//! `git` commands that change the index and the working tree.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

use crate::{BackendError, CommandError};

fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd);
    command
}

/// Check out `HEAD` over the working tree and the index, which discards
/// the changes to tracked files.
pub(super) fn checkout_head(cwd: &Path) -> Result<(), BackendError> {
    let mut command = git(cwd);
    command.args(["checkout", "-f", "HEAD", "--"]);
    crate::error::checked_output(&mut command)?;
    Ok(())
}

/// Stage `paths`. Git's messages go to stderr, so a failure has only the
/// exit code.
pub(super) fn add(cwd: &Path, paths: &[OsString]) -> Result<(), BackendError> {
    let mut command = git(cwd);
    command.arg("add").args(paths);
    let status = command
        .status()
        .map_err(|e| CommandError::spawn(&command, e))?;
    if !status.success() {
        return Err(CommandError::exited(&command, status.code(), "").into());
    }
    Ok(())
}

/// Whether the index differs from `HEAD` in any of `paths`.
pub(super) fn has_staged_changes(cwd: &Path, paths: &[OsString]) -> Result<bool, BackendError> {
    let mut command = git(cwd);
    command
        .args(["diff", "--cached", "--quiet", "--"])
        .args(paths);
    let status = command
        .status()
        .map_err(|e| CommandError::spawn(&command, e))?;
    Ok(!status.success())
}

/// Commit `paths` as they are in the working tree, with `message`, and
/// leave anything else that is staged as it is.
pub(super) fn commit_only(
    cwd: &Path,
    message: &OsStr,
    paths: &[OsString],
) -> Result<(), BackendError> {
    let mut command = git(cwd);
    command
        .args(["commit", "-q", "--allow-empty-message", "-m"])
        .arg(message)
        .args(["--only", "--"])
        .args(paths);
    crate::error::checked_output(&mut command)?;
    Ok(())
}
