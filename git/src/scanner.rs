//! Find the LFS pointers in history, a tree, the index, or the stash.
//!
//! Most scanners list candidate blobs with git, drop those too large to be
//! a pointer using [`CatFileBatchCheck`], then read the rest with
//! [`CatFileBatch`] and keep the ones that parse as a [`Pointer`].
//!
//! - [`scan_pointers`] walks the history reachable from some refs, with
//!   [`rev_list`](crate::rev_list::rev_list), and returns each LFS object
//!   once.
//! - [`scan_tree`] returns one entry per pointer path in a single tree.
//! - [`scan_index_lfs`] reads the index entries whose path has the
//!   `filter=lfs` attribute.
//! - [`scan_index_pointers`] reads what's staged or changed relative to a
//!   ref.
//! - [`scan_previous_versions`] and [`scan_stashed`] read pointer text out
//!   of the diffs of commits instead of reading blobs.
//! - [`scan_tree_blobs`] lists every blob in a tree, pointer or not.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use git_lfs_pointer::{Extension, MAX_POINTER_SIZE, Oid, Pointer};

use crate::backend::DiffSide;
use crate::cat_file::{CatFileBatch, CatFileBatchCheck, CatFileHeader};
use crate::rev_list::Limits;
use crate::{Error, Repo};

/// One LFS pointer discovered by the scanner.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PointerEntry {
    /// The LFS object's OID, from the pointer's `oid` line.
    pub oid: Oid,
    /// The LFS object's size in bytes, from the pointer's `size` line.
    pub size: u64,
    /// The first path the pointer was found at.
    ///
    /// Fine for progress output. To filter by path, use
    /// [`paths`](Self::paths).
    pub path: Option<PathBuf>,
    /// Every path the pointer was found at.
    ///
    /// Filter by path (`--include`, `--exclude`) against all of these, not
    /// just [`path`](Self::path). Otherwise an object stored at two paths is
    /// dropped whenever the first path seen happens to be excluded. Never
    /// empty when `path` is `Some`.
    pub paths: Vec<PathBuf>,
    /// Whether the pointer text was exactly the canonical encoding.
    ///
    /// `git lfs fsck --pointers` reports pointers that parse but aren't
    /// canonical.
    pub canonical: bool,
    /// The pointer's extensions, sorted by priority as in
    /// [`Pointer::extensions`].
    pub extensions: Vec<Extension>,
}

impl PointerEntry {
    /// An entry for a canonical pointer with no extensions and no path.
    pub fn new(oid: Oid, size: u64) -> Self {
        Self {
            oid,
            size,
            path: None,
            paths: Vec::new(),
            canonical: true,
            extensions: Vec::new(),
        }
    }
}

/// Find the LFS pointers reachable from `include` but not from `exclude`.
///
/// Like upstream's `ScanRefs`, this looks at every blob in history, not
/// just the tips, so it also finds pointers that were later modified or
/// deleted. Each LFS object appears once, with every path it was seen at
/// in [`PointerEntry::paths`]. The order of the result is unspecified.
pub fn scan_pointers(
    repo: &Repo,
    include: &[&str],
    exclude: &[&str],
) -> Result<Vec<PointerEntry>, Error> {
    scan_pointers_within(repo, include, exclude, &Limits::default())
}

/// [`scan_pointers`] within `limits`.
pub fn scan_pointers_within(
    repo: &Repo,
    include: &[&str],
    exclude: &[&str],
    limits: &Limits,
) -> Result<Vec<PointerEntry>, Error> {
    scan(repo, include, exclude, limits, &mut |_| {})
}

/// [`scan_pointers`], calling `found` with the number of LFS objects found
/// so far each time it finds one, such as to show progress.
pub fn scan_pointers_reporting(
    repo: &Repo,
    include: &[&str],
    exclude: &[&str],
    mut found: impl FnMut(usize),
) -> Result<Vec<PointerEntry>, Error> {
    scan(repo, include, exclude, &Limits::default(), &mut found)
}

fn scan(
    repo: &Repo,
    include: &[&str],
    exclude: &[&str],
    limits: &Limits,
    found: &mut dyn FnMut(usize),
) -> Result<Vec<PointerEntry>, Error> {
    let entries = crate::rev_list::rev_list_within(repo, include, exclude, limits)?;

    let candidates = entries
        .into_iter()
        .map(|entry| (entry.oid, entry.name))
        .collect();
    read_pointers(repo, candidates, Sizes::CheckFirst, true, found)
}

/// How [`read_pointers`] finds the blobs small enough to be pointers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sizes {
    /// Ask `git cat-file --batch-check` for every size first. Right for
    /// a walk of history, where most blobs are ordinary files that Git
    /// would otherwise send whole.
    CheckFirst,
    /// Read each blob and skip the large ones as they come. Right when
    /// the candidates are expected to be pointers.
    ReadAll,
}

/// Read the blobs in `candidates`, each with the path it was found at,
/// and keep those that are LFS pointers.
///
/// With `merge`, an LFS object found at several paths gets one entry
/// that lists them all. Without it, each path gets its own entry. `found`
/// gets the number of entries each time there's a new one.
fn read_pointers(
    repo: &Repo,
    mut candidates: Vec<(String, Option<PathBuf>)>,
    sizes: Sizes,
    merge: bool,
    found: &mut dyn FnMut(usize),
) -> Result<Vec<PointerEntry>, Error> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    if sizes == Sizes::CheckFirst {
        let mut bcheck = CatFileBatchCheck::spawn(repo)?;
        let mut small = Vec::new();
        for (oid, path) in candidates {
            match bcheck.check(&oid)? {
                CatFileHeader::Found { kind, size, .. }
                    if kind == "blob" && (size as usize) < MAX_POINTER_SIZE =>
                {
                    small.push((oid, path));
                }
                _ => {}
            }
        }
        candidates = small;
    }

    let mut batch = CatFileBatch::spawn(repo)?;
    let mut by_oid: HashMap<Oid, usize> = HashMap::new();
    let mut out: Vec<PointerEntry> = Vec::new();
    for (oid, path) in candidates {
        let Some(blob) = batch.read_below(&oid, MAX_POINTER_SIZE as u64)? else {
            continue;
        };
        let Ok(pointer) = Pointer::parse(&blob.content) else {
            continue;
        };
        if merge && let Some(&idx) = by_oid.get(&pointer.oid) {
            if let Some(path) = path
                && !out[idx].paths.contains(&path)
            {
                out[idx].paths.push(path);
            }
            continue;
        }
        by_oid.insert(pointer.oid, out.len());
        out.push(PointerEntry {
            oid: pointer.oid,
            size: pointer.size,
            paths: path.iter().cloned().collect(),
            path,
            canonical: pointer.canonical,
            extensions: pointer.extensions,
        });
        found(out.len());
    }
    Ok(out)
}

/// Find the LFS pointers in the index whose path has the `filter=lfs`
/// attribute.
///
/// Runs `git ls-files --stage -z -- :(attr:filter=lfs)` from the top of
/// the working tree, or from the Git directory in a bare repository.
/// Symlinks are skipped. In a sparse checkout or a bare repository,
/// entries whose parent directory doesn't exist in the working tree are
/// skipped too. Each LFS object appears once.
///
/// Upstream's pull and fetch list pointers this way on Git 2.42 and later.
/// It avoids a history walk, which is slow in a partial clone made with
/// `--filter=tree:0`.
pub fn scan_index_lfs(repo: &Repo) -> Result<Vec<PointerEntry>, Error> {
    let intent = |source| Error::ScanIndex { source };
    // `git ls-files` run from a subdirectory lists only that subdirectory.
    let scan_cwd = scan_dir(repo);
    // Cone-mode sparse checkout leaves out-of-cone directories
    // uncreated, so a missing parent directory means "out of cone". In a
    // bare repository only top-level entries pass. In an ordinary
    // checkout the check stays off, so a file the user deleted is still
    // restored by `git lfs pull`.
    let filter_by_parent_dir = repo.is_bare() || repo.config().bool("core.sparseCheckout", false);

    let entries = repo
        .backend()
        .index_entries_with_attr("filter", "lfs")
        .map_err(intent)?;
    let mut candidates: Vec<(String, Option<PathBuf>)> = Vec::new();
    for (mode, oid, path) in entries {
        if mode == "120000" {
            continue;
        }
        if filter_by_parent_dir
            && let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !scan_cwd.join(parent).is_dir()
        {
            continue;
        }
        candidates.push((oid, Some(path)));
    }
    // A blob too large to be a pointer is skipped unread: it's a file
    // that was added without being cleaned.
    read_pointers(repo, candidates, Sizes::ReadAll, true, &mut |_| {})
}

/// Where to run a scan of the whole index: the top of the working tree,
/// or the Git directory where there's none.
///
/// `git ls-files` and `git diff-index` run from a subdirectory list only
/// that subdirectory.
fn scan_dir(repo: &Repo) -> &Path {
    repo.work_tree()
        .or_else(|_| repo.git_dir())
        .unwrap_or(repo.cwd())
}

/// One blob from [`scan_tree_blobs`], whether or not it's a pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TreeBlob {
    /// Path of the blob in the tree.
    pub path: PathBuf,
    /// Git object ID of the blob, in hex.
    pub blob_oid: String,
    /// Size of the blob in bytes.
    pub size: u64,
    /// Tree entry mode in octal, such as `100644`, or `120000` for a
    /// symlink.
    pub mode: String,
}

/// List every blob in the tree at `reference`, pointer or not.
///
/// `reference` may also be a range such as `HEAD^..HEAD`. Then the trees of
/// all commits in the range are listed, and each path and blob pair
/// appears once.
pub fn scan_tree_blobs(repo: &Repo, reference: &str) -> Result<Vec<TreeBlob>, Error> {
    if reference.contains("..") {
        return scan_blobs_in_range(repo, reference);
    }
    scan_tree_blobs_for_ref(repo, reference)
}

/// Every blob in the tree at `reference`, with its size.
fn scan_tree_blobs_for_ref(repo: &Repo, reference: &str) -> Result<Vec<TreeBlob>, Error> {
    repo.backend()
        .tree_blobs(reference)
        .map_err(|source| Error::ReadTree {
            reference: reference.to_owned(),
            source,
        })
}

/// List the blobs in the tree of every commit in `range`, each path and
/// blob pair once.
fn scan_blobs_in_range(repo: &Repo, range: &str) -> Result<Vec<TreeBlob>, Error> {
    let commits = repo
        .backend()
        .commits(&[range.into()], &[])
        .map_err(|source| Error::ReadTree {
            reference: range.to_owned(),
            source,
        })?;
    let mut seen: HashSet<(PathBuf, String)> = HashSet::new();
    let mut all = Vec::new();
    for commit in commits {
        for blob in scan_tree_blobs_for_ref(repo, &commit)? {
            if seen.insert((blob.path.clone(), blob.blob_oid.clone())) {
                all.push(blob);
            }
        }
    }
    Ok(all)
}

/// Find the LFS pointers in the tree at `reference`, one entry per path.
///
/// Unlike [`scan_pointers`], this doesn't walk history, and an LFS object
/// stored at several paths gets an entry for each, like upstream's
/// `ScanTree`.
pub fn scan_tree(repo: &Repo, reference: &str) -> Result<Vec<PointerEntry>, Error> {
    // The listing has the sizes, so only the small blobs are read.
    let candidates = scan_tree_blobs_for_ref(repo, reference)?
        .into_iter()
        .filter(|blob| (blob.size as usize) < MAX_POINTER_SIZE)
        .map(|blob| (blob.blob_oid, Some(blob.path)))
        .collect();
    read_pointers(repo, candidates, Sizes::ReadAll, false, &mut |_| {})
}

/// Find the LFS pointers in the index that differ from `reference`.
///
/// Runs `git diff-index` and `git diff-index --cached` against
/// `reference`, like upstream's `scanIndex` in `lfs/gitscanner_index.go`.
/// Content that git hasn't hashed (an unstaged edit) has no blob to read,
/// so in practice this finds staged pointers. Deletions, symlinks, and
/// submodules are skipped. Each LFS object appears once. If `reference`
/// doesn't resolve, as in a repository with no commits, or the repository
/// is bare, the result is empty. Any other failure of `git diff-index` is
/// an error, so that a caller deciding what to delete doesn't take a
/// broken index for an empty one.
pub fn scan_index_pointers(repo: &Repo, reference: &str) -> Result<Vec<PointerEntry>, Error> {
    let intent = |source| Error::DiffIndex {
        reference: reference.to_owned(),
        source,
    };
    let tree = format!("{reference}^{{tree}}");
    if repo.is_bare() || !matches!(repo.backend().resolve(tree.as_ref()), Ok(Some(_))) {
        return Ok(Vec::new());
    }

    let mut candidates: Vec<(String, Option<PathBuf>)> = Vec::new();
    let mut seen: HashSet<(String, PathBuf)> = HashSet::new();
    for cached in [false, true] {
        // Without the LFS filter, as upstream runs it. Otherwise Git may
        // clean a file whose timestamps look racy, which stores its object
        // again, and `fsck` wouldn't see that it was missing.
        let entries = repo
            .backend()
            .diff_index(reference, cached, false, false)
            .map_err(intent)?;
        for entry in entries {
            // Skip symlinks (120000), submodules (160000), and an all-zero
            // ID, which a deletion has, and a change in the working tree
            // that Git hasn't hashed.
            let skipped_mode = matches!(entry.dst_mode.as_str(), "120000" | "160000");
            if skipped_mode || entry.dst_sha.bytes().all(|b| b == b'0') {
                continue;
            }
            let path = crate::path_from_bytes(entry.path_bytes());
            if seen.insert((entry.dst_sha.clone(), path.clone())) {
                candidates.push((entry.dst_sha, Some(path)));
            }
        }
    }
    read_pointers(repo, candidates, Sizes::CheckFirst, true, &mut |_| {})
}

/// Find the LFS pointers added by every stash entry.
///
/// Covers the stashed working tree, the stashed index, and the untracked
/// files of `git stash -u`, like upstream's `scanStashed` in
/// `lfs/gitscanner_log.go`. Returns an empty list when there is no stash.
/// The same LFS object can appear more than once.
pub fn scan_stashed(repo: &Repo) -> Result<Vec<PointerEntry>, Error> {
    let intent = |source| Error::ScanStash { source };
    let backend = repo.backend();
    if backend
        .resolve("refs/stash".as_ref())
        .map_err(intent)?
        .is_none()
    {
        return Ok(Vec::new());
    }
    let stashes = backend.reflog("refs/stash").map_err(intent)?;
    if stashes.is_empty() {
        return Ok(Vec::new());
    }
    let revs: Vec<String> = stashes.iter().map(|sha| format!("{sha}^..{sha}")).collect();
    // A stash entry is a merge commit whose first parent is HEAD at
    // stash time. Its other parents are the index commit and, with
    // `git stash -u`, the untracked files commit. The first pass diffs
    // the stash commit against HEAD. The second pass skips merge diffs,
    // so it shows the index and untracked commits.
    let mut entries: Vec<PointerEntry> = Vec::new();
    for first_parent in [true, false] {
        // Upstream's `scanStashed` ignores a failure too.
        let log = backend
            .log_pointers(&revs, None, first_parent, DiffSide::Added)
            .map_err(intent)?;
        entries.extend(log.entries);
    }
    Ok(entries)
}

/// Find the LFS pointers that commits on `reference` since `since`
/// replaced or deleted.
///
/// Reads the removed side of `git log -p` diffs, like upstream's
/// `logPreviousSHAs` in `lfs/gitscanner_log.go`. Fetch uses this for
/// `lfs.fetchrecentcommitsdays` and prune to decide what to keep. The
/// same LFS object can appear more than once.
pub fn scan_previous_versions(
    repo: &Repo,
    reference: &str,
    since: SystemTime,
) -> Result<Vec<PointerEntry>, Error> {
    let intent = |source| Error::ScanHistory {
        reference: reference.to_owned(),
        source,
    };
    let since_unix = since
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let log = repo
        .backend()
        .log_pointers(
            &[reference.to_owned()],
            Some(since_unix),
            false,
            DiffSide::Removed,
        )
        .map_err(intent)?;
    if let Some(failure) = log.failure {
        return Err(intent(failure.into()));
    }
    Ok(log.entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::commit_helper::*;

    /// The canonical pointer for `content`, as `git lfs clean` writes it.
    fn pointer_text(content: &[u8]) -> Vec<u8> {
        let oid = git_lfs_pointer::Oid::digest(content);
        git_lfs_pointer::Pointer::new(oid, content.len() as u64)
            .encode()
            .into_bytes()
    }

    #[test]
    fn empty_repo_returns_no_pointers() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"plain content");
        let result = scan_pointers(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[]).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn finds_pointer_blobs_skips_plain_blobs() {
        let repo = init_repo();
        // Plain content and an LFS pointer side by side.
        commit_file(&repo, "plain.txt", b"just text");
        let pointer = pointer_text(b"this would be the actual binary content");
        commit_file(&repo, "big.bin", &pointer);

        let result = scan_pointers(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[]).unwrap();
        assert_eq!(result.len(), 1, "{result:?}");
        assert_eq!(
            result[0].size,
            b"this would be the actual binary content".len() as u64,
        );
        assert_eq!(result[0].path.as_deref(), Some(Path::new("big.bin")));
    }

    #[test]
    fn dedups_same_lfs_oid_in_multiple_paths() {
        let repo = init_repo();
        let pointer = pointer_text(b"shared payload");
        commit_file(&repo, "first.bin", &pointer);
        commit_file(&repo, "second.bin", &pointer);

        let result = scan_pointers(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[]).unwrap();
        // The same content gives the same pointer text and Git blob, so
        // this checks that an LFS object is listed once.
        assert_eq!(result.len(), 1, "{result:?}");
    }

    #[test]
    fn finds_pointers_in_history_not_just_tip() {
        let repo = init_repo();
        // A pointer that is later overwritten by plain content. ScanRefs
        // semantics require we still find it, since older commits are part
        // of the history reachable from HEAD.
        let pointer = pointer_text(b"deleted later");
        commit_file(&repo, "x.bin", &pointer);
        commit_file(&repo, "x.bin", b"plain text now");

        let result = scan_pointers(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[]).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].size, b"deleted later".len() as u64);
    }

    #[test]
    fn excludes_filter_history_walk() {
        let repo = init_repo();
        commit_file(&repo, "old.bin", &pointer_text(b"old payload"));
        let first = head_oid(&repo);
        commit_file(&repo, "new.bin", &pointer_text(b"new payload"));

        // Include HEAD, exclude the first commit: only new.bin's pointer.
        let result =
            scan_pointers(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[&first]).unwrap();
        assert_eq!(result.len(), 1, "{result:?}");
        assert_eq!(result[0].size, b"new payload".len() as u64);
    }

    #[test]
    fn skips_blobs_that_look_like_pointers_but_dont_parse() {
        let repo = init_repo();
        // Small, but malformed pointer-shaped content.
        commit_file(&repo, "fake.bin", b"version foo\nbut not really a pointer");

        let result = scan_pointers(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[]).unwrap();
        assert!(result.is_empty(), "{result:?}");
    }

    #[test]
    fn scan_tree_returns_only_tree_entries_not_history() {
        let repo = init_repo();
        // A pointer that exists historically but is gone at HEAD must
        // NOT show up in scan_tree (this is the point of the helper:
        // ls-files should only see what's in the named tree).
        let pointer = pointer_text(b"deleted later");
        commit_file(&repo, "x.bin", &pointer);
        commit_file(&repo, "x.bin", b"plain text now");

        let result = scan_tree(&Repo::open(repo.path()).unwrap(), "HEAD").unwrap();
        assert!(result.is_empty(), "{result:?}");
    }

    #[test]
    fn scan_tree_emits_one_entry_per_path_not_per_oid() {
        let repo = init_repo();
        // Same pointer at two paths in the current tree gives two entries.
        // (scan_pointers would dedupe to one, scan_tree must not.)
        let pointer = pointer_text(b"shared payload");
        commit_file(&repo, "first.bin", &pointer);
        commit_file(&repo, "second.bin", &pointer);

        let mut result = scan_tree(&Repo::open(repo.path()).unwrap(), "HEAD").unwrap();
        result.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(result.len(), 2, "{result:?}");
        assert_eq!(result[0].path.as_deref(), Some(Path::new("first.bin")));
        assert_eq!(result[1].path.as_deref(), Some(Path::new("second.bin")));
        // Same OID under both paths.
        assert_eq!(result[0].oid, result[1].oid);
    }

    #[test]
    fn scan_tree_blobs_has_sizes_and_skips_a_missing_blob() {
        let repo = init_repo();
        commit_file(&repo, "kept.txt", b"kept");
        commit_file(&repo, "gone.txt", b"gone");
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["rev-parse", "HEAD:gone.txt"])
            .output()
            .unwrap();
        let gone = String::from_utf8(out.stdout).unwrap();
        let gone = gone.trim();
        std::fs::remove_file(
            repo.path()
                .join(".git/objects")
                .join(&gone[..2])
                .join(&gone[2..]),
        )
        .unwrap();

        let blobs = scan_tree_blobs(&Repo::open(repo.path()).unwrap(), "HEAD").unwrap();
        assert_eq!(blobs.len(), 1, "{blobs:?}");
        assert_eq!(blobs[0].path, Path::new("kept.txt"));
        assert_eq!(blobs[0].size, 4);
        assert_eq!(blobs[0].mode, "100644");
    }

    #[test]
    fn scan_tree_skips_plain_blobs_and_keeps_pointers() {
        let repo = init_repo();
        commit_file(&repo, "plain.txt", b"just text");
        let pointer = pointer_text(b"binary content");
        commit_file(&repo, "big.bin", &pointer);

        let result = scan_tree(&Repo::open(repo.path()).unwrap(), "HEAD").unwrap();
        assert_eq!(result.len(), 1, "{result:?}");
        assert_eq!(result[0].path.as_deref(), Some(Path::new("big.bin")));
    }

    #[test]
    fn scan_tree_unknown_ref_errors() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"x");
        let err = scan_tree(&Repo::open(repo.path()).unwrap(), "does-not-exist").unwrap_err();
        match err.failure() {
            Some(crate::CommandFailure::Exited { stderr: msg, .. }) => assert!(
                msg.contains("does-not-exist") || msg.contains("Not a valid"),
                "unexpected message: {msg}"
            ),
            _ => panic!("expected Exited, got {err:?}"),
        }
    }

    #[test]
    fn scan_previous_versions_says_what_git_said() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"a");
        let error = scan_previous_versions(
            &Repo::open(repo.path()).unwrap(),
            "no-such-ref",
            SystemTime::UNIX_EPOCH,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            r#"can't scan the history of "no-such-ref""#
        );
        let command = error.backend_error().unwrap().to_string();
        assert!(command.starts_with("running git log "), "{command}");
        let failure = error.failure().unwrap().to_string();
        assert!(
            failure.starts_with("exited with code 128: fatal: "),
            "{failure}"
        );
        assert!(failure.contains("no-such-ref"), "{failure}");
    }

    /// Write `content` as a blob, and stage it at `path` with `mode`,
    /// without running any filter.
    fn stage(repo: &Path, mode: &str, content: &[u8], path: &str) -> String {
        use std::io::Write;
        let mut child = std::process::Command::new("git")
            .args(["hash-object", "-w", "--stdin"])
            .current_dir(repo)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(content).unwrap();
        let out = child.wait_with_output().unwrap();
        let oid = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        let info = format!("{mode},{oid},{path}");
        run(repo, &["update-index", "--add", "--cacheinfo", &info]);
        oid
    }

    fn paths(entries: &[PointerEntry]) -> Vec<&Path> {
        let mut paths: Vec<&Path> = entries.iter().filter_map(|e| e.path.as_deref()).collect();
        paths.sort();
        paths
    }

    /// Different blobs can hold the same LFS object, such as a pointer
    /// with CRLF line endings. Its entry lists each path once.
    #[test]
    fn merges_the_paths_of_one_lfs_object() {
        let repo = init_repo();
        let pointer = String::from_utf8(pointer_text(b"shared payload")).unwrap();
        commit_file(&repo, "first.bin", pointer.as_bytes());
        commit_file(
            &repo,
            "second.bin",
            pointer.replace('\n', "\r\n").as_bytes(),
        );
        commit_file(&repo, "first.bin", pointer.trim_end().as_bytes());

        let result = scan_pointers(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[]).unwrap();
        assert_eq!(result.len(), 1, "{result:?}");
        let mut paths = result[0].paths.clone();
        paths.sort();
        assert_eq!(paths, [Path::new("first.bin"), Path::new("second.bin")]);
    }

    #[test]
    fn scan_pointers_reporting_counts_what_it_finds() {
        let repo = init_repo();
        commit_file(&repo, "a.bin", &pointer_text(b"a"));
        commit_file(&repo, "b.bin", &pointer_text(b"b"));
        let mut reported = Vec::new();
        let result =
            scan_pointers_reporting(&Repo::open(repo.path()).unwrap(), &["HEAD"], &[], |n| {
                reported.push(n)
            })
            .unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(reported, [1, 2]);
    }

    #[test]
    fn scan_tree_blobs_lists_each_blob_in_a_range_once() {
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"1");
        let first = head_oid(&repo);
        commit_file(&repo, "b.txt", b"2");
        commit_file(&repo, "a.txt", b"3");
        let range = format!("{first}..HEAD");
        let blobs = scan_tree_blobs(&Repo::open(repo.path()).unwrap(), &range).unwrap();
        let mut listed: Vec<(&Path, u64)> =
            blobs.iter().map(|b| (b.path.as_path(), b.size)).collect();
        listed.sort();
        assert_eq!(
            listed,
            [
                (Path::new("a.txt"), 1),
                (Path::new("a.txt"), 1),
                (Path::new("b.txt"), 1)
            ]
        );
        let oids: HashSet<&str> = blobs.iter().map(|b| b.blob_oid.as_str()).collect();
        assert_eq!(oids.len(), 3);
    }

    /// Pointers at paths with `filter=lfs` are listed, but not those at
    /// other paths or symlinks, even a symlink whose target is a pointer.
    #[cfg(unix)]
    #[test]
    fn scan_index_lfs_lists_the_tracked_pointers() {
        let repo = init_repo();
        let dir = repo.path();
        std::fs::write(dir.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        run(dir, &["add", ".gitattributes"]);
        stage(dir, "100644", &pointer_text(b"a"), "a.bin");
        stage(dir, "100644", &pointer_text(b"b"), "dir/b.bin");
        stage(dir, "100644", &pointer_text(b"c"), "c.dat");
        stage(dir, "120000", &pointer_text(b"d"), "link.bin");
        let found = scan_index_lfs(&Repo::open(dir).unwrap()).unwrap();
        assert_eq!(paths(&found), [Path::new("a.bin"), Path::new("dir/b.bin")]);
    }

    /// In a sparse checkout, a pointer whose directory isn't checked out is
    /// left out.
    #[test]
    fn scan_index_lfs_skips_what_a_sparse_checkout_leaves_out() {
        let repo = init_repo();
        let dir = repo.path();
        std::fs::write(dir.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        run(dir, &["add", ".gitattributes"]);
        run(dir, &["config", "core.sparseCheckout", "true"]);
        std::fs::create_dir(dir.join("in")).unwrap();
        stage(dir, "100644", &pointer_text(b"top"), "top.bin");
        stage(dir, "100644", &pointer_text(b"in"), "in/a.bin");
        stage(dir, "100644", &pointer_text(b"out"), "out/b.bin");
        let found = scan_index_lfs(&Repo::open(dir).unwrap()).unwrap();
        assert_eq!(paths(&found), [Path::new("in/a.bin"), Path::new("top.bin")]);
    }

    /// A staged pointer is found, but not a staged symlink whose target is
    /// a pointer. The pointer's blob ID has no `0` in it, as a check that
    /// only an all-zero ID is skipped.
    #[cfg(unix)]
    #[test]
    fn scan_index_pointers_finds_staged_pointers() {
        let repo = init_repo();
        let dir = repo.path();
        commit_file(&repo, "base.txt", b"base");
        let pointer = (0..)
            .map(|n| pointer_text(format!("payload {n}").as_bytes()))
            .find(|p| {
                let out = std::process::Command::new("git")
                    .args(["hash-object", "--stdin"])
                    .current_dir(dir)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .and_then(|mut c| {
                        use std::io::Write;
                        c.stdin.take().unwrap().write_all(p)?;
                        c.wait_with_output()
                    })
                    .unwrap();
                !out.stdout.trim_ascii().contains(&b'0')
            })
            .unwrap();
        std::fs::write(dir.join("new.bin"), &pointer).unwrap();
        let target = String::from_utf8(pointer_text(b"linked")).unwrap();
        std::os::unix::fs::symlink(target, dir.join("link.bin")).unwrap();
        run(dir, &["add", "new.bin", "link.bin"]);

        let found = scan_index_pointers(&Repo::open(dir).unwrap(), "HEAD").unwrap();
        assert_eq!(paths(&found), [Path::new("new.bin")]);
    }

    /// With no commit to compare with, or in a bare repository, there's
    /// nothing staged.
    #[test]
    fn scan_index_pointers_is_empty_without_a_commit_or_a_work_tree() {
        let repo = init_repo();
        stage(repo.path(), "100644", &pointer_text(b"a"), "a.bin");
        let found = scan_index_pointers(&Repo::open(repo.path()).unwrap(), "HEAD").unwrap();
        assert!(found.is_empty(), "{found:?}");

        commit_file(&repo, "b.bin", &pointer_text(b"b"));
        let bare = tempfile::TempDir::new().unwrap();
        run(
            bare.path(),
            &[
                "clone",
                "--quiet",
                "--bare",
                repo.path().to_str().unwrap(),
                ".",
            ],
        );
        let found = scan_index_pointers(&Repo::open(bare.path()).unwrap(), "HEAD").unwrap();
        assert!(found.is_empty(), "{found:?}");
    }
}
