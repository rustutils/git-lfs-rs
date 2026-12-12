//! Starting `git fast-export` and `git fast-import`, to rewrite history.

use std::ffi::OsString;
use std::path::Path;
use std::process::Child;

use crate::{BackendError, GitCommand, Repo};

/// Start `git fast-export` for the commits that `include` reaches and
/// `exclude` doesn't, with its stdout and stderr piped.
///
/// Returns the command too, for the error if it fails later.
pub fn export(
    repo: &Repo,
    include: &[OsString],
    exclude: &[OsString],
) -> Result<(Child, GitCommand), BackendError> {
    repo.backend().fast_export(include, exclude)
}

/// Start `git fast-import --force`, with its stdin and stderr piped, to
/// write its marks to `marks` if that's given.
///
/// Returns the command too, for the error if it fails later.
pub fn import(repo: &Repo, marks: Option<&Path>) -> Result<(Child, GitCommand), BackendError> {
    repo.backend().fast_import(marks)
}
