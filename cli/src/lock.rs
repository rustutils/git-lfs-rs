//! `git lfs lock`, `git lfs locks`, and `git lfs unlock`.
//!
//! Requests go through [`LockClient`], over HTTP or pure SSH. Paths are
//! sent relative to the repository root with `/` separators.
//!
//! `git lfs locks --local` reads the [`lock_cache`] that `lock` and `unlock`
//! keep up to date. `git lfs locks --cached` reads the results of the last
//! search without filters or a limit, which `locks` saves there.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use git_lfs_api::{ApiError, ListLocksFilter, Lock, Ref, VerifyLocksRequest};
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;

use crate::lock_cache;
use crate::lock_client::{LockClient, LockClientError, VerifyPage, build_lock_client};
use crate::lockable;

#[derive(Debug, thiserror::Error)]
pub enum LockCommandError {
    #[error("--cached option can't be combined with {0}")]
    CachedWith(&'static str),
    #[error("--verify option can't be combined with {0}")]
    VerifyWith(&'static str),
    /// `--cached` found no saved search. Upstream's wording, as for the
    /// two below.
    #[error("Error while retrieving locks: no cached locks present")]
    NoCachedLocks,
    #[error("Error while retrieving locks: {0}")]
    ReadCachedLocks(#[source] std::io::Error),
    #[error("Error while retrieving locks: {0}")]
    ParseCachedLocks(#[source] serde_json::Error),
    /// The async runtime couldn't be started.
    #[error("can't start the async runtime")]
    Runtime(#[source] std::io::Error),
    /// Neither or both of `--id` and paths were given. Upstream's wording,
    /// which the shell tests grep for.
    #[error("Exactly one of --id or a set of paths must be provided")]
    IdOrPaths,
    #[error(transparent)]
    Path(#[from] LockPathError),
    #[error(transparent)]
    Setup(#[from] crate::fetcher::SetupError),
    #[error(transparent)]
    Git(#[from] git_lfs_git::Error),
    /// A lock request failed. The message is the server's, where there
    /// is one.
    #[error("lock api: {}", lock_client_error_reason(.0))]
    Api(#[source] LockClientError),
    #[error("could not serialize JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Default, Clone)]
pub struct LockOptions {
    pub remote: Option<String>,
    /// The ref to send. `None` means the current branch's
    /// `branch.<name>.merge`, else the branch itself.
    pub refspec: Option<String>,
    pub json: bool,
}

#[derive(Debug, Default, Clone)]
pub struct LocksOptions {
    pub remote: Option<String>,
    pub refspec: Option<String>,
    pub path: Option<String>,
    pub id: Option<String>,
    pub limit: Option<u32>,
    pub verify: bool,
    pub json: bool,
    /// List from the [`lock_cache`] without contacting the server.
    ///
    /// `--path`, `--id`, and `--limit` filter the cache.
    pub local: bool,
    /// List the saved results of the last search without filters or a
    /// limit, instead of asking the server.
    pub cached: bool,
}

#[derive(Debug, Default, Clone)]
pub struct UnlockOptions {
    pub remote: Option<String>,
    pub refspec: Option<String>,
    pub id: Option<String>,
    pub force: bool,
    pub json: bool,
}

// --------------------------------------------------------------------------
// lock
// --------------------------------------------------------------------------

pub fn lock(
    repo: &git_lfs_git::Repo,
    paths: &[OsString],
    opts: &LockOptions,
) -> Result<bool, LockCommandError> {
    // Without paths there's nothing to do, even outside a repository, as
    // in upstream.
    if paths.is_empty() {
        if opts.json {
            println!("[]");
        }
        return Ok(true);
    }
    let runtime = Arc::new(build_runtime().map_err(LockCommandError::Runtime)?);
    let client = build_lock_client(repo, opts.remote.as_deref(), runtime.clone())?;
    let root = crate::work_tree(repo)?;
    let refspec = resolve_refspec(repo, opts.refspec.as_deref(), opts.remote.as_deref())?;

    let mut success = true;
    let mut locks: Vec<Lock> = Vec::new();
    for raw in paths {
        let (path, local) = match resolve_lock_path_os(repo.cwd(), &root, raw) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{e}");
                success = false;
                continue;
            }
        };
        match client.create_lock(&path, refspec.as_deref()) {
            Ok(lock) => {
                if !opts.json {
                    print_with_path("Locked", &local, &format!(" ({})", lock.id));
                }
                // A lockable file may have been made read-only by a hook.
                // A failed chmod doesn't fail the lock.
                let _ = lockable::force_writable(&root, &local);
                lock_cache::add(repo, &lock);
                locks.push(lock);
            }
            Err(LockClientError::Conflict { existing, message }) => {
                // Upstream's wording, which `t-lock.sh` checks.
                eprintln!("Locking {path} failed: server unable to create lock: {message}");
                if let Some(owner) = existing.as_ref().and_then(|l| l.owner.as_ref()) {
                    eprintln!("  Lock owner: {}", owner.name);
                }
                success = false;
            }
            Err(e) => {
                eprintln!("Locking {path} failed: {}", lock_client_error_reason(&e));
                success = false;
            }
        }
    }

    if opts.json {
        println!("{}", serde_json::to_string(&locks)?);
    }
    Ok(success)
}

// --------------------------------------------------------------------------
// locks (list)
// --------------------------------------------------------------------------

/// The `--verify` JSON output, which is also how its results are saved.
#[derive(Debug, Serialize, Deserialize)]
struct VerifyJsonOutput {
    ours: Vec<Lock>,
    theirs: Vec<Lock>,
}

pub fn locks(repo: &git_lfs_git::Repo, opts: &LocksOptions) -> Result<(), LockCommandError> {
    let root = crate::work_tree(repo)?;

    if opts.cached {
        let conflict = if opts.limit.is_some() {
            Some("--limit")
        } else if opts.path.is_some() || opts.id.is_some() {
            Some("filters")
        } else if opts.local {
            Some("--local")
        } else {
            None
        };
        if let Some(other) = conflict {
            return Err(LockCommandError::CachedWith(other));
        }
    }
    if opts.verify {
        if opts.path.is_some() || opts.id.is_some() {
            return Err(LockCommandError::VerifyWith("filters"));
        }
        if opts.local {
            return Err(LockCommandError::VerifyWith("--local"));
        }
    }

    // This must not touch the remote: `t-locks.sh` removes `origin` to
    // check.
    if opts.local {
        let path_filter = match opts.path.as_deref() {
            Some(raw) => Some(resolve_lock_path(repo.cwd(), &root, raw)?),
            None => None,
        };
        let cached = lock_cache::read(repo);
        let mut filtered: Vec<Lock> = cached
            .into_iter()
            .filter(|l| match (&path_filter, &opts.id) {
                (Some(p), _) if &l.path != p => false,
                (_, Some(id)) if &l.id != id => false,
                _ => true,
            })
            .collect();
        if let Some(limit) = opts.limit {
            filtered.truncate(limit as usize);
        }
        return print_locks(&filtered, opts.json);
    }

    let refspec = resolve_refspec(repo, opts.refspec.as_deref(), opts.remote.as_deref())?;
    let kind = if opts.verify { "verifiable" } else { "remote" };
    let saved = lock_cache::search_path(repo, refspec.as_deref(), kind)?;

    if opts.cached {
        let bytes = std::fs::read(&saved).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => LockCommandError::NoCachedLocks,
            _ => LockCommandError::ReadCachedLocks(e),
        })?;
        let bad = LockCommandError::ParseCachedLocks;
        if opts.verify {
            let resp: VerifyJsonOutput = serde_json::from_slice(&bytes).map_err(bad)?;
            print_verify(&resp, opts.json)?;
        } else {
            let locks: Vec<Lock> = serde_json::from_slice(&bytes).map_err(bad)?;
            print_locks(&locks, opts.json)?;
        }
        return Ok(());
    }

    let runtime = Arc::new(build_runtime().map_err(LockCommandError::Runtime)?);
    let client = build_lock_client(repo, opts.remote.as_deref(), runtime.clone())?;

    if opts.verify {
        let resp =
            verify_all(&client, opts.limit, refspec.clone()).map_err(LockCommandError::Api)?;
        let resp = VerifyJsonOutput {
            ours: resp.ours,
            theirs: resp.theirs,
        };
        // The server's view of our locks replaces the local record, as in
        // upstream, which also records other people's locks there. Only a
        // full list does: upstream also replaces it with a limited one.
        if opts.limit.is_none() {
            lock_cache::save_search(&saved, &resp);
            lock_cache::replace(repo, &resp.ours);
        }
        print_verify(&resp, opts.json)?;
        return Ok(());
    }

    // The server stores paths relative to the root, so `./data/x.bin`
    // must be resolved like `lock` does to match anything.
    let path_filter = match opts.path.as_deref() {
        Some(raw) => Some(resolve_lock_path(repo.cwd(), &root, raw)?),
        None => None,
    };

    let mut filter = ListLocksFilter::default();
    filter.path = path_filter;
    filter.id = opts.id.clone();
    filter.limit = opts.limit;
    filter.refspec = refspec.clone();
    let mut all_locks: Vec<Lock> = Vec::new();
    loop {
        let page = client.list_locks(&filter).map_err(LockCommandError::Api)?;
        all_locks.extend(page.locks);
        // Check the limit before the cursor, so a server that ignores the
        // limit and returns too many locks on the last page is still cut
        // off.
        if let Some(limit) = opts.limit
            && all_locks.len() >= limit as usize
        {
            all_locks.truncate(limit as usize);
            break;
        }
        match page.next_cursor {
            Some(c) if !c.is_empty() => filter.cursor = Some(c),
            _ => break,
        }
    }

    if opts.path.is_none() && opts.id.is_none() && opts.limit.is_none() {
        lock_cache::save_search(&saved, &all_locks);
    }
    print_locks(&all_locks, opts.json)
}

fn print_locks(locks: &[Lock], json: bool) -> Result<(), LockCommandError> {
    if json {
        println!("{}", serde_json::to_string(locks)?);
    } else {
        print_lock_table(locks, None);
    }
    Ok(())
}

fn print_verify(resp: &VerifyJsonOutput, json: bool) -> Result<(), LockCommandError> {
    if json {
        println!("{}", serde_json::to_string(resp)?);
    } else {
        let mut combined = Vec::with_capacity(resp.ours.len() + resp.theirs.len());
        combined.extend(resp.ours.iter().cloned());
        combined.extend(resp.theirs.iter().cloned());
        let owned: HashSet<String> = resp.ours.iter().map(|l| l.id.clone()).collect();
        print_lock_table(&combined, Some(&owned));
    }
    Ok(())
}

/// Fetch the pages of ours and theirs, up to `limit` locks in all.
///
/// `limit` is also sent as the page size.
fn verify_all(
    client: &LockClient,
    limit: Option<u32>,
    refspec: Option<String>,
) -> Result<VerifyPage, LockClientError> {
    let mut req = VerifyLocksRequest::default();
    req.limit = limit;
    req.r#ref = refspec.map(Ref::new);
    let mut combined = VerifyPage::default();
    // Like upstream, a limit counts both lists, each page's own locks
    // before the others'.
    let full = |c: &VerifyPage| limit.is_some_and(|l| c.ours.len() + c.theirs.len() >= l as usize);
    loop {
        let page = client.verify_locks(&req)?;
        for lock in page.ours {
            if full(&combined) {
                return Ok(combined);
            }
            combined.ours.push(lock);
        }
        for lock in page.theirs {
            if full(&combined) {
                return Ok(combined);
            }
            combined.theirs.push(lock);
        }
        if full(&combined) {
            return Ok(combined);
        }
        match page.next_cursor {
            Some(c) if !c.is_empty() => req.cursor = Some(c),
            _ => break,
        }
    }
    Ok(combined)
}

// --------------------------------------------------------------------------
// unlock
// --------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct UnlockJsonEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    unlocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl UnlockJsonEntry {
    /// A lock that was removed, named by its ID or its path.
    fn unlocked(id: Option<String>, path: Option<String>) -> Self {
        Self {
            id,
            path,
            unlocked: true,
            reason: None,
        }
    }

    /// A lock that couldn't be removed, and why.
    fn failed(id: Option<String>, path: Option<String>, reason: impl Into<String>) -> Self {
        Self {
            id,
            path,
            unlocked: false,
            reason: Some(reason.into()),
        }
    }
}

pub fn unlock(
    repo: &git_lfs_git::Repo,
    paths: &[OsString],
    opts: &UnlockOptions,
) -> Result<bool, LockCommandError> {
    if paths.is_empty() != opts.id.is_some() {
        return Err(LockCommandError::IdOrPaths);
    }

    let runtime = Arc::new(build_runtime().map_err(LockCommandError::Runtime)?);
    let client = build_lock_client(repo, opts.remote.as_deref(), runtime.clone())?;
    let root = crate::work_tree(repo)?;
    let refspec = resolve_refspec(repo, opts.refspec.as_deref(), opts.remote.as_deref())?;
    let lockable_readonly = crate::lockable::lockable_readonly_enabled(repo.config());
    // Only printed with `--json`. A failure also goes to stderr.
    let mut report: Vec<UnlockJsonEntry> = Vec::new();
    let attrs = git_lfs_git::AttrSet::from_workdir(repo, &root).ok();

    if let Some(id) = opts.id.clone() {
        match client.delete_lock(&id, refspec.as_deref(), opts.force) {
            Ok(lock) => {
                if !opts.json {
                    println!("Unlocked Lock {id}");
                }
                // The response has the lock's path, so the file can be
                // made read-only again, as for a path-based unlock.
                if lockable_readonly && let Some(attrs) = attrs.as_ref() {
                    let _ = lockable::enforce_readonly_if_lockable(&root, attrs, &lock.path);
                }
                lock_cache::remove_by_id(repo, &id);
                report.push(UnlockJsonEntry::unlocked(Some(id), None));
            }
            Err(e) => {
                let reason = lock_client_error_reason(&e);
                eprintln!("Unlocking {id} failed: {reason}");
                report.push(UnlockJsonEntry::failed(Some(id), None, reason));
            }
        }
    }
    // Ask Git once whether any of the paths has changes. Usually none
    // does, and then each needn't be asked about.
    let locals: Vec<PathBuf> = paths
        .iter()
        .filter_map(|raw| match resolve_lock_path_os(repo.cwd(), &root, raw) {
            Ok((_, local)) => Some(local),
            Err(_) if opts.force => Some(PathBuf::from(raw)),
            Err(_) => None,
        })
        .collect();
    let locals: Vec<&Path> = locals.iter().map(PathBuf::as_path).collect();
    let check_each = !matches!(
        git_lfs_git::index::any_has_changes(repo, &locals),
        Ok(false)
    );
    for raw in paths {
        let (path, local) = match resolve_lock_path_os(repo.cwd(), &root, raw) {
            Ok(p) => p,
            Err(e) if opts.force => {
                // With `--force`, upstream sends the path as given.
                eprintln!("git-lfs: warning: {e} (continuing because --force)");
                let name = raw.to_string_lossy().replace('\\', "/");
                let name = name.trim_start_matches("./").to_owned();
                (name, PathBuf::from(raw))
            }
            Err(e) => {
                // Upstream's wording.
                let reason = format!("Unable to determine path: {e}");
                eprintln!("{reason}");
                let shown = raw.to_string_lossy().into_owned();
                report.push(UnlockJsonEntry::failed(None, Some(shown), reason));
                continue;
            }
        };

        if check_each && has_uncommitted_changes(repo, &local) {
            if opts.force {
                eprintln!("warning: unlocking with uncommitted changes");
            } else {
                let reason = "Cannot unlock file with uncommitted changes";
                eprintln!("{reason}");
                report.push(UnlockJsonEntry::failed(None, Some(path), reason));
                continue;
            }
        }

        // Only the first page is read. A path has at most one lock.
        let mut lookup = ListLocksFilter::default();
        lookup.path = Some(path.clone());
        lookup.refspec = refspec.clone();
        let found = match client.list_locks(&lookup) {
            Ok(list) => list.locks.into_iter().find(|l| l.path == path),
            Err(e) => {
                let reason = lock_client_error_reason(&e);
                eprintln!("git-lfs: lookup failed for {path}: {reason}");
                report.push(UnlockJsonEntry::failed(None, Some(path), reason));
                continue;
            }
        };
        let Some(Lock { id, .. }) = found else {
            eprintln!("git-lfs: {path} is not locked");
            report.push(UnlockJsonEntry::failed(None, Some(path), "not locked"));
            continue;
        };
        match client.delete_lock(&id, refspec.as_deref(), opts.force) {
            Ok(_) => {
                if !opts.json {
                    print_with_path("Unlocked", &local, "");
                }
                if lockable_readonly && let Some(attrs) = attrs.as_ref() {
                    let _ = lockable::enforce_readonly_if_lockable(&root, attrs, &local);
                }
                lock_cache::remove_by_id(repo, &id);
                lock_cache::remove_by_path(repo, &path);
                // Upstream leaves out `id` for path-based unlocks.
                report.push(UnlockJsonEntry::unlocked(None, Some(path)));
            }
            Err(e) => {
                let reason = lock_client_error_reason(&e);
                eprintln!("Unlocking {path} failed: {reason}");
                report.push(UnlockJsonEntry::failed(None, Some(path), reason));
            }
        }
    }

    if opts.json {
        println!("{}", serde_json::to_string(&report)?);
    }
    Ok(report.iter().all(|entry| entry.unlocked))
}

// --------------------------------------------------------------------------
// helpers
// --------------------------------------------------------------------------

fn build_runtime() -> std::io::Result<Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

/// The ref to send with lock requests: the override, else the one that
/// pushing the current branch to `remote` updates.
///
/// `None`, on a detached HEAD without an override, sends no ref.
fn resolve_refspec(
    repo: &git_lfs_git::Repo,
    override_ref: Option<&str>,
    remote: Option<&str>,
) -> Result<Option<String>, git_lfs_git::Error> {
    if let Some(s) = override_ref {
        return Ok(Some(s.to_owned()));
    }
    git_lfs_git::refs::push_refspec(repo, remote)
}

/// The reason to print for an API error.
///
/// If the server sent an error body, it's just the server's message,
/// without the status prefix. `t-lock.sh` greps for lines like
/// `Locking a.dat failed: Expected ref ...`.
fn api_error_reason(e: &ApiError) -> String {
    match e {
        ApiError::Status { body: Some(b), .. } => b.message.clone(),
        _ => e.to_string(),
    }
}

/// The reason to print for a [`LockClientError`].
///
/// Like [`api_error_reason`], it's the server's message where there is one.
fn lock_client_error_reason(e: &LockClientError) -> String {
    match e {
        LockClientError::Api(inner) => api_error_reason(inner),
        LockClientError::Conflict { message, .. } => message.clone(),
        LockClientError::SshStatus { message, status } => {
            if message.is_empty() {
                format!("ssh status {status}")
            } else {
                message.clone()
            }
        }
        e @ (LockClientError::Ssh(_) | LockClientError::MissingLock { .. }) => e.to_string(),
    }
}

/// Why a path can't be locked.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LockPathError {
    #[error("path is outside the repository: {0}")]
    Outside(String),
    /// `t-lock.sh` greps for this message.
    #[error("cannot lock directory: {0}")]
    Directory(String),
}

/// Whether `git status --porcelain` prints anything for `path`.
///
/// That includes staged and unstaged changes and an untracked file, as in
/// upstream's `IsFileModified`. If `git status` fails, the file counts as
/// unchanged.
fn has_uncommitted_changes(repo: &git_lfs_git::Repo, path: &Path) -> bool {
    git_lfs_git::index::has_changes(repo, path)
}

/// Turn `file` into a path relative to the repository root, with `/`
/// separators, for the locking API.
///
/// Like upstream's `lockPath`, symlinks in a relative path aren't followed:
/// with `folder1/folder2` a symlink, `folder1/folder2/a.dat` is sent as
/// typed, which `t-lock.sh` checks. An absolute path has its symlinks
/// resolved, so it matches the repository root Git reports even when it
/// goes through a symlink like macOS's `/var`. Directories, the root, and
/// paths outside the repository are rejected.
fn resolve_lock_path(cwd: &Path, repo_root: &Path, file: &str) -> Result<String, LockPathError> {
    resolve_lock_path_os(cwd, repo_root, OsStr::new(file)).map(|(name, _)| name)
}

/// [`resolve_lock_path`] for a path that may not be UTF-8: the name for
/// the locking API, and the path relative to the root with its bytes.
///
/// The name is matched as text, with the bytes that aren't UTF-8
/// replaced, as upstream's JSON has them.
fn resolve_lock_path_os(
    cwd: &Path,
    repo_root: &Path,
    file: &OsStr,
) -> Result<(String, PathBuf), LockPathError> {
    let file_path = Path::new(file);
    let abs = if file_path.is_absolute() {
        canonicalize_lenient(file_path)
    } else {
        cwd.join(file_path)
    };
    let cleaned = git_lfs_git::path::clean(&abs);
    let root_cleaned = git_lfs_git::path::clean(repo_root);
    let shown = || file.to_string_lossy().into_owned();

    let rel = cleaned
        .strip_prefix(&root_cleaned)
        .map_err(|_| LockPathError::Outside(shown()))?;
    let s = rel.to_string_lossy().replace('\\', "/");
    // `t-lock.sh` greps for this message. The root is a directory too.
    if s.is_empty() || cleaned.is_dir() {
        return Err(LockPathError::Directory(shown()));
    }

    Ok((s, rel.to_path_buf()))
}

/// Print `verb`, a space, `path` with its bytes, and `after`, as upstream
/// prints the paths it locks and unlocks.
fn print_with_path(verb: &str, path: &Path, after: &str) {
    let mut line = format!("{verb} ").into_bytes();
    let bytes = path.as_os_str().as_encoded_bytes();
    line.extend(bytes.iter().map(|&b| if b == b'\\' { b'/' } else { b }));
    line.extend_from_slice(after.as_bytes());
    line.push(b'\n');
    crate::stdio::write_stdout_bytes(&line);
}

/// Resolve the symlinks in `path`. When it doesn't exist, as when unlocking
/// a deleted file, resolve its parent and keep the file name. Upstream
/// errors there instead.
fn canonicalize_lenient(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    let cleaned = git_lfs_git::path::clean(path);
    match (cleaned.parent(), cleaned.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .map(|p| p.join(name))
            .unwrap_or(cleaned.clone()),
        _ => cleaned,
    }
}

fn print_lock_table(locks: &[Lock], owned: Option<&HashSet<String>>) {
    let mut sorted: Vec<&Lock> = locks.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));

    let max_path = sorted.iter().map(|l| l.path.len()).max().unwrap_or(0);
    let max_owner = sorted
        .iter()
        .map(|l| l.owner.as_ref().map(|o| o.name.len()).unwrap_or(0))
        .max()
        .unwrap_or(0);

    for lock in sorted {
        let owner_name = lock.owner.as_ref().map(|o| o.name.as_str()).unwrap_or("");
        let path_pad = " ".repeat(max_path.saturating_sub(lock.path.len()));
        let owner_pad = " ".repeat(max_owner.saturating_sub(owner_name.len()));
        let kind = match owned {
            Some(set) if set.contains(&lock.id) => "O ",
            Some(_) => "  ",
            None => "",
        };
        println!(
            "{kind}{}{path_pad}\t{}{owner_pad}\tID:{}",
            lock.path, owner_name, lock.id,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn init_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(tmp.path())
            .status()
            .unwrap();
        assert!(status.success());
        tmp
    }

    #[test]
    fn resolve_lock_path_relative_under_root() {
        let tmp = init_repo();
        std::fs::write(tmp.path().join("a.bin"), b"x").unwrap();
        let path = resolve_lock_path(tmp.path(), tmp.path(), "a.bin").unwrap();
        assert_eq!(path, "a.bin");
    }

    #[test]
    fn resolve_lock_path_absolute() {
        let tmp = init_repo();
        std::fs::write(tmp.path().join("a.bin"), b"x").unwrap();
        // Git reports the root with its symlinks resolved.
        let root = tmp.path().canonicalize().unwrap();
        let abs = tmp.path().join("a.bin");
        let path = resolve_lock_path(&root, &root, abs.to_str().unwrap()).unwrap();
        assert_eq!(path, "a.bin");
    }

    #[test]
    fn resolve_lock_path_subdir_uses_forward_slashes() {
        let tmp = init_repo();
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        std::fs::write(tmp.path().join("data/blob.bin"), b"x").unwrap();
        let path = resolve_lock_path(tmp.path(), tmp.path(), "data/blob.bin").unwrap();
        assert_eq!(path, "data/blob.bin");
    }

    #[test]
    fn resolve_lock_path_rejects_directory() {
        let tmp = init_repo();
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        let err = resolve_lock_path(tmp.path(), tmp.path(), "data").unwrap_err();
        assert!(matches!(err, LockPathError::Directory(_)), "{err}");
    }

    #[test]
    fn resolve_lock_path_rejects_outside_repo() {
        let tmp_repo = init_repo();
        let tmp_other = TempDir::new().unwrap();
        std::fs::write(tmp_other.path().join("x.bin"), b"x").unwrap();
        let outside = tmp_other.path().join("x.bin");
        let err = resolve_lock_path(tmp_repo.path(), tmp_repo.path(), outside.to_str().unwrap())
            .unwrap_err();
        assert!(matches!(err, LockPathError::Outside(_)), "{err}");
    }

    #[test]
    fn resolve_lock_path_allows_nonexistent_leaf() {
        // Locking a file before creating it is allowed.
        let tmp = init_repo();
        let path = resolve_lock_path(tmp.path(), tmp.path(), "nope.bin").unwrap();
        assert_eq!(path, "nope.bin");
    }
}
