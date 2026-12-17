//! Single Git objects: whether one exists, reading one, and writing one.
//!
//! To read many objects, use [`cat_file`](crate::cat_file), which keeps
//! one `git cat-file` running.

use std::ffi::OsStr;
use std::io::Read;

use crate::{BackendError, Repo};

/// Whether the object `id` is in the repository.
pub fn exists(repo: &Repo, id: &str) -> bool {
    repo.backend().object_exists(id).unwrap_or(false)
}

/// The content of object `id`, which must be of type `kind`, such as
/// `blob` or `tag`.
pub fn read(repo: &Repo, kind: &str, id: &str) -> Result<Vec<u8>, BackendError> {
    let mut content = Vec::new();
    repo.backend().read_object(kind, id, &mut |reader| {
        reader.read_to_end(&mut content).map(drop)
    })?;
    Ok(content)
}

/// Read the content of object `id`, of type `kind`, with `consume`, as
/// it's read.
pub fn read_with<T>(
    repo: &Repo,
    kind: &str,
    id: &str,
    consume: impl FnOnce(&mut dyn Read) -> T,
) -> Result<T, BackendError> {
    let mut consume = Some(consume);
    let mut value = None;
    repo.backend().read_object(kind, id, &mut |reader| {
        if let Some(consume) = consume.take() {
            value = Some(consume(reader));
        }
        Ok(())
    })?;
    Ok(value.expect("the backend calls consume once on success"))
}

/// Write `content` to the repository as an object of type `kind`, and
/// return its ID.
pub fn write(repo: &Repo, kind: &str, content: &[u8]) -> Result<String, BackendError> {
    repo.backend().write_object(kind, content)
}

/// Whether the repository names objects by SHA-256. False outside a
/// repository.
pub fn uses_sha256(repo: &Repo) -> bool {
    repo.backend().uses_sha256().unwrap_or(false)
}

/// An entry of a tree, from [`tree_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TreeEntry {
    /// The mode in octal, such as `100644`, or `120000` for a symlink.
    pub mode: String,
    /// The type of the object: `blob`, `tree` or `commit`.
    pub kind: String,
    /// The ID of the object, in hex.
    pub id: String,
}

/// The entry for `path` in the tree of `treeish`.
///
/// `None` if the tree has no such entry, or Git fails.
pub fn tree_entry(repo: &Repo, treeish: &OsStr, path: &str) -> Option<TreeEntry> {
    repo.backend().tree_entry(treeish, path).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tests::commit_helper::{commit_file, init_repo};

    #[test]
    fn reads_and_writes_objects_through_the_backend() {
        let tmp = init_repo();
        commit_file(&tmp, "a.txt", b"hello");
        let repo = Repo::open(tmp.path()).unwrap();
        let id = write(&repo, "blob", b"content").unwrap();
        assert_eq!(id, "6b584e8ece562ebffc15d38808cd6b98fc3d97ea");
        assert!(exists(&repo, &id));
        assert!(!exists(&repo, &"1".repeat(40)));
        assert_eq!(read(&repo, "blob", &id).unwrap(), b"content");
        assert!(!uses_sha256(&repo));
        let entry = tree_entry(&repo, OsStr::new("HEAD"), "a.txt").unwrap();
        assert_eq!(
            (entry.mode.as_str(), entry.kind.as_str()),
            ("100644", "blob")
        );
        assert_eq!(read(&repo, "blob", &entry.id).unwrap(), b"hello");
        assert_eq!(tree_entry(&repo, OsStr::new("HEAD"), "nothing"), None);
    }

    #[test]
    fn knows_a_sha256_repository() {
        let tmp = tempfile::TempDir::new().unwrap();
        crate::tests::commit_helper::run(
            tmp.path(),
            &["init", "--quiet", "--object-format=sha256"],
        );
        assert!(uses_sha256(&Repo::open(tmp.path()).unwrap()));
    }
}
