//! Objects read with gix.
//!
//! Where gix can't give Git's answer, such as for an object that a
//! partial clone would fetch, the work goes to [`Shell`].

use std::ffi::OsStr;

use gix::ObjectId;
use gix::bstr::ByteSlice;
use gix::objs::tree::EntryKind;

use super::{OrGix, trace_fallback, unsupported};
use crate::backend::{Backend, Consume, HeaderReader, ObjectReader, Shell};
use crate::cat_file::{BlobContent, CatFileHeader};
use crate::object::TreeEntry;
use crate::scanner::TreeBlob;
use crate::{BackendError, GixError, Unsupported};

/// Write `content` as an object of type `kind`, as `git hash-object -t
/// <kind> -w --stdin` does, and return its ID.
///
/// Git checks the content of a tree, commit or tag, so unsupported for
/// one gix can't parse, where Git says why. Also unsupported with
/// `core.sharedRepository`, whose file permissions gix doesn't set.
pub(super) fn write(
    repo: &gix::Repository,
    kind: &str,
    content: &[u8],
) -> Result<String, GixError> {
    let Ok(kind) = gix::object::Kind::from_bytes(kind.as_bytes()) else {
        return unsupported(Unsupported::Operation("unknown object types"));
    };
    if repo
        .config_snapshot()
        .string("core.sharedRepository")
        .is_some()
    {
        return unsupported(Unsupported::Config);
    }
    if kind != gix::object::Kind::Blob
        && gix::objs::ObjectRef::from_bytes(content, kind, repo.object_hash()).is_err()
    {
        return unsupported(Unsupported::Operation("objects gix can't parse"));
    }
    // As written, where `write_object` would write what gix parsed.
    let id = gix::objs::Write::write_buf(&repo.objects, kind, content).or_gix()?;
    Ok(id.to_hex().to_string())
}

/// The full ID in `id`, which Git might read otherwise if it isn't one.
fn full_id(repo: &gix::Repository, id: &str) -> Result<ObjectId, GixError> {
    if id.len() != repo.object_hash().len_in_hex() {
        return unsupported(Unsupported::Operation("abbreviated object IDs"));
    }
    ObjectId::from_hex(id.as_bytes()).or_gix()
}

/// The ID that `name` names, as `git cat-file --batch` reads it.
fn object_id(repo: &gix::Repository, name: &str) -> Result<ObjectId, GixError> {
    if let Ok(id) = full_id(repo, name) {
        return Ok(id);
    }
    match super::refs::resolve(repo, OsStr::new(name))? {
        Some(id) => ObjectId::from_hex(id.as_bytes()).or_gix(),
        // Git says what it makes of it.
        None => unsupported(Unsupported::Operation("an unborn HEAD as an object")),
    }
}

/// The header of the object `name` names.
pub(super) fn header(
    repo: &gix::Repository,
    promisor: bool,
    name: &str,
) -> Result<CatFileHeader, GixError> {
    let id = object_id(repo, name)?;
    match repo.try_find_header(id).or_gix()? {
        Some(header) => Ok(CatFileHeader::Found {
            oid: id.to_hex().to_string(),
            kind: header.kind().to_string(),
            size: header.size(),
        }),
        None if !promisor => Ok(CatFileHeader::Missing {
            oid: name.to_owned(),
        }),
        None => unsupported(Unsupported::PartialClone),
    }
}

/// The object `name` names, if it's smaller than `limit`, or `None` if
/// it's missing or isn't.
fn read(
    repo: &gix::Repository,
    promisor: bool,
    name: &str,
    limit: Option<u64>,
) -> Result<Option<BlobContent>, GixError> {
    let CatFileHeader::Found { oid, kind, size } = header(repo, promisor, name)? else {
        return Ok(None);
    };
    if limit.is_some_and(|limit| size >= limit) {
        return Ok(None);
    }
    let id = ObjectId::from_hex(oid.as_bytes()).or_gix()?;
    let object = repo.find_object(id).or_gix()?;
    Ok(Some(BlobContent {
        oid,
        kind,
        size,
        content: object.detach().data,
    }))
}

/// Reads headers with gix, and with `git cat-file` where it must.
pub(super) struct Headers {
    repo: gix::Repository,
    promisor: bool,
    /// The backend to fall back to, if there is one.
    shell: Option<Shell>,
    fallback: Option<Box<dyn HeaderReader>>,
}

impl Headers {
    pub(super) fn new(repo: gix::Repository, promisor: bool, shell: Option<Shell>) -> Self {
        Self {
            repo,
            promisor,
            shell,
            fallback: None,
        }
    }
}

impl HeaderReader for Headers {
    fn header(&mut self, name: &str) -> Result<CatFileHeader, BackendError> {
        match header(&self.repo, self.promisor, name) {
            Ok(header) => Ok(header),
            Err(e) => {
                let Some(shell) = &self.shell else {
                    return Err(e.into());
                };
                trace_fallback("cat-file --batch-check", &e);
                let fallback = match &mut self.fallback {
                    Some(fallback) => fallback,
                    fallback => fallback.insert(shell.header_reader()?),
                };
                fallback.header(name)
            }
        }
    }
}

/// Reads objects with gix, and with `git cat-file` where it must.
pub(super) struct Objects {
    repo: gix::Repository,
    promisor: bool,
    /// The backend to fall back to, if there is one.
    shell: Option<Shell>,
    fallback: Option<Box<dyn ObjectReader>>,
}

impl Objects {
    pub(super) fn new(repo: gix::Repository, promisor: bool, shell: Option<Shell>) -> Self {
        Self {
            repo,
            promisor,
            shell,
            fallback: None,
        }
    }
}

impl Objects {
    /// The `git cat-file` reader to fall back to after `e`, or `e` if
    /// there's none.
    fn fallback(&mut self, e: GixError) -> Result<&mut Box<dyn ObjectReader>, BackendError> {
        let Some(shell) = &self.shell else {
            return Err(e.into());
        };
        trace_fallback("cat-file --batch", &e);
        Ok(match &mut self.fallback {
            Some(fallback) => fallback,
            fallback => fallback.insert(shell.object_reader()?),
        })
    }
}

impl ObjectReader for Objects {
    fn read(
        &mut self,
        name: &str,
        limit: Option<u64>,
    ) -> Result<Option<BlobContent>, BackendError> {
        match read(&self.repo, self.promisor, name, limit) {
            Ok(content) => Ok(content),
            Err(e) => self.fallback(e)?.read(name, limit),
        }
    }

    /// gix reads the whole object into memory first.
    fn read_with(&mut self, name: &str, consume: Consume<'_>) -> Result<bool, BackendError> {
        match read(&self.repo, self.promisor, name, None) {
            Ok(Some(object)) => {
                consume(&object.kind, &mut object.content.as_slice());
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(e) => self.fallback(e)?.read_with(name, consume),
        }
    }
}

/// The content of the object with the full ID `id`, which must be of
/// `kind`.
///
/// Git does more for an object of another kind, as peel a commit to its
/// tree, or says why it can't.
pub(super) fn content(repo: &gix::Repository, kind: &str, id: &str) -> Result<Vec<u8>, GixError> {
    let object = repo.find_object(full_id(repo, id)?).or_gix()?;
    if object.kind.to_string() != kind {
        return unsupported(Unsupported::Operation("reading an object as another kind"));
    }
    Ok(object.detach().data)
}

/// Whether the object with the full ID `id` exists.
pub(super) fn exists(repo: &gix::Repository, promisor: bool, id: &str) -> Result<bool, GixError> {
    match repo.has_object(full_id(repo, id)?) {
        true => Ok(true),
        false if !promisor => Ok(false),
        false => unsupported(Unsupported::PartialClone),
    }
}

/// The tree that `treeish` names.
fn tree<'r>(repo: &'r gix::Repository, treeish: &str) -> Result<gix::Tree<'r>, GixError> {
    let Some(id) = super::refs::resolve(repo, OsStr::new(treeish))? else {
        return unsupported(Unsupported::Operation("the tree of an unborn HEAD"));
    };
    let id = ObjectId::from_hex(id.as_bytes()).or_gix()?;
    repo.find_object(id).or_gix()?.peel_to_tree().or_gix()
}

/// `ls-tree`'s mode and type for an entry.
fn mode_and_kind(kind: EntryKind) -> (String, &'static str) {
    let mode = match kind {
        EntryKind::Tree => "040000".to_owned(),
        kind => kind.as_octal_str().to_string(),
    };
    let kind = match kind {
        EntryKind::Tree => "tree",
        EntryKind::Commit => "commit",
        _ => "blob",
    };
    (mode, kind)
}

/// The entry at `path`, from the root of the tree `treeish` names, or
/// `None` if there's none.
///
/// Only for a plain path. `git ls-tree` reads one with a trailing `/` or
/// a glob differently.
pub(super) fn tree_entry(
    repo: &gix::Repository,
    treeish: &OsStr,
    path: &str,
) -> Result<Option<TreeEntry>, GixError> {
    if path.is_empty() || path.ends_with('/') || path.contains(['*', '?', '[', '\\']) {
        return unsupported(Unsupported::Operation("tree paths that aren't plain"));
    }
    let Some(treeish) = treeish.to_str() else {
        return unsupported(Unsupported::Operation("revisions that aren't UTF-8"));
    };
    let tree = tree(repo, treeish)?;
    let Some(entry) = tree.lookup_entry_by_path(path).or_gix()? else {
        return Ok(None);
    };
    let (mode, kind) = mode_and_kind(entry.mode().kind());
    Ok(Some(TreeEntry {
        mode,
        kind: kind.to_owned(),
        id: entry.object_id().to_hex().to_string(),
    }))
}

/// Every blob under the tree `treeish` names, with its mode and its path
/// from the root, in the order `git ls-tree -r` lists them.
pub(super) fn tree_blobs(
    repo: &gix::Repository,
    promisor: bool,
    treeish: &str,
) -> Result<Vec<TreeBlob>, GixError> {
    let tree = tree(repo, treeish)?;
    let mut recorder = gix::traverse::tree::Recorder::default();
    tree.traverse().depthfirst(&mut recorder).or_gix()?;
    let mut blobs = Vec::new();
    for entry in recorder.records {
        if !entry.mode.is_blob_or_symlink() {
            continue;
        }
        let Some(header) = repo.try_find_header(entry.oid).or_gix()? else {
            if promisor {
                return unsupported(Unsupported::PartialClone);
            }
            continue;
        };
        let (mode, _) = mode_and_kind(entry.mode.kind());
        blobs.push(TreeBlob {
            path: crate::path_from_bytes(entry.filepath.as_bytes()),
            blob_oid: entry.oid.to_hex().to_string(),
            size: header.size(),
            mode,
        });
    }
    Ok(blobs)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::super::Gitoxide;
    use crate::backend::{Backend, Shell};
    use crate::tests::commit_helper::{commit_file, init_repo, run};

    #[test]
    fn writes_objects_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        commit_file(&tmp, "a.txt", b"a");
        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let shell = Shell::open(dir).0;
        let repo = gitoxide.repo.to_thread_local();
        let head = shell.resolve("HEAD".as_ref()).unwrap().unwrap();
        let tree = shell.resolve("HEAD^{tree}".as_ref()).unwrap().unwrap();
        let commit = read(&shell, "commit", &head).unwrap();
        let tag = format!(
            "object {head}\ntype commit\ntag v1\ntagger A U Thor <a@example.com> 1 +0000\n\nmessage\n"
        );
        for (kind, content) in [
            ("blob", b"new blob\n".to_vec()),
            ("blob", b"a".to_vec()),
            ("tree", read(&shell, "tree", &tree).unwrap()),
            ("commit", commit.clone()),
            ("commit", [&commit[..], b"more\n"].concat()),
            ("tag", tag.clone().into_bytes()),
        ] {
            // gix itself, since the backend would hide a failure behind
            // `git`'s answer.
            let id = super::write(&repo, kind, &content).unwrap();
            assert_eq!(read(&shell, kind, &id).unwrap(), content, "{kind} {id}");
            assert_eq!(
                id,
                shell.write_object(kind, &content).unwrap(),
                "{kind} {id}"
            );
        }

        // Git refuses these, and says why.
        for (kind, content) in [
            ("tag", tag.replace("type commit", "type nothing")),
            ("tag", tag.replace(&format!("object {head}\n"), "")),
            ("commit", "not a commit\n".to_owned()),
            ("tree", "not a tree".to_owned()),
        ] {
            assert!(shell.write_object(kind, content.as_bytes()).is_err());
            assert!(
                matches!(
                    super::write(&repo, kind, content.as_bytes()),
                    Err(crate::GixError::Unsupported { .. })
                ),
                "{kind}: {content}"
            );
        }
    }

    /// The object's content as `read_object` gives it, or why it failed.
    fn read(backend: &dyn Backend, kind: &str, id: &str) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        backend
            .read_object(kind, id, &mut |r| r.read_to_end(&mut out).map(drop))
            .map(|()| out)
            .map_err(|e| {
                e.failure()
                    .map_or_else(|| e.to_string(), ToString::to_string)
            })
    }

    #[test]
    fn knows_the_object_format_as_git_does() {
        for format in ["sha1", "sha256"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let dir = tmp.path();
            run(
                dir,
                &["init", "--quiet", &format!("--object-format={format}")],
            );
            let (gitoxide, _) = Gitoxide::open(dir).unwrap();
            let shell = Shell::open(dir).0;
            assert_eq!(
                gitoxide.uses_sha256().unwrap(),
                shell.uses_sha256().unwrap(),
                "uses sha256 with {format}"
            );
            assert_eq!(
                gitoxide.empty_tree().unwrap(),
                shell.empty_tree().unwrap(),
                "empty tree with {format}"
            );
        }
    }

    #[test]
    fn reads_objects_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("sub/deeper")).unwrap();
        std::fs::write(dir.join("sub/deeper/c.txt"), "c").unwrap();
        std::fs::write(dir.join("run.sh"), "#!/bin/sh\n").unwrap();
        run(dir, &["update-index", "--add", "--chmod=+x", "run.sh"]);
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", dir.join("link")).unwrap();
        commit_file(&tmp, "a.txt", b"a");
        run(dir, &["add", "-A"]);
        run(dir, &["commit", "-qm", "more"]);
        let submodule = crate::tests::commit_helper::head_oid(&tmp);
        run(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{submodule},sm"),
            ],
        );
        run(dir, &["commit", "-qm", "submodule"]);
        run(dir, &["tag", "-a", "-m", "annotated", "v1"]);

        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let shell = Shell::open(dir).0;
        let blob = shell.resolve(OsStr::new("HEAD:a.txt")).unwrap().unwrap();
        let tag = shell.resolve(OsStr::new("v1")).unwrap().unwrap();
        let commit = shell.resolve(OsStr::new("HEAD")).unwrap().unwrap();
        let missing = "0123456789012345678901234567890123456789";

        let names = [
            &*blob,
            &*tag,
            &*commit,
            missing,
            "HEAD",
            "HEAD:a.txt",
            "HEAD:nothing",
            "0123",
        ];
        let (mut ours, mut theirs) = (
            gitoxide.header_reader().unwrap(),
            shell.header_reader().unwrap(),
        );
        for name in names {
            assert_eq!(
                ours.header(name).unwrap(),
                theirs.header(name).unwrap(),
                "header {name}"
            );
        }
        let (mut ours, mut theirs) = (
            gitoxide.object_reader().unwrap(),
            shell.object_reader().unwrap(),
        );
        for name in names {
            for limit in [None, Some(1), Some(1024)] {
                assert_eq!(
                    ours.read(name, limit).unwrap(),
                    theirs.read(name, limit).unwrap(),
                    "read {name} {limit:?}"
                );
            }
        }
        for id in [&*blob, &*commit, missing, "HEAD"] {
            assert_eq!(
                gitoxide.object_exists(id).unwrap(),
                shell.object_exists(id).unwrap(),
                "exists {id}"
            );
        }
        for (kind, id) in [
            ("blob", &*blob),
            ("tag", &*tag),
            ("tree", &*commit),
            ("blob", &*commit),
            ("blob", missing),
        ] {
            assert_eq!(
                read(&gitoxide, kind, id),
                read(&shell, kind, id),
                "read_object {kind} {id}"
            );
        }
        assert_eq!(
            gitoxide.uses_sha256().unwrap(),
            shell.uses_sha256().unwrap()
        );
        for path in [
            "a.txt",
            "sub",
            "sub/deeper/c.txt",
            "run.sh",
            "link",
            "sm",
            "nothing",
            "sub/",
        ] {
            for treeish in ["HEAD", "v1"] {
                assert_eq!(
                    gitoxide.tree_entry(OsStr::new(treeish), path).unwrap(),
                    shell.tree_entry(OsStr::new(treeish), path).unwrap(),
                    "tree entry {treeish} {path}"
                );
            }
        }
        for treeish in ["HEAD", "HEAD~1", "v1", "HEAD^{tree}"] {
            assert_eq!(
                gitoxide.tree_blobs(treeish).unwrap(),
                shell.tree_blobs(treeish).unwrap(),
                "tree blobs {treeish}"
            );
        }
    }
}
