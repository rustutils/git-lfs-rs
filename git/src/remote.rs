//! Git's own dealings with remotes: fetching, listing tags, and cloning.

use std::process::ExitStatus;

use crate::{BackendError, Repo};

/// Whether `name` is a configured remote.
pub fn exists(repo: &Repo, name: &str) -> bool {
    repo.backend().remote_exists(name)
}

/// What `git ls-remote --tags` lists for `remote`: an object ID and a ref
/// name per line, with a tab between.
///
/// An annotated tag has a second line, whose name ends in `^{}` and whose
/// ID is the commit.
pub fn ls_tags(repo: &Repo, remote: &str) -> Result<String, BackendError> {
    repo.backend().remote_tags(remote)
}

/// Fetch each of `remotes`.
pub fn fetch(repo: &Repo, remotes: &[String]) -> Result<(), BackendError> {
    repo.backend().fetch(remotes)
}

/// Run `git clone <args>` in the directory `repo` was opened for, with
/// each of `config` set through `-c`, and Git's output going to ours.
pub fn clone(repo: &Repo, config: &[&str], args: &[String]) -> Result<ExitStatus, BackendError> {
    repo.backend().clone_repository(config, args)
}

/// Run `command` in each submodule of `repo`, and in theirs, with the
/// output going to ours.
pub fn submodule_foreach(repo: &Repo, command: &str) -> Result<ExitStatus, BackendError> {
    repo.backend().submodule_foreach(command)
}
