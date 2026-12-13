//! How this crate gets its answers from Git.
//!
//! A [`Backend`] does what this crate needs from a repository, such as
//! finding its directories or listing its config. Its methods are
//! operations, not Git commands, so that something other than the `git`
//! binary could answer them. A [`Repo`](crate::Repo) holds one, and the
//! rest of the crate goes through it: nothing else runs `git`.
//!
//! [`Shell`] runs `git`. With the `gitoxide` feature, `Gitoxide` reads
//! the repository with gix, and hands the rest to a [`Shell`].

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::Arc;

use crate::cat_file::{BlobContent, CatFileHeader};
use crate::config::{Config, ConfigList, ConfigScope};
use crate::diff_index::DiffEntry;
use crate::object::TreeEntry;
use crate::refs::{Ref, WorktreeEntry};
use crate::repo::Layout;
use crate::rev_list::{Limits, RevListEntry};
use crate::scanner::{PointerEntry, TreeBlob};
use crate::{BackendError, CommandError, Error, GitCommand};

#[cfg(feature = "gitoxide")]
mod gitoxide;
pub(crate) mod shell;

pub(crate) use shell::Shell;

/// The backend for `cwd`, and the layout of the repository there.
///
/// That's [`Shell`], unless [`GitBackend`] asks for gitoxide in a build
/// with that feature. Then it's gix, where gix can open the repository.
pub(crate) fn open(cwd: &Path) -> (Arc<dyn Backend>, Result<Layout, Error>) {
    #[cfg(feature = "gitoxide")]
    if let Some(opened) = gitoxide::open(cwd) {
        return opened;
    }
    let (shell, layout) = Shell::open(cwd);
    (Arc::new(shell), layout)
}

/// Which backend answers for a repository.
///
/// `GIT_LFS_BACKEND` picks it, or else `lfs.gitBackend` in the Git
/// config. `.lfsconfig` can't set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum GitBackend {
    /// Run `git` for everything.
    #[default]
    Git,
    /// Read the repository with gix, and run `git` for what gix can't do.
    Gitoxide,
    /// Read the repository with gix, and fail where gix can't.
    GitoxideOnly,
}

impl GitBackend {
    /// The value that names this backend, such as `gitoxide-only`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Gitoxide => "gitoxide",
            Self::GitoxideOnly => "gitoxide-only",
        }
    }

    /// The backend `name` names, in any case.
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Git, Self::Gitoxide, Self::GitoxideOnly]
            .into_iter()
            .find(|backend| name.eq_ignore_ascii_case(backend.name()))
    }

    /// The backend this process uses for a repository with `config`.
    ///
    /// That's the one `GIT_LFS_BACKEND` or `lfs.gitBackend` names, and
    /// [`Git`](Self::Git) where they name none, or name gitoxide in a
    /// build without it.
    pub fn of(config: &Config) -> Self {
        choose(
            env_setting().as_deref(),
            config.get("lfs.gitbackend"),
            |_| {},
        )
    }
}

/// `GIT_LFS_BACKEND`, if it's set and not empty.
fn env_setting() -> Option<String> {
    std::env::var("GIT_LFS_BACKEND")
        .ok()
        .filter(|value| !value.is_empty())
}

/// Why the backend asked for isn't the one used.
#[derive(Debug, PartialEq, Eq)]
enum Unavailable<'a> {
    /// The value names no backend.
    Unknown { from: &'static str, value: &'a str },
    /// The backend isn't in this build.
    NotBuilt {
        from: &'static str,
        backend: GitBackend,
    },
}

/// The backend for the variable `env` and the setting `setting`, where
/// the variable wins. `unavailable` hears why it's [`GitBackend::Git`]
/// where they ask for another.
fn choose(
    env: Option<&str>,
    setting: Option<&str>,
    unavailable: impl FnOnce(Unavailable<'_>),
) -> GitBackend {
    let (from, value) = match (env, setting) {
        (Some(value), _) => ("GIT_LFS_BACKEND", value),
        (None, Some(value)) => ("lfs.gitBackend", value),
        (None, None) => return GitBackend::Git,
    };
    let Some(backend) = GitBackend::from_name(value) else {
        unavailable(Unavailable::Unknown { from, value });
        return GitBackend::Git;
    };
    if backend != GitBackend::Git && !cfg!(feature = "gitoxide") {
        unavailable(Unavailable::NotBuilt { from, backend });
        return GitBackend::Git;
    }
    backend
}

/// Warn, once in this process, if `config` or `GIT_LFS_BACKEND` asks for
/// a backend that isn't used.
pub(crate) fn warn_unavailable(config: &Config) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let env = env_setting();
    choose(env.as_deref(), config.get("lfs.gitbackend"), |why| {
        WARNED.call_once(|| match why {
            Unavailable::Unknown { from, value } => log::warn!(
                "warning: {from} is {value:?}, which isn't git, gitoxide or \
                 gitoxide-only. Using git."
            ),
            Unavailable::NotBuilt { from, backend } => log::warn!(
                "warning: {from} asks for {}, but this Git LFS was built \
                 without gitoxide. Using git.",
                backend.name()
            ),
        });
    });
}

/// The operations this crate needs from Git, for one directory.
///
/// The directory is the one the backend was made for, which needn't be
/// in a repository. An operation that needs a repository is only asked
/// for once [`layout`](Self::layout) has found one.
///
/// A path given to an operation, or returned by one, is relative to the
/// root of the working tree, unless the operation says otherwise.
pub(crate) trait Backend: fmt::Debug + Send + Sync {
    /// The directories of the repository containing the directory.
    ///
    /// Errors with [`Error::NotARepository`] outside a repository, and
    /// with [`Error::FindRepository`] if the backend can't look.
    fn layout(&self) -> Result<Layout, Error>;

    /// Whether the current directory is inside the working tree. `None`
    /// if the backend can't tell, as outside a repository.
    fn inside_work_tree(&self) -> Option<bool>;

    /// Whether the current directory is inside the Git directory. `None`
    /// if the backend can't tell, as outside a repository.
    fn inside_git_dir(&self) -> Option<bool>;

    /// The current directory relative to the root of the working tree,
    /// with a trailing `/`. Empty at the root.
    fn prefix(&self) -> Option<String>;

    /// The ID of the empty tree in the repository's hash algorithm.
    fn empty_tree(&self) -> Result<String, BackendError>;

    /// Git's config, with includes, in the order Git reads it.
    ///
    /// Outside a repository that's the global and system config.
    fn config(&self) -> Result<ConfigList, BackendError>;

    /// The config file at `path`, with includes.
    fn config_file(&self, path: &Path) -> Result<ConfigList, BackendError>;

    /// A blob read as a config file, with includes, such as
    /// `:.lfsconfig` for the index or `HEAD:.lfsconfig`.
    ///
    /// `None` if the blob or the ref doesn't exist or can't be parsed.
    fn config_blob(&self, revision: &str) -> Result<Option<ConfigList>, BackendError>;

    /// The short name of the branch `HEAD` points at. `None` when it's
    /// detached.
    fn current_branch(&self) -> Result<Option<String>, BackendError>;

    /// The names of the remotes, in the order Git lists them.
    fn remotes(&self) -> Result<Vec<String>, BackendError>;

    /// The value of `key` in the config file `scope` names.
    ///
    /// `None` if the key isn't set or the file can't be read.
    fn config_get(&self, scope: &ConfigScope, key: &str) -> Result<Option<String>, BackendError>;

    /// Set `key` to `value` in the config file `scope` names, replacing
    /// every value it had.
    fn config_set(&self, scope: &ConfigScope, key: &str, value: &str) -> Result<(), BackendError>;

    /// Remove every value of `key` from the config file `scope` names.
    /// Nothing to remove isn't an error.
    fn config_unset(&self, scope: &ConfigScope, key: &str) -> Result<(), BackendError>;

    /// Each key in Git's config that matches the regular expression
    /// `pattern`, with its value, in the order Git reads them.
    fn config_matching(&self, pattern: &str) -> Result<Vec<(String, String)>, BackendError>;

    /// The ID of the object that `rev` names. `None` if it names none.
    fn resolve(&self, rev: &OsStr) -> Result<Option<String>, BackendError>;

    /// The full name of the ref that `rev` means, such as
    /// `refs/heads/main` for `main`, or its short name with `short`.
    ///
    /// Empty for a revision that isn't a ref, and `None` if `rev` names
    /// nothing or is ambiguous.
    fn ref_name(&self, rev: &str, short: bool) -> Result<Option<String>, BackendError>;

    /// The full name of the ref that `name` means, with its bytes kept,
    /// even when a file has the same name.
    ///
    /// Empty when `name` isn't a ref, or when several refs match.
    fn full_ref_name(&self, name: &OsStr) -> Result<Vec<u8>, BackendError>;

    /// Whether there is a ref with the full name `name`.
    fn ref_exists(&self, name: &OsStr) -> Result<bool, BackendError>;

    /// Point the ref `name` at `new`, if it points at `old` now.
    fn update_ref(&self, name: &OsStr, new: &str, old: &str) -> Result<(), BackendError>;

    /// The refs whose names start with one of `prefixes`, or every ref
    /// if there are none, sorted by name.
    fn refs(&self, prefixes: &[&str]) -> Result<Vec<Ref>, BackendError>;

    /// Every ref with the committer time of its commit, in seconds since
    /// the Unix epoch, newest first. A ref that doesn't point at a
    /// commit has no time.
    fn refs_by_date(&self) -> Result<Vec<(String, String, Option<i64>)>, BackendError>;

    /// The committer time of the commit that `rev` names, in seconds
    /// since the Unix epoch. `None` if it names none.
    fn committer_time(&self, rev: &str) -> Result<Option<i64>, BackendError>;

    /// The remote-tracking branches that contain `commit`, such as
    /// `origin/main`, in Git's order.
    fn remote_branches_containing(&self, commit: &str) -> Result<Vec<String>, BackendError>;

    /// The main worktree, unless the repository is bare, and every
    /// linked worktree.
    fn worktrees(&self) -> Result<Vec<WorktreeEntry>, BackendError>;

    /// A reader of object headers, for many objects.
    fn header_reader(&self) -> Result<Box<dyn HeaderReader>, BackendError>;

    /// A reader of whole objects, for many objects.
    fn object_reader(&self) -> Result<Box<dyn ObjectReader>, BackendError>;

    /// Whether the object `id` is in the repository.
    fn object_exists(&self, id: &str) -> Result<bool, BackendError>;

    /// Give `consume` the content of object `id`, which must be of type
    /// `kind`, such as `blob` or `tag`, as it's read.
    ///
    /// An error from `consume` is a failure to read the object.
    fn read_object(
        &self,
        kind: &str,
        id: &str,
        consume: &mut dyn FnMut(&mut dyn Read) -> io::Result<()>,
    ) -> Result<(), BackendError>;

    /// Write `content` as an object of type `kind`, and return its ID.
    fn write_object(&self, kind: &str, content: &[u8]) -> Result<String, BackendError>;

    /// Whether the repository names objects by SHA-256.
    fn uses_sha256(&self) -> Result<bool, BackendError>;

    /// The entry for `path` in the tree of `treeish`, or `None` if it has
    /// none.
    fn tree_entry(&self, treeish: &OsStr, path: &str) -> Result<Option<TreeEntry>, BackendError>;

    /// Every blob in the tree of `treeish` and the trees under it, with its
    /// size. A blob that isn't in the repository is left out.
    fn tree_blobs(&self, treeish: &str) -> Result<Vec<TreeBlob>, BackendError>;

    /// The entries of the index whose path has the attribute `attr` set
    /// to `value`: each one's mode, such as `100644`, its ID and its path.
    fn index_entries_with_attr(
        &self,
        attr: &str,
        value: &str,
    ) -> Result<Vec<(String, String, PathBuf)>, BackendError>;

    /// How the index differs from `treeish`, or with `cached` false, how
    /// the working tree does.
    ///
    /// With `renames`, a rename is one entry. Without `lfs_filter`, the
    /// LFS filter isn't run on files whose content has to be hashed.
    fn diff_index(
        &self,
        treeish: &str,
        cached: bool,
        renames: bool,
        lfs_filter: bool,
    ) -> Result<Vec<DiffEntry>, BackendError>;

    /// Refresh the index's cached file information for `paths`, or for
    /// every file with `None`, so that a file whose content didn't change
    /// isn't taken for a modified one.
    ///
    /// A file that is still modified isn't an error.
    fn refresh_index(&self, paths: Option<&[PathBuf]>) -> Result<(), BackendError>;

    /// The paths in the index, or only those that `pathspec` matches,
    /// relative to the directory the backend was made for.
    ///
    /// A submodule is listed as its own path, without its contents.
    fn ls_files(&self, pathspec: Option<&OsStr>) -> Result<Vec<PathBuf>, BackendError>;

    /// The paths in the index that the exclude pattern `pattern`
    /// matches, as in a `.gitignore`, relative to the directory the
    /// backend was made for.
    fn ls_files_excluded(&self, pattern: &OsStr) -> Result<Vec<PathBuf>, BackendError>;

    /// The paths that differ between the commits `from` and `to`, or that
    /// `from` changed from its parent without `to`. A root commit lists
    /// all of its files.
    fn changed_files(&self, from: &str, to: Option<&str>) -> Result<Vec<PathBuf>, BackendError>;

    /// Whether any of `paths` has a staged or unstaged change, or is
    /// untracked.
    fn has_changes(&self, paths: &[&Path]) -> Result<bool, BackendError>;

    /// Whether any tracked file has a staged or unstaged change.
    fn has_tracked_changes(&self) -> Result<bool, BackendError>;

    /// Every object reachable from `include` and not from `exclude`,
    /// within `limits`: commits, then trees and blobs with their paths.
    fn rev_list_objects(
        &self,
        include: &[&str],
        exclude: &[&str],
        limits: &Limits,
    ) -> Result<Vec<RevListEntry>, BackendError>;

    /// The commits that `include` reaches and `exclude` doesn't, newest
    /// first. An include can be a range, such as `a..b`.
    fn commits(
        &self,
        include: &[OsString],
        exclude: &[OsString],
    ) -> Result<Vec<String>, BackendError>;

    /// Every path changed by a commit that `include` reaches and that
    /// `exclude` doesn't, within `limits`, sorted, each once.
    fn changed_paths(
        &self,
        include: &[&str],
        exclude: &[&str],
        limits: &Limits,
    ) -> Result<Vec<String>, BackendError>;

    /// The IDs of the commits in the reflog of `name`, newest first.
    fn reflog(&self, name: &str) -> Result<Vec<String>, BackendError>;

    /// The pointers on the `side` of the diffs of the commits `revs`
    /// selects, committed since `since`, in seconds since the Unix epoch.
    ///
    /// With `first_parent`, a merge is diffed against its first parent,
    /// and otherwise not at all.
    fn log_pointers(
        &self,
        revs: &[String],
        since: Option<i64>,
        first_parent: bool,
        side: DiffSide,
    ) -> Result<LogPointers, BackendError>;

    /// What `git version` prints, such as `git version 2.39.5`. `None` if
    /// Git can't be run.
    fn git_version(&self) -> Option<String>;

    /// The absolute Git directory of the repository at `path`, found
    /// without the `GIT_*` variables, which point at this one.
    fn git_dir_at(&self, path: &Path) -> Result<PathBuf, BackendError>;

    /// What `git var GIT_ATTR_SYSTEM` prints, the path of the system
    /// attributes file. `None` where Git is older than 2.42 and has no
    /// such variable.
    fn system_attributes_var(&self) -> Option<String>;

    /// Whether `name` is a configured remote.
    fn remote_exists(&self, name: &str) -> bool;

    /// What `git ls-remote --tags` lists for `remote`: an object ID and a
    /// ref name per line, with a tab between.
    fn remote_tags(&self, remote: &str) -> Result<String, BackendError>;

    /// Fetch each of `remotes`.
    fn fetch(&self, remotes: &[String]) -> Result<(), BackendError>;

    /// Run `git clone <args>`, with each of `config` set through `-c`,
    /// and Git's output going to ours.
    fn clone_repository(
        &self,
        config: &[&str],
        args: &[String],
    ) -> Result<ExitStatus, BackendError>;

    /// Run `command` in each submodule, and in theirs, with the output
    /// going to ours.
    fn submodule_foreach(&self, command: &str) -> Result<ExitStatus, BackendError>;

    /// Start `git fast-export` for the commits that `include` reaches and
    /// `exclude` doesn't, with its stdout and stderr piped.
    fn fast_export(
        &self,
        include: &[OsString],
        exclude: &[OsString],
    ) -> Result<(Child, GitCommand), BackendError>;

    /// Start `git fast-import --force`, with its stdin and stderr piped,
    /// to write its marks to `marks` if that's given.
    fn fast_import(&self, marks: Option<&Path>) -> Result<(Child, GitCommand), BackendError>;

    /// Check out `HEAD` over the working tree and the index.
    fn checkout_head(&self) -> Result<(), BackendError>;

    /// Stage `paths`.
    fn add(&self, paths: &[OsString]) -> Result<(), BackendError>;

    /// Whether the index differs from `HEAD` in any of `paths`.
    fn has_staged_changes(&self, paths: &[OsString]) -> Result<bool, BackendError>;

    /// Commit `paths` as they are in the working tree, with `message`.
    fn commit_only(&self, message: &OsStr, paths: &[OsString]) -> Result<(), BackendError>;
}

/// Which side of a diff to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffSide {
    /// The file after the commit.
    Added,
    /// The file before the commit.
    Removed,
}

/// The pointers [`Backend::log_pointers`] found.
pub(crate) struct LogPointers {
    pub(crate) entries: Vec<PointerEntry>,
    /// Why the walk failed, after finding [`entries`](Self::entries).
    pub(crate) failure: Option<CommandError>,
}

/// Reads the headers of many objects, one after another.
pub(crate) trait HeaderReader: Send {
    /// The type and size of the object `name` names.
    fn header(&mut self, name: &str) -> Result<CatFileHeader, BackendError>;
}

/// Reads many objects, one after another.
pub(crate) trait ObjectReader: Send {
    /// The object `name` names, if it's smaller than `limit` bytes.
    ///
    /// `None` if it's missing or isn't that small.
    fn read(&mut self, name: &str, limit: Option<u64>)
    -> Result<Option<BlobContent>, BackendError>;

    /// Read the object `name` names with `consume`, given its type and its
    /// content as it's read. Returns whether the object exists.
    ///
    /// The content `consume` leaves unread is skipped.
    fn read_with(&mut self, name: &str, consume: Consume<'_>) -> Result<bool, BackendError>;
}

/// What [`ObjectReader::read_with`] calls with an object's type and
/// content.
pub(crate) type Consume<'a> = &'a mut dyn FnMut(&str, &mut dyn Read);

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(env: Option<&str>, setting: Option<&str>) -> (GitBackend, Option<String>) {
        let mut why = None;
        let backend = choose(env, setting, |u| why = Some(format!("{u:?}")));
        (backend, why)
    }

    #[test]
    fn the_variable_wins_over_the_setting() {
        assert_eq!(chosen(None, None), (GitBackend::Git, None));
        assert_eq!(chosen(Some("git"), Some("gitoxide")).0, GitBackend::Git);
        if cfg!(feature = "gitoxide") {
            assert_eq!(
                chosen(None, Some("Gitoxide-Only")).0,
                GitBackend::GitoxideOnly
            );
            assert_eq!(
                chosen(Some("gitoxide"), Some("git")).0,
                GitBackend::Gitoxide
            );
        }
    }

    #[test]
    fn an_unknown_value_is_git() {
        let (backend, why) = chosen(None, Some("libgit2"));
        assert_eq!(backend, GitBackend::Git);
        assert_eq!(
            why.as_deref(),
            Some(r#"Unknown { from: "lfs.gitBackend", value: "libgit2" }"#)
        );
    }

    #[cfg(not(feature = "gitoxide"))]
    #[test]
    fn gitoxide_is_git_without_the_feature() {
        let (backend, why) = chosen(Some("gitoxide"), None);
        assert_eq!(backend, GitBackend::Git);
        assert_eq!(
            why.as_deref(),
            Some(r#"NotBuilt { from: "GIT_LFS_BACKEND", backend: Gitoxide }"#)
        );
    }
}
