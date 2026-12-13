use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use git_lfs_api::{ApiError, ObjectError, RedirectError, TransportError};
use git_lfs_pointer::Oid;
use git_lfs_store::StoreError;
use time::OffsetDateTime;
use time::macros::format_description;

use crate::sshtransfer::connection::ConnectionError;

/// Why a per-object transfer failed.
///
/// Errors for which [`is_retryable`](Self::is_retryable) is true are retried
/// up to [`TransferConfig::max_attempts`](crate::TransferConfig::max_attempts)
/// times. Others fail the object at once.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransferError {
    /// The batch response carried an error for this object.
    #[error("server error for object: {} ({})", .0.message, .0.code)]
    ServerObject(ObjectError),

    /// The batch response gave a download no download action and no error.
    #[error("server returned no download action for object")]
    NoDownloadAction,

    /// An action URL answered with a non-success status.
    ///
    /// `url` has its query string removed, so signed URL parameters don't
    /// end up in messages. It shows the URL after any `insteadOf`
    /// rewriting. `retry_after` holds the response's `Retry-After` delay.
    #[error("{}", format_action_status(*.status, .url))]
    ActionStatus {
        status: u16,
        url: String,
        retry_after: Option<Duration>,
    },

    /// There's no HTTP client for the request's URL, as when a client
    /// certificate set for it can't be read.
    #[error(transparent)]
    HttpClient(Box<dyn std::error::Error + Send + Sync>),

    /// HTTP transport failure, such as a reset connection or a TLS error.
    #[error(transparent)]
    Http(#[from] TransportError),

    /// A download's body couldn't be read, or decompressed.
    #[error("can't read the response body")]
    ReadBody(#[source] std::io::Error),

    /// A download couldn't be written to disk.
    #[error("can't save the download")]
    SaveDownload(#[source] FileError),

    /// The partial download couldn't be locked, so the download couldn't
    /// start.
    #[error("can't save the download")]
    LockDownload(#[source] StoreError),

    /// The object to upload couldn't be read.
    #[error("can't read the object to upload")]
    ReadUpload(#[source] FileError),

    /// The pure SSH connection couldn't be set up, or broke.
    #[error(transparent)]
    Ssh(#[from] ConnectionError),

    /// A pure SSH command was answered with an error status.
    ///
    /// Retried as in upstream: a `get-object` always, and a `put-object`
    /// answered with 403 or 429.
    #[error("{message}")]
    SshStatus {
        command: SshCommand,
        status: u16,
        /// What to show, with the server's message.
        message: String,
    },

    /// The server's reply was missing something or couldn't be parsed,
    /// such as an upload without an upload action.
    #[error(transparent)]
    InvalidResponse(#[from] InvalidResponse),

    /// A request to an action URL failed in a way other than its status
    /// or its transport.
    #[error(transparent)]
    Request(Box<ApiError>),

    /// A task doing part of the transfer panicked or was cancelled.
    #[error("a transfer task failed")]
    Task(#[source] tokio::task::JoinError),

    /// The local store failed.
    #[error(transparent)]
    Store(#[from] StoreError),

    /// A download didn't hash to its OID. Nothing is stored.
    ///
    /// Displays with upstream's wording, which the shell tests match.
    #[error("expected OID {expected}, got {actual} after {written} bytes written")]
    Corrupt {
        expected: Oid,
        actual: Oid,
        /// Size of the downloaded content.
        written: u64,
    },

    /// The batch response left out an object that was requested.
    #[error("The server did not answer for this object.")]
    NotInResponse,

    /// The batch response named a hash algorithm other than `sha256`.
    #[error("unsupported hash algorithm: {0}")]
    UnsupportedHashAlgo(String),

    /// The HTTP batch request failed.
    ///
    /// Displays with upstream's `batch response:` prefix.
    #[error("batch response: {0}")]
    BatchResponse(#[source] Box<ApiError>),

    /// The batch request couldn't be built, such as for an invalid `href`
    /// from `git-lfs-authenticate`.
    #[error("batch request: {0}")]
    BatchRequest(#[source] Box<ApiError>),

    /// An action expires within 5 seconds, so it wasn't used.
    ///
    /// Retried with a fresh batch request, which gives new actions.
    /// Displays with upstream's wording, which the shell tests match, but
    /// in UTC.
    #[error("LFS: action \"{rel}\" expires at {}", format_rfc822(*.at))]
    ActionExpired { rel: String, at: SystemTime },

    /// An upload was redirected from HTTPS to HTTP.
    #[error("refusing insecure redirect: HTTPS to HTTP")]
    InsecureRedirect,

    /// The transfer was cancelled with a
    /// [`CancelHandle`](crate::CancelHandle).
    #[error("the transfer was cancelled")]
    Cancelled,

    /// The transfer stopped at `error`, such as a failed batch request,
    /// after the objects in `report` were done.
    ///
    /// Only returned when `report` isn't empty. Displays as `error`.
    #[error("{error}")]
    Partial {
        #[source]
        error: Box<TransferError>,
        report: Report,
    },

    /// A download or verify request was redirected from HTTPS to HTTP, or
    /// a request was redirected too many times.
    #[error(transparent)]
    Redirect(#[from] RedirectError),

    /// Every verify attempt failed. Holds the last attempt's error.
    ///
    /// Not retried, since verify has its own budget,
    /// [`TransferConfig::max_verifies`](crate::TransferConfig::max_verifies).
    #[error(transparent)]
    VerifyExhausted(Box<TransferError>),

    /// A custom transfer adapter failed, or couldn't be talked to.
    ///
    /// Not retried, as in upstream.
    #[error(transparent)]
    Custom(#[from] crate::custom::CustomError),

    /// `lfs.transfer.httpDownloadEncoding` has a value other than `gzip`
    /// or `zstd`. Displays with upstream's wording.
    #[error(
        "unsupported lfs.transfer.httpDownloadEncoding value {0:?}: must be \"gzip\" or \"zstd\""
    )]
    UnsupportedEncoding(String),
}

/// Format an action status error with upstream's `lfshttp.defaultError`
/// wording, which the upstream tests match.
///
/// Statuses upstream treats as fatal (5xx except 501, 507, and 509) get the
/// `Fatal error:` prefix. The rest get `LFS:`.
fn format_action_status(status: u16, url: &str) -> String {
    let (fatal, prefix) = match status {
        400 => (false, "Client error:"),
        401 | 403 => (false, "Authorization error:"),
        404 => (false, "Repository or object not found:"),
        422 => (false, "Unprocessable entity:"),
        429 => (false, "Rate limit exceeded:"),
        500 => (true, "Server error:"),
        501 => (false, "Not Implemented:"),
        503 => (true, "LFS is temporarily unavailable:"),
        507 => (false, "Insufficient server storage:"),
        509 => (false, "Bandwidth limit exceeded:"),
        _ if status < 500 => return format!("LFS: Client error {url} from HTTP {status}"),
        _ => return format!("Fatal error: Server error {url} from HTTP {status}"),
    };
    if fatal {
        format!("Fatal error: {prefix} {url}")
    } else {
        format!("LFS: {prefix} {url}")
    }
}

/// What a server's reply was missing, or had wrong.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidResponse {
    /// An upload has no upload action.
    #[error("No upload action for object: {oid}")]
    NoUploadAction { oid: Oid },
    /// A tus.io server didn't say how much it has. Upstream's wording.
    #[error(
        "missing Upload-Offset header from tus.io HEAD response at {href:?}, contact server admin"
    )]
    NoUploadOffset { href: String },
    /// A tus.io server's offset isn't a number. Upstream's wording.
    #[error(
        "invalid Upload-Offset value {value:?} in response from tus.io HEAD at {href:?}, contact server admin"
    )]
    InvalidUploadOffset { value: String, href: String },
    /// A line of a pure SSH batch reply isn't `<oid> <size> <action>`.
    #[error("malformed batch line: {0:?}")]
    BatchLine(String),
    /// A pure SSH `get-object` sent another size than it announced.
    #[error("get-object {oid}: expected {expected} bytes, got {got}")]
    SizeMismatch { oid: Oid, expected: u64, got: u64 },
}

impl From<reqwest::Error> for TransferError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e.into())
    }
}

/// A filesystem operation that failed: what it was, on which path, and
/// the [`io::Error`] as its source.
#[derive(Debug, thiserror::Error)]
#[error("{}", self.describe())]
pub struct FileError {
    action: FileAction,
    path: PathBuf,
    #[source]
    source: io::Error,
}

/// The kind of filesystem operation in a [`FileError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileAction {
    /// Opening a file.
    Open,
    /// Reading a file.
    Read,
    /// Writing to a file.
    Write,
    /// Creating a temporary file in a directory.
    CreateTemp,
}

impl FileError {
    /// An error for `action` on `path`.
    pub fn new(action: FileAction, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self {
            action,
            path: path.into(),
            source,
        }
    }

    /// What was being done.
    pub fn action(&self) -> FileAction {
        self.action
    }

    /// The path it was done to.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// The operating system's error.
    pub fn io_error(&self) -> &io::Error {
        &self.source
    }

    fn describe(&self) -> String {
        let path = self.path.display();
        match self.action {
            FileAction::Open => format!("opening file at {path}"),
            FileAction::Read => format!("reading file at {path}"),
            FileAction::Write => format!("writing to {path}"),
            FileAction::CreateTemp => format!("creating a temporary file in {path}"),
        }
    }
}

/// Format `time` in UTC like Go's `time.RFC822`, such as
/// `02 Jan 06 15:04 UTC`.
fn format_rfc822(time: SystemTime) -> String {
    let format =
        format_description!("[day] [month repr:short] [year repr:last_two] [hour]:[minute] UTC");
    let secs = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs)
        .ok()
        .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs).ok())
        .and_then(|time| time.format(format).ok())
        .unwrap_or_default()
}

impl TransferError {
    /// `error`, as [`Partial`](Self::Partial) with `report` if any object
    /// was done before it.
    pub(crate) fn partial(error: TransferError, report: Report) -> Self {
        if report.succeeded.is_empty() && report.failed.is_empty() && report.unknown.is_empty() {
            error
        } else {
            TransferError::Partial {
                error: Box::new(error),
                report,
            }
        }
    }

    /// Whether the failed attempt is worth repeating.
    ///
    /// True for transport errors, action statuses 408, 429, and 5xx, and
    /// batch errors the [`ApiError`] calls retryable. An I/O error is
    /// retried unless its kind says the next attempt would fail the same
    /// way, such as a missing file, a full disk, or no permission.
    pub fn is_retryable(&self) -> bool {
        match self {
            TransferError::Http(e) => {
                // reqwest::Error doesn't say enough to be precise, so treat
                // everything but decode and builder errors as transient.
                !e.reqwest().is_decode() && !e.reqwest().is_builder()
            }
            TransferError::ReadBody(_) => true,
            TransferError::SaveDownload(e) | TransferError::ReadUpload(e) => {
                !is_permanent(e.io_error().kind())
            }
            TransferError::ActionStatus { status, .. } => {
                matches!(status, 408 | 429 | 500..=599)
            }
            TransferError::Ssh(ConnectionError::Io(e)) => !is_permanent(e.kind()),
            TransferError::Ssh(_) => false,
            TransferError::SshStatus {
                command, status, ..
            } => match command {
                SshCommand::GetObject => true,
                SshCommand::PutObject => matches!(status, 403 | 429),
                SshCommand::Batch | SshCommand::VerifyObject => false,
            },
            TransferError::Request(e) => e.is_retryable(),
            TransferError::ActionExpired { .. } => true,
            TransferError::ServerObject(_)
            | TransferError::NoDownloadAction
            | TransferError::Store(_)
            | TransferError::LockDownload(_)
            | TransferError::Corrupt { .. }
            | TransferError::NotInResponse
            | TransferError::UnsupportedHashAlgo(_)
            | TransferError::InsecureRedirect
            | TransferError::Redirect(_)
            | TransferError::VerifyExhausted(_)
            | TransferError::Custom(_)
            | TransferError::UnsupportedEncoding(_)
            | TransferError::HttpClient(_)
            | TransferError::InvalidResponse(_)
            | TransferError::Task(_)
            | TransferError::Cancelled
            | TransferError::BatchRequest(_) => false,
            TransferError::BatchResponse(e) => e.is_retryable(),
            TransferError::Partial { error, .. } => error.is_retryable(),
        }
    }

    /// The delay from an action response's `Retry-After` header.
    ///
    /// When set, the retry loop waits this long instead of backing off.
    /// Always `None` for [`BatchResponse`](Self::BatchResponse), whose
    /// delay is read from the [`ApiError`] directly.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            TransferError::ActionStatus { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// A command of the pure SSH protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SshCommand {
    Batch,
    GetObject,
    PutObject,
    VerifyObject,
}

/// Whether an I/O error of this kind would happen again on a retry.
fn is_permanent(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        kind,
        NotFound
            | PermissionDenied
            | AlreadyExists
            | NotADirectory
            | IsADirectory
            | DirectoryNotEmpty
            | ReadOnlyFilesystem
            | StorageFull
            | QuotaExceeded
            | FileTooLarge
            | InvalidInput
            | InvalidFilename
            | Unsupported
    )
}

/// Outcome of a download or upload, by OID.
///
/// `succeeded` and `failed` together cover every object requested.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Report {
    /// OIDs of objects that completed successfully.
    pub succeeded: Vec<Oid>,
    /// OIDs of objects that failed, with the reason.
    pub failed: Vec<(Oid, TransferError)>,
    /// OIDs the server answered for that weren't requested, as it sent
    /// them.
    ///
    /// They needn't be valid. Nothing is transferred for them, so a server
    /// can't have an object uploaded that it didn't ask for in this batch.
    pub unknown: Vec<String>,
}

impl Report {
    /// Add the objects of `other`.
    pub fn extend(&mut self, other: Report) {
        self.succeeded.extend(other.succeeded);
        self.failed.extend(other.failed);
        self.unknown.extend(other.unknown);
    }

    /// Whether no object failed and the server sent no unknown OID.
    pub fn is_complete_success(&self) -> bool {
        self.failed.is_empty() && self.unknown.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Storage statuses use upstream's `defaultError` wording, with
    /// `Fatal error:` for the 5xx statuses upstream treats as fatal.
    #[test]
    fn storage_status_messages() {
        let url = "https://s/o";
        for (status, message) in [
            (400, "LFS: Client error: https://s/o"),
            (418, "LFS: Client error https://s/o from HTTP 418"),
            (500, "Fatal error: Server error: https://s/o"),
            (501, "LFS: Not Implemented: https://s/o"),
            (502, "Fatal error: Server error https://s/o from HTTP 502"),
            (507, "LFS: Insufficient server storage: https://s/o"),
            (509, "LFS: Bandwidth limit exceeded: https://s/o"),
        ] {
            assert_eq!(format_action_status(status, url), message, "{status}");
        }
    }

    #[test]
    fn ssh_statuses_are_retried_as_upstream() {
        let status = |command, status| TransferError::SshStatus {
            command,
            status,
            message: String::new(),
        };
        assert!(status(SshCommand::GetObject, 404).is_retryable());
        assert!(status(SshCommand::PutObject, 403).is_retryable());
        assert!(status(SshCommand::PutObject, 429).is_retryable());
        assert!(!status(SshCommand::PutObject, 500).is_retryable());
        assert!(!status(SshCommand::VerifyObject, 500).is_retryable());
        assert!(!status(SshCommand::Batch, 500).is_retryable());
    }

    #[test]
    fn errors_that_would_happen_again_are_not_retried() {
        for err in [
            TransferError::Ssh(ConnectionError::PoolFull),
            TransferError::InvalidResponse(InvalidResponse::NoUploadAction { oid: Oid::EMPTY }),
        ] {
            assert!(!err.is_retryable(), "{err:?}");
        }
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(TransferError::Ssh(ConnectionError::Io(reset)).is_retryable());
    }

    #[test]
    fn file_errors_are_retried_unless_permanent() {
        use std::io::ErrorKind;
        let io = |kind: ErrorKind| {
            let file = FileError::new(FileAction::Write, "/tmp/x", std::io::Error::from(kind));
            TransferError::SaveDownload(file)
        };
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::PermissionDenied,
            ErrorKind::StorageFull,
            ErrorKind::ReadOnlyFilesystem,
        ] {
            assert!(!io(kind).is_retryable(), "{kind:?}");
        }
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::BrokenPipe,
            ErrorKind::TimedOut,
            ErrorKind::UnexpectedEof,
            ErrorKind::Other,
        ] {
            assert!(io(kind).is_retryable(), "{kind:?}");
        }
    }

    #[test]
    fn rfc822_formats_utc() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_523_460);
        assert_eq!(format_rfc822(at), "24 Nov 26 12:31 UTC");
        assert_eq!(format_rfc822(SystemTime::UNIX_EPOCH), "01 Jan 70 00:00 UTC");
    }
}
