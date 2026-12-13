//! `git lfs update`: install or upgrade the four Git LFS hooks.
//!
//! A hook that is missing, empty, or one of our older templates is
//! written. If any hook has other content, nothing is written: the
//! conflict is printed and the exit code is 2. `--force` overwrites such
//! hooks, and `--manual` prints what to add to each hook instead of
//! writing anything. The two can't be combined.
//!
//! First, old `lfs.<url>.access` values are rewritten in the local config:
//! `private` becomes `basic`, and anything other than `basic` is removed.

use std::path::Path;

use git_lfs_git::config::{self, ConfigScope};

use crate::install;

/// The error for `--force` with `--manual`, which `install` also uses.
pub const FORCE_AND_MANUAL: &str = "You cannot use --force and --manual options together";

/// The hooks, in the order `--manual` prints them, which is upstream's.
const HOOKS: &[&str] = &["pre-push", "post-checkout", "post-commit", "post-merge"];

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error(transparent)]
    Install(#[from] install::InstallError),
    /// The command was run outside a repository.
    #[error("Not in a Git repository.")]
    NotInRepo,
}

/// Run `git lfs update` and return the exit code.
///
/// That's 0 on success and 2 after printing a hook conflict to stderr.
/// Outside a repository it returns [`UpdateError::NotInRepo`], which the
/// caller prints and turns into exit code 128, as upstream does.
pub fn run(repo: &git_lfs_git::Repo, force: bool, manual: bool) -> Result<u8, UpdateError> {
    repo.git_dir().map_err(|_| UpdateError::NotInRepo)?;
    migrate_access(repo);
    if force && manual {
        eprintln!("{FORCE_AND_MANUAL}");
        return Ok(2);
    }
    if manual {
        print_manual(repo)?;
        return Ok(0);
    }

    let opts = install::InstallOptions {
        scope: install::InstallScope::Local,
        force,
        skip_repo: false,
        skip_smudge: false,
    };
    match install::install_all_hooks(repo, &opts) {
        Ok(()) => {
            println!("Updated Git hooks.");
            Ok(0)
        }
        Err(install::InstallError::HookConflict { hook, existing }) => {
            install::print_hook_conflict(&hook, &existing);
            Ok(2)
        }
        Err(e) => Err(e.into()),
    }
}

/// Rewrite the `lfs.<url>.access` values older versions wrote, as
/// upstream does in `update`, and in `install` in a repository.
///
/// Changes are made in the local config, and failures are ignored, so a
/// value set in another file is reported but stays.
pub fn migrate_access(repo: &git_lfs_git::Repo) {
    for (key, value) in access_settings(repo) {
        let url = &key["lfs.".len()..key.len() - ".access".len()];
        match value.as_str() {
            "basic" => {}
            "private" => {
                let _ = config::set(repo, ConfigScope::Local, &key, "basic");
                println!("Updated {url} access from private to basic.");
            }
            _ => {
                let _ = config::unset(repo, ConfigScope::Local, &key);
                println!("Removed invalid {url} access of {value}.");
            }
        }
    }
}

/// Every `lfs.<url>.access` key in Git's config with its effective value,
/// in config order, as `git config --get-regexp '^lfs\..*\.access$'`
/// lists them.
fn access_settings(repo: &git_lfs_git::Repo) -> Vec<(String, String)> {
    let mut settings: Vec<(String, String)> = Vec::new();
    for (key, value) in repo.config().git_entries() {
        // The key's first and last parts are lowercase, and it has a URL
        // between them, even an empty one.
        let is_access =
            key.len() >= "lfs..access".len() && key.starts_with("lfs.") && key.ends_with(".access");
        if !is_access {
            continue;
        }
        let (key, value) = (key.to_owned(), value.to_owned());
        // A later value overrides an earlier one.
        match settings.iter_mut().find(|(k, _)| *k == key) {
            Some(existing) => existing.1 = value,
            None => settings.push((key, value)),
        }
    }
    settings
}

/// Show the hooks directory relative to the Git directory's parent (the
/// working tree root, normally) or to `cwd`, or absolute if it's under
/// neither.
fn display_hooks_dir(cwd: &Path, git_dir: &Path, hooks_dir: &Path) -> String {
    let work_root = git_dir.parent().unwrap_or(git_dir);
    if let Ok(rel) = hooks_dir.strip_prefix(work_root) {
        return rel.display().to_string();
    }
    if let Ok(rel) = hooks_dir.strip_prefix(cwd) {
        return rel.display().to_string();
    }
    hooks_dir.display().to_string()
}

/// Print what to add to each hook to install it by hand.
pub fn print_manual(repo: &git_lfs_git::Repo) -> Result<(), UpdateError> {
    let git_dir = repo.git_dir().map_err(|_| UpdateError::NotInRepo)?;
    let hooks_dir = install::effective_hooks_dir(repo)?;
    let display_dir = display_hooks_dir(repo.cwd(), git_dir, &hooks_dir);
    let mut first = true;
    for hook in HOOKS {
        if !first {
            println!();
        }
        first = false;
        println!("Add the following to '{display_dir}/{hook}':");
        println!();
        for line in install::current_template(hook).lines() {
            println!("\t{line}");
        }
    }
    Ok(())
}
