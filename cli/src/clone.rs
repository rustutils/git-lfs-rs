//! `git lfs clone`: the deprecated wrapper around `git clone`.
//!
//! It runs `git clone` with the LFS filters turned off, like upstream's
//! `gitConfigNoLFS`, so the working tree gets pointer files. Then it runs
//! `git lfs pull` in the new repository, and `git lfs pull` in each
//! submodule if submodules were cloned, and installs the hooks unless
//! `--skip-repo` is given.
//!
//! With `--bare` or `--no-checkout`, the objects for the current ref are
//! fetched without a checkout, as in upstream.

use crate::error::{FileAction, FileError};
use std::path::{Path, PathBuf};

use crate::fetch;
use crate::install;
use crate::pull;

#[derive(Debug, thiserror::Error)]
pub enum CloneError {
    #[error("missing repository URL")]
    MissingRepo,
    #[error("`git clone` failed: exit status {0}")]
    CloneFailed(i32),
    #[error("Unable to find clone dir at {0:?}")]
    MissingCloneDir(String),
    #[error(transparent)]
    Pull(#[from] pull::PullCommandError),
    #[error(transparent)]
    Fetch(#[from] fetch::FetchCommandError),
    /// `git lfs pull` failed in a submodule. Its errors were printed.
    #[error("Error performing `git lfs pull` for submodules: exit status {0}")]
    Submodules(i32),
    /// The clone has a repository format version this doesn't know. Its
    /// error was printed, and this is the exit code.
    #[error("unknown repository format version")]
    RepositoryFormat(u8),
    /// The hooks couldn't be installed in the clone.
    #[error(transparent)]
    Hooks(#[from] install::InstallError),
    /// `git clone` or `git submodule` couldn't be run.
    #[error(transparent)]
    Git(#[from] git_lfs_git::BackendError),
    #[error(transparent)]
    File(#[from] crate::error::FileError),
}

/// The command line split into what `git clone` gets and what this
/// command needs to know.
#[derive(Default)]
struct DecodedArgs {
    /// Arguments for `git clone`, which are all of them except
    /// `--include`, `--exclude`, and `--skip-repo`.
    forward: Vec<String>,
    /// The repository and the optional directory.
    positional: Vec<String>,
    no_checkout: bool,
    bare: bool,
    skip_repo: bool,
    /// `--recursive` or `--recurse-submodules`.
    recurse_submodules: bool,
    include: Vec<String>,
    exclude: Vec<String>,
}

pub fn run(repo: &git_lfs_git::Repo, raw_args: &[String]) -> Result<(), CloneError> {
    let decoded = decode_args(raw_args);

    if decoded.positional.is_empty() {
        return Err(CloneError::MissingRepo);
    }

    eprintln!("WARNING: `git lfs clone` is deprecated and will not be updated");
    eprintln!("          with new flags from `git clone`");
    eprintln!();
    eprintln!("`git clone` has been updated in upstream Git to have comparable");
    eprintln!("speeds to `git lfs clone`.");

    let no_filters = [
        "filter.lfs.smudge=",
        "filter.lfs.clean=",
        "filter.lfs.process=",
        "filter.lfs.required=false",
    ];
    let status = git_lfs_git::remote::clone(repo, &no_filters, &decoded.forward)?;
    if !status.success() {
        return Err(CloneError::CloneFailed(status.code().unwrap_or(1)));
    }

    let clonedir = derive_clone_dir(repo.cwd(), &decoded.positional)?;
    // Like upstream, work from inside the clone. Child processes, such as
    // a custom transfer adapter for a local remote, start there too.
    std::env::set_current_dir(&clonedir).map_err(FileError::at(FileAction::Enter, &clonedir))?;
    let repo = &crate::open_repo(&clonedir);
    let _config = repo.config();
    if let Some(code) = crate::verify_repository_version(repo) {
        return Err(CloneError::RepositoryFormat(code));
    }

    // An empty repository has no HEAD commit. Upstream skips the pull
    // then too.
    if git_lfs_git::refs::resolve(repo, "HEAD").is_some() {
        if decoded.bare || decoded.no_checkout {
            // Without a checkout, only fetch, like upstream's `fetchRef`.
            // The index is empty, so the ref's tree is scanned instead.
            // Objects that fail are listed but don't fail the clone.
            let head = ["HEAD".into()];
            let opts = fetch::FetchOptions {
                args: &head,
                stdin_lines: &[],
                dry_run: false,
                json: false,
                all: false,
                refetch: false,
                stdin: false,
                prune: false,
                recent: false,
                include: &decoded.include,
                exclude: &decoded.exclude,
                announce_refs: false,
            };
            fetch::fetch(repo, &opts)?;
        } else {
            pull::pull_with_filter(repo, &[], &decoded.include, &decoded.exclude)?;
            if decoded.recurse_submodules {
                // Git passes the `-c` options on to submodules, so they
                // have pointer files too.
                let status = git_lfs_git::remote::submodule_foreach(repo, "git lfs pull")?;
                if !status.success() {
                    return Err(CloneError::Submodules(status.code().unwrap_or(1)));
                }
            }
        }
    }

    // Like upstream, a hook from a template that isn't ours stops here,
    // with the clone already made.
    if !decoded.skip_repo {
        let opts = install::InstallOptions {
            scope: install::InstallScope::Local,
            force: false,
            skip_repo: false,
            skip_smudge: false,
        };
        install::install_all_hooks(repo, &opts)?;
    }

    Ok(())
}

/// Split the command line into the `git clone` arguments and the flags
/// this command handles.
fn decode_args(raw: &[String]) -> DecodedArgs {
    let mut d = DecodedArgs::default();
    let mut args = raw.iter();
    let mut after_dashdash = false;
    while let Some(a) = args.next() {
        if after_dashdash {
            d.forward.push(a.clone());
            d.positional.push(a.clone());
            continue;
        }
        match a.as_str() {
            "--" => {
                d.forward.push(a.clone());
                after_dashdash = true;
                continue;
            }
            "--skip-repo" => {
                d.skip_repo = true;
                continue;
            }
            "-I" | "--include" => {
                d.include.extend(args.next().cloned());
                continue;
            }
            "-X" | "--exclude" => {
                d.exclude.extend(args.next().cloned());
                continue;
            }
            "--bare" => d.bare = true,
            "--recursive" | "--recurse-submodules" => d.recurse_submodules = true,
            _ => {}
        }
        if let Some(v) = a.strip_prefix("--include=") {
            d.include.push(v.to_owned());
            continue;
        }
        if let Some(v) = a.strip_prefix("--exclude=") {
            d.exclude.push(v.to_owned());
            continue;
        }
        d.forward.push(a.clone());
        let Some(option) = a.strip_prefix('-') else {
            d.positional.push(a.clone());
            continue;
        };
        let value_follows = if option.starts_with('-') {
            d.no_checkout |= a == "--no-checkout";
            d.recurse_submodules |= a.starts_with("--recurse-submodules=");
            value_taking_long(a)
        } else {
            // Bundled short flags, such as `-lvn` or `-nbmain`.
            let cluster = short_cluster(option);
            d.no_checkout |= cluster.no_checkout;
            cluster.value_follows
        };
        // Pass a flag's separate value through without taking it as the
        // repository or directory.
        if value_follows {
            d.forward.extend(args.next().cloned());
        }
    }
    d
}

/// Whether `s` is a long `git clone` option whose value is the next
/// argument.
///
/// A missing option here makes its value look like the repository or
/// directory.
fn value_taking_long(s: &str) -> bool {
    if s.contains('=') {
        return false;
    }
    matches!(
        s,
        "--template"
            | "--origin"
            | "--branch"
            | "--upload-pack"
            | "--reference"
            | "--reference-if-able"
            | "--separate-git-dir"
            | "--depth"
            | "--config"
            | "--shallow-since"
            | "--shallow-exclude"
            | "--jobs"
            | "--server-option"
            | "--filter"
            | "--bundle-uri"
            | "--revision"
    )
}

/// What a cluster of short `git clone` options, after its `-`, says.
#[derive(Debug, PartialEq, Eq)]
struct ShortCluster {
    /// `n`, for `--no-checkout`, is one of the options.
    no_checkout: bool,
    /// The last option takes a value that's the next argument.
    value_follows: bool,
}

/// Read a cluster of short options as Git does.
///
/// The first option that takes a value, such as `b`, ends the cluster:
/// the rest is its value, as in `-bmain`, or the next argument is when
/// nothing's left.
fn short_cluster(rest: &str) -> ShortCluster {
    let mut no_checkout = false;
    for (i, c) in rest.char_indices() {
        match c {
            'o' | 'b' | 'u' | 'c' | 'j' => {
                return ShortCluster {
                    no_checkout,
                    value_follows: i + c.len_utf8() == rest.len(),
                };
            }
            'n' => no_checkout = true,
            _ => {}
        }
    }
    ShortCluster {
        no_checkout,
        value_follows: false,
    }
}

/// Find the new repository, like upstream.
///
/// That's the last positional argument if it's an existing directory,
/// and otherwise the repository's base name without `.git`.
fn derive_clone_dir(cwd: &Path, args: &[String]) -> Result<PathBuf, CloneError> {
    let last = args.last().ok_or(CloneError::MissingRepo)?;
    let abs_last = if Path::new(last).is_absolute() {
        PathBuf::from(last)
    } else {
        cwd.join(last)
    };
    if abs_last.is_dir() {
        return Ok(abs_last);
    }
    // Derive from the URL basename.
    let base = Path::new(last)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = base.strip_suffix(".git").unwrap_or(&base);
    let derived = cwd.join(base);
    if derived.is_dir() {
        return Ok(derived);
    }
    Err(CloneError::MissingCloneDir(derived.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(args: &[&str]) -> DecodedArgs {
        decode_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_value_in_a_short_option_is_not_more_options() {
        let d = decode(&["-bmain", "https://h/r.git", "dir"]);
        assert!(!d.no_checkout, "the n in main was read as -n");
        assert_eq!(d.positional, ["https://h/r.git", "dir"]);
    }

    #[test]
    fn short_options_bundle_like_git() {
        let d = decode(&["-qn", "https://h/r.git"]);
        assert!(d.no_checkout);

        // `b` takes the next argument when nothing's left after it.
        let d = decode(&["-nb", "main", "https://h/r.git"]);
        assert!(d.no_checkout);
        assert_eq!(d.positional, ["https://h/r.git"]);
        assert_eq!(d.forward, ["-nb", "main", "https://h/r.git"]);

        let d = decode(&["-b", "dev", "https://h/r.git"]);
        assert!(!d.no_checkout);
        assert_eq!(d.positional, ["https://h/r.git"]);
    }
}
