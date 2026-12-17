//! Content-addressable on-disk store for Git LFS objects.
//!
//! A [`Store`] manages the LFS directory, usually `.git/lfs`. Each object is
//! stored under `objects/` at a path made from its OID, as in the [spec].
//!
//! There are two ways to add an object. [`Store::insert`] hashes the content
//! as it's written and returns the OID, which is what the clean filter needs.
//! [`Store::insert_verified`] checks the content against an OID you already
//! have, which is what downloads need. Both write to a temporary file first,
//! so an interrupted write never leaves a partial object.
//!
//! Resumable downloads instead write to [`Store::incomplete_path`] and move
//! the finished file into place with [`Store::commit_partial`]. A download
//! locks its file first with [`Store::try_lock_partial`], so that two
//! processes downloading the same object don't write it at once.
//!
//! [`Store::with_references`] adds other stores to fall back on, such as the
//! source of a `git clone --shared`. [`Store::with_shared_repository`] sets
//! file permissions from `core.sharedRepository`.
//!
//! ```
//! use git_lfs_store::Store;
//!
//! # let _tmp = tempfile::TempDir::new().unwrap();
//! # let lfs_dir = _tmp.path().join("lfs");
//! let store = Store::new(&lfs_dir);
//! let (oid, size) = store.insert(&mut &b"hello world"[..]).unwrap();
//! assert!(store.contains(oid));
//! assert_eq!(size, 11);
//! ```
//!
//! [spec]: https://gitlab.com/rustutils/git-lfs-rs/-/blob/main/docs/spec.md

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use git_lfs_pointer::{CopyError, Oid};
use tempfile::NamedTempFile;

/// The null device, which [`Store::object_path`] returns for [`Oid::EMPTY`].
const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// A local LFS object store.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    /// Other stores' `objects` directories, searched in order when an object
    /// is missing locally.
    references: Vec<PathBuf>,
    /// Permissions for new files and directories.
    mode_policy: ModePolicy,
}

/// Permissions for new files and directories.
///
/// They follow `core.sharedRepository`, like upstream's `getMask` in
/// `config/config.go`. Windows has no permission bits, so there it's parsed
/// but not applied.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(unix), allow(dead_code))]
struct ModePolicy {
    /// Permission bits to clear, like a umask.
    ///
    /// Files are always chmodded, because `tempfile` creates them with mode
    /// 0o600 whatever the umask is.
    mask: u32,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl ModePolicy {
    fn from_umask() -> Self {
        Self {
            mask: process_umask(),
        }
    }

    /// Parse a `core.sharedRepository` value.
    ///
    /// `group`, or a true value such as `true` or `yes`, makes files
    /// group-writable, and `all` (or `world`, `everybody`, `2`) also makes
    /// them world-readable. An octal mode such as `0660` is used as given.
    /// Anything else, including `umask`, uses the process umask. As
    /// upstream, a mode may have bits above `0777`, which are ignored.
    fn from_shared_repository(value: &str) -> Self {
        let v = value.trim().to_ascii_lowercase();
        let mask = match v.as_str() {
            "group" | "true" | "1" | "on" | "yes" | "t" => 0o007,
            "all" | "world" | "everybody" | "2" => 0o002,
            "umask" | "false" | "0" | "" => process_umask(),
            // Octal, as upstream's strconv.ParseInt(v, 8, 16).
            other => match i16::from_str_radix(other, 8) {
                Ok(mode) => (0o666 & !i32::from(mode)) as u32,
                Err(_) => process_umask(),
            },
        };
        Self { mask: mask & 0o777 }
    }

    /// Mode for object files.
    fn file_mode(self) -> u32 {
        0o666 & !self.mask
    }

    /// Mode for directories.
    ///
    /// This is the file mode, with each read bit also granting execute, like
    /// upstream's `tools.ExecutablePermissions`.
    fn dir_mode(self) -> u32 {
        let file = self.file_mode();
        file | ((file & 0o444) >> 2)
    }
}

/// The process umask, read once.
///
/// POSIX can only read the umask by setting it, so the first call sets it
/// and then restores the old value. Later calls return what that found,
/// so the umask isn't touched again while other threads create files. A
/// program that changes its umask after opening a store doesn't change
/// the store's.
fn process_umask() -> u32 {
    #[cfg(not(unix))]
    return 0o022;

    #[cfg(unix)]
    {
        use rustix::fs::Mode;
        use rustix::process::umask;

        static UMASK: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *UMASK.get_or_init(|| {
            // The umask is briefly 0o022, which only matters to a thread
            // creating a file at that moment.
            let previous = umask(Mode::from_bits_truncate(0o022));
            umask(previous);
            // The bits are a u16 on some platforms, such as macOS.
            #[allow(clippy::useless_conversion)]
            let bits = u32::from(previous.bits());
            bits & 0o777
        })
    }
}

/// Why a store operation failed.
///
/// Each variant says what failed. A filesystem error is its
/// [`FileError`] source, which says where and why.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// An object couldn't be opened.
    ///
    /// [`StoreError::is_not_found`] says whether it's missing.
    #[error("can't open object {oid}")]
    Open {
        oid: Oid,
        #[source]
        source: FileError,
    },
    /// New content couldn't be stored.
    ///
    /// Its OID isn't known yet.
    #[error("can't store the object")]
    Insert {
        #[source]
        source: FileError,
    },
    /// An object with a known OID couldn't be stored.
    #[error("can't store object {oid}")]
    InsertObject {
        oid: Oid,
        #[source]
        source: FileError,
    },
    /// Listing the objects failed.
    #[error("can't list the objects in the store")]
    List {
        #[source]
        source: FileError,
    },
    /// The directory for partial downloads couldn't be created.
    #[error("can't create the directory for partial downloads")]
    PrepareIncomplete {
        #[source]
        source: FileError,
    },
    /// The partial download of an object couldn't be opened or locked.
    #[error("can't lock the partial download of {oid}")]
    LockPartial {
        oid: Oid,
        #[source]
        source: FileError,
    },
    /// The content to store couldn't be read.
    #[error("can't read the content to store")]
    Read {
        #[source]
        source: io::Error,
    },
    /// The content given to [`Store::insert_verified`] doesn't match the
    /// expected OID.
    ///
    /// Nothing is stored.
    #[error("expected OID {expected}, got {actual}")]
    HashMismatch { expected: Oid, actual: Oid },
}

impl StoreError {
    /// The filesystem error underneath, if there is one.
    fn file_error(&self) -> Option<&FileError> {
        match self {
            Self::Open { source, .. }
            | Self::Insert { source }
            | Self::InsertObject { source, .. }
            | Self::List { source }
            | Self::PrepareIncomplete { source }
            | Self::LockPartial { source, .. } => Some(source),
            Self::Read { .. } | Self::HashMismatch { .. } => None,
        }
    }

    /// Whether the object or file wasn't there.
    pub fn is_not_found(&self) -> bool {
        self.file_error()
            .is_some_and(|e| e.io_error().kind() == io::ErrorKind::NotFound)
    }
}

/// A partial download that this process has locked.
///
/// Read and write it through [`Partial::file`]. On Windows, the lock keeps
/// other handles from reading or writing it.
#[derive(Debug)]
pub struct Partial {
    handle: same_file::Handle,
    path: PathBuf,
}

impl Partial {
    /// The open file.
    pub fn file(&self) -> &File {
        self.handle.as_file()
    }

    /// Where it is, for [`Store::commit_partial`] and error messages.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A filesystem operation that failed.
///
/// It holds what the operation was and on which path, with the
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
    /// Opening a file to read it.
    Open,
    /// Writing to a file.
    Write,
    /// Creating a directory and its parents.
    CreateDir,
    /// Creating a temporary file in a directory.
    CreateTemp,
    /// Moving a file to `to`.
    Rename { to: PathBuf },
    /// Setting a file's permissions.
    SetPermissions,
    /// Listing a directory.
    ReadDir,
    /// Locking a file.
    Lock,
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
    ///
    /// For a rename, this is the file being moved.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The error from the operating system.
    pub fn io_error(&self) -> &io::Error {
        &self.source
    }

    fn describe(&self) -> String {
        let path = self.path.display();
        match &self.action {
            FileAction::Open => format!("opening file at {path}"),
            FileAction::Write => format!("writing to {path}"),
            FileAction::CreateDir => format!("creating directory {path}"),
            FileAction::CreateTemp => format!("creating a temporary file in {path}"),
            FileAction::Rename { to } => format!("moving {path} to {}", to.display()),
            FileAction::SetPermissions => format!("setting the permissions of {path}"),
            FileAction::ReadDir => format!("listing directory {path}"),
            FileAction::Lock => format!("locking {path}"),
        }
    }
}

impl Store {
    /// Create a store for an LFS directory.
    ///
    /// Directories are created when they're first needed.
    pub fn new(lfs_dir: impl Into<PathBuf>) -> Self {
        Self {
            root: lfs_dir.into(),
            references: Vec::new(),
            mode_policy: ModePolicy::from_umask(),
        }
    }

    /// Set permissions from a `core.sharedRepository` value, such as `group`
    /// or `0660`.
    ///
    /// Unrecognized values use the process umask.
    #[must_use]
    pub fn with_shared_repository(mut self, value: &str) -> Self {
        self.mode_policy = ModePolicy::from_shared_repository(value);
        self
    }

    /// Set the other stores' `objects` directories to fall back on.
    ///
    /// When an object is missing locally but one of these has it, it's
    /// hardlinked into this store, or copied if that fails. A hardlinked
    /// object keeps the permissions it has in the other store. The CLI passes
    /// the LFS directories of the repository's Git alternates, from
    /// `git_lfs_git::lfs_alternate_dirs`.
    #[must_use]
    pub fn with_references(mut self, refs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.references = refs.into_iter().collect();
        self
    }

    /// The LFS directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory for temporary files.
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// The directory for partial downloads, which are kept between runs so
    /// they can be resumed.
    pub fn incomplete_dir(&self) -> PathBuf {
        self.root.join("incomplete")
    }

    /// Where the partial download of `oid` goes.
    ///
    /// The file may not exist.
    pub fn incomplete_path(&self, oid: Oid) -> PathBuf {
        self.incomplete_dir().join(format!("{oid}.part"))
    }

    /// Lock the partial download of `oid`, to write it.
    ///
    /// The file is created if it doesn't exist. Returns `None` if another
    /// process has it, or moved it into the store while this one locked it.
    /// Try again later then, and check whether the object is in the store
    /// before downloading it.
    ///
    /// The lock is held until the [`Partial`] is dropped, so keep it until
    /// the download is moved into the store with [`Store::commit_partial`].
    pub fn try_lock_partial(&self, oid: Oid) -> Result<Option<Partial>, StoreError> {
        self.prepare_incomplete_dir()?;
        let path = self.incomplete_path(oid);
        let error = |action, source| StoreError::LockPartial {
            oid,
            source: FileError::new(action, &path, source),
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| error(FileAction::Open, e))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(error(FileAction::Lock, e)),
        }
        let handle = same_file::Handle::from_file(file).map_err(|e| error(FileAction::Lock, e))?;
        // The process that had it may have moved it into the store between
        // the open and the lock.
        match same_file::Handle::from_path(&path) {
            Ok(at_path) if at_path == handle => Ok(Some(Partial { handle, path })),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(error(FileAction::Open, e)),
        }
    }

    /// Move a finished download into the store.
    ///
    /// This doesn't check the content, so verify it against `oid` first. Any
    /// existing file for `oid` is replaced.
    pub fn commit_partial(&self, oid: Oid, partial: &Path) -> Result<(), StoreError> {
        if oid == Oid::EMPTY {
            return Ok(());
        }
        self.place_partial(partial, &self.object_path(oid))
            .map_err(|source| StoreError::InsertObject { oid, source })
    }

    fn place_partial(&self, partial: &Path, dest: &Path) -> Result<(), FileError> {
        if let Some(parent) = dest.parent() {
            self.create_dir_all_with_mode(parent)?;
        }
        std::fs::rename(partial, dest).map_err(|source| {
            let to = dest.to_owned();
            FileError::new(FileAction::Rename { to }, partial, source)
        })?;
        self.set_file_mode(dest)
    }

    /// Delete temporary files left behind by interrupted runs.
    ///
    /// Meant to run when a command starts, like upstream's cleanup in
    /// `fs/cleanup.go`. Errors are ignored, and each deletion is traced. A
    /// file is deleted if:
    ///
    /// - its name is an OID followed by `-`, and that object is already in
    ///   the store, or
    /// - it's more than an hour old, and so is its directory. Another process
    ///   may still be using old files in a recently changed subdirectory.
    ///   Files directly in the temporary directory don't need this check.
    pub fn cleanup_tmp_objects(&self) {
        let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(3600)) else {
            return;
        };
        self.cleanup_tmp_dir(&self.tmp_dir(), cutoff, true);
    }

    /// Clean up `dir` and the directories below it. `top_level` says
    /// whether `dir` is the temporary directory itself.
    fn cleanup_tmp_dir(&self, dir: &Path, cutoff: SystemTime, top_level: bool) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        // Whether `dir` changed after the cutoff, read when a file first
        // needs it.
        let mut dir_is_recent = None;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                self.cleanup_tmp_dir(&path, cutoff, false);
                continue;
            }
            // An object that's already stored. The prefix isn't checked for
            // hex, because upstream's tests use names like `good...`.
            let name = entry.file_name();
            if let Some((oid, _)) = name.to_string_lossy().split_once('-')
                && oid.len() == 64
                && oid.is_ascii()
                && sharded(&self.objects_dir(), oid).is_file()
            {
                log::trace!("Removing existing tmp object file: {}", path.display());
                let _ = std::fs::remove_file(&path);
                continue;
            }
            // Skip files in recently changed subdirectories. The top-level
            // directory changes too often for this check to be useful.
            if !top_level
                && *dir_is_recent.get_or_insert_with(|| {
                    std::fs::metadata(dir)
                        .and_then(|m| m.modified())
                        .is_ok_and(|mtime| mtime > cutoff)
                })
            {
                continue;
            }
            // Delete files older than the cutoff.
            let Ok(meta) = entry.metadata() else { continue };
            let Ok(mtime) = meta.modified() else { continue };
            if mtime < cutoff {
                log::trace!("Removing old tmp object file: {}", path.display());
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    /// The directory the objects are stored in.
    fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    /// Where the object for `oid` is stored.
    ///
    /// For [`Oid::EMPTY`], this is the null device, so opening the empty object
    /// needs no special case.
    pub fn object_path(&self, oid: Oid) -> PathBuf {
        if oid == Oid::EMPTY {
            return PathBuf::from(NULL_DEVICE);
        }
        sharded(&self.objects_dir(), &oid.to_string())
    }

    /// Whether the object is in the store.
    ///
    /// The empty object always is. An object found in a fallback store is
    /// linked into this one first.
    pub fn contains(&self, oid: Oid) -> bool {
        if oid == Oid::EMPTY {
            return true;
        }
        self.object_path(oid).is_file() || self.materialize_from_reference(oid, None)
    }

    /// Whether the object is in the store with the expected size.
    ///
    /// A different size means the local copy is incomplete or corrupt. Like
    /// [`Store::contains`], this uses fallback stores.
    pub fn contains_with_size(&self, oid: Oid, size: u64) -> bool {
        if oid == Oid::EMPTY {
            return size == 0;
        }
        std::fs::metadata(self.object_path(oid)).is_ok_and(|m| m.is_file() && m.len() == size)
            || self.materialize_from_reference(oid, Some(size))
    }

    /// Link or copy an object from the first fallback store that has it.
    ///
    /// With a `size`, only a copy of that size counts. Returns whether it
    /// worked.
    fn materialize_from_reference(&self, oid: Oid, size: Option<u64>) -> bool {
        let hex = oid.to_string();
        let dest = self.object_path(oid);
        for objects_dir in &self.references {
            let src = sharded(objects_dir, &hex);
            let found = std::fs::metadata(&src)
                .is_ok_and(|m| m.is_file() && size.is_none_or(|want| m.len() == want));
            if !found {
                continue;
            }
            if let Some(parent) = dest.parent() {
                let _ = self.create_dir_all_with_mode(parent);
            }
            // A hardlink is the other store's file, so its permissions are
            // left alone, as upstream does. It fails across filesystems, so
            // fall back to copying.
            if std::fs::hard_link(&src, &dest).is_ok() || self.copy_object(&src, &dest).is_ok() {
                return true;
            }
        }
        false
    }

    /// Copy `src` to `dest` through a temporary file, so an interrupted
    /// copy doesn't leave part of an object under its OID.
    fn copy_object(&self, src: &Path, dest: &Path) -> Result<(), FileError> {
        let mut tmp = self.temp_file()?;
        let mut file =
            File::open(src).map_err(|source| FileError::new(FileAction::Open, src, source))?;
        io::copy(&mut file, tmp.as_file_mut())
            .map_err(|source| FileError::new(FileAction::Write, tmp.path(), source))?;
        persist(tmp, dest)?;
        self.set_file_mode(dest)
    }

    /// A new temporary file in the store's temporary directory.
    fn temp_file(&self) -> Result<NamedTempFile, FileError> {
        let dir = self.tmp_dir();
        self.create_dir_all_with_mode(&dir)?;
        NamedTempFile::new_in(&dir)
            .map_err(|source| FileError::new(FileAction::CreateTemp, dir, source))
    }

    /// List every object in the store, with its size on disk.
    ///
    /// Files that aren't named like an OID are skipped. A store that doesn't
    /// exist yet is empty.
    pub fn objects(&self) -> Result<Vec<(Oid, u64)>, StoreError> {
        let objects_dir = self.objects_dir();
        if !objects_dir.exists() {
            return Ok(Vec::new());
        }
        Self::list_objects(&objects_dir).map_err(|source| StoreError::List { source })
    }

    fn list_objects(objects_dir: &Path) -> Result<Vec<(Oid, u64)>, FileError> {
        let mut out = Vec::new();
        for (aa, meta) in list_dir(objects_dir)? {
            if !meta.is_dir() {
                continue;
            }
            for (bb, meta) in list_dir(&aa)? {
                if !meta.is_dir() {
                    continue;
                }
                for (path, meta) in list_dir(&bb)? {
                    let Some(oid) = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| n.parse::<Oid>().ok())
                    else {
                        continue;
                    };
                    if meta.is_file() {
                        out.push((oid, meta.len()));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Open an object for reading.
    ///
    /// Uses fallback stores, and fails with an error for which
    /// [`StoreError::is_not_found`] is true if the object isn't in any of
    /// them.
    pub fn open(&self, oid: Oid) -> Result<File, StoreError> {
        let path = self.object_path(oid);
        let result = match File::open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && oid != Oid::EMPTY => {
                if self.materialize_from_reference(oid, None) {
                    File::open(&path)
                } else {
                    Err(e)
                }
            }
            other => other,
        };
        result.map_err(|source| StoreError::Open {
            oid,
            source: FileError::new(FileAction::Open, path, source),
        })
    }

    /// Add content to the store, returning its OID and size.
    ///
    /// If the object is already stored, the existing file is left alone, since
    /// it may be a hardlink into a fallback store.
    pub fn insert(&self, src: &mut impl Read) -> Result<(Oid, u64), StoreError> {
        let (oid, size, tmp) = self.stream_to_tmp(src, |source| StoreError::Insert { source })?;
        if oid != Oid::EMPTY && self.object_path(oid).is_file() {
            drop(tmp);
            return Ok((oid, size));
        }
        self.commit(oid, tmp)
            .map_err(|source| StoreError::InsertObject { oid, source })?;
        Ok((oid, size))
    }

    /// Add content that should have the OID `expected`, returning its size.
    ///
    /// Fails with [`StoreError::HashMismatch`] if it doesn't, and stores
    /// nothing. Any existing file for the OID is replaced, which is how
    /// `git lfs fetch --refetch` repairs a corrupt copy.
    pub fn insert_verified(&self, expected: Oid, src: &mut impl Read) -> Result<u64, StoreError> {
        let insert_error = |source| StoreError::InsertObject {
            oid: expected,
            source,
        };
        let (actual, size, tmp) = self.stream_to_tmp(src, insert_error)?;
        if actual != expected {
            return Err(StoreError::HashMismatch { expected, actual });
        }
        self.commit(actual, tmp).map_err(insert_error)?;
        Ok(size)
    }

    /// Copy `src` to a temporary file.
    ///
    /// A filesystem error goes through `file_error`, which says what failed.
    fn stream_to_tmp(
        &self,
        src: &mut impl Read,
        file_error: impl Fn(FileError) -> StoreError,
    ) -> Result<(Oid, u64, NamedTempFile), StoreError> {
        let mut tmp = self.temp_file().map_err(&file_error)?;
        match git_lfs_pointer::copy_and_hash(src, tmp.as_file_mut()) {
            Ok((oid, size)) => Ok((oid, size, tmp)),
            Err(CopyError::Read(source)) => Err(StoreError::Read { source }),
            Err(CopyError::Write(source)) => Err(file_error(FileError::new(
                FileAction::Write,
                tmp.path(),
                source,
            ))),
        }
    }

    fn commit(&self, oid: Oid, tmp: NamedTempFile) -> Result<(), FileError> {
        // The empty object is the null device, so there's nothing to store.
        if oid == Oid::EMPTY {
            return Ok(());
        }
        let dest = self.object_path(oid);
        if let Some(parent) = dest.parent() {
            self.create_dir_all_with_mode(parent)?;
        }
        // Replace any existing file. It either has the same content or is
        // corrupt.
        persist(tmp, &dest)?;
        self.set_file_mode(&dest)
    }

    /// Create a directory and its parents, setting the permissions of the
    /// ones it creates.
    ///
    /// Directories that already exist keep their permissions, as in
    /// upstream's `tools.MkdirAll`.
    fn create_dir_all_with_mode(&self, target: &Path) -> Result<(), FileError> {
        #[cfg(unix)]
        let missing: Vec<&Path> = target
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
            .collect();
        std::fs::create_dir_all(target)
            .map_err(|source| FileError::new(FileAction::CreateDir, target, source))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Chmod them, since the mode may grant more than the umask
            // allows.
            let permissions = std::fs::Permissions::from_mode(self.mode_policy.dir_mode());
            for dir in missing {
                let _ = std::fs::set_permissions(dir, permissions.clone());
            }
        }
        Ok(())
    }

    /// Create the directory for partial downloads, with the right
    /// permissions.
    pub fn prepare_incomplete_dir(&self) -> Result<(), StoreError> {
        self.create_dir_all_with_mode(&self.incomplete_dir())
            .map_err(|source| StoreError::PrepareIncomplete { source })
    }

    /// Set an object file's permissions.
    ///
    /// Does nothing on Windows.
    fn set_file_mode(&self, path: &Path) -> Result<(), FileError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = self.mode_policy.file_mode();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .map_err(|source| FileError::new(FileAction::SetPermissions, path, source))?;
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
        Ok(())
    }
}

/// Move a temporary file into place as `dest`.
fn persist(tmp: NamedTempFile, dest: &Path) -> Result<(), FileError> {
    let from = tmp.path().to_owned();
    tmp.persist(dest).map_err(|e| {
        let to = dest.to_owned();
        FileError::new(FileAction::Rename { to }, from, e.error)
    })?;
    Ok(())
}

/// Where the object named `hex` is under `objects_dir`.
fn sharded(objects_dir: &Path, hex: &str) -> PathBuf {
    objects_dir.join(&hex[0..2]).join(&hex[2..4]).join(hex)
}

/// The entries of `dir`, each with its path and metadata.
fn list_dir(dir: &Path) -> Result<Vec<(PathBuf, std::fs::Metadata)>, FileError> {
    let err = |source| FileError::new(FileAction::ReadDir, dir, source);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let meta = entry.metadata().map_err(err)?;
        out.push((entry.path(), meta));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, Store) {
        let tmp = TempDir::new().unwrap();
        let store = Store::new(tmp.path().join("lfs"));
        (tmp, store)
    }

    /// Sample non-empty OID used across tests (SHA-256 of "abc").
    const ABC_OID_HEX: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn abc_oid() -> Oid {
        ABC_OID_HEX.parse().unwrap()
    }

    /// Input that can't be read is a read error, not one writing the
    /// temporary file.
    #[test]
    fn insert_from_failing_reader_is_a_read_error() {
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("broken pipe"))
            }
        }
        let (_tmp, store) = fixture();
        let err = store.insert(&mut Failing).unwrap_err();
        assert!(matches!(err, StoreError::Read { .. }), "{err:?}");
        let err = store.insert_verified(abc_oid(), &mut Failing).unwrap_err();
        assert!(matches!(err, StoreError::Read { .. }), "{err:?}");
    }

    #[test]
    fn object_path_is_sharded() {
        let (_tmp, store) = fixture();
        let oid: Oid = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393"
            .parse()
            .unwrap();
        let path = store.object_path(oid);
        let suffix: PathBuf = ["objects", "4d", "7a", &oid.to_string()].iter().collect();
        assert!(
            path.ends_with(&suffix),
            "{path:?} does not end with {suffix:?}"
        );
    }

    #[test]
    fn empty_oid_short_circuits() {
        let (_tmp, store) = fixture();
        assert_eq!(store.object_path(Oid::EMPTY), PathBuf::from(NULL_DEVICE));
        assert!(store.contains(Oid::EMPTY));
        assert!(store.contains_with_size(Oid::EMPTY, 0));
        assert!(!store.contains_with_size(Oid::EMPTY, 1));
        // Opening the empty OID yields zero bytes.
        let mut buf = Vec::new();
        store
            .open(Oid::EMPTY)
            .unwrap()
            .read_to_end(&mut buf)
            .unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn insert_round_trip() {
        let (_tmp, store) = fixture();
        let content = b"hello world!";
        let (oid, size) = store.insert(&mut content.as_slice()).unwrap();
        assert_eq!(size, content.len() as u64);
        assert!(store.contains(oid));
        assert!(store.contains_with_size(oid, size));
        let mut readback = Vec::new();
        store.open(oid).unwrap().read_to_end(&mut readback).unwrap();
        assert_eq!(readback, content);
    }

    #[test]
    fn insert_computes_correct_sha256() {
        let (_tmp, store) = fixture();
        let (oid, _) = store.insert(&mut b"abc".as_slice()).unwrap();
        assert_eq!(oid, abc_oid());
    }

    #[test]
    fn insert_empty_yields_empty_oid_and_no_object_file() {
        let (_tmp, store) = fixture();
        let (oid, size) = store.insert(&mut [].as_slice()).unwrap();
        assert_eq!(oid, Oid::EMPTY);
        assert_eq!(size, 0);
        // Critically: nothing was persisted under objects/.
        assert!(!store.root.join("objects").exists());
    }

    #[test]
    fn insert_idempotent() {
        let (_tmp, store) = fixture();
        let (oid1, _) = store.insert(&mut b"abc".as_slice()).unwrap();
        let (oid2, _) = store.insert(&mut b"abc".as_slice()).unwrap();
        assert_eq!(oid1, oid2);
        assert!(store.contains(oid1));
    }

    #[test]
    fn insert_verified_succeeds_on_match() {
        let (_tmp, store) = fixture();
        let size = store
            .insert_verified(abc_oid(), &mut b"abc".as_slice())
            .unwrap();
        assert_eq!(size, 3);
        assert!(store.contains(abc_oid()));
    }

    #[test]
    fn insert_verified_errors_on_mismatch_and_leaves_no_file() {
        let (_tmp, store) = fixture();
        let wrong: Oid = "0000000000000000000000000000000000000000000000000000000000000001"
            .parse()
            .unwrap();
        let err = store
            .insert_verified(wrong, &mut b"abc".as_slice())
            .unwrap_err();
        match err {
            StoreError::HashMismatch { expected, actual } => {
                assert_eq!(expected, wrong);
                assert_eq!(actual, abc_oid());
            }
            ref other => panic!("expected HashMismatch, got {other:?}"),
        }
        assert!(!err.is_not_found());
        // Neither the wrong OID nor the actual OID should be present:
        // a failed verify must not leak a half-committed file.
        assert!(!store.contains(wrong));
        assert!(!store.contains(abc_oid()));
        // And no leftover tmp file.
        let tmp_entries: Vec<_> = std::fs::read_dir(store.tmp_dir())
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(tmp_entries.is_empty(), "tmp dir not empty: {tmp_entries:?}");
    }

    #[test]
    fn open_missing_oid_is_not_found() {
        let (_tmp, store) = fixture();
        let oid: Oid = "0000000000000000000000000000000000000000000000000000000000000001"
            .parse()
            .unwrap();
        let err = store.open(oid).unwrap_err();
        assert!(err.is_not_found(), "{err}");
        let path = store.object_path(oid);
        assert_eq!(
            err.file_error().unwrap().to_string(),
            format!("opening file at {}", path.display())
        );
    }

    #[test]
    fn streaming_megabyte_input() {
        let (_tmp, store) = fixture();
        // ~1 MiB to exercise the streaming loop across many buffer fills.
        let content: Vec<u8> = (0..1_048_576u32).map(|i| (i ^ (i >> 5)) as u8).collect();
        let (oid, size) = store.insert(&mut content.as_slice()).unwrap();
        assert_eq!(size, content.len() as u64);
        let mut readback = Vec::new();
        store.open(oid).unwrap().read_to_end(&mut readback).unwrap();
        assert_eq!(readback, content);
    }

    #[test]
    fn objects_returns_empty_when_no_objects_dir() {
        let (_tmp, store) = fixture();
        // Store dir doesn't exist yet.
        assert!(store.objects().unwrap().is_empty());
    }

    #[test]
    fn objects_finds_inserted_objects_with_correct_size() {
        let (_tmp, store) = fixture();
        let (oid_a, _) = store.insert(&mut b"hello".as_slice()).unwrap();
        let (oid_b, _) = store.insert(&mut b"world!!!".as_slice()).unwrap();
        let mut got = store.objects().unwrap();
        got.sort_by_key(|(_, size)| *size);
        assert_eq!(got.len(), 2);
        // Order by size: "hello" (5 bytes) first, then "world!!!" (8 bytes).
        assert_eq!(got[0].0, oid_a);
        assert_eq!(got[0].1, 5);
        assert_eq!(got[1].0, oid_b);
        assert_eq!(got[1].1, 8);
    }

    #[test]
    fn objects_skips_unrecognized_filenames() {
        let (_tmp, store) = fixture();
        let (oid, _) = store.insert(&mut b"hi".as_slice()).unwrap();
        // Drop a stray file in the same shard directory that isn't a
        // 64-char hex name: must not crash or be reported.
        let shard = store
            .root()
            .join("objects")
            .join(&oid.to_string()[0..2])
            .join(&oid.to_string()[2..4]);
        std::fs::write(shard.join("README"), b"ignored").unwrap();
        let got = store.objects().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, oid);
    }

    #[test]
    fn insert_verified_overwrites_corrupt_existing_file() {
        // Mirrors the scenario t-fetch's `--refetch` test exercises:
        // a previous fetch landed an object, then the file got
        // truncated (cp /dev/null over it). A subsequent verified
        // insert must replace the corrupt file rather than silently
        // skipping the write.
        let (_tmp, store) = fixture();
        let dest = store.object_path(abc_oid());
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"").unwrap();
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), 0);

        store
            .insert_verified(abc_oid(), &mut b"abc".as_slice())
            .unwrap();
        let bytes = std::fs::read(&dest).unwrap();
        assert_eq!(bytes, b"abc");
    }

    #[test]
    fn insert_creates_dirs_on_demand() {
        let (_tmp, store) = fixture();
        // Before any insert, neither objects/ nor tmp/ exists.
        assert!(!store.root.exists());
        let (oid, _) = store.insert(&mut b"abc".as_slice()).unwrap();
        assert!(store.tmp_dir().is_dir());
        assert!(store.object_path(oid).is_file());
    }

    /// Build a "source" store with an object pre-installed, plus an
    /// empty "shared" store that references it. Mirrors the
    /// `git clone --shared` setup from t-fetch's init.
    fn shared_fixture() -> (TempDir, Store, Store, Oid) {
        let tmp = TempDir::new().unwrap();
        let source = Store::new(tmp.path().join("src/lfs"));
        let (oid, _) = source.insert(&mut b"abc".as_slice()).unwrap();
        let shared = Store::new(tmp.path().join("shared/lfs"))
            .with_references([source.root().join("objects")]);
        (tmp, source, shared, oid)
    }

    #[test]
    fn contains_finds_object_via_reference() {
        let (_tmp, _source, shared, oid) = shared_fixture();
        // Object lives only in the source's lfs/objects/ at this
        // point. `contains` should report it as present (and fault
        // it in along the way).
        assert!(shared.contains(oid));
        assert!(shared.object_path(oid).is_file());
    }

    #[test]
    fn open_faults_in_from_reference() {
        let (_tmp, _source, shared, oid) = shared_fixture();
        let mut buf = Vec::new();
        shared.open(oid).unwrap().read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"abc");
        // After open, the object is materialized locally so future
        // reads are independent of the alternate.
        assert!(shared.object_path(oid).is_file());
    }

    #[test]
    fn contains_with_size_rejects_size_mismatch_in_reference() {
        let (_tmp, _source, shared, oid) = shared_fixture();
        // The object is 3 bytes, so a reference to it doesn't count for 4.
        assert!(!shared.contains_with_size(oid, 4));
        assert!(!shared.object_path(oid).is_file());
    }

    /// The copy used when a hardlink can't be made goes through `tmp`
    /// and leaves nothing behind there.
    #[test]
    fn copy_object_goes_through_tmp() {
        let (_tmp, source, shared, oid) = shared_fixture();
        let dest = shared.object_path(oid);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();

        shared.copy_object(&source.object_path(oid), &dest).unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"abc");
        let left: Vec<_> = std::fs::read_dir(shared.tmp_dir()).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// An object hardlinked from a reference is that store's file, so it
    /// keeps the permissions it has there.
    #[cfg(unix)]
    #[test]
    fn linking_from_a_reference_leaves_its_permissions_alone() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, source, shared, oid) = shared_fixture();
        let shared = shared.with_shared_repository("group");
        let src = source.object_path(oid);
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o400)).unwrap();

        assert!(shared.contains(oid));

        let mode = std::fs::metadata(&src).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o400);
    }

    /// A directory that already exists keeps its permissions, and a new
    /// one gets them from `core.sharedRepository`.
    #[cfg(unix)]
    #[test]
    fn insert_sets_permissions_only_on_directories_it_creates() {
        use std::os::unix::fs::PermissionsExt;

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let (_tmp, store) = fixture();
        let store = store.with_shared_repository("group");
        std::fs::create_dir_all(store.root()).unwrap();
        std::fs::set_permissions(store.root(), std::fs::Permissions::from_mode(0o700)).unwrap();

        let (oid, _) = store.insert(&mut b"abc".as_slice()).unwrap();

        assert_eq!(mode(store.root()), 0o700);
        let object = store.object_path(oid);
        assert_eq!(mode(&object), 0o660);
        for dir in object.ancestors().skip(1).take(3) {
            assert_eq!(mode(dir), 0o770, "{}", dir.display());
        }
        assert_eq!(mode(&store.tmp_dir()), 0o770);
    }

    #[test]
    fn store_without_references_misses() {
        // Sanity: same OID that the shared fixture finds via
        // alternates is genuinely absent in a plain store.
        let (_tmp, store) = fixture();
        let oid = abc_oid();
        assert!(!store.contains(oid));
        assert!(store.open(oid).unwrap_err().is_not_found());
    }

    #[test]
    fn cleanup_ignores_non_ascii_names() {
        let (_tmp, store) = fixture();
        std::fs::create_dir_all(store.tmp_dir()).unwrap();
        // Byte 64 is `-`, but byte 2 is inside a multi-byte character.
        let name = format!("€{}-x", "a".repeat(61));
        std::fs::write(store.tmp_dir().join(name), b"x").unwrap();
        store.cleanup_tmp_objects();
    }

    /// The file and directory modes for each kind of
    /// `core.sharedRepository` value, as upstream reads them.
    #[test]
    fn shared_repository_modes() {
        let umask = ModePolicy::from_umask().file_mode();
        for (value, file, dir) in [
            ("group", 0o660, 0o770),
            ("yes", 0o660, 0o770),
            ("On", 0o660, 0o770),
            ("everybody", 0o664, 0o775),
            ("0640", 0o640, 0o750),
            ("02770", 0o660, 0o770),
        ] {
            let policy = ModePolicy::from_shared_repository(value);
            assert_eq!(policy.file_mode(), file, "{value}");
            assert_eq!(policy.dir_mode(), dir, "{value}");
        }
        for value in ["umask", "no", "bogus", "0999", "", "200000"] {
            let policy = ModePolicy::from_shared_repository(value);
            assert_eq!(policy.file_mode(), umask, "{value}");
        }
    }

    /// An object missing from the first reference, or there with the
    /// wrong size, is taken from the next.
    #[test]
    fn a_later_reference_is_used_when_an_earlier_one_lacks_the_object() {
        let tmp = TempDir::new().unwrap();
        let empty = Store::new(tmp.path().join("empty/lfs"));
        let wrong = tmp.path().join("wrong/lfs/objects");
        let source = Store::new(tmp.path().join("src/lfs"));
        let (oid, _) = source.insert(&mut b"abc".as_slice()).unwrap();
        let hex = oid.to_string();
        let wrong_path = wrong.join(&hex[0..2]).join(&hex[2..4]).join(&hex);
        std::fs::create_dir_all(wrong_path.parent().unwrap()).unwrap();
        std::fs::write(&wrong_path, b"abcd").unwrap();
        let store = Store::new(tmp.path().join("shared/lfs")).with_references([
            empty.root().join("objects"),
            wrong,
            source.root().join("objects"),
        ]);

        assert!(store.contains_with_size(oid, 3));
        assert_eq!(std::fs::read(store.object_path(oid)).unwrap(), b"abc");
    }

    /// Files where a shard directory belongs, and a directory named like
    /// an object, aren't listed as objects.
    #[test]
    fn objects_skips_stray_entries_at_every_level() {
        let (_tmp, store) = fixture();
        let (oid, _) = store.insert(&mut b"hi".as_slice()).unwrap();
        let objects = store.root().join("objects");
        let hex = oid.to_string();
        std::fs::write(objects.join("stray"), b"x").unwrap();
        std::fs::write(objects.join(&hex[0..2]).join("stray"), b"x").unwrap();
        let other = abc_oid().to_string();
        let dir = objects.join(&other[0..2]).join(&other[2..4]).join(&other);
        std::fs::create_dir_all(dir).unwrap();

        assert_eq!(store.objects().unwrap(), [(oid, 2)]);
    }

    /// A partial download can be locked by one holder at a time. Once it's
    /// committed, the next lock gets a new, empty file.
    #[test]
    fn a_partial_download_is_locked_until_dropped() {
        use std::io::Write as _;

        let (_tmp, store) = fixture();
        let oid: Oid = ABC_OID_HEX.parse().unwrap();
        assert!(store.incomplete_path(oid).starts_with(store.root()));
        let partial = store.try_lock_partial(oid).unwrap().unwrap();
        assert!(store.try_lock_partial(oid).unwrap().is_none());

        partial.file().write_all(b"abc").unwrap();
        store.commit_partial(oid, partial.path()).unwrap();

        let next = store.try_lock_partial(oid).unwrap().unwrap();
        assert_eq!(next.file().metadata().unwrap().len(), 0);
        assert_eq!(std::fs::read(store.object_path(oid)).unwrap(), b"abc");
    }

    /// The mask is the umask the process runs with.
    #[cfg(target_os = "linux")]
    #[test]
    fn mode_policy_uses_the_process_umask() {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let umask = status
            .lines()
            .find_map(|l| l.strip_prefix("Umask:"))
            .unwrap();
        let umask = u32::from_str_radix(umask.trim(), 8).unwrap();
        assert_eq!(ModePolicy::from_umask().mask, umask);
    }

    /// Inserting an object that's already stored leaves the file alone, as
    /// it may be a hardlink into a reference.
    #[cfg(unix)]
    #[test]
    fn insert_keeps_an_existing_object_file() {
        use std::os::unix::fs::MetadataExt;

        let (_tmp, store) = fixture();
        let (oid, _) = store.insert(&mut b"abc".as_slice()).unwrap();
        let inode = |store: &Store| std::fs::metadata(store.object_path(oid)).unwrap().ino();
        let before = inode(&store);
        store.insert(&mut b"abc".as_slice()).unwrap();
        assert_eq!(inode(&store), before);
    }

    /// A local object of the wrong size doesn't count, and is replaced
    /// from a reference that has the right one.
    #[test]
    fn contains_with_size_replaces_a_wrong_local_copy() {
        let (_tmp, _source, shared, oid) = shared_fixture();
        let local = shared.object_path(oid);
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(&local, b"abcd").unwrap();
        assert!(!Store::new(shared.root()).contains_with_size(oid, 3));

        assert!(shared.contains_with_size(oid, 3));
        assert_eq!(std::fs::read(&local).unwrap(), b"abc");
    }

    /// Only a missing object is taken from a reference. One that's there
    /// but can't be read is an error.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_object_is_not_replaced_from_a_reference() {
        use std::os::unix::fs::PermissionsExt;

        if rustix::process::geteuid().is_root() {
            return;
        }
        let (_tmp, _source, shared, oid) = shared_fixture();
        let local = shared.object_path(oid);
        std::fs::create_dir_all(local.parent().unwrap()).unwrap();
        std::fs::write(&local, b"abc").unwrap();
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o000)).unwrap();

        let err = shared.open(oid).unwrap_err();
        let kind = err.file_error().unwrap().io_error().kind();
        assert_eq!(kind, io::ErrorKind::PermissionDenied, "{err}");
    }

    /// Cleanup deletes temporary files of stored objects, and files older
    /// than an hour unless their subdirectory changed recently.
    #[test]
    fn cleanup_deletes_stored_and_old_files() {
        let (_tmp, store) = fixture();
        let (stored, _) = store.insert(&mut b"abc".as_slice()).unwrap();
        let tmp = store.tmp_dir();
        let old = SystemTime::now() - Duration::from_secs(2 * 3600);
        let age = |path: &Path| File::open(path).unwrap().set_modified(old).unwrap();
        let write = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        };

        let of_stored = tmp.join(format!("{stored}-1"));
        let of_missing = tmp.join(format!("{}-1", "0".repeat(64)));
        let old_top = tmp.join("old");
        let new_top = tmp.join("new");
        let in_recent_dir = tmp.join("recent/old");
        let in_old_dir = tmp.join("stale/old");
        for path in [
            &of_stored,
            &of_missing,
            &old_top,
            &new_top,
            &in_recent_dir,
            &in_old_dir,
        ] {
            write(path);
        }
        for path in [&old_top, &in_recent_dir, &in_old_dir] {
            age(path);
        }
        age(&tmp.join("stale"));

        store.cleanup_tmp_objects();

        for (path, kept) in [
            (&of_stored, false),
            (&of_missing, true),
            (&old_top, false),
            (&new_top, true),
            (&in_recent_dir, true),
            (&in_old_dir, false),
        ] {
            assert_eq!(path.exists(), kept, "{}", path.display());
        }
    }
}
