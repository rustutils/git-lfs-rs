//! `git lfs standalone-file`: the built-in `lfs-standalone-file` transfer
//! adapter, for remotes with a `file://` URL or a local path.
//!
//! It speaks the custom transfer protocol (`docs/custom-transfers.md`) on
//! stdin and stdout, and copies objects between this repository's store
//! and the store of the repository the remote points at. Objects are
//! hard-linked where possible. Messages follow upstream's
//! `lfshttp/standalone`.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use git_lfs_git::endpoint::Operation;
use git_lfs_pointer::Oid;
use git_lfs_store::Store;

use crate::error::{FileAction, FileError};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct Input {
    #[serde(default)]
    event: String,
    #[serde(default)]
    operation: String,
    #[serde(default)]
    remote: String,
    #[serde(default)]
    oid: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    path: Option<PathBuf>,
}

#[derive(Serialize)]
struct ErrorMessage {
    message: String,
}

#[derive(Serialize)]
struct Complete<'a> {
    event: &'static str,
    oid: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorMessage>,
}

/// Serve requests from stdin until `terminate` or the end of input.
pub fn run(repo: &git_lfs_git::Repo) -> Result<(), AgentError> {
    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut handler: Option<Handler> = None;
    let mut result = Ok(());
    for line in stdin.lines() {
        let line = line.map_err(AgentError::Read)?;
        let msg: Input = serde_json::from_str(&line).map_err(AgentError::Decode)?;
        let h = match &mut handler {
            Some(h) => h,
            None => match Handler::new(repo, &msg) {
                Ok(h) => handler.insert(h),
                Err(e) => {
                    let e = AgentError::Handler(e);
                    let reply = serde_json::json!({ "error": { "message": one_line(&e) } });
                    writeln!(stdout, "{reply}")?;
                    stdout.flush()?;
                    return Err(e);
                }
            },
        };
        match msg.event.as_str() {
            "init" => writeln!(stdout, "{{}}")?,
            "upload" => {
                let outcome = h.upload(&msg.oid, msg.size, msg.path.as_deref());
                respond(&mut stdout, &msg.oid, outcome)?;
            }
            "download" => {
                let outcome = h.download(&msg.oid, msg.size);
                respond(&mut stdout, &msg.oid, outcome)?;
            }
            "terminate" => break,
            other => {
                result = Err(AgentError::UnknownEvent(other.to_owned()));
                break;
            }
        }
        stdout.flush()?;
    }
    result
}

/// Write the `complete` message for a transfer's outcome.
fn respond(
    out: &mut impl Write,
    oid: &str,
    outcome: Result<Option<PathBuf>, ObjectError>,
) -> io::Result<()> {
    let (path, error) = match outcome {
        Ok(path) => (path, None),
        Err(e) => (
            None,
            Some(ErrorMessage {
                message: one_line(&e),
            }),
        ),
    };
    let line = serde_json::to_string(&Complete {
        event: "complete",
        oid,
        path,
        error,
    })
    .map_err(io::Error::other)?;
    writeln!(out, "{line}")
}

/// `e` and its causes on one line, joined by `: `, for a message to Git.
fn one_line(e: &(dyn std::error::Error + 'static)) -> String {
    let mut line = e.to_string();
    let mut layer = e.source();
    while let Some(cause) = layer {
        let message = cause.to_string();
        if !line.contains(&message) {
            line.push_str(": ");
            line.push_str(&message);
        }
        layer = cause.source();
    }
    line
}

/// Why the agent stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AgentError {
    #[error("error reading input: {0}")]
    Read(#[source] io::Error),
    #[error("error decoding JSON: {0}")]
    Decode(#[source] serde_json::Error),
    /// The first message couldn't be served. Upstream's wording, which
    /// the shell tests grep for.
    #[error("error creating handler: {0}")]
    Handler(#[source] HandlerError),
    #[error("unknown event {0:?}")]
    UnknownEvent(String),
    /// Writing a reply to Git failed.
    #[error("can't reply to Git")]
    Write(#[from] io::Error),
}

/// Why the agent couldn't find the remote repository.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HandlerError {
    #[error("no valid file:// URLs found")]
    NoFileUrl,
    #[error("invalid file URL {0}")]
    InvalidUrl(url::Url),
    #[error("failed to call `git rev-parse --git-dir`")]
    GitDir(#[source] git_lfs_git::BackendError),
    #[error("can't find the local LFS directory")]
    LfsDir(#[source] git_lfs_git::Error),
    #[error("can't create a directory for downloads")]
    Tmp(#[source] crate::error::FileError),
}

/// Why an object couldn't be transferred.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ObjectError {
    #[error("invalid object ID {oid:?}")]
    InvalidOid {
        oid: String,
        #[source]
        source: git_lfs_pointer::OidParseError,
    },
    #[error("no path given for upload")]
    NoPath,
    #[error("remote missing object {0}")]
    Missing(String),
    #[error("can't copy the object")]
    Copy(#[source] io::Error),
}

/// The two stores, and a directory for downloads in flight.
struct Handler {
    remote: Store,
    remote_path: PathBuf,
    /// Removed when the handler is dropped.
    tmp: tempfile::TempDir,
}

impl Handler {
    fn new(repo: &git_lfs_git::Repo, msg: &Input) -> Result<Self, HandlerError> {
        let url = file_url(repo, &msg.remote, &msg.operation).ok_or(HandlerError::NoFileUrl)?;
        let remote_path = url
            .to_file_path()
            .map_err(|()| HandlerError::InvalidUrl(url.clone()))?;
        let git_dir = git_dir_at(repo, &remote_path)?;
        log::trace!(
            "using {:?} as remote git directory",
            git_dir.display().to_string()
        );
        let tmp_root = repo
            .lfs_dir()
            .map(|d| d.join("tmp"))
            .map_err(HandlerError::LfsDir)?;
        let create_dir = |e| HandlerError::Tmp(FileError::new(FileAction::CreateDir, &tmp_root, e));
        std::fs::create_dir_all(&tmp_root).map_err(create_dir)?;
        let tmp = tempfile::Builder::new()
            .prefix("lfs-standalone-file-")
            .tempdir_in(&tmp_root)
            .map_err(create_dir)?;
        Ok(Self {
            remote: Store::new(git_dir.join("lfs")),
            remote_path,
            tmp,
        })
    }

    /// Put the object at `path` in the remote store, unless it's there.
    fn upload(
        &self,
        oid: &str,
        size: u64,
        path: Option<&Path>,
    ) -> Result<Option<PathBuf>, ObjectError> {
        let oid = parse_oid(oid)?;
        if self.remote.contains_with_size(oid, size) {
            return Ok(None);
        }
        let src = path.ok_or(ObjectError::NoPath)?;
        link_or_copy(src, &self.remote.object_path(oid)).map_err(ObjectError::Copy)?;
        Ok(None)
    }

    /// Copy the object from the remote store to a temporary file, and
    /// return its path.
    fn download(&self, oid: &str, size: u64) -> Result<Option<PathBuf>, ObjectError> {
        let parsed = parse_oid(oid)?;
        if !self.remote.contains_with_size(parsed, size) {
            log::trace!(
                "missing object in {:?} ({oid})",
                self.remote_path.display().to_string()
            );
            return Err(ObjectError::Missing(oid.to_owned()));
        }
        let dest = self.tmp.path().join(format!("download-{oid}"));
        link_or_copy(&self.remote.object_path(parsed), &dest).map_err(ObjectError::Copy)?;
        Ok(Some(dest))
    }
}

fn parse_oid(oid: &str) -> Result<Oid, ObjectError> {
    Oid::from_hex(oid).map_err(|source| ObjectError::InvalidOid {
        oid: oid.to_owned(),
        source,
    })
}

/// The `file://` URL for `remote`, which is a URL or the name of a remote
/// whose endpoint for `operation` is one.
fn file_url(repo: &git_lfs_git::Repo, remote: &str, operation: &str) -> Option<url::Url> {
    if remote.starts_with("file://")
        && let Ok(url) = url::Url::parse(remote)
    {
        return Some(url);
    }
    let operation = if operation == "upload" {
        Operation::Upload
    } else {
        Operation::Download
    };
    let info = git_lfs_git::endpoint::resolve_endpoint_for(repo, Some(remote), operation).ok()?;
    if !info.url.starts_with("file://") {
        return None;
    }
    url::Url::parse(&info.url).ok()
}

/// The git directory of the repository at `path`, which may be a working
/// tree, its `.git` directory, or a bare repository.
///
/// `GIT_*` variables are cleared, so they can't point Git at `repo`.
fn git_dir_at(repo: &git_lfs_git::Repo, path: &Path) -> Result<PathBuf, HandlerError> {
    let path = if path.file_name().is_some_and(|n| n == ".git") {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    git_lfs_git::repo::git_dir_at(repo, path).map_err(HandlerError::GitDir)
}

/// Hard-link `src` to `dest`, or copy it if that fails, creating the
/// parent directories.
///
/// A copy is written next to `dest` and renamed into place, so a reader
/// never sees part of it.
fn link_or_copy(src: &Path, dest: &Path) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::hard_link(src, dest).is_ok() {
        return Ok(());
    }
    let dir = dest.parent().unwrap_or(Path::new("."));
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::fs::copy(src, tmp.path())?;
    tmp.persist(dest).map_err(|e| e.error)?;
    Ok(())
}
