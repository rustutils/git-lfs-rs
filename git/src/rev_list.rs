//! List the objects or commits reachable from some refs but not others.
//!
//! [`rev_list`] returns every commit, tree, and blob in the walk.
//! [`scanner`](crate::scanner) uses it to find the blobs that might be
//! LFS pointers.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::{BackendError, Error, Repo};

/// One object from [`rev_list`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RevListEntry {
    /// Object ID in hex.
    pub oid: String,
    /// Path of a tree or blob, `None` for a commit.
    ///
    /// A root tree has an empty name. The path needn't be UTF-8.
    pub name: Option<PathBuf>,
}

/// What a walk covers, besides the refs it starts from and stops at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// Start from every ref as well.
    pub all: bool,
    /// Only the commits given, not their history.
    pub no_walk: bool,
    /// Stop at the remote-tracking branches of this remote.
    pub not_remote: Option<String>,
}

impl Limits {
    /// Start from every ref as well.
    pub fn all() -> Self {
        Self {
            all: true,
            ..Self::default()
        }
    }

    /// Only the commits given, not their history.
    pub fn no_walk() -> Self {
        Self {
            no_walk: true,
            ..Self::default()
        }
    }

    /// Stop at the remote-tracking branches of `remote`.
    pub fn not_remote(remote: impl Into<String>) -> Self {
        Self {
            not_remote: Some(remote.into()),
            ..Self::default()
        }
    }
}

/// List the objects reachable from `include` but not from `exclude`.
///
/// Entries come in the order Git gives them. On failure, Git's message
/// has gone to stderr, and the error only has the exit status.
pub fn rev_list(
    repo: &Repo,
    include: &[&str],
    exclude: &[&str],
) -> Result<Vec<RevListEntry>, Error> {
    rev_list_within(repo, include, exclude, &Limits::default())
}

/// [`rev_list`] within `limits`.
pub fn rev_list_within(
    repo: &Repo,
    include: &[&str],
    exclude: &[&str],
    limits: &Limits,
) -> Result<Vec<RevListEntry>, Error> {
    repo.backend()
        .rev_list_objects(include, exclude, limits)
        .map_err(|source| Error::ListObjects {
            refs: include.iter().map(|r| (*r).to_owned()).collect(),
            source,
        })
}

/// The commits that `include` reaches and `exclude` doesn't, newest
/// first.
pub fn commits(
    repo: &Repo,
    include: &[OsString],
    exclude: &[OsString],
) -> Result<Vec<String>, BackendError> {
    repo.backend().commits(include, exclude)
}

/// Every path changed by a commit that `include` reaches, and that
/// `exclude` doesn't, within `limits`. Sorted, with each path once.
///
/// Bytes that aren't UTF-8 are replaced.
pub fn changed_paths(
    repo: &Repo,
    include: &[&str],
    exclude: &[&str],
    limits: &Limits,
) -> Result<Vec<String>, BackendError> {
    if include.is_empty() {
        return Ok(Vec::new());
    }
    repo.backend().changed_paths(include, exclude, limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::commit_helper::*;
    use std::path::Path;

    #[test]
    fn rev_list_empty_include_returns_nothing() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"hello");
        let entries = rev_list(&Repo::open(repo.path()).unwrap(), &[], &[]).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn rev_list_one_commit_yields_commit_tree_and_blob() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"hello");
        let entries = rev_list(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[]).unwrap();

        // We expect one commit, one root tree, one blob. Order is
        // git-defined but: commit comes first, then the tree, then blobs.
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert!(entries[0].name.is_none(), "commit has no name");
        let blob = entries
            .iter()
            .find(|e| e.name.as_deref() == Some(Path::new("a.txt")));
        assert!(blob.is_some(), "no blob with path 'a.txt' in {entries:?}");
    }

    #[test]
    fn rev_list_excludes_filter_ancestors() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"first");
        let first = head_oid(&repo);
        commit_file(&repo, "b.txt", b"second");

        // include=HEAD, exclude=first: only the second commit, its tree,
        // and the new blob (a.txt is unchanged so not re-emitted).
        let entries = rev_list(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[&first]).unwrap();
        let blobs: Vec<_> = entries.iter().filter_map(|e| e.name.as_deref()).collect();
        assert!(blobs.contains(&Path::new("b.txt")), "{entries:?}");
        assert!(!blobs.contains(&Path::new("a.txt")), "{entries:?}");
    }

    #[test]
    fn rev_list_unknown_ref_errors() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"x");
        // We only inspect that it failed. Stderr goes to the parent (so
        // `GIT_TRACE=1` users see git's error directly), which means our
        // wrapped message doesn't carry git's text.
        let err =
            rev_list(&Repo::open(repo.path()).unwrap(), &["does-not-exist"], &[]).unwrap_err();
        assert!(
            matches!(err.failure(), Some(crate::CommandFailure::Exited { .. })),
            "got {err:?}"
        );
    }

    #[test]
    fn commits_and_changed_paths_follow_the_limits() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"a");
        let first = head_oid(&repo);
        run(repo.path(), &["checkout", "--quiet", "-b", "side"]);
        commit_file(&repo, "side.txt", b"side");
        run(repo.path(), &["checkout", "--quiet", "main"]);
        commit_file(&repo, "b.txt", b"b");
        let second = head_oid(&repo);
        let repo = Repo::open(repo.path()).unwrap();

        assert_eq!(
            commits(&repo, &["HEAD".into()], &[]).unwrap(),
            [second, first.clone()]
        );
        let paths = |limits| changed_paths(&repo, &["HEAD"], &[], &limits).unwrap();
        assert_eq!(paths(Limits::default()), ["a.txt", "b.txt"]);
        assert_eq!(paths(Limits::all()), ["a.txt", "b.txt", "side.txt"]);
        assert_eq!(
            changed_paths(&repo, &["HEAD"], &[&first], &Limits::default()).unwrap(),
            ["b.txt"]
        );
    }
}
