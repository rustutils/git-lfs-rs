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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tests::commit_helper::{commit_file, init_repo, run};

    #[test]
    fn fetches_clones_and_lists_through_git() {
        let source = init_repo();
        commit_file(&source, "a.txt", b"a");
        run(source.path(), &["tag", "-a", "v1", "-m", "one"]);
        let target = init_repo();
        let repo = Repo::open(target.path()).unwrap();
        assert!(!exists(&repo, "origin"));
        run(
            target.path(),
            &["remote", "add", "origin", source.path().to_str().unwrap()],
        );
        let repo = Repo::open(target.path()).unwrap();
        assert!(exists(&repo, "origin"));

        fetch(&repo, &["origin".to_owned()]).unwrap();
        assert!(crate::refs::exists(
            &repo,
            "refs/remotes/origin/main".as_ref()
        ));
        let tags = ls_tags(&repo, "origin").unwrap();
        assert!(tags.contains("\trefs/tags/v1\n"), "{tags}");
        assert!(tags.contains("\trefs/tags/v1^{}\n"), "{tags}");

        let into = tempfile::TempDir::new().unwrap();
        let elsewhere = Repo::open(into.path()).unwrap();
        let missing = into.path().join("missing").to_str().unwrap().to_owned();
        let status = clone(&elsewhere, &[], &["--quiet".into(), missing, "dest".into()]).unwrap();
        assert!(!status.success());
        // A command that fails in a submodule fails the whole.
        run(
            target.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                source.path().to_str().unwrap(),
                "sub",
            ],
        );
        let status = submodule_foreach(&Repo::open(target.path()).unwrap(), "false").unwrap();
        assert!(!status.success());
    }
}
