//! Readers for many objects, one after another.
//!
//! [`CatFileBatchCheck`] reads object headers (type and size) and
//! [`CatFileBatch`] reads whole objects. Each keeps what it needs open
//! across lookups, such as one `git cat-file` process, since starting
//! one per object would dominate the cost of scanning thousands of them.

use std::io::Read;

use crate::backend::{HeaderReader, ObjectReader};
use crate::{Error, Repo};

/// An object header, from [`CatFileBatchCheck::check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatFileHeader {
    /// The object exists.
    Found {
        /// Object ID in hex.
        oid: String,
        /// Object type: `blob`, `tree`, `commit`, or `tag`.
        kind: String,
        /// Size of the object's content in bytes.
        size: u64,
    },
    /// The object isn't in the repository.
    Missing {
        /// The object name as requested.
        oid: String,
    },
}

/// An object read by [`CatFileBatch::read`].
///
/// Any object type can be read, despite the name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlobContent {
    /// Object ID in hex.
    pub oid: String,
    /// Object type: `blob`, `tree`, `commit`, or `tag`.
    pub kind: String,
    /// Size of [`content`](Self::content) in bytes.
    pub size: u64,
    /// The object's content.
    pub content: Vec<u8>,
}

/// A reader of object headers, for many objects.
///
/// Use it to skip objects not worth reading in full, such as blobs too
/// large to be a pointer.
pub struct CatFileBatchCheck {
    reader: Box<dyn HeaderReader>,
}

impl CatFileBatchCheck {
    /// Start reading the headers of objects in `repo`.
    pub fn spawn(repo: &Repo) -> Result<Self, Error> {
        repo.backend()
            .header_reader()
            .map(|reader| Self { reader })
            .map_err(|source| Error::ReadObjects { source })
    }

    /// Read the header of the object named `oid`.
    pub fn check(&mut self, oid: &str) -> Result<CatFileHeader, Error> {
        self.reader.header(oid).map_err(|source| Error::ReadObject {
            name: oid.to_owned(),
            source,
        })
    }
}

/// A reader of whole objects, for many objects.
pub struct CatFileBatch {
    reader: Box<dyn ObjectReader>,
}

impl CatFileBatch {
    /// Start reading objects in `repo`.
    pub fn spawn(repo: &Repo) -> Result<Self, Error> {
        repo.backend()
            .object_reader()
            .map(|reader| Self { reader })
            .map_err(|source| Error::ReadObjects { source })
    }

    /// Read the object named `oid` if it's smaller than `limit` bytes.
    ///
    /// `None` if it's missing or isn't that small. A larger object is
    /// skipped without being held in memory, which is what a search for
    /// pointers wants.
    pub fn read_below(&mut self, oid: &str, limit: u64) -> Result<Option<BlobContent>, Error> {
        self.read_with_limit(oid, Some(limit))
    }

    /// Read the object named `oid`, or `None` if it's missing.
    pub fn read(&mut self, oid: &str) -> Result<Option<BlobContent>, Error> {
        self.read_with_limit(oid, None)
    }

    /// Read the object named `oid` with `consume`, given its type, such
    /// as `blob`, and its content as it's read. `None` if it's missing.
    ///
    /// Unlike [`CatFileBatch::read`], this doesn't hold the content in
    /// memory with the `git` backend. The content `consume` leaves unread
    /// is skipped.
    pub fn read_with<T>(
        &mut self,
        oid: &str,
        consume: impl FnOnce(&str, &mut dyn Read) -> T,
    ) -> Result<Option<T>, Error> {
        let mut consume = Some(consume);
        let mut value = None;
        let found = self
            .reader
            .read_with(oid, &mut |kind, content| {
                if let Some(consume) = consume.take() {
                    value = Some(consume(kind, content));
                }
            })
            .map_err(|source| Error::ReadObject {
                name: oid.to_owned(),
                source,
            })?;
        Ok(found.then(|| value.expect("the reader calls consume for an object it found")))
    }

    fn read_with_limit(
        &mut self,
        oid: &str,
        limit: Option<u64>,
    ) -> Result<Option<BlobContent>, Error> {
        self.reader
            .read(oid, limit)
            .map_err(|source| Error::ReadObject {
                name: oid.to_owned(),
                source,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Repo;
    use crate::tests::commit_helper::*;

    #[test]
    fn read_below_skips_a_large_blob_and_stays_in_step() {
        let repo = init_repo();
        commit_file(&repo, "big.txt", &[b'x'; 5000]);
        commit_file(&repo, "small.txt", b"small");
        let mut batch = CatFileBatch::spawn(&Repo::open(repo.path()).unwrap()).unwrap();

        assert!(batch.read_below("HEAD:big.txt", 1024).unwrap().is_none());
        // The next answer is the next object's, not the rest of the last.
        let small = batch.read_below("HEAD:small.txt", 1024).unwrap().unwrap();
        assert_eq!(small.content, b"small");
        let big = batch.read("HEAD:big.txt").unwrap().unwrap();
        assert_eq!(big.size, 5000);
    }

    #[test]
    fn read_with_streams_and_stays_in_step() {
        let repo = init_repo();
        commit_file(&repo, "big.txt", &[b'x'; 5000]);
        commit_file(&repo, "small.txt", b"small");
        let mut batch = CatFileBatch::spawn(&Repo::open(repo.path()).unwrap()).unwrap();

        // Reading only part of an object skips the rest.
        let start = batch
            .read_with("HEAD:big.txt", |kind, content| {
                let mut start = [0u8; 10];
                content.read_exact(&mut start).unwrap();
                (kind.to_owned(), start)
            })
            .unwrap()
            .unwrap();
        assert_eq!(start, ("blob".to_owned(), [b'x'; 10]));
        let small = batch
            .read_with("HEAD:small.txt", |_, content| {
                let mut out = Vec::new();
                content.read_to_end(&mut out).unwrap();
                out
            })
            .unwrap();
        assert_eq!(small.as_deref(), Some(&b"small"[..]));
        let missing = "0000000000000000000000000000000000000001";
        assert!(batch.read_with(missing, |_, _| ()).unwrap().is_none());
        let commit = batch.read_with("HEAD", |kind, _| kind.to_owned()).unwrap();
        assert_eq!(commit.as_deref(), Some("commit"));
    }

    #[test]
    fn batch_check_known_blob() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"hello");
        // Find the blob OID via ls-tree (cheap shell).
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["ls-tree", "-r", "HEAD"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let blob_oid = stdout.split_whitespace().nth(2).unwrap();

        let mut bc = CatFileBatchCheck::spawn(&Repo::open(repo.path()).unwrap()).unwrap();
        let h = bc.check(blob_oid).unwrap();
        match h {
            CatFileHeader::Found { kind, size, .. } => {
                assert_eq!(kind, "blob");
                assert_eq!(size, 5); // "hello"
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn batch_check_missing_oid() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"x");
        let mut bc = CatFileBatchCheck::spawn(&Repo::open(repo.path()).unwrap()).unwrap();
        let nope = "0000000000000000000000000000000000000001";
        match bc.check(nope).unwrap() {
            CatFileHeader::Missing { oid } => assert_eq!(oid, nope),
            other => panic!("expected Missing, got {other:?}"),
        }
    }

    #[test]
    fn batch_reads_content_and_trailing_newline() {
        let repo = init_repo();
        // Use bytes that include a literal newline in the middle so we
        // exercise the read_exact path rather than relying on read_line.
        let content = b"line one\nline two\n";
        commit_file(&repo, "multi.txt", content);
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["ls-tree", "-r", "HEAD"])
            .output()
            .unwrap();
        let blob_oid = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .nth(2)
            .unwrap()
            .to_owned();

        let mut b = CatFileBatch::spawn(&Repo::open(repo.path()).unwrap()).unwrap();
        let blob = b.read(&blob_oid).unwrap().unwrap();
        assert_eq!(blob.kind, "blob");
        assert_eq!(blob.size, content.len() as u64);
        assert_eq!(blob.content, content);
    }

    #[test]
    fn batch_returns_none_for_missing() {
        let repo = init_repo();
        commit_file(&repo, "x.txt", b"x");
        let mut b = CatFileBatch::spawn(&Repo::open(repo.path()).unwrap()).unwrap();
        let r = b.read("0000000000000000000000000000000000000001").unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn batch_handles_many_queries_in_one_session() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"AAA");
        commit_file(&repo, "b.txt", b"BBBB");
        commit_file(&repo, "c.txt", b"CCCCC");

        // Collect all blob OIDs.
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["ls-tree", "-r", "HEAD"])
            .output()
            .unwrap();
        let oids: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.split_whitespace().nth(2).unwrap().to_owned())
            .collect();
        assert_eq!(oids.len(), 3);

        let mut b = CatFileBatch::spawn(&Repo::open(repo.path()).unwrap()).unwrap();
        let mut sizes = Vec::new();
        for oid in &oids {
            let blob = b.read(oid).unwrap().unwrap();
            sizes.push(blob.size);
        }
        sizes.sort_unstable();
        assert_eq!(sizes, vec![3, 4, 5]);
    }
}
