//! `git` commands that talk to remotes.

use std::path::Path;
use std::process::{Command, ExitStatus};

use crate::{BackendError, CommandError};

/// Whether `name` is a configured remote.
pub(super) fn exists(cwd: &Path, name: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["remote", "get-url", name])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// What `git ls-remote --tags` lists for `remote`: an object ID and a ref
/// name per line, with a tab between.
///
/// An annotated tag has a second line, whose name ends in `^{}` and whose
/// ID is the commit.
pub(super) fn ls_tags(cwd: &Path, remote: &str) -> Result<String, BackendError> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(["ls-remote", "--tags", "-q", remote]);
    let out = crate::error::checked_output(&mut command)?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run `git fetch` for each of `remotes`.
pub(super) fn fetch(cwd: &Path, remotes: &[String]) -> Result<(), BackendError> {
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd).arg("fetch");
    if remotes.len() > 1 {
        command.args(["--multiple", "--"]);
    }
    command.args(remotes);
    crate::error::checked_output(&mut command)?;
    Ok(())
}

/// Run `git clone <args>` in `cwd`, with each of `config` set through
/// `-c`, and Git's output going to ours.
pub(super) fn clone(
    cwd: &Path,
    config: &[&str],
    args: &[String],
) -> Result<ExitStatus, BackendError> {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    for setting in config {
        command.args(["-c", setting]);
    }
    command.arg("clone").args(args);
    command
        .status()
        .map_err(|e| CommandError::spawn(&command, e).into())
}

/// Run `command` in each submodule of the repository at `cwd`, and in
/// theirs, with the output going to ours.
pub(super) fn submodule_foreach(cwd: &Path, command: &str) -> Result<ExitStatus, BackendError> {
    let mut git = Command::new("git");
    git.current_dir(cwd)
        .args(["submodule", "foreach", "--recursive", command]);
    git.status()
        .map_err(|e| CommandError::spawn(&git, e))
        .map_err(Into::into)
}
