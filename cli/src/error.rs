//! How a failed command reports its error.
//!
//! Every error is printed in the same shape: the error's own message as the
//! headline, then one line per layer of its [`source`](Error::source)
//! chain, then a hint if one applies.
//!
//! ```text
//! can't clean b.bin
//!   -> can't store the object
//!   -> creating directory /repo/.git/lfs/objects/73/cb
//!   -> Permission denied (os error 13)
//!
//! hint: check that you can create that directory, and who owns it
//! ```
//!
//! For this to read well, each layer says one thing. The outer layers say
//! what failed, a [`FileError`] or its library counterpart says what was
//! being done to which path, and the operating system's error says why.
//! An error's message leaves out the error it wraps, which is its
//! `#[source]`. [`ResultExt::with_context`] adds a layer where only the
//! command knows what it was doing. Hints come from [`Hint`], which the CLI
//! implements for the library crates' errors as well as its own.

use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::fsck::FsckError;

/// What the user can do about an error.
pub trait Hint {
    /// A hint for this error, if there's something to suggest.
    fn hint(&self) -> Option<Cow<'static, str>> {
        None
    }
}

/// The report for `err`: its message, the trace and a hint.
///
/// A layer whose message the layer above already includes isn't repeated.
/// Errors that put their source in their own message do that, as do
/// `#[error(transparent)]` wrappers.
pub fn render(err: &(dyn Error + 'static)) -> String {
    let mut out = trace(err);
    if let Some(hint) = hint(err) {
        out.push_str("\nhint: ");
        out.push_str(&hint);
        out.push('\n');
    }
    out
}

/// [`render`] without the hint, for one of several errors that would each
/// get the same one, such as an object that failed to transfer.
pub fn trace(err: &(dyn Error + 'static)) -> String {
    let mut out = err.to_string();
    out.push('\n');
    let mut above = err.to_string();
    let mut layer = err.source();
    while let Some(e) = layer {
        let message = e.to_string();
        if !above.contains(&message) {
            out.push_str("  -> ");
            out.push_str(&message);
            out.push('\n');
        }
        above = message;
        layer = e.source();
    }
    out
}

/// The first hint in `err`'s chain, from the outside in, since the layers
/// nearer the command know more about what the user asked for.
///
/// Rust can't ask a `dyn Error` whether it implements [`Hint`], so each
/// type with hints is listed here. An `#[error(transparent)]` variant
/// hides the error it wraps from the chain, so a type with one passes the
/// wrapped error's hint on.
fn hint(err: &(dyn Error + 'static)) -> Option<Cow<'static, str>> {
    fn of<T: Hint + Error + 'static>(e: &(dyn Error + 'static)) -> Option<Cow<'static, str>> {
        e.downcast_ref::<T>().and_then(Hint::hint)
    }
    let mut layer = Some(err);
    while let Some(e) = layer {
        let found = of::<FsckError>(e)
            .or_else(|| of::<FileError>(e))
            .or_else(|| of::<git_lfs_store::FileError>(e))
            .or_else(|| of::<git_lfs_filter::FileError>(e))
            .or_else(|| of::<git_lfs_git::Error>(e))
            .or_else(|| of::<git_lfs_git::BackendError>(e))
            .or_else(|| of::<git_lfs_git::GixError>(e))
            .or_else(|| of::<crate::clone::CloneError>(e))
            .or_else(|| of::<git_lfs_git::FileError>(e))
            .or_else(|| of::<git_lfs_creds::HelperError>(e))
            .or_else(|| of::<crate::http_client::ClientError>(e))
            .or_else(|| of::<git_lfs_api::ApiError>(e))
            .or_else(|| of::<Box<git_lfs_api::ApiError>>(e));
        if found.is_some() {
            return found;
        }
        layer = e.source();
    }
    None
}

/// Whether an error is a fault, not something the user can fix, such as a
/// server error. A command that fails with one writes a crash log.
pub trait Unexpected {
    /// Whether this error is unexpected.
    fn unexpected(&self) -> bool {
        false
    }
}

/// Whether any layer of `err` is [`Unexpected`].
///
/// As with [`Hint`], each type is listed here, and a type with an
/// `#[error(transparent)]` variant asks the error it wraps.
pub fn unexpected(err: &(dyn Error + 'static)) -> bool {
    fn of<T: Unexpected + Error + 'static>(e: &(dyn Error + 'static)) -> bool {
        e.downcast_ref::<T>().is_some_and(Unexpected::unexpected)
    }
    let mut layer = Some(err);
    while let Some(e) = layer {
        if of::<FileError>(e)
            || of::<git_lfs_store::FileError>(e)
            || of::<git_lfs_filter::FileError>(e)
            || of::<git_lfs_git::Error>(e)
            || of::<git_lfs_git::BackendError>(e)
            || of::<git_lfs_git::GixError>(e)
            || of::<git_lfs_git::FileError>(e)
            || of::<git_lfs_api::ApiError>(e)
            || of::<Box<git_lfs_api::ApiError>>(e)
        {
            return true;
        }
        layer = e.source();
    }
    false
}

/// Whether a filesystem error is one the code doesn't expect, such as an
/// I/O error from the disk. A missing file, a lack of permission or a full
/// disk are the user's to fix.
fn io_unexpected(e: &io::Error) -> bool {
    io_kind_unexpected(e.kind())
}

/// [`io_unexpected`], for an error of which only the kind is known.
fn io_kind_unexpected(kind: io::ErrorKind) -> bool {
    use io::ErrorKind::*;
    !matches!(
        kind,
        NotFound
            | PermissionDenied
            | AlreadyExists
            | StorageFull
            | QuotaExceeded
            | FileTooLarge
            | ReadOnlyFilesystem
            | IsADirectory
            | NotADirectory
            | DirectoryNotEmpty
            | InvalidFilename
            | ResourceBusy
            | ExecutableFileBusy
            | Interrupted
    )
}

impl Unexpected for FileError {
    fn unexpected(&self) -> bool {
        io_unexpected(&self.source)
    }
}

impl Unexpected for git_lfs_store::FileError {
    fn unexpected(&self) -> bool {
        io_unexpected(self.io_error())
    }
}

impl Unexpected for git_lfs_filter::FileError {
    fn unexpected(&self) -> bool {
        io_unexpected(self.io_error())
    }
}

impl Unexpected for git_lfs_git::FileError {
    fn unexpected(&self) -> bool {
        io_unexpected(self.io_error())
    }
}

/// Talking to Git failing, or Git being killed. Git exiting with an error
/// is usually about the repository or the arguments.
impl Unexpected for git_lfs_git::Error {
    fn unexpected(&self) -> bool {
        self.backend_error().is_some_and(Unexpected::unexpected)
    }
}

impl Unexpected for git_lfs_git::BackendError {
    fn unexpected(&self) -> bool {
        match self {
            Self::Git(e) => e.unexpected(),
            Self::Gix(e) => e.unexpected(),
            _ => false,
        }
    }
}

impl Unexpected for git_lfs_git::CommandError {
    fn unexpected(&self) -> bool {
        matches!(
            self.failure(),
            git_lfs_git::CommandFailure::Io(_)
                | git_lfs_git::CommandFailure::Exited { code: None, .. }
        )
    }
}

/// gix failing in a way it can't say, or an I/O error from the disk. A
/// repository it doesn't support or that's corrupt is the user's to fix.
impl Unexpected for git_lfs_git::GixError {
    fn unexpected(&self) -> bool {
        match self {
            Self::Io { kind, .. } => io_kind_unexpected(*kind),
            Self::Other { .. } => true,
            _ => false,
        }
    }
}

/// A server error, as for upstream: a 5xx other than 501, 507 and 509,
/// which mean that something isn't supported or a quota is full. Also a
/// request or response that can't be encoded or parsed, and a task that
/// failed.
impl Unexpected for git_lfs_api::ApiError {
    fn unexpected(&self) -> bool {
        match self {
            Self::Status { status, .. } => *status >= 500 && !matches!(status, 501 | 507 | 509),
            Self::Encode { .. } | Self::ResponseParse { .. } | Self::Task { .. } => true,
            _ => false,
        }
    }
}

impl Unexpected for Box<git_lfs_api::ApiError> {
    fn unexpected(&self) -> bool {
        (**self).unexpected()
    }
}

/// A layer saying what the command was doing when `source` failed.
#[derive(Debug)]
pub struct Context {
    message: Cow<'static, str>,
    source: Box<dyn Error + Send + Sync + 'static>,
}

impl fmt::Display for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for Context {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.source)
    }
}

/// Adds a [`Context`] layer to a failed result.
pub trait ResultExt<T> {
    /// Wrap the error with the message `f` returns, built only on failure.
    fn with_context<M: Into<Cow<'static, str>>>(self, f: impl FnOnce() -> M) -> Result<T, Context>;
}

impl<T, E: Error + Send + Sync + 'static> ResultExt<T> for Result<T, E> {
    fn with_context<M: Into<Cow<'static, str>>>(self, f: impl FnOnce() -> M) -> Result<T, Context> {
        self.map_err(|e| Context {
            message: f().into(),
            source: Box::new(e),
        })
    }
}

/// A filesystem operation in the CLI that failed: what it was, on which
/// path, and the [`io::Error`] as its source.
///
/// The library crates each have their own, such as
/// [`git_lfs_store::FileError`].
#[derive(Debug, thiserror::Error)]
#[error("{}", self.describe())]
pub struct FileError {
    action: FileAction,
    path: PathBuf,
    #[source]
    source: io::Error,
}

/// The kind of filesystem operation in a [`FileError`].
#[derive(Debug)]
pub enum FileAction {
    /// Reading a file.
    Read,
    /// Creating a file.
    Create,
    /// Writing a file.
    Write,
    /// Removing a file.
    Remove,
    /// Creating a directory and its parents.
    CreateDir,
    /// Moving a file to `to`.
    Rename { to: PathBuf },
    /// Creating a temporary file or directory in a directory.
    CreateTemp,
    /// Setting a file's permissions.
    SetPermissions,
    /// Making a directory the current one.
    Enter,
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

    /// A function that turns an [`io::Error`] into the error for `action`
    /// on `path`, for `map_err`.
    pub fn at(action: FileAction, path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        |source| Self::new(action, path, source)
    }

    /// What was being done.
    pub fn action(&self) -> &FileAction {
        &self.action
    }

    /// The operating system's error.
    pub fn io_error(&self) -> &io::Error {
        &self.source
    }

    fn describe(&self) -> String {
        let path = self.path.display();
        match &self.action {
            FileAction::Read => format!("reading file at {path}"),
            FileAction::Create => format!("creating file at {path}"),
            FileAction::Write => format!("writing to {path}"),
            FileAction::Remove => format!("removing {path}"),
            FileAction::CreateDir => format!("creating directory {path}"),
            FileAction::Rename { to } => format!("moving {path} to {}", to.display()),
            FileAction::CreateTemp => format!("creating a temporary file in {path}"),
            FileAction::SetPermissions => format!("setting the permissions of {path}"),
            FileAction::Enter => format!("entering directory {path}"),
        }
    }
}

/// A hint for a filesystem error, for the kinds the user can fix.
///
/// `what` is the access that failed, such as "read that file", for the
/// path the trace shows.
fn io_hint(e: &io::Error, what: &'static str) -> Option<Cow<'static, str>> {
    io_kind_hint(e.kind(), what)
}

/// [`io_hint`], for an error of which only the kind is known.
fn io_kind_hint(kind: io::ErrorKind, what: &'static str) -> Option<Cow<'static, str>> {
    match kind {
        io::ErrorKind::PermissionDenied => {
            Some(format!("check that you can {what}, and who owns it").into())
        }
        io::ErrorKind::StorageFull => {
            Some("free some disk space, or move the object store elsewhere with lfs.storage".into())
        }
        io::ErrorKind::ReadOnlyFilesystem => Some(
            "the file system is read-only. Move the object store elsewhere with lfs.storage".into(),
        ),
        _ => None,
    }
}

impl Hint for FileError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        let what = match self.action {
            FileAction::Read => "read that file",
            FileAction::Create | FileAction::Write | FileAction::Remove => {
                "write to that file's directory"
            }
            FileAction::CreateDir => "create that directory",
            FileAction::CreateTemp => "write to that directory",
            FileAction::SetPermissions => "change that file",
            FileAction::Enter => "enter that directory",
            FileAction::Rename { .. } => "write to both directories",
        };
        io_hint(&self.source, what)
    }
}

impl Hint for git_lfs_store::FileError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        use git_lfs_store::FileAction;
        let what = match self.action() {
            FileAction::Open => "read that file",
            FileAction::CreateDir => "create that directory",
            FileAction::ReadDir => "read that directory",
            FileAction::Rename { .. } => "write to both directories",
            _ => "write to that file's directory",
        };
        io_hint(self.io_error(), what)
    }
}

impl Hint for git_lfs_filter::FileError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        use git_lfs_filter::FileAction;
        let what = match self.action() {
            FileAction::Open | FileAction::Read => "read that file",
            FileAction::CreateDir => "create that directory",
            _ => "write to that file's directory",
        };
        io_hint(self.io_error(), what)
    }
}

impl Hint for git_lfs_git::Error {
    fn hint(&self) -> Option<Cow<'static, str>> {
        self.backend_error()?.hint()
    }
}

impl Hint for git_lfs_git::BackendError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::Git(e) => e.hint(),
            Self::Gix(e) => e.hint(),
            _ => None,
        }
    }
}

impl Hint for crate::clone::CloneError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::Git(e) => e.hint(),
            Self::File(e) => e.hint(),
            _ => None,
        }
    }
}

impl Hint for git_lfs_git::CommandError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        match self.failure() {
            git_lfs_git::CommandFailure::Spawn(e) if e.kind() == io::ErrorKind::NotFound => {
                Some("Git LFS runs `git`. Check that Git is installed and on your PATH".into())
            }
            _ => None,
        }
    }
}

impl Hint for git_lfs_git::GixError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::Unsupported { .. } => {
                Some("set lfs.gitBackend to gitoxide to run `git` where gitoxide can't".into())
            }
            Self::Corrupt { .. } => Some("check the repository with `git fsck`".into()),
            Self::Io { kind, .. } => io_kind_hint(*kind, "read the repository"),
            _ => None,
        }
    }
}

impl Hint for git_lfs_git::FileError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        let what = match self.action() {
            git_lfs_git::FileAction::ReadDir => "read that directory",
            _ => "read that file",
        };
        io_hint(self.io_error(), what)
    }
}

impl Hint for crate::http_client::ClientError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        use crate::http_client::ClientError;
        let (setting, e) = match self {
            ClientError::ReadCert { source, .. } => ("http.sslCert", source),
            ClientError::ReadKey { source, .. } => ("http.sslKey", source),
            ClientError::ReadCaInfo { source, .. } => ("http.sslCAInfo", source),
            ClientError::NoPem { .. } => {
                return Some("http.sslKey should name a PEM file with the private key".into());
            }
            ClientError::NoCaCert { .. } => {
                return Some(
                    "http.sslCAInfo should name a PEM file with the CA certificates".into(),
                );
            }
            _ => return None,
        };
        match e.kind() {
            io::ErrorKind::NotFound => Some(format!("check the path that {setting} names").into()),
            _ => io_hint(e, "read that file"),
        }
    }
}

impl Hint for git_lfs_creds::HelperError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::InvalidValue {
                problem: git_lfs_creds::InvalidValue::CarriageReturn,
                ..
            } => Some("If this is intended, set `credential.protectProtocol=false`".into()),
            Self::Shared(e) => e.hint(),
            _ => None,
        }
    }
}

impl Hint for git_lfs_api::ApiError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::Transport(e) => e.hint(),
            Self::Status { status: 403, .. } => Some(
                "the server refused access. Check that your account has access to \
                 this repository, and that the credentials are for that account"
                    .into(),
            ),
            Self::Status { status: 404, .. } => {
                Some("check the LFS endpoint, which `git lfs env` shows".into())
            }
            _ => None,
        }
    }
}

impl Hint for Box<git_lfs_api::ApiError> {
    fn hint(&self) -> Option<Cow<'static, str>> {
        (**self).hint()
    }
}

impl Hint for git_lfs_api::TransportError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        if self
            .io_error()
            .is_some_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
        {
            return Some(
                "check that the LFS server is running at that address. \
                 `git lfs env` shows the endpoint"
                    .into(),
            );
        }
        let mut layer = Error::source(self);
        while let Some(e) = layer {
            let message = e.to_string();
            if message == "dns error" {
                return Some(
                    "check the host name of the LFS endpoint, which `git lfs env` shows".into(),
                );
            }
            if message.contains("certificate") {
                return Some(
                    "if the server's certificate is signed by a private CA, \
                     set http.sslCAInfo to that CA's certificate"
                        .into(),
                );
            }
            layer = e.source();
        }
        None
    }
}

impl Hint for FsckError {
    fn hint(&self) -> Option<Cow<'static, str>> {
        match self {
            Self::MoveAside { .. } => {
                Some("run `git lfs fsck --dry-run` to check without moving anything".into())
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    enum Outer {
        #[error("can't do the thing")]
        Layer(#[source] io::Error),
        #[error("can't do the thing: {0}")]
        Repeats(#[source] io::Error),
        #[error(transparent)]
        Transparent(io::Error),
    }

    fn denied() -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, "denied")
    }

    #[test]
    fn each_layer_is_a_line() {
        let err = Outer::Layer(denied());
        assert_eq!(render(&err), "can't do the thing\n  -> denied\n");
    }

    #[test]
    fn a_layer_already_in_the_message_is_not_repeated() {
        assert_eq!(
            render(&Outer::Repeats(denied())),
            "can't do the thing: denied\n"
        );
        assert_eq!(render(&Outer::Transparent(denied())), "denied\n");
    }

    #[test]
    fn context_adds_a_layer() {
        let err = Err::<(), _>(Outer::Layer(denied()))
            .with_context(|| "checking a.bin")
            .unwrap_err();
        assert_eq!(
            render(&err),
            "checking a.bin\n  -> can't do the thing\n  -> denied\n"
        );
    }

    #[test]
    fn a_403_from_the_api_hints_at_access() {
        let err = git_lfs_api::ApiError::Status {
            status: 403,
            url: Some("https://example.com/repo.git/info/lfs/objects/batch".into()),
            lfs_authenticate: None,
            body: None,
            retry_after: None,
        };
        // As transfer wraps it, boxed.
        let err = Err::<(), _>(Box::new(err))
            .with_context(|| "upload failed")
            .unwrap_err();
        let report = render(&err);
        assert!(
            report.contains("\nhint: the server refused access."),
            "{report}"
        );
    }

    #[test]
    fn a_hint_is_found_below_context_and_transparent_wrappers() {
        let file = git_lfs_store::FileError::new(
            git_lfs_store::FileAction::CreateDir,
            "/repo/.git/lfs/tmp",
            denied(),
        );
        let store = git_lfs_store::StoreError::Insert { source: file };
        let err = Err::<(), _>(git_lfs_filter::CleanError::Store(store))
            .with_context(|| "can't clean a.bin")
            .unwrap_err();
        assert_eq!(
            render(&err),
            "can't clean a.bin\n  \
             -> can't store the object\n  \
             -> creating directory /repo/.git/lfs/tmp\n  \
             -> denied\n\
             \n\
             hint: check that you can create that directory, and who owns it\n"
        );
    }

    fn gix_failure(error: git_lfs_git::GixError) -> git_lfs_git::Error {
        git_lfs_git::Error::ReadConfig {
            source: error.into(),
        }
    }

    #[test]
    fn a_gix_failure_hints_by_its_kind() {
        let corrupt = gix_failure(git_lfs_git::GixError::Corrupt {
            source: std::sync::Arc::new(io::Error::other("bad zlib stream")),
        });
        assert_eq!(
            render(&corrupt),
            "can't read the Git config\n  \
             -> the repository's data is corrupt\n  \
             -> bad zlib stream\n\
             \n\
             hint: check the repository with `git fsck`\n"
        );
        assert!(!unexpected(&corrupt));

        let unsupported = gix_failure(git_lfs_git::GixError::unsupported(
            git_lfs_git::Unsupported::SparseIndex,
        ));
        let report = render(&unsupported);
        assert!(
            report.contains("-> gitoxide doesn't support a sparse index\n"),
            "{report}"
        );
        assert!(report.contains("\nhint: set lfs.gitBackend"), "{report}");
        assert!(!unexpected(&unsupported));
    }

    #[test]
    fn a_gix_failure_is_unexpected_unless_the_user_can_fix_it() {
        let io = |kind| {
            gix_failure(git_lfs_git::GixError::Io {
                kind,
                source: std::sync::Arc::new(io::Error::from(kind)),
            })
        };
        assert!(!unexpected(&io(io::ErrorKind::PermissionDenied)));
        assert!(unexpected(&io(io::ErrorKind::UnexpectedEof)));
        let other = gix_failure(git_lfs_git::GixError::Other {
            source: std::sync::Arc::new(io::Error::other("?")),
        });
        assert!(unexpected(&other));
    }
}
