//! Errors from asking Git.
//!
//! An [`Error`] says what a function of this crate was doing, such as
//! reading a tree. Its source is a [`BackendError`], for the backend that
//! failed. With `git`, that's a [`CommandError`], which names the command,
//! and whose source is the [`CommandFailure`], which says why. With gix,
//! it's a [`GixError`], which says why, with gix's error as its source.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

/// What failed, with how the backend failed as its source.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The directory isn't in a Git repository. Holds git's message.
    #[error("{0}")]
    NotARepository(String),
    /// The repository has no working tree, as when it's bare or the
    /// directory is inside the Git directory. Holds git's message.
    #[error("{0}")]
    NoWorkTree(String),
    /// Finding the repository's directories failed.
    #[error("can't find the repository")]
    FindRepository {
        #[source]
        source: BackendError,
    },
    /// Reading the Git config failed.
    #[error("can't read the Git config")]
    ReadConfig {
        #[source]
        source: BackendError,
    },
    /// Reading `.lfsconfig` failed.
    #[error("can't read .lfsconfig")]
    ReadLfsConfig {
        #[source]
        source: BackendError,
    },
    /// Reading a key from the Git config failed.
    #[error("can't read {key} from the Git config")]
    GetConfig {
        key: String,
        #[source]
        source: BackendError,
    },
    /// Setting a key in the Git config failed.
    #[error("can't set {key} in the Git config")]
    SetConfig {
        key: String,
        #[source]
        source: BackendError,
    },
    /// Removing a key from the Git config failed.
    #[error("can't unset {key} in the Git config")]
    UnsetConfig {
        key: String,
        #[source]
        source: BackendError,
    },
    /// Finding the branch `HEAD` points at failed.
    #[error("can't find the current branch")]
    CurrentBranch {
        #[source]
        source: BackendError,
    },
    /// Looking up a ref, such as `HEAD`, failed.
    #[error("can't look up {name:?}")]
    LookUpRef {
        name: String,
        #[source]
        source: BackendError,
    },
    /// Listing the remotes failed.
    #[error("can't list the remotes")]
    ListRemotes {
        #[source]
        source: BackendError,
    },
    /// Listing the refs failed.
    #[error("can't list the refs")]
    ListRefs {
        #[source]
        source: BackendError,
    },
    /// Listing the worktrees failed.
    #[error("can't list the worktrees")]
    ListWorktrees {
        #[source]
        source: BackendError,
    },
    /// Listing the objects the given refs reach failed.
    #[error("can't list the objects in {}", list(refs))]
    ListObjects {
        refs: Vec<String>,
        #[source]
        source: BackendError,
    },
    /// Reading objects from the object database failed.
    #[error("can't read objects from the repository")]
    ReadObjects {
        #[source]
        source: BackendError,
    },
    /// Reading one object failed.
    #[error("can't read object {name:?}")]
    ReadObject {
        name: String,
        #[source]
        source: BackendError,
    },
    /// Reading the tree of a ref or commit failed.
    #[error("can't read the tree of {reference:?}")]
    ReadTree {
        reference: String,
        #[source]
        source: BackendError,
    },
    /// Finding the pointers in a ref's recent history failed.
    #[error("can't scan the history of {reference:?}")]
    ScanHistory {
        reference: String,
        #[source]
        source: BackendError,
    },
    /// Finding the pointers in the index failed.
    #[error("can't scan the index")]
    ScanIndex {
        #[source]
        source: BackendError,
    },
    /// Finding the pointers in the stash failed.
    #[error("can't scan the stash")]
    ScanStash {
        #[source]
        source: BackendError,
    },
    /// Comparing the index with a tree failed.
    #[error("can't compare the index with {reference:?}")]
    DiffIndex {
        reference: String,
        #[source]
        source: BackendError,
    },
    /// Finding the ID of the empty tree failed.
    #[error("can't find the ID of the empty tree")]
    EmptyTree {
        #[source]
        source: BackendError,
    },
}

/// Refs for a message: quoted, comma-separated, and cut short.
fn list(refs: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut text = refs
        .iter()
        .take(SHOWN)
        .map(|r| format!("{r:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    if refs.len() > SHOWN {
        text.push_str(&format!(" and {} more", refs.len() - SHOWN));
    }
    text
}

impl Error {
    /// How the backend underneath failed, if it did.
    pub fn backend_error(&self) -> Option<&BackendError> {
        use Error::*;
        match self {
            NotARepository(_) | NoWorkTree(_) => None,
            FindRepository { source }
            | ReadConfig { source }
            | ReadLfsConfig { source }
            | GetConfig { source, .. }
            | SetConfig { source, .. }
            | UnsetConfig { source, .. }
            | CurrentBranch { source }
            | LookUpRef { source, .. }
            | ListRemotes { source }
            | ListRefs { source }
            | ListWorktrees { source }
            | ListObjects { source, .. }
            | ReadObjects { source }
            | ReadObject { source, .. }
            | ReadTree { source, .. }
            | ScanHistory { source, .. }
            | ScanIndex { source }
            | ScanStash { source }
            | DiffIndex { source, .. }
            | EmptyTree { source } => Some(source),
        }
    }

    /// Why the `git` command underneath failed, if one did.
    pub fn failure(&self) -> Option<&CommandFailure> {
        self.backend_error().and_then(BackendError::failure)
    }
}

/// How a backend failed: a `git` command, or gix.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum BackendError {
    /// A `git` command failed.
    #[error(transparent)]
    Git(#[from] CommandError),
    /// gix failed, for the gitoxide backend.
    #[error(transparent)]
    Gix(#[from] GixError),
}

impl BackendError {
    /// Why the `git` command failed, if it was one.
    pub fn failure(&self) -> Option<&CommandFailure> {
        match self {
            Self::Git(e) => Some(e.failure()),
            Self::Gix(_) => None,
        }
    }
}

/// An error from gix.
type GixSource = Arc<dyn std::error::Error + Send + Sync>;

/// Why gix failed, for the gitoxide backend.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum GixError {
    /// gix can't do this in this repository.
    #[error("gitoxide doesn't support {what}")]
    Unsupported {
        what: Unsupported,
        #[source]
        source: Option<GixSource>,
    },
    /// An object or ref that has to exist doesn't.
    #[error("it's missing from the repository")]
    NotFound {
        #[source]
        source: GixSource,
    },
    /// Data in the repository can't be decoded.
    #[error("the repository's data is corrupt")]
    Corrupt {
        #[source]
        source: GixSource,
    },
    /// Reading the repository failed.
    #[error("gitoxide can't read the repository")]
    Io {
        /// The kind of the I/O error underneath.
        kind: io::ErrorKind,
        #[source]
        source: GixSource,
    },
    /// gix failed in a way it doesn't classify.
    #[error("gitoxide failed")]
    Other {
        #[source]
        source: GixSource,
    },
}

impl GixError {
    /// The error for gix not supporting `what`.
    pub fn unsupported(what: Unsupported) -> Self {
        Self::Unsupported { what, source: None }
    }
}

/// What gix doesn't support, in a [`GixError::Unsupported`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unsupported {
    /// A sparse index, whose directory entries Git expands first.
    SparseIndex,
    /// A sparse checkout.
    SparseCheckout,
    /// Unmerged paths in the index.
    UnmergedPaths,
    /// Paths added with `git add --intent-to-add`.
    IntentToAdd,
    /// Comparing submodules in the working tree.
    Submodules,
    /// Fetching a missing object in a partial clone.
    PartialClone,
    /// Config that gix doesn't read as Git does.
    Config,
    /// Something gix reports it doesn't support.
    Repository,
    /// An environment variable gix doesn't read as Git does.
    Variable(&'static str),
    /// An operation the gitoxide backend doesn't have, such as writing
    /// objects.
    Operation(&'static str),
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SparseIndex => "a sparse index",
            Self::SparseCheckout => "a sparse checkout",
            Self::UnmergedPaths => "unmerged paths",
            Self::IntentToAdd => "paths added with --intent-to-add",
            Self::Submodules => "comparing submodules",
            Self::PartialClone => "fetching objects in a partial clone",
            Self::Config => "this config",
            Self::Repository => "this repository",
            Self::Variable(name) => name,
            Self::Operation(what) => what,
        })
    }
}

/// A `git` command that failed: the command, and why as its source.
#[derive(Debug, Clone, thiserror::Error)]
#[error("running {command}")]
pub struct CommandError {
    command: GitCommand,
    #[source]
    failure: CommandFailure,
}

/// Why a `git` command failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CommandFailure {
    /// `git` couldn't be started, such as when it isn't installed.
    #[error("can't start git")]
    Spawn(#[source] io::Error),
    /// Reading from or writing to `git` failed.
    #[error("can't talk to git")]
    Io(#[source] io::Error),
    /// `git` exited with an error.
    #[error("{}", exited(*code, stderr))]
    Exited {
        /// Its exit code, or `None` if a signal ended it.
        code: Option<i32>,
        /// What it wrote to stderr, trimmed.
        stderr: String,
    },
    /// `git` printed something that couldn't be parsed.
    #[error("unexpected output: {0}")]
    UnexpectedOutput(String),
}

fn exited(code: Option<i32>, stderr: &str) -> String {
    let status = match code {
        Some(code) => format!("exited with code {code}"),
        None => "killed by a signal".to_owned(),
    };
    if stderr.is_empty() {
        status
    } else {
        format!("{status}: {stderr}")
    }
}

/// A `git` command as text, for error messages.
///
/// `-C <dir>` is left out, and long commands are cut short.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommand(String);

/// The longest command kept in full.
const MAX_COMMAND: usize = 200;

impl GitCommand {
    /// The text for `command`.
    pub fn of(command: &Command) -> Self {
        let mut text = command.get_program().to_string_lossy().into_owned();
        let mut args = command.get_args();
        while let Some(arg) = args.next() {
            if arg == "-C" {
                args.next();
                continue;
            }
            text.push(' ');
            text.push_str(&quote(arg));
        }
        if text.chars().count() > MAX_COMMAND {
            text = text.chars().take(MAX_COMMAND).collect();
            text.push('…');
        }
        Self(text)
    }
}

/// An argument as typed in a shell, quoted when it needs to be.
fn quote(arg: &OsStr) -> String {
    let arg = arg.to_string_lossy();
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_=./:@%^~+,".contains(c));
    if plain {
        arg.into_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

impl fmt::Display for GitCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl CommandError {
    /// The error for `command` failing with `failure`.
    pub fn new(command: &Command, failure: CommandFailure) -> Self {
        Self {
            command: GitCommand::of(command),
            failure,
        }
    }

    /// The error for the command `command` describes failing with
    /// `failure`, when the [`Command`] is gone.
    pub fn of(command: GitCommand, failure: CommandFailure) -> Self {
        Self { command, failure }
    }

    /// The error for `command` failing to start.
    pub fn spawn(command: &Command, source: io::Error) -> Self {
        Self::new(command, CommandFailure::Spawn(source))
    }

    /// The error for reading from or writing to `command` failing.
    pub fn io(command: &Command, source: io::Error) -> Self {
        Self::new(command, CommandFailure::Io(source))
    }

    /// The error for `command` exiting with `code`, having written
    /// `stderr`.
    pub fn exited(command: &Command, code: Option<i32>, stderr: impl AsRef<str>) -> Self {
        Self::new(
            command,
            CommandFailure::Exited {
                code,
                stderr: stderr.as_ref().trim().to_owned(),
            },
        )
    }

    /// The error for `command` exiting unsuccessfully with `out`.
    pub fn from_output(command: &Command, out: &Output) -> Self {
        Self::exited(
            command,
            out.status.code(),
            String::from_utf8_lossy(&out.stderr),
        )
    }

    /// The error for `command` printing something that couldn't be parsed.
    pub fn unexpected(command: &Command, what: impl Into<String>) -> Self {
        Self::new(command, CommandFailure::UnexpectedOutput(what.into()))
    }

    /// The command, as text.
    pub fn command(&self) -> &GitCommand {
        &self.command
    }

    /// Why it failed.
    pub fn failure(&self) -> &CommandFailure {
        &self.failure
    }
}

/// An I/O error is copied with its kind and message.
impl Clone for CommandFailure {
    fn clone(&self) -> Self {
        let copy = |e: &io::Error| io::Error::new(e.kind(), e.to_string());
        match self {
            Self::Spawn(e) => Self::Spawn(copy(e)),
            Self::Io(e) => Self::Io(copy(e)),
            Self::Exited { code, stderr } => Self::Exited {
                code: *code,
                stderr: stderr.clone(),
            },
            Self::UnexpectedOutput(m) => Self::UnexpectedOutput(m.clone()),
        }
    }
}

/// A filesystem operation that failed: what it was, on which path, and the
/// [`io::Error`] as its source.
#[derive(Debug, thiserror::Error)]
#[error("{}", self.describe())]
pub struct FileError {
    action: FileAction,
    path: PathBuf,
    #[source]
    source: io::Error,
}

/// The kind of filesystem operation in a [`FileError`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileAction {
    /// Reading a file.
    Read,
    /// Listing a directory.
    ReadDir,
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
    pub fn action(&self) -> &FileAction {
        &self.action
    }

    /// The path it was done on.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The error from the operating system.
    pub fn io_error(&self) -> &io::Error {
        &self.source
    }

    fn describe(&self) -> String {
        let path = self.path.display();
        match self.action {
            FileAction::Read => format!("reading file at {path}"),
            FileAction::ReadDir => format!("listing directory {path}"),
        }
    }
}

/// Run `command` and return its output, which may be a failure.
pub(crate) fn output(command: &mut Command) -> Result<Output, CommandError> {
    command
        .output()
        .map_err(|e| CommandError::spawn(command, e))
}

/// Run `command` and return its output if it succeeded.
pub(crate) fn checked_output(command: &mut Command) -> Result<Output, CommandError> {
    let out = output(command)?;
    if !out.status.success() {
        return Err(CommandError::from_output(command, &out));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_text_leaves_out_the_directory_and_quotes() {
        let mut cmd = Command::new("git");
        cmd.args([
            "-C",
            "/some/dir",
            "log",
            "--format=%H %P",
            "-G",
            "oid sha256:",
        ]);
        assert_eq!(
            GitCommand::of(&cmd).to_string(),
            "git log '--format=%H %P' -G 'oid sha256:'"
        );
    }

    #[test]
    fn long_commands_are_cut_short() {
        let mut cmd = Command::new("git");
        cmd.arg("rev-list")
            .args(std::iter::repeat_n("refs/heads/main", 30));
        let text = GitCommand::of(&cmd).to_string();
        assert_eq!(text.chars().count(), MAX_COMMAND + 1);
        assert!(text.ends_with('…'));
    }

    #[test]
    fn exit_messages() {
        let mut cmd = Command::new("git");
        cmd.args(["rev-parse", "nope"]);
        let err = CommandError::exited(&cmd, Some(128), "fatal: bad revision 'nope'\n");
        assert_eq!(err.to_string(), "running git rev-parse nope");
        assert_eq!(
            err.failure().to_string(),
            "exited with code 128: fatal: bad revision 'nope'"
        );
        let err = CommandError::exited(&cmd, None, "");
        assert_eq!(err.failure().to_string(), "killed by a signal");
    }

    #[test]
    fn many_refs_are_cut_short() {
        let refs: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).into();
        assert_eq!(list(&refs), r#""a", "b", "c" and 2 more"#);
    }

    #[test]
    fn three_refs_are_listed_whole() {
        let refs = |n: usize| (0..n).map(|i| format!("r{i}")).collect::<Vec<_>>();
        assert_eq!(list(&refs(3)), r#""r0", "r1", "r2""#);
        assert_eq!(list(&refs(4)), r#""r0", "r1", "r2" and 1 more"#);
    }

    #[test]
    fn a_command_of_the_longest_length_is_kept_whole() {
        let program = "g".repeat(MAX_COMMAND);
        assert_eq!(GitCommand::of(&Command::new(&program)).to_string(), program);
    }

    #[test]
    fn says_what_is_unsupported_and_what_was_done_to_a_file() {
        assert_eq!(Unsupported::SparseCheckout.to_string(), "a sparse checkout");
        let err = FileError::new(
            FileAction::ReadDir,
            "/some/dir",
            io::Error::from(io::ErrorKind::NotFound),
        );
        assert_eq!(err.to_string(), "listing directory /some/dir");
    }
}
