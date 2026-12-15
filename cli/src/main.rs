use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;

use clap::{Arg, CommandFactory, FromArgMatches};
use git_lfs_store::Store;

// First, so that its `print!` family replaces std's in every module.
#[macro_use]
mod stdio;

mod action_auth;
mod checkout;
mod checkout_file;
mod client_key;
mod clone;
mod completion;
mod dedup;
mod env;
mod error;
mod ext;
mod fetch;
mod fetcher;
mod filter_cmd;
mod fsck;
mod git_version;
mod hooks;
mod http_client;
mod humanize;
mod install;
mod interrupt;
mod lock;
mod lock_cache;
mod lock_client;
mod lockable;
mod locks_verify;
mod logs;
mod ls_files;
mod merge_driver;
mod migrate;
mod pointer_cmd;
mod pre_push;
mod prune;
mod pull;
mod push;
mod quote;
mod ref_args;
mod smudge_fetcher;
mod standalone_file;
mod status;
mod trace_log;
mod track;
mod track_cmd;
mod update;

use fetcher::LfsFetcher;

use git_lfs::args::{
    CheckoutArgs, CleanArgs, Cli, CloneArgs, Command, CompletionArgs, DedupArgs, EnvArgs, ExtArgs,
    ExtCmd, ExtListArgs, FetchArgs, FilterProcessArgs, FsckArgs, InstallArgs, LockArgs, LocksArgs,
    LogsArgs, LogsSub, LsFilesArgs, MergeDriverArgs, MigrateArgs, MigrateCmd, MigrateExportArgs,
    MigrateImportArgs, MigrateInfoArgs, PointerArgs, PostCheckoutArgs, PostCommitArgs,
    PostMergeArgs, PrePushArgs, PruneArgs, PullArgs, PushArgs, SmudgeArgs, StandaloneFileArgs,
    StatusArgs, TrackArgs, UninstallArgs, UnlockArgs, UntrackArgs, UpdateArgs, VersionArgs,
};

/// Strip the backticks from all help text in the clap command tree.
///
/// The help text keeps them for the man pages and the manual, which render
/// them as code. In a terminal they're noise.
fn strip_backticks_in_help(cmd: clap::Command) -> clap::Command {
    let mut cmd = cmd.mut_args(strip_backticks_in_arg);
    let about = cmd.get_about().map(|s| s.to_string().replace('`', ""));
    let long_about = cmd.get_long_about().map(|s| s.to_string().replace('`', ""));
    if let Some(s) = about {
        cmd = cmd.about(s);
    }
    if let Some(s) = long_about {
        cmd = cmd.long_about(s);
    }
    cmd.mut_subcommands(strip_backticks_in_help)
}

fn strip_backticks_in_arg(arg: Arg) -> Arg {
    let help = arg.get_help().map(|s| s.to_string().replace('`', ""));
    let long_help = arg.get_long_help().map(|s| s.to_string().replace('`', ""));
    let mut arg = arg;
    if let Some(s) = help {
        arg = arg.help(s);
    }
    if let Some(s) = long_help {
        arg = arg.long_help(s);
    }
    arg
}

/// The command-line parser, with the commands grouped in its help.
fn command() -> clap::Command {
    git_lfs::help::with_grouped_commands(strip_backticks_in_help(Cli::command()))
}

/// The exit code for a command line that can't be parsed.
const USAGE_ERROR: u8 = 127;

/// The exit code for an error, like upstream's `Exit` and `ExitWithError`.
const ERROR: u8 = 2;

fn main() -> ExitCode {
    // Git before 2.40 sets this for the processes it starts while recursing
    // into submodules. Passed back to Git, it adds `--super-prefix` to every
    // command, which most commands refuse. Upstream drops it too.
    //
    // SAFETY: Nothing else runs yet, so no other thread reads the
    // environment.
    unsafe {
        std::env::remove_var("GIT_INTERNAL_SUPER_PREFIX");
    }
    trace_log::install();
    http_client::install_crypto_provider();
    install_panic_hook();
    interrupt::install();
    let cmd = command();
    // The completion scripts' request, handled before clap so that the
    // words being completed aren't parsed as our own arguments.
    // `args_os`, since `args` panics on an argument that isn't UTF-8.
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if let Some((first, rest)) = argv.split_first() {
        let descriptions = match first.as_str() {
            "__complete" => Some(true),
            "__completeNoDesc" => Some(false),
            _ => None,
        };
        if let Some(descriptions) = descriptions {
            return ExitCode::from(completion::run_complete(cmd, rest, descriptions));
        }
    }
    let cli = match cmd
        .try_get_matches()
        .and_then(|matches| Cli::from_arg_matches(&matches))
    {
        Ok(cli) => cli,
        Err(e) => {
            e.print().ok();
            // Help and version requests exit 0. A command line that
            // can't be parsed exits 127, like upstream.
            return ExitCode::from(if e.use_stderr() { USAGE_ERROR } else { 0 });
        }
    };
    if cli.version {
        println!("{}", version());
        return ExitCode::SUCCESS;
    }
    // Without a command, print the help and exit 0, like upstream.
    let Some(command) = cli.command else {
        command().print_help().ok();
        return ExitCode::SUCCESS;
    };
    let result = dispatch(command);
    // A command that stopped because of Ctrl-C exits as upstream does,
    // without its own error.
    if interrupt::interrupted() {
        interrupt::exit();
    }
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprint!("{}", error::render(&*e));
            if error::unexpected(&*e) {
                logs::crash(&error::trace(&*e));
            }
            ExitCode::from(ERROR)
        }
    }
}

/// What `git lfs version` prints, such as `git-lfs/0.16.0 (rust)`.
pub(crate) fn version() -> String {
    format!("git-lfs/{} (rust)", env!("CARGO_PKG_VERSION"))
}

/// Write a crash log when the program panics, and exit with code 2, as
/// upstream does when it panics.
///
/// Release builds abort on a panic, so it ends the program in any thread.
/// The hook exits in debug builds too, so they behave the same.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("{info}");
        let backtrace = std::backtrace::Backtrace::force_capture();
        logs::crash(&format!("{info}\n\n{backtrace}"));
        std::process::exit(ERROR.into());
    }));
}

/// Git environment variables holding paths, which Git resolves against the
/// current directory.
const PATH_GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
];

/// The values of [`PATH_GIT_ENV_VARS`] before [`canonicalize_path_envs`]
/// made them absolute.
static ORIGINAL_PATH_ENVS: OnceLock<Vec<(&'static str, OsString)>> = OnceLock::new();

/// The value environment variable `name` had at startup, if it's one of
/// [`PATH_GIT_ENV_VARS`] and was set.
///
/// `git lfs env` prints these, as upstream does.
pub fn original_path_env(name: &str) -> Option<OsString> {
    ORIGINAL_PATH_ENVS
        .get()?
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.clone())
}

/// Make relative [`PATH_GIT_ENV_VARS`] absolute against `base`.
///
/// Otherwise a later `git -C <dir>` would resolve them against `<dir>`.
/// The original values stay available through [`original_path_env`].
fn canonicalize_path_envs(base: &Path) {
    let mut snapshot = Vec::new();
    for name in PATH_GIT_ENV_VARS {
        let Some(raw) = std::env::var_os(name) else {
            continue;
        };
        snapshot.push((*name, raw.clone()));
        if raw.is_empty() {
            continue;
        }
        let p = Path::new(&raw);
        if p.is_absolute() {
            continue;
        }
        let absolute = base.join(p);
        // SAFETY: This runs at the start of `dispatch`, before any other
        // thread exists, so nothing can read the environment at the same
        // time.
        unsafe {
            std::env::set_var(name, absolute);
        }
    }
    let _ = ORIGINAL_PATH_ENVS.set(snapshot);
}

/// Turn the scope flags of `install` and `uninstall` into a scope.
///
/// With no flag it's global. More than one flag is an error, with
/// upstream's message.
fn resolve_install_scope(
    local: bool,
    system: bool,
    worktree: bool,
    file: Option<PathBuf>,
) -> Result<install::InstallScope, &'static str> {
    let count = [local, system, worktree, file.is_some()]
        .iter()
        .filter(|b| **b)
        .count();
    if count > 1 {
        return Err(
            "Only one of the --local, --system, --worktree, and --file options can be specified.",
        );
    }
    Ok(if let Some(p) = file {
        install::InstallScope::File(p)
    } else if local {
        install::InstallScope::Local
    } else if system {
        install::InstallScope::System
    } else if worktree {
        install::InstallScope::Worktree
    } else {
        install::InstallScope::Global
    })
}

/// Print a failed `git config` write and return exit code 2, or return
/// `None` for any other error.
///
/// It goes to stdout, since t-install.sh and t-install-worktree.sh only
/// capture stdout.
fn handle_install_config_failure(e: &install::InstallError) -> Option<u8> {
    if let install::InstallError::ConfigCommandFailed { .. } = e {
        println!("{e}");
        Some(2)
    } else {
        None
    }
}

/// Path patterns from the command line as text, with bytes that aren't
/// UTF-8 replaced, which is how the paths they're matched against are
/// compared.
fn lossy(patterns: &[OsString]) -> Vec<String> {
    patterns
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

/// Outside a repository, print upstream's message to stdout and return
/// exit code 128, as upstream's `requireInRepo` does.
fn bail_if_outside_repo(repo: &git_lfs_git::Repo) -> Option<u8> {
    if !repo.exists() {
        println!("Not in a Git repository.");
        return Some(128);
    }
    None
}

/// Check `lfs.repositoryformatversion` in the local config, as upstream's
/// `verifyRepositoryVersion` does for the commands that work on a
/// repository.
///
/// An unset value is set to 0. Any other value prints upstream's error to
/// stdout and returns exit code 128, so that a repository a newer Git LFS
/// marked isn't changed. Outside a repository there's nothing to check.
pub(crate) fn verify_repository_version(repo: &git_lfs_git::Repo) -> Option<u8> {
    use git_lfs_git::config::{self, ConfigScope};
    const KEY: &str = "lfs.repositoryformatversion";
    if !repo.exists() {
        return None;
    }
    match config::get(repo, ConfigScope::Local, KEY) {
        Ok(None) => {
            let _ = config::set(repo, ConfigScope::Local, KEY, "0");
            None
        }
        Ok(Some(val)) if val == "0" => None,
        Ok(Some(val)) => {
            println!("Unknown repository format version: {val}");
            Some(128)
        }
        Err(_) => None,
    }
}

/// The exit code of a hook command, after printing why one that wasn't
/// run by Git won't run, on stdout like upstream.
fn hook_exit_code(result: Result<(), hooks::HookError>) -> u8 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            println!("{e}");
            1
        }
    }
}

/// Print a migrate error and return the exit code.
fn handle_migrate_error(e: migrate::MigrateError) -> u8 {
    eprint!("{}", error::render(&e));
    ERROR
}

/// Split each of `values` on commas, trimming whitespace and dropping
/// empty entries.
///
/// Upstream accepts `--include="*.md, *.txt"`.
fn split_csv(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Open the repository's object store, which every command should do
/// here so that they all honor `core.sharedRepository`.
///
/// Objects in Git alternates aren't looked for: see
/// [`open_store_with_alternates`]. Errors outside a repository.
pub(crate) fn open_store(repo: &git_lfs_git::Repo) -> Result<Store, git_lfs_git::Error> {
    let store = Store::new(repo.lfs_dir()?);
    Ok(match repo.config().get("core.sharedRepository") {
        Some(shared) => store.with_shared_repository(shared),
        None => store,
    })
}

/// [`open_store`] for a command that reads objects: one that is missing
/// is taken from a Git alternate's LFS objects if it's there, as after
/// `git clone --shared` or `--reference`.
pub(crate) fn open_store_with_alternates(
    repo: &git_lfs_git::Repo,
) -> Result<Store, git_lfs_git::Error> {
    let alternates = git_lfs_git::lfs_alternate_dirs(repo).unwrap_or_default();
    Ok(open_store(repo)?.with_references(alternates))
}

/// The lines of stdin for `--stdin`, trimmed and without the empty ones.
///
/// A line needn't be UTF-8, as a ref name needn't be.
fn read_stdin_lines() -> io::Result<Vec<OsString>> {
    let mut input = Vec::new();
    io::stdin().lock().read_to_end(&mut input)?;
    Ok(input
        .split(|&b| b == b'\n')
        .map(<[u8]>::trim_ascii)
        .filter(|line| !line.is_empty())
        .map(ref_args::from_bytes)
        .collect())
}

/// A command that handled several items, some of which failed. Each
/// failure was printed already.
#[derive(Debug, thiserror::Error)]
enum SomeFailed {
    #[error("one or more objects failed to upload")]
    Upload,
    #[error("pre-push: one or more objects failed to upload")]
    PrePush,
    #[error("one or more locks failed")]
    Lock,
    #[error("one or more unlocks failed")]
    Unlock,
}

/// Open the repository containing `cwd`, once for the command.
///
/// Warns about the `.lfsconfig` keys that were left out, in upstream's
/// wording. Errors are reported and the command goes on, as upstream's
/// do: if Git can't be run, it's as outside a repository, and a config Git
/// can't read is left out.
pub(crate) fn open_repo(cwd: &Path) -> git_lfs_git::Repo {
    let repo = match git_lfs_git::Repo::open(cwd) {
        Ok(repo) => repo,
        Err(e) => {
            if matches!(e, git_lfs_git::Error::FindRepository { .. }) {
                eprint!("{}", error::render(&e));
            } else {
                report_config_error(&e);
            }
            git_lfs_git::Repo::open_with_config(cwd, git_lfs_git::Config::default())
        }
    };
    let config = repo.config();
    if let Some(e) = config.lfsconfig_error() {
        report_config_error(e);
    }
    let ignored = config.ignored_lfsconfig_keys();
    if !ignored.is_empty() {
        eprintln!("warning: These unsafe '.lfsconfig' keys were ignored:");
        eprintln!();
        for key in ignored {
            eprintln!("  {key}");
        }
    }
    repo
}

/// Print upstream's line for a config Git couldn't read, then how the
/// backend failed. Upstream's headline already says what failed.
fn report_config_error(e: &git_lfs_git::Error) {
    let shown: &(dyn std::error::Error + 'static) = match e.backend_error() {
        Some(backend) => backend,
        None => e,
    };
    eprint!("Error reading `git config`: {}", error::render(shown));
}

/// The root of the working tree, or Git's reason for there being none.
pub(crate) fn work_tree(repo: &git_lfs_git::Repo) -> Result<PathBuf, git_lfs_git::Error> {
    repo.work_tree().map(Into::into)
}

fn dispatch(cmd: Command) -> Result<u8, Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    canonicalize_path_envs(&cwd);
    let repo = &open_repo(&cwd);
    logs::set_crash_dir(repo);
    let config = repo.config();

    // Delete leftover temporary objects. Upstream does this when a
    // command exits instead.
    if let Ok(store) = open_store(repo) {
        store.cleanup_tmp_objects();
    }

    match cmd {
        Command::Clean(CleanArgs { path }) => return filter_cmd::clean(repo, path.as_deref()),
        Command::Smudge(SmudgeArgs { path, skip }) => {
            return filter_cmd::smudge(repo, path.as_deref(), skip);
        }
        Command::Install(InstallArgs {
            local,
            system,
            worktree,
            file,
            force,
            skip_repo,
            skip_smudge,
            manual,
        }) => {
            if let Err(msg) = git_version::require(repo) {
                eprintln!("{msg}");
                return Ok(2);
            }
            let scope = match resolve_install_scope(local, system, worktree, file) {
                Ok(s) => s,
                Err(msg) => {
                    eprintln!("{msg}");
                    return Ok(2);
                }
            };
            if scope.is_repo_scope() {
                if let Some(code) = bail_if_outside_repo(repo) {
                    return Ok(code);
                }
                if let Some(code) = verify_repository_version(repo) {
                    return Ok(code);
                }
            }
            // The same condition `install::install` uses for hooks.
            let hooks_active = !skip_repo && (scope.is_repo_scope() || repo.exists());
            if hooks_active && force && manual {
                eprintln!("{}", update::FORCE_AND_MANUAL);
                return Ok(2);
            }
            if hooks_active {
                update::migrate_access(repo);
            }
            let opts = install::InstallOptions {
                scope,
                force,
                // With `--manual`, the hooks are printed instead.
                skip_repo: skip_repo || manual,
                skip_smudge,
            };
            match install::install(repo, &opts) {
                Ok(()) => {
                    if hooks_active && manual {
                        update::print_manual(repo)?;
                    } else if hooks_active {
                        println!("Updated Git hooks.");
                    }
                    println!("Git LFS initialized.");
                }
                Err(e @ install::InstallError::FilterAttribute { .. }) => {
                    // On stdout, like upstream: t-install.sh only
                    // captures stdout.
                    println!("warning: {e}");
                    println!("Run `git lfs install --force` to reset Git configuration.");
                    return Ok(2);
                }
                Err(install::InstallError::HookConflict { hook, existing }) => {
                    install::print_hook_conflict(&hook, &existing);
                    return Ok(2);
                }
                Err(e) if let Some(code) = handle_install_config_failure(&e) => {
                    return Ok(code);
                }
                Err(e) => return Err(Box::new(e)),
            }
        }
        Command::Uninstall(UninstallArgs {
            mode,
            local,
            system,
            worktree,
            file,
            skip_repo,
        }) => {
            let scope = match resolve_install_scope(local, system, worktree, file) {
                Ok(s) => s,
                Err(msg) => {
                    eprintln!("{msg}");
                    return Ok(2);
                }
            };
            let hooks_only = match mode.as_deref() {
                None => false,
                Some("hooks") => true,
                Some(other) => {
                    eprintln!("git-lfs: unknown mode {other:?}");
                    return Ok(2);
                }
            };
            if scope.is_repo_scope()
                && let Some(code) = bail_if_outside_repo(repo)
            {
                return Ok(code);
            }
            let opts = install::UninstallOptions {
                scope: scope.clone(),
                skip_repo,
                hooks_only,
            };
            if install::uninstall(repo, &opts)? {
                println!("Hooks for this repository have been removed.");
            }
            if !hooks_only && let Some(message) = scope.removed_message() {
                println!("{message}");
            }
        }
        Command::Clone(CloneArgs { args }) => {
            match clone::run(repo, &args) {
                Ok(()) => {}
                // Upstream exits 2 with this, after the submodules'
                // own errors.
                Err(e @ clone::CloneError::Submodules(_)) => {
                    eprintln!("{e}");
                    return Ok(2);
                }
                Err(clone::CloneError::Hooks(install::InstallError::HookConflict {
                    hook,
                    existing,
                })) => {
                    install::print_hook_conflict(&hook, &existing);
                    return Ok(2);
                }
                Err(clone::CloneError::RepositoryFormat(code)) => return Ok(code),
                Err(clone::CloneError::Hooks(e)) => {
                    eprintln!("{e}");
                    return Ok(2);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Command::FilterProcess(FilterProcessArgs { skip }) => {
            return filter_cmd::filter_process(repo, skip);
        }
        Command::Fetch(FetchArgs {
            args,
            dry_run,
            json,
            all,
            refetch,
            stdin,
            prune,
            recent,
            include,
            exclude,
        }) => {
            if let Some(code) = verify_repository_version(repo) {
                return Ok(code);
            }
            let (include, exclude) = (lossy(&include), lossy(&exclude));
            let stdin_lines = if stdin {
                read_stdin_lines()?
            } else {
                Vec::new()
            };
            let opts = fetch::FetchOptions {
                args: &args,
                stdin_lines: &stdin_lines,
                dry_run,
                json,
                all,
                refetch,
                stdin,
                prune,
                recent,
                include: &include,
                exclude: &exclude,
                announce_refs: true,
            };
            match fetch::fetch(repo, &opts) {
                Ok(outcome) => {
                    if !outcome.report.is_complete_success() {
                        eprintln!(
                            "error: failed to fetch some objects from '{}'",
                            outcome.endpoint
                        );
                        return Ok(2);
                    }
                }
                Err(e @ fetch::FetchCommandError::NotInRepo) => {
                    // On stdout, like upstream: t-fetch.sh only captures
                    // stdout.
                    println!("{e}");
                    return Ok(128);
                }
                Err(fetch::FetchCommandError::Prune(e)) if e.exits_2() => {
                    eprintln!("{e}");
                    return Ok(2);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Command::Pull(PullArgs {
            args,
            include,
            exclude,
        }) => {
            if let Some(code) = verify_repository_version(repo) {
                return Ok(code);
            }
            let (include, exclude) = (lossy(&include), lossy(&exclude));
            match pull::pull_with_filter(repo, &args, &include, &exclude) {
                Ok(()) => {}
                Err(pull::PullCommandError::Fetch(e @ fetch::FetchCommandError::NotInRepo)) => {
                    println!("{e}");
                    return Ok(128);
                }
                Err(e @ pull::PullCommandError::FetchFailures(_)) => {
                    // Upstream exits 2 when objects fail to download,
                    // and t-pull.sh checks for that.
                    eprintln!("{e}");
                    return Ok(2);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Command::Push(PushArgs {
            remote,
            args,
            dry_run,
            all,
            stdin,
            object_id,
        }) => {
            let stdin_lines = if stdin {
                read_stdin_lines()?
            } else {
                Vec::new()
            };
            let opts = push::PushOptions {
                args: &args,
                stdin_lines: &stdin_lines,
                dry_run,
                all,
                stdin,
                object_id,
            };
            let outcome = match push::push(repo, &remote, &opts) {
                Ok(outcome) => outcome,
                Err(e @ push::PushCommandError::MissingArgument(_)) => {
                    println!("{e}");
                    return Ok(1);
                }
                Err(e) => return Err(e.into()),
            };
            if outcome.aborted {
                return Ok(2);
            }
            if !outcome.report.is_complete_success() {
                return Err(Box::new(SomeFailed::Upload));
            }
        }
        Command::PostCheckout(PostCheckoutArgs { args }) => {
            return Ok(hook_exit_code(hooks::post_checkout(repo, &args)));
        }
        Command::PostCommit(PostCommitArgs { args: _ }) => {
            hooks::post_commit(repo);
        }
        Command::PostMerge(PostMergeArgs { args }) => {
            return Ok(hook_exit_code(hooks::post_merge(repo, &args)));
        }
        Command::PrePush(PrePushArgs {
            remote,
            url: _,
            dry_run,
        }) => {
            let Some(remote) = remote else {
                return Ok(hook_exit_code(Err(hooks::HookError::NotRunByGit(
                    "pre-push",
                ))));
            };
            let stdin = io::stdin().lock();
            let outcome = pre_push::pre_push(repo, &remote, stdin, dry_run)?;
            if outcome.aborted {
                return Ok(2);
            }
            if !outcome.report.is_complete_success() {
                return Err(Box::new(SomeFailed::PrePush));
            }
        }
        Command::Track(TrackArgs {
            patterns,
            lockable,
            not_lockable,
            dry_run,
            verbose,
            json,
            no_excluded,
            filename,
            no_modify_attrs,
        }) => {
            return track_cmd::run(track_cmd::Args {
                repo,
                patterns: &patterns,
                lockable,
                not_lockable,
                dry_run,
                verbose,
                json,
                no_excluded,
                filename,
                no_modify_attrs,
            })
            .map_err(Into::into);
        }
        Command::StandaloneFile(StandaloneFileArgs) => {
            if let Some(code) = bail_if_outside_repo(repo) {
                return Ok(code);
            }
            standalone_file::run(repo)?;
        }
        Command::Dedup(DedupArgs { test }) => {
            if let Some(code) = bail_if_outside_repo(repo) {
                return Ok(code);
            }
            if let Some(code) = verify_repository_version(repo) {
                return Ok(code);
            }
            return dedup::run(repo, test).map_err(Into::into);
        }
        Command::Completion(CompletionArgs { shell }) => {
            return Ok(completion::run(shell.as_deref()));
        }
        Command::Version(VersionArgs) => {
            println!("{}", version());
        }
        Command::Pointer(PointerArgs {
            file,
            pointer,
            stdin,
            check,
            strict,
            no_strict,
            no_extensions,
        }) => {
            let opts = pointer_cmd::Options {
                file,
                pointer,
                stdin,
                check,
                strict,
                no_strict,
                no_extensions,
                extensions: git_lfs_filter::ExtensionCommands::from_config(config),
            };
            let code = pointer_cmd::run(repo, &opts)?;
            return Ok(code as u8);
        }
        Command::Env(EnvArgs) => {
            env::run(repo);
        }
        Command::Ext(ExtArgs { cmd }) => match cmd {
            None => ext::run(config),
            Some(ExtCmd::List(ExtListArgs { names })) => ext::run_list(config, &names),
        },
        Command::Update(UpdateArgs { force, manual }) => {
            if let Some(code) = verify_repository_version(repo) {
                return Ok(code);
            }
            match update::run(repo, force, manual) {
                Ok(code) => return Ok(code),
                Err(update::UpdateError::NotInRepo) => {
                    // On stdout, like upstream: t-update.sh only captures
                    // stdout.
                    println!("Not in a Git repository.");
                    return Ok(128);
                }
                Err(e) => return Err(Box::new(e)),
            }
        }
        Command::Migrate(MigrateArgs { cmd: None }) => {
            // Upstream prints its usage and exits 0.
            let mut cli = strip_backticks_in_help(Cli::command());
            if let Some(migrate) = cli.find_subcommand_mut("migrate") {
                migrate.set_bin_name("git lfs migrate");
                migrate.print_help()?;
            }
        }
        Command::Migrate(_) if !repo.exists() => {
            // Upstream fails here too, with whichever Git command it
            // runs first.
            return Ok(handle_migrate_error(migrate::MigrateError::NotInRepo));
        }
        Command::Migrate(MigrateArgs { cmd: Some(cmd) }) => match cmd {
            MigrateCmd::Export(MigrateExportArgs {
                branches,
                everything,
                include,
                exclude,
                include_ref,
                exclude_ref,
                skip_fetch,
                object_map,
                verbose,
                remote,
                yes,
            }) => {
                if let Some(code) = verify_repository_version(repo) {
                    return Ok(code);
                }
                let opts = migrate::ExportOptions {
                    refs: migrate::RefSelection {
                        branches,
                        everything,
                        include_ref,
                        exclude_ref,
                        skip_fetch,
                    },
                    include: split_csv(&lossy(&include)),
                    exclude: split_csv(&lossy(&exclude)),
                    object_map,
                    verbose,
                    remote,
                    yes,
                };
                if let Err(e) = migrate::export(repo, &opts) {
                    return Ok(handle_migrate_error(e));
                }
            }
            MigrateCmd::Import(MigrateImportArgs {
                args,
                everything,
                include,
                exclude,
                include_ref,
                exclude_ref,
                above,
                no_rewrite,
                message,
                yes,
                fixup,
                skip_fetch,
                object_map,
                verbose,
            }) => {
                let above_bytes = match humanize::parse_bytes(&above) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        return Ok(handle_migrate_error(migrate::MigrateError::ImportAbove(e)));
                    }
                };
                let (branches, paths) = if no_rewrite {
                    (Vec::new(), args)
                } else {
                    (args, Vec::new())
                };
                let opts = migrate::ImportOptions {
                    refs: migrate::RefSelection {
                        branches,
                        everything,
                        include_ref,
                        exclude_ref,
                        skip_fetch,
                    },
                    include: split_csv(&lossy(&include)),
                    exclude: split_csv(&lossy(&exclude)),
                    above: above_bytes,
                    no_rewrite,
                    message,
                    paths,
                    fixup,
                    object_map,
                    verbose,
                    yes,
                };
                // Upstream's `--no-rewrite` doesn't check it.
                if !no_rewrite && let Some(code) = verify_repository_version(repo) {
                    return Ok(code);
                }
                let _ = install::try_install_hooks(repo);
                if let Err(e) = migrate::import(repo, &opts) {
                    return Ok(handle_migrate_error(e));
                }
            }
            MigrateCmd::Info(MigrateInfoArgs {
                branches,
                everything,
                include,
                exclude,
                include_ref,
                exclude_ref,
                above,
                top,
                pointers,
                unit,
                skip_fetch,
                fixup,
            }) => {
                if let Some(code) = verify_repository_version(repo) {
                    return Ok(code);
                }
                let pointer_mode = match pointers.as_deref() {
                    Some("follow") => migrate::PointerMode::Follow,
                    Some("no-follow") => migrate::PointerMode::NoFollow,
                    Some("ignore") => migrate::PointerMode::Ignore,
                    Some(other) => {
                        return Ok(handle_migrate_error(migrate::MigrateError::PointersValue(
                            other.to_owned(),
                        )));
                    }
                    // `--fixup` looks for files that should be pointers
                    // but aren't, so it ignores pointers.
                    None if fixup => migrate::PointerMode::Ignore,
                    None => migrate::PointerMode::Follow,
                };
                let usage = |e| Ok(handle_migrate_error(e));
                let above_bytes = match humanize::parse_bytes(&above) {
                    Ok(bytes) => bytes,
                    Err(e) => return usage(migrate::MigrateError::InfoAbove(e)),
                };
                let unit_bytes = match unit.as_deref().map(humanize::parse_byte_unit) {
                    None => None,
                    Some(Ok(bytes)) => Some(bytes),
                    Some(Err(e)) => return usage(migrate::MigrateError::InfoUnit(e)),
                };
                let opts = migrate::InfoOptions {
                    refs: migrate::RefSelection {
                        branches,
                        everything,
                        include_ref,
                        exclude_ref,
                        skip_fetch,
                    },
                    include: split_csv(&lossy(&include)),
                    exclude: split_csv(&lossy(&exclude)),
                    above: above_bytes,
                    top,
                    pointers: pointer_mode,
                    unit: unit_bytes,
                    fixup,
                };
                if let Err(e) = migrate::info(repo, &opts) {
                    return Ok(handle_migrate_error(e));
                }
            }
        },
        Command::Checkout(CheckoutArgs {
            paths,
            to,
            ours,
            theirs,
            base,
        }) => {
            if let Some(code) = verify_repository_version(repo) {
                return Ok(code);
            }
            let opts = checkout::Options {
                paths,
                to,
                ours,
                theirs,
                base,
            };
            match checkout::run(repo, &opts) {
                Ok(()) => {}
                Err(checkout::CheckoutError::NotInWorkTree) => {
                    // A bare repository. Upstream exits 0 here too.
                    println!("This operation must be run in a work tree.");
                }
                Err(checkout::CheckoutError::NotInRepo) => {
                    println!("Not in a Git repository.");
                    return Ok(128);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Command::Prune(PruneArgs {
            dry_run,
            verbose,
            recent,
            force,
            verify_remote,
            no_verify_remote,
            verify_unreachable,
            no_verify_unreachable,
            when_unverified,
        }) => {
            let opts = prune::Options {
                dry_run,
                verbose,
                recent,
                force,
                verify_remote,
                no_verify_remote,
                verify_unreachable,
                no_verify_unreachable,
                continue_when_unverified: when_unverified == "continue",
            };
            match prune::run(repo, &opts) {
                Ok(()) => {}
                Err(e) if e.exits_2() => {
                    eprintln!("{e}");
                    return Ok(2);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Command::Fsck(FsckArgs {
            refspec,
            objects,
            pointers,
            dry_run,
        }) => {
            // Upstream installs the hooks first here.
            let _ = install::try_install_hooks(repo);
            if let Some(code) = verify_repository_version(repo) {
                return Ok(code);
            }
            let mode = match (objects, pointers) {
                (true, false) => fsck::Mode::Objects,
                (false, true) => fsck::Mode::Pointers,
                _ => fsck::Mode::Both,
            };
            let opts = fsck::Options { mode, dry_run };
            let refspec = refspec.map(|r| ref_args::rev(repo, &r));
            let code = fsck::run(repo, refspec.as_deref(), &opts)?;
            return Ok(code as u8);
        }
        Command::Status(StatusArgs { porcelain, json }) => {
            // Upstream checks for a work tree first.
            if repo.work_tree().is_ok()
                && let Some(code) = verify_repository_version(repo)
            {
                return Ok(code);
            }
            // With both, porcelain wins, as in upstream.
            let format = if porcelain {
                status::Format::Porcelain
            } else if json {
                status::Format::Json
            } else {
                status::Format::Default
            };
            match status::run(repo, format) {
                Ok(()) => {}
                Err(status::StatusError::NotInRepo) => {
                    println!("Not in a Git repository.");
                    return Ok(128);
                }
                Err(status::StatusError::NotInWorkTree) => {
                    // A bare repository.
                    println!("This operation must be run in a work tree.");
                    return Ok(128);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Command::Lock(LockArgs {
            paths,
            remote,
            refspec,
            json,
        }) => {
            let opts = lock::LockOptions {
                remote,
                refspec,
                json,
            };
            let ok = lock::lock(repo, &paths, &opts)?;
            if !ok {
                return Err(Box::new(SomeFailed::Lock));
            }
        }
        Command::Locks(LocksArgs {
            remote,
            path,
            id,
            limit,
            refspec,
            verify,
            local,
            cached,
            json,
        }) => {
            let opts = lock::LocksOptions {
                remote,
                refspec,
                path,
                id,
                limit,
                verify,
                local,
                cached,
                json,
            };
            lock::locks(repo, &opts)?;
        }
        Command::Unlock(UnlockArgs {
            paths,
            id,
            force,
            remote,
            refspec,
            json,
        }) => {
            let opts = lock::UnlockOptions {
                remote,
                refspec,
                id,
                force,
                json,
            };
            let ok = lock::unlock(repo, &paths, &opts)?;
            if !ok {
                return Err(Box::new(SomeFailed::Unlock));
            }
        }
        Command::LsFiles(LsFilesArgs {
            refs,
            long,
            size,
            name_only,
            all,
            debug,
            deleted,
            include,
            exclude,
            json,
        }) => {
            if let Some(code) = verify_repository_version(repo) {
                return Ok(code);
            }
            if let Some(code) = bail_if_outside_repo(repo) {
                return Ok(code);
            }
            let refs: Vec<String> = refs.iter().map(|r| ref_args::rev(repo, r)).collect();
            // Upstream's checks and messages, in its order.
            let usage_error = if all && !refs.is_empty() {
                Some("Cannot use --all with explicit reference")
            } else if refs.first().is_some_and(|r| r == "--all") {
                // `git lfs ls-files -- --all` would otherwise treat
                // `--all` as a ref.
                Some("Did you mean `git lfs ls-files --all --` ?")
            } else if deleted && refs.len() > 1 {
                Some("Cannot use --deleted with reference range")
            } else {
                None
            };
            if let Some(message) = usage_error {
                eprintln!("{message}");
                return Ok(2);
            }
            let format = if json {
                ls_files::Format::Json
            } else if debug {
                ls_files::Format::Debug
            } else {
                ls_files::Format::Default
            };
            let opts = ls_files::Options {
                long,
                show_size: size,
                name_only,
                all,
                deleted,
                include: fetch::pattern_set(repo.config(), &lossy(&include))?,
                exclude: fetch::pattern_set(repo.config(), &lossy(&exclude))?,
                format,
            };
            ls_files::run(repo, &refs, &opts)?;
        }
        Command::MergeDriver(MergeDriverArgs {
            ancestor,
            current,
            other,
            output,
            program,
            marker_size,
        }) => {
            if let Some(code) = bail_if_outside_repo(repo) {
                return Ok(code);
            }
            let opts = merge_driver::MergeDriverOpts {
                ancestor: ancestor.as_deref(),
                current: current.as_deref(),
                other: other.as_deref(),
                output: output.as_deref(),
                program: program.as_deref(),
                marker_size,
            };
            match merge_driver::run(repo, &opts) {
                Ok(code) => return Ok(code),
                Err(e @ merge_driver::MergeDriverError::MissingOptions) => {
                    eprintln!("{e}");
                    return Ok(2);
                }
                Err(e) => return Err(Box::new(e)),
            }
        }
        Command::Logs(LogsArgs { sub }) => {
            if let Some(code) = bail_if_outside_repo(repo) {
                return Ok(code);
            }
            return match sub {
                None => Ok(logs::list(repo)?),
                Some(LogsSub::Last) => Ok(logs::last(repo)?),
                Some(LogsSub::Show { name }) => match logs::show(repo, &name) {
                    Err(e @ logs::LogsError::Read(_)) => {
                        // Like upstream's `Exit`.
                        eprintln!("{e}");
                        Ok(2)
                    }
                    other => Ok(other?),
                },
                Some(LogsSub::Clear) => Ok(logs::clear(repo)?),
                Some(LogsSub::Boomtown) => logs::boomtown(),
            };
        }
        Command::Untrack(UntrackArgs { patterns }) => {
            // Like upstream, edit `.gitattributes` in the current
            // directory, or at the work tree root if `GIT_WORK_TREE`
            // points elsewhere. A bare repository fails like no
            // repository.
            let work_tree = match track_cmd::check_repo_context(repo) {
                Ok(p) => p,
                Err(code) => return Ok(code),
            };
            let attrs_dir = if cwd.starts_with(&work_tree) {
                cwd.clone()
            } else {
                work_tree
            };
            if let Some(code) = verify_repository_version(repo) {
                return Ok(code);
            }
            let _ = install::try_install_hooks(repo);
            if patterns.is_empty() {
                // Upstream's usage line, and exit 0.
                println!("git lfs untrack <path> [path]*");
                return Ok(0);
            }
            let outcome = track::untrack(&attrs_dir, config, &patterns)?;
            for p in &outcome.removed {
                println!(
                    "Untracking {}",
                    crate::quote::go_quote_bytes(p.as_encoded_bytes())
                );
            }
            for p in &outcome.missing {
                println!(
                    "{} was not tracked",
                    crate::quote::go_quote_bytes(p.as_encoded_bytes())
                );
            }
        }
    }
    Ok(0)
}
