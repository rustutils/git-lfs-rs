//! How the index or the working tree differs from a commit.
//!
//! `git lfs status` uses [`diff_index`].

use crate::{Error, Repo};

/// One changed path from [`diff_index`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DiffEntry {
    /// Mode on the index or working tree side, in octal, such as
    /// `100644`. All zeros if the path was deleted.
    pub dst_mode: String,
    /// Object ID on the commit side, all zeros if the path is new.
    pub src_sha: String,
    /// Object ID on the index or working tree side.
    ///
    /// All zeros if the path was deleted, or if the working tree content
    /// differs from the index and git hasn't hashed it.
    pub dst_sha: String,
    /// Status letter, such as `M` for modified or `R` for renamed.
    pub status: char,
    /// Similarity score in percent, for a rename or copy.
    pub similarity: Option<u16>,
    /// Path on the commit side, with any bytes that aren't UTF-8
    /// replaced.
    pub src_name: String,
    /// New path, for a rename or copy, with any bytes that aren't UTF-8
    /// replaced.
    pub dst_name: Option<String>,
    /// [`src_name`](Self::src_name) with its bytes.
    pub src_name_bytes: Vec<u8>,
    /// [`dst_name`](Self::dst_name) with its bytes.
    pub dst_name_bytes: Option<Vec<u8>>,
}

impl DiffEntry {
    /// The path after the change: [`dst_name`](Self::dst_name) for a rename
    /// or copy, [`src_name`](Self::src_name) otherwise.
    pub fn path(&self) -> &str {
        self.dst_name.as_deref().unwrap_or(&self.src_name)
    }

    /// [`path`](Self::path) with its bytes.
    pub fn path_bytes(&self) -> &[u8] {
        self.dst_name_bytes
            .as_deref()
            .unwrap_or(&self.src_name_bytes)
    }
}

/// Compare `refname` with the index, or with the working tree.
///
/// With `cached`, this compares against the index, which shows staged
/// changes. Without it, this compares against the working tree, which
/// shows staged and unstaged changes together. Renames are detected,
/// like upstream's `git lfs status`.
///
/// Without `cached`, this first refreshes the index, so a file whose
/// timestamps or permissions changed but whose content didn't isn't
/// reported.
pub fn diff_index(repo: &Repo, refname: &str, cached: bool) -> Result<Vec<DiffEntry>, Error> {
    if !cached {
        // Best effort: if the index can't be written, such as while
        // another Git command holds its lock, the comparison still works.
        let _ = repo.backend().refresh_index(None);
    }
    repo.backend()
        .diff_index(refname, cached, true, true)
        .map_err(|source| Error::DiffIndex {
            reference: refname.to_owned(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_index_against_real_repo_finds_staged_modification() {
        use crate::tests::commit_helper::*;
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"first");
        // Modify and stage.
        std::fs::write(repo.path().join("a.txt"), b"second").unwrap();
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["add", "a.txt"])
            .status()
            .unwrap();

        let staged = diff_index(&Repo::open(repo.path()).unwrap(), "HEAD", true).unwrap();
        assert_eq!(staged.len(), 1, "{staged:?}");
        assert_eq!(staged[0].status, 'M');
        assert_eq!(staged[0].src_name, "a.txt");

        // diff_index without --cached compares HEAD with the working
        // tree, so this includes the staged change. The caller is
        // responsible for deduping (which `status` does).
        let unstaged = diff_index(&Repo::open(repo.path()).unwrap(), "HEAD", false).unwrap();
        assert_eq!(unstaged.len(), 1);
    }

    #[test]
    fn diff_index_ignores_a_stat_only_change() {
        use crate::tests::commit_helper::*;
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"same");
        // An mtime older than the index's isn't racy, so without a
        // refresh Git reports the file as modified without reading it.
        let f = std::fs::File::options()
            .write(true)
            .open(repo.path().join("a.txt"))
            .unwrap();
        f.set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000),
        )
        .unwrap();
        drop(f);

        let unstaged = diff_index(&Repo::open(repo.path()).unwrap(), "HEAD", false).unwrap();
        assert!(unstaged.is_empty(), "{unstaged:?}");
    }

    #[test]
    fn the_path_is_the_new_one_for_a_rename() {
        let mut entry = DiffEntry {
            src_name: "old".into(),
            src_name_bytes: b"old\xff".to_vec(),
            ..DiffEntry::default()
        };
        assert_eq!(entry.path_bytes(), b"old\xff");
        entry.dst_name = Some("new".into());
        entry.dst_name_bytes = Some(b"new\xff".to_vec());
        assert_eq!(entry.path(), "new");
        assert_eq!(entry.path_bytes(), b"new\xff");
    }
}
