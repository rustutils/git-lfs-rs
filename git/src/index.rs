//! The index and the working tree: listing, comparing, and updating them.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::{BackendError, CommandFailure, Repo};

/// Check out `HEAD` over the working tree and the index, which discards
/// the changes to tracked files.
pub fn checkout_head(repo: &Repo) -> Result<(), BackendError> {
    repo.backend().checkout_head()
}

/// Stage `paths`. Git's messages go to stderr, so a failure has only the
/// exit code.
pub fn add(repo: &Repo, paths: &[OsString]) -> Result<(), BackendError> {
    repo.backend().add(paths)
}

/// Whether the index differs from `HEAD` in any of `paths`.
pub fn has_staged_changes(repo: &Repo, paths: &[OsString]) -> Result<bool, BackendError> {
    repo.backend().has_staged_changes(paths)
}

/// Commit `paths` as they are in the working tree, with `message`, and
/// leave anything else that is staged as it is.
pub fn commit_only(repo: &Repo, message: &OsStr, paths: &[OsString]) -> Result<(), BackendError> {
    repo.backend().commit_only(message, paths)
}

/// The paths in the index, or only those `pathspec` matches, relative to
/// the directory `repo` was opened for.
///
/// A submodule is listed as its own path, without its contents. If Git
/// fails, the list is empty. Errors only if Git can't be run.
pub fn ls_files(repo: &Repo, pathspec: Option<&OsStr>) -> Result<Vec<PathBuf>, BackendError> {
    match repo.backend().ls_files(pathspec) {
        Err(e) if matches!(e.failure(), Some(CommandFailure::Exited { .. })) => Ok(Vec::new()),
        result => result,
    }
}

/// The paths in the index that the exclude pattern `pattern` matches, as
/// in a `.gitignore`, relative to the directory `repo` was opened for.
/// Bytes that aren't UTF-8 are replaced.
///
/// Empty if Git fails.
pub fn ls_files_excluded(repo: &Repo, pattern: &OsStr) -> Vec<String> {
    repo.backend()
        .ls_files_excluded(pattern)
        .unwrap_or_default()
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

/// The paths that differ between the commits `from` and `to`, or that
/// `from` changed from its parent without `to`.
///
/// A root commit lists all of its files.
pub fn changed_files(
    repo: &Repo,
    from: &str,
    to: Option<&str>,
) -> Result<Vec<PathBuf>, BackendError> {
    repo.backend().changed_files(from, to)
}

/// Whether `git status` has anything to say about `path`, relative to the
/// root of the working tree: a staged or unstaged change, or an untracked
/// file.
///
/// False if Git fails.
pub fn has_changes(repo: &Repo, path: &Path) -> bool {
    repo.backend().has_changes(&[path]).unwrap_or(false)
}

/// Whether [`has_changes`] is true for any of `paths`, asking Git once for
/// all of them rather than once each.
///
/// An empty list has none.
pub fn any_has_changes(repo: &Repo, paths: &[&Path]) -> Result<bool, BackendError> {
    if paths.is_empty() {
        return Ok(false);
    }
    repo.backend().has_changes(paths)
}

/// Whether any tracked file has a staged or unstaged change. Untracked
/// files don't count.
pub fn has_tracked_changes(repo: &Repo) -> Result<bool, BackendError> {
    repo.backend().has_tracked_changes()
}

/// Refresh the index's cached file information for `paths`, relative to
/// the root of the working tree, so that Git doesn't take a rewritten
/// file for a modified one.
///
/// A path that is still modified isn't an error.
pub fn refresh(repo: &Repo, paths: &[PathBuf]) -> Result<(), BackendError> {
    repo.backend().refresh_index(Some(paths))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::commit_helper::*;

    /// Thousands of paths take more than one `git status`, and a change in
    /// the last one is still found.
    #[test]
    fn any_has_changes_reads_every_chunk() {
        let dir = init_repo();
        commit_file(&dir, "a.txt", b"a");
        let repo = Repo::open(dir.path()).unwrap();
        let names: Vec<PathBuf> = (0..3000)
            .map(|i| PathBuf::from(format!("missing-{i:04}.txt")))
            .chain([PathBuf::from("a.txt")])
            .collect();
        let paths: Vec<&Path> = names.iter().map(PathBuf::as_path).collect();

        assert!(!any_has_changes(&repo, &paths).unwrap());
        std::fs::write(dir.path().join("a.txt"), b"changed").unwrap();
        assert!(any_has_changes(&repo, &paths).unwrap());
        assert!(!any_has_changes(&repo, &paths[..3000]).unwrap());
        assert!(!any_has_changes(&repo, &[]).unwrap());
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn changes_stages_and_commits_through_the_backend() {
        let tmp = init_repo();
        let dir = tmp.path();
        commit_file(&tmp, "a.txt", b"a");
        commit_file(&tmp, "b.txt", b"b");
        let repo = Repo::open(dir).unwrap();
        let a = [OsString::from("a.txt")];
        let b = [OsString::from("b.txt")];

        std::fs::write(dir.join("a.txt"), "a2").unwrap();
        assert!(has_changes(&repo, Path::new("a.txt")));
        assert!(!has_changes(&repo, Path::new("b.txt")));
        assert!(has_tracked_changes(&repo).unwrap());
        assert!(!has_staged_changes(&repo, &a).unwrap());
        add(&repo, &a).unwrap();
        assert!(has_staged_changes(&repo, &a).unwrap());

        checkout_head(&repo).unwrap();
        assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"a");
        assert!(!has_tracked_changes(&repo).unwrap());

        std::fs::write(dir.join("a.txt"), "a3").unwrap();
        add(&repo, &a).unwrap();
        std::fs::write(dir.join("b.txt"), "b3").unwrap();
        commit_only(&repo, OsStr::new("only b"), &b).unwrap();
        assert_eq!(git_out(dir, &["show", "HEAD:b.txt"]), "b3");
        assert_eq!(git_out(dir, &["show", "HEAD:a.txt"]), "a");
        assert!(has_staged_changes(&repo, &a).unwrap());
        assert_eq!(
            changed_files(&repo, "HEAD", None).unwrap(),
            [Path::new("b.txt")]
        );

        assert_eq!(
            ls_files(&repo, None).unwrap(),
            [Path::new("a.txt"), Path::new("b.txt")]
        );
        assert_eq!(
            ls_files(&repo, Some(OsStr::new("b*"))).unwrap(),
            [Path::new("b.txt")]
        );
        // A pathspec Git refuses lists nothing.
        assert!(
            ls_files(&repo, Some(OsStr::new(":(nonsense)a")))
                .unwrap()
                .is_empty()
        );
        assert_eq!(ls_files_excluded(&repo, OsStr::new("a.*")), ["a.txt"]);

        // A file whose cached times are out of date looks changed to Git
        // until the index is refreshed.
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(dir.join("b.txt"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(git_out(dir, &["diff-files", "--name-only"]), "b.txt\n");
        refresh(&repo, &[PathBuf::from("b.txt")]).unwrap();
        assert_eq!(git_out(dir, &["diff-files", "--name-only"]), "");
    }
}
