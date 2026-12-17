//! A backend that reads the repository with gix, and runs `git` for
//! what it doesn't cover.
//!
//! The modules here return a [`GixError`] where gix can't give Git's
//! answer, and [`or_git`] hands the work to [`Shell`] then.

use std::error::Error as _;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::Arc;

use gix::error::{Class, ResultExt as _};

mod config;
mod config_write;
mod diff_index;
mod index;
mod log_scan;
mod nogit;
mod objects;
#[cfg(test)]
mod parity;
mod refs;
mod rev_list;
mod status;
mod tree_diff;

use super::{Backend, DiffSide, HeaderReader, LogPointers, ObjectReader, Shell};
use crate::config::{ConfigList, ConfigScope};
use crate::diff_index::DiffEntry;
use crate::object::TreeEntry;
use crate::refs::{Ref, WorktreeEntry};
use crate::repo::Layout;
use crate::rev_list::{Limits, RevListEntry};
use crate::scanner::TreeBlob;
use crate::{BackendError, Error, GitBackend, GitCommand, GixError, Unsupported};

/// Git's message where there's no working tree.
const NO_WORK_TREE: &str = "fatal: this operation must be run in a work tree";

/// Say in the trace why `operation` goes to `git`.
fn trace_fallback(operation: &str, error: &GixError) {
    let mut why = error.to_string();
    let mut source = error.source();
    while let Some(e) = source {
        why.push_str(": ");
        why.push_str(&e.to_string());
        source = e.source();
    }
    log::trace!("gitoxide: {operation}: {why}");
}

/// A gix failure, as the kind of failure it is.
fn classify(error: gix::Error) -> GixError {
    let class = error.dominant_class();
    let io_kind = error.downcast_any_ref::<io::Error>().map(io::Error::kind);
    let source = Arc::new(error);
    match (class, io_kind) {
        (Some(Class::Unsupported), _) => GixError::Unsupported {
            what: Unsupported::Repository,
            source: Some(source),
        },
        (Some(Class::Corruption), _) => GixError::Corrupt { source },
        (Some(Class::NotFound), None) => GixError::NotFound { source },
        (_, Some(kind)) => GixError::Io { kind, source },
        (Some(Class::PermissionDenied | Class::ResourceExhaustion(_) | Class::Retryable), None) => {
            GixError::Io {
                kind: io::ErrorKind::Other,
                source,
            }
        }
        _ => GixError::Other { source },
    }
}

/// An I/O failure while gix reads the repository.
fn io_error(error: io::Error) -> GixError {
    GixError::Io {
        kind: error.kind(),
        source: Arc::new(error),
    }
}

/// Classify the failure of a gix call.
trait OrGix<T> {
    fn or_gix(self) -> Result<T, GixError>;
}

impl<T, E: std::error::Error + Send + Sync + 'static> OrGix<T> for Result<T, E> {
    fn or_gix(self) -> Result<T, GixError> {
        self.or_error().map_err(classify)
    }
}

/// gix doesn't support `what`.
fn unsupported<T>(what: Unsupported) -> Result<T, GixError> {
    Err(GixError::unsupported(what))
}

/// The backend for `cwd`, and the layout of the repository there, if
/// [`GitBackend`] asks for gitoxide. `None` where the caller uses
/// [`Shell`]: the setting asks for `git`, or gix can't open the
/// repository and `git` may answer for it.
pub(crate) fn open(cwd: &Path) -> Option<(Arc<dyn Backend>, Result<Layout, Error>)> {
    let env = super::env_setting();
    let from_env = env.as_deref().map(|v| super::choose(Some(v), None, |_| {}));
    if from_env == Some(GitBackend::Git) {
        return None;
    }
    match Gitoxide::open(cwd) {
        Ok((mut gitoxide, layout)) => {
            let setting = gitoxide
                .repo
                .to_thread_local()
                .config_snapshot()
                .string("lfs.gitBackend")
                .map(|value| gix::bstr::ByteSlice::to_str_lossy(value.as_slice()).into_owned());
            let backend =
                from_env.unwrap_or_else(|| super::choose(None, setting.as_deref(), |_| {}));
            gitoxide.falls_back = match backend {
                GitBackend::Gitoxide => true,
                GitBackend::GitoxideOnly => false,
                _ => return None,
            };
            Some((Arc::new(gitoxide), Ok(layout)))
        }
        Err(refused) => {
            let backend = from_env
                .unwrap_or_else(|| super::choose(None, nogit::setting().as_deref(), |_| {}));
            if backend != GitBackend::GitoxideOnly {
                if backend == GitBackend::Gitoxide
                    && let Refused::Unsupported(e) = &refused
                {
                    trace_fallback("open", e);
                }
                return None;
            }
            let layout = match refused {
                Refused::NotARepository => Err(Error::NotARepository(NOT_A_REPOSITORY.to_owned())),
                Refused::Unsupported(e) => Err(Error::FindRepository { source: e.into() }),
            };
            let backend = nogit::NoGit {
                layout: layout.clone(),
            };
            Some((Arc::new(backend), layout))
        }
    }
}

/// Git's message outside a repository.
const NOT_A_REPOSITORY: &str =
    "fatal: not a git repository (or any of the parent directories): .git";

/// Why gix didn't open a repository.
#[derive(Debug)]
enum Refused {
    /// There's none.
    NotARepository,
    /// gix can't read it the way Git does.
    Unsupported(GixError),
}

/// Reads with gix, and hands everything else to [`Shell`], or with
/// `gitoxide-only`, refuses it.
#[derive(Debug)]
pub(crate) struct Gitoxide {
    repo: gix::ThreadSafeRepository,
    layout: Layout,
    shell: Shell,
    /// Whether to run `git` where gix can't do something.
    falls_back: bool,
    /// The directory the backend is for, with symlinks resolved.
    cwd: PathBuf,
    /// Whether this is a partial clone, where Git fetches a missing
    /// object, and gix doesn't.
    promisor: bool,
    /// Whether the directory is the root of the working tree, which
    /// `git ls-tree` takes paths from.
    at_top: bool,
}

impl Gitoxide {
    /// A backend for the repository containing `cwd`, which hands what
    /// gix can't do to `git`, and its layout.
    ///
    /// Refused if there's no repository, or it's a kind of repository gix
    /// doesn't read the way Git does.
    fn open(cwd: &Path) -> Result<(Self, Layout), Refused> {
        let unsupported = |what| Err(Refused::Unsupported(GixError::unsupported(what)));
        // gix doesn't read these, so it would look in the wrong place.
        for name in [
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
        ] {
            if std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
                return unsupported(Unsupported::Variable(name));
            }
        }
        let Some(parameters) = config::parameters() else {
            return unsupported(Unsupported::Variable("GIT_CONFIG_PARAMETERS"));
        };
        let repo = match gix::ThreadSafeRepository::discover_with_environment_overrides_opts(
            cwd,
            Default::default(),
            |options, _| options.cli_overrides(parameters),
        ) {
            Ok(repo) => repo,
            Err(e) => {
                use gix::discover::upwards::Error::*;
                return Err(
                    match e.downcast_any_ref::<gix::discover::upwards::Error>() {
                        Some(
                            NoGitRepository { .. }
                            | NoGitRepositoryWithinCeiling { .. }
                            | NoGitRepositoryWithinFs { .. },
                        ) => Refused::NotARepository,
                        _ => Refused::Unsupported(classify(e)),
                    },
                );
            }
        };
        let local = repo.to_thread_local();
        // Git refuses a repository it doesn't trust, which gix would open
        // with part of its config.
        if local.git_dir_trust() != gix::sec::Trust::Full {
            return unsupported(Unsupported::Operation("a repository it doesn't trust"));
        }
        let refs = local.config_snapshot().string("extensions.refStorage");
        if refs.is_some_and(|value| !value.eq_ignore_ascii_case(b"files")) {
            return unsupported(Unsupported::Operation("refs in the reftable format"));
        }
        let real = |path: &Path| {
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            };
            std::fs::canonicalize(&path).unwrap_or_else(|_| crate::path::clean(&path))
        };
        // Git refuses a working tree that doesn't exist, such as a
        // relative `GIT_WORK_TREE` that names nothing from here.
        if let Some(root) = local.workdir()
            && !cwd.join(root).is_dir()
        {
            return unsupported(Unsupported::Operation("a working tree that doesn't exist"));
        }
        let git_dir = real(local.git_dir());
        // A linked worktree of a bare repository has a working tree,
        // though the shared `core.bare` is true.
        let bare = local.workdir().is_none();
        // Inside the Git directory there's no working tree, unless one
        // is set explicitly.
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        let explicit =
            set("GIT_WORK_TREE") || local.config_snapshot().string("core.worktree").is_some();
        // With `GIT_DIR` alone, Git takes the current directory as the
        // root of the working tree.
        let root = match local.workdir() {
            Some(_) if set("GIT_DIR") && !explicit => Some(cwd),
            root => root,
        };
        let work_tree = match root {
            Some(root) if explicit || !real(cwd).starts_with(&git_dir) => Ok(real(root)),
            _ => Err(Error::NoWorkTree(NO_WORK_TREE.to_owned())),
        };
        let layout = Layout {
            git_dir,
            common_dir: real(local.common_dir()),
            bare,
            work_tree,
        };
        let top = layout.work_tree.as_ref().unwrap_or(&layout.git_dir).clone();
        let config = local.config_snapshot();
        let promisor = config.string("extensions.partialClone").is_some()
            || local
                .remote_names()
                .iter()
                .any(|name| config.boolean(&format!("remote.{name}.promisor")) == Some(true));
        let backend = Self {
            at_top: real(cwd) == top,
            cwd: real(cwd),
            repo,
            layout: layout.clone(),
            shell: Shell::new(cwd, &top),
            falls_back: true,
            promisor,
        };
        Ok((backend, layout))
    }
}

impl Gitoxide {
    /// The config file `scope` names, as `git config` finds it to read or
    /// write.
    ///
    /// Unsupported where Git might pick another: where `GIT_CONFIG` is
    /// set, which Git refuses with a scope, for the system file unless
    /// `GIT_CONFIG_SYSTEM` names it, for the worktree's file, for `-`,
    /// which is standard input, and where the global file depends on a
    /// relative path or a missing `HOME`.
    fn config_path(&self, scope: &ConfigScope) -> Result<PathBuf, GixError> {
        if std::env::var_os("GIT_CONFIG").is_some() {
            return unsupported(Unsupported::Variable("GIT_CONFIG"));
        }
        let absolute = |path: PathBuf| {
            if path.is_absolute() {
                Ok(path)
            } else {
                unsupported(Unsupported::Config)
            }
        };
        let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        match scope {
            ConfigScope::Local => Ok(self.layout.common_dir.join("config")),
            // Git reads and refuses to write standard input.
            ConfigScope::File(path) if path == "-" => {
                unsupported(Unsupported::Operation("config from standard input"))
            }
            ConfigScope::File(path) => Ok(self.cwd.join(path)),
            ConfigScope::System => match var("GIT_CONFIG_SYSTEM") {
                Some(path) => absolute(path.into()),
                None => unsupported(Unsupported::Variable("GIT_CONFIG_SYSTEM")),
            },
            ConfigScope::Worktree => unsupported(Unsupported::Operation("worktree config")),
            ConfigScope::Global => {
                if let Some(path) = std::env::var_os("GIT_CONFIG_GLOBAL") {
                    return absolute(path.into());
                }
                let Some(home) = var("HOME") else {
                    return unsupported(Unsupported::Variable("HOME"));
                };
                let home = absolute(home.into())?;
                let user = home.join(".gitconfig");
                let xdg = match var("XDG_CONFIG_HOME") {
                    Some(dir) => absolute(dir.into())?.join("git/config"),
                    None => home.join(".config/git/config"),
                };
                // Git writes to `~/.gitconfig`, unless only the XDG file
                // can be read.
                let readable = |path: &Path| std::fs::File::open(path).is_ok();
                Ok(if !readable(&user) && readable(&xdg) {
                    xdg
                } else {
                    user
                })
            }
        }
    }

    /// gix's answer, or where gix failed, `git`'s, if this falls back.
    fn or_git<T>(
        &self,
        operation: &str,
        gix: Result<T, GixError>,
        git: impl FnOnce() -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        gix.or_else(|e| {
            if !self.falls_back {
                return Err(e.into());
            }
            trace_fallback(operation, &e);
            git()
        })
    }

    /// The backend that runs `git`, for `what`, which gix can't do.
    /// Refused if this doesn't fall back.
    fn git(&self, what: &'static str) -> Result<&Shell, BackendError> {
        if self.falls_back {
            Ok(&self.shell)
        } else {
            Err(GixError::unsupported(Unsupported::Operation(what)).into())
        }
    }
}

impl Backend for Gitoxide {
    fn layout(&self) -> Result<Layout, Error> {
        Ok(self.layout.clone())
    }

    fn inside_work_tree(&self) -> Option<bool> {
        Some(
            self.layout
                .work_tree
                .as_ref()
                .is_ok_and(|root| self.cwd.starts_with(root)),
        )
    }

    fn inside_git_dir(&self) -> Option<bool> {
        Some(self.cwd.starts_with(&self.layout.git_dir))
    }

    fn prefix(&self) -> Option<String> {
        let Ok(root) = &self.layout.work_tree else {
            return Some(String::new());
        };
        let Ok(rel) = self.cwd.strip_prefix(root) else {
            return Some(String::new());
        };
        let mut prefix = String::new();
        for part in rel.components() {
            prefix.push_str(&part.as_os_str().to_string_lossy());
            prefix.push('/');
        }
        Some(prefix)
    }

    fn empty_tree(&self) -> Result<String, BackendError> {
        let hash = self.repo.to_thread_local().object_hash();
        Ok(gix::ObjectId::empty_tree(hash).to_hex().to_string())
    }

    fn config(&self) -> Result<ConfigList, BackendError> {
        Ok(config::list(
            self.repo.to_thread_local().config_snapshot().plumbing(),
        ))
    }

    fn config_file(&self, path: &Path) -> Result<ConfigList, BackendError> {
        // Git says why a file can't be read or parsed.
        let entries = std::fs::read(path)
            .map_err(io_error)
            .and_then(|bytes| config::parse(&bytes));
        self.or_git("config --file", entries, || self.shell.config_file(path))
    }

    fn config_blob(&self, revision: &str) -> Result<Option<ConfigList>, BackendError> {
        let entries = config::blob(&self.repo.to_thread_local(), revision);
        self.or_git("config --blob", entries, || {
            self.shell.config_blob(revision)
        })
    }

    fn current_branch(&self) -> Result<Option<String>, BackendError> {
        let branch = refs::current_branch(&self.repo.to_thread_local());
        self.or_git("symbolic-ref HEAD", branch, || self.shell.current_branch())
    }

    fn remotes(&self) -> Result<Vec<String>, BackendError> {
        Ok(refs::remotes(&self.repo.to_thread_local()))
    }

    fn config_get(&self, scope: &ConfigScope, key: &str) -> Result<Option<String>, BackendError> {
        let value = self
            .config_path(scope)
            .and_then(|path| config::file_value(&path, key));
        self.or_git("config --get", value, || self.shell.config_get(scope, key))
    }

    fn config_set(&self, scope: &ConfigScope, key: &str, value: &str) -> Result<(), BackendError> {
        let written = self
            .config_path(scope)
            .and_then(|path| config_write::set(&path, key, Some(value)));
        self.or_git("config --replace-all", written, || {
            self.shell.config_set(scope, key, value)
        })
    }

    fn config_unset(&self, scope: &ConfigScope, key: &str) -> Result<(), BackendError> {
        let written = self
            .config_path(scope)
            .and_then(|path| config_write::set(&path, key, None));
        self.or_git("config --unset-all", written, || {
            self.shell.config_unset(scope, key)
        })
    }

    fn resolve(&self, rev: &OsStr) -> Result<Option<String>, BackendError> {
        let id = refs::resolve(&self.repo.to_thread_local(), rev);
        self.or_git("rev-parse", id, || self.shell.resolve(rev))
    }

    fn ref_name(&self, rev: &str, short: bool) -> Result<Option<String>, BackendError> {
        let name = refs::ref_name(&self.repo.to_thread_local(), rev, short);
        self.or_git("rev-parse --symbolic-full-name", name, || {
            self.shell.ref_name(rev, short)
        })
    }

    fn full_ref_name(&self, name: &OsStr) -> Result<Vec<u8>, BackendError> {
        let full = refs::full_name(&self.repo.to_thread_local(), name);
        self.or_git("rev-parse --symbolic-full-name", full, || {
            self.shell.full_ref_name(name)
        })
    }

    fn ref_exists(&self, name: &OsStr) -> Result<bool, BackendError> {
        let exists = refs::exists(&self.repo.to_thread_local(), name);
        self.or_git("show-ref", exists, || self.shell.ref_exists(name))
    }

    fn update_ref(&self, name: &OsStr, new: &str, old: &str) -> Result<(), BackendError> {
        let hooks = self.layout.common_dir.join("hooks");
        let updated = refs::update(&self.repo.to_thread_local(), &hooks, name, new, old);
        self.or_git("update-ref", updated, || {
            self.shell.update_ref(name, new, old)
        })
    }

    fn refs(&self, prefixes: &[&str]) -> Result<Vec<Ref>, BackendError> {
        let refs = refs::list(&self.repo.to_thread_local(), prefixes);
        self.or_git("for-each-ref", refs, || self.shell.refs(prefixes))
    }

    fn refs_by_date(&self) -> Result<Vec<(String, String, Option<i64>)>, BackendError> {
        let refs = refs::by_date(&self.repo.to_thread_local());
        self.or_git("for-each-ref --sort=-committerdate", refs, || {
            self.shell.refs_by_date()
        })
    }

    fn committer_time(&self, rev: &str) -> Result<Option<i64>, BackendError> {
        let time = refs::committer_time(&self.repo.to_thread_local(), rev);
        self.or_git("log -1 --format=%ct", time, || {
            self.shell.committer_time(rev)
        })
    }

    fn remote_branches_containing(&self, commit: &str) -> Result<Vec<String>, BackendError> {
        let branches = refs::remote_branches_containing(&self.repo.to_thread_local(), commit);
        self.or_git("branch -r --contains", branches, || {
            self.shell.remote_branches_containing(commit)
        })
    }

    fn worktrees(&self) -> Result<Vec<WorktreeEntry>, BackendError> {
        let worktrees = refs::worktrees(&self.repo.to_thread_local());
        self.or_git("worktree list", worktrees, || self.shell.worktrees())
    }

    fn header_reader(&self) -> Result<Box<dyn HeaderReader>, BackendError> {
        let repo = self.repo.to_thread_local();
        let shell = self.falls_back.then(|| self.shell.clone());
        Ok(Box::new(objects::Headers::new(repo, self.promisor, shell)))
    }

    fn object_reader(&self) -> Result<Box<dyn ObjectReader>, BackendError> {
        let repo = self.repo.to_thread_local();
        let shell = self.falls_back.then(|| self.shell.clone());
        Ok(Box::new(objects::Objects::new(repo, self.promisor, shell)))
    }

    fn object_exists(&self, id: &str) -> Result<bool, BackendError> {
        let exists = objects::exists(&self.repo.to_thread_local(), self.promisor, id);
        self.or_git("cat-file -e", exists, || self.shell.object_exists(id))
    }

    fn read_object(
        &self,
        kind: &str,
        id: &str,
        consume: &mut dyn FnMut(&mut dyn Read) -> io::Result<()>,
    ) -> Result<(), BackendError> {
        match objects::content(&self.repo.to_thread_local(), kind, id) {
            Ok(data) => Ok(consume(&mut data.as_slice()).map_err(io_error)?),
            Err(e) if !self.falls_back => Err(e.into()),
            Err(e) => {
                trace_fallback("cat-file", &e);
                self.shell.read_object(kind, id, consume)
            }
        }
    }

    fn write_object(&self, kind: &str, content: &[u8]) -> Result<String, BackendError> {
        let id = objects::write(&self.repo.to_thread_local(), kind, content);
        self.or_git("hash-object -w", id, || {
            self.shell.write_object(kind, content)
        })
    }

    fn uses_sha256(&self) -> Result<bool, BackendError> {
        Ok(self.repo.to_thread_local().object_hash() == gix::hash::Kind::Sha256)
    }

    fn tree_entry(&self, treeish: &OsStr, path: &str) -> Result<Option<TreeEntry>, BackendError> {
        // `git ls-tree` takes the path from the current directory.
        if !self.at_top {
            return self
                .git("tree paths outside the root of the working tree")?
                .tree_entry(treeish, path);
        }
        let entry = objects::tree_entry(&self.repo.to_thread_local(), treeish, path);
        self.or_git("ls-tree", entry, || self.shell.tree_entry(treeish, path))
    }

    fn tree_blobs(&self, treeish: &str) -> Result<Vec<TreeBlob>, BackendError> {
        let blobs = objects::tree_blobs(&self.repo.to_thread_local(), self.promisor, treeish);
        self.or_git("ls-tree -r", blobs, || self.shell.tree_blobs(treeish))
    }

    fn index_entries_with_attr(
        &self,
        attr: &str,
        value: &str,
    ) -> Result<Vec<(String, String, PathBuf)>, BackendError> {
        let entries = index::entries_with_attr(&self.repo.to_thread_local(), attr, value);
        self.or_git("ls-files --stage", entries, || {
            self.shell.index_entries_with_attr(attr, value)
        })
    }

    fn diff_index(
        &self,
        treeish: &str,
        cached: bool,
        renames: bool,
        lfs_filter: bool,
    ) -> Result<Vec<DiffEntry>, BackendError> {
        let repo = self.repo.to_thread_local();
        let entries = diff_index::diff_index(repo, treeish, cached, renames, lfs_filter);
        self.or_git("diff-index", entries, || {
            self.shell.diff_index(treeish, cached, renames, lfs_filter)
        })
    }

    fn refresh_index(&self, paths: Option<&[PathBuf]>) -> Result<(), BackendError> {
        self.git("refreshing the index")?.refresh_index(paths)
    }

    fn ls_files(&self, pathspec: Option<&OsStr>) -> Result<Vec<PathBuf>, BackendError> {
        let prefix = self.prefix().unwrap_or_default();
        let files = index::ls_files(&self.repo.to_thread_local(), &prefix, pathspec);
        self.or_git("ls-files", files, || self.shell.ls_files(pathspec))
    }

    fn ls_files_excluded(&self, pattern: &OsStr) -> Result<Vec<PathBuf>, BackendError> {
        let prefix = self.prefix().unwrap_or_default();
        let files = index::ls_files_excluded(&self.repo.to_thread_local(), &prefix, pattern);
        self.or_git("ls-files --ignored", files, || {
            self.shell.ls_files_excluded(pattern)
        })
    }

    fn changed_files(&self, from: &str, to: Option<&str>) -> Result<Vec<PathBuf>, BackendError> {
        let files = tree_diff::changed_files(&self.repo.to_thread_local(), from, to);
        self.or_git("diff-tree", files, || self.shell.changed_files(from, to))
    }

    fn has_changes(&self, paths: &[&Path]) -> Result<bool, BackendError> {
        let changed = status::has_changes(&self.repo.to_thread_local(), Some(paths));
        self.or_git("status", changed, || self.shell.has_changes(paths))
    }

    fn has_tracked_changes(&self) -> Result<bool, BackendError> {
        let changed = status::has_changes(&self.repo.to_thread_local(), None);
        self.or_git("status --untracked-files=no", changed, || {
            self.shell.has_tracked_changes()
        })
    }

    fn rev_list_objects(
        &self,
        include: &[&str],
        exclude: &[&str],
        limits: &Limits,
    ) -> Result<Vec<RevListEntry>, BackendError> {
        let entries = rev_list::objects(&self.repo.to_thread_local(), include, exclude, limits);
        self.or_git("rev-list --objects", entries, || {
            self.shell.rev_list_objects(include, exclude, limits)
        })
    }

    fn commits(
        &self,
        include: &[OsString],
        exclude: &[OsString],
    ) -> Result<Vec<String>, BackendError> {
        let commits = rev_list::commits(&self.repo.to_thread_local(), include, exclude);
        self.or_git("rev-list", commits, || self.shell.commits(include, exclude))
    }

    fn changed_paths(
        &self,
        include: &[&str],
        exclude: &[&str],
        limits: &Limits,
    ) -> Result<Vec<String>, BackendError> {
        let repo = self.repo.to_thread_local();
        let paths = rev_list::changed_paths(&repo, include, exclude, limits);
        self.or_git("log --name-only", paths, || {
            self.shell.changed_paths(include, exclude, limits)
        })
    }

    fn reflog(&self, name: &str) -> Result<Vec<String>, BackendError> {
        let ids = refs::reflog(&self.repo.to_thread_local(), name);
        self.or_git("log -g", ids, || self.shell.reflog(name))
    }

    fn log_pointers(
        &self,
        revs: &[String],
        since: Option<i64>,
        first_parent: bool,
        side: DiffSide,
    ) -> Result<LogPointers, BackendError> {
        let repo = self.repo.to_thread_local();
        let entries =
            log_scan::pointers(&repo, revs, since, first_parent, side).map(|entries| LogPointers {
                entries,
                failure: None,
            });
        self.or_git("log -p", entries, || {
            self.shell.log_pointers(revs, since, first_parent, side)
        })
    }

    fn git_version(&self) -> Option<String> {
        self.falls_back.then(|| self.shell.git_version()).flatten()
    }

    fn git_dir_at(&self, path: &Path) -> Result<PathBuf, BackendError> {
        self.git("finding another repository")?.git_dir_at(path)
    }

    fn system_attributes_var(&self) -> Option<String> {
        self.falls_back
            .then(|| self.shell.system_attributes_var())
            .flatten()
    }

    fn remote_exists(&self, name: &str) -> bool {
        // Git also reads remotes from `.git/remotes` and `.git/branches`,
        // which gix doesn't.
        let found = self
            .repo
            .to_thread_local()
            .find_remote(name)
            .is_ok_and(|remote| remote.url(gix::remote::Direction::Fetch).is_some());
        found || (self.falls_back && self.shell.remote_exists(name))
    }

    fn remote_tags(&self, remote: &str) -> Result<String, BackendError> {
        self.git("listing a remote\'s tags")?.remote_tags(remote)
    }

    fn fetch(&self, remotes: &[String]) -> Result<(), BackendError> {
        self.git("fetching")?.fetch(remotes)
    }

    fn clone_repository(
        &self,
        config: &[&str],
        args: &[String],
    ) -> Result<ExitStatus, BackendError> {
        self.git("cloning")?.clone_repository(config, args)
    }

    fn submodule_foreach(&self, command: &str) -> Result<ExitStatus, BackendError> {
        self.git("running a command in submodules")?
            .submodule_foreach(command)
    }

    fn fast_export(
        &self,
        include: &[OsString],
        exclude: &[OsString],
    ) -> Result<(Child, GitCommand), BackendError> {
        self.git("exporting history")?.fast_export(include, exclude)
    }

    fn fast_import(&self, marks: Option<&Path>) -> Result<(Child, GitCommand), BackendError> {
        self.git("importing history")?.fast_import(marks)
    }

    fn checkout_head(&self) -> Result<(), BackendError> {
        self.git("checking out")?.checkout_head()
    }

    fn add(&self, paths: &[OsString]) -> Result<(), BackendError> {
        self.git("staging files")?.add(paths)
    }

    fn has_staged_changes(&self, paths: &[OsString]) -> Result<bool, BackendError> {
        let staged = match self.inside_work_tree() {
            Some(true) => {
                let prefix = self.prefix().unwrap_or_default();
                index::has_staged_changes(&self.repo.to_thread_local(), &prefix, paths)
            }
            // Git says why it needs one.
            _ => unsupported(Unsupported::Operation(
                "a repository without a working tree",
            )),
        };
        self.or_git("diff --cached --quiet", staged, || {
            self.shell.has_staged_changes(paths)
        })
    }

    fn commit_only(&self, message: &OsStr, paths: &[OsString]) -> Result<(), BackendError> {
        self.git("committing")?.commit_only(message, paths)
    }
}

#[cfg(test)]
mod tests {
    use gix::error::tag;

    use super::*;

    fn classified(class: Class) -> GixError {
        let error = std::fmt::Error;
        Err::<(), _>(tag(error, class)).or_gix().unwrap_err()
    }

    #[test]
    fn a_class_picks_the_variant() {
        assert!(matches!(
            classified(Class::Unsupported),
            GixError::Unsupported {
                what: Unsupported::Repository,
                source: Some(_)
            }
        ));
        assert!(matches!(
            classified(Class::Corruption),
            GixError::Corrupt { .. }
        ));
        assert!(matches!(
            classified(Class::Validation),
            GixError::Other { .. }
        ));
        assert!(matches!(
            classified(Class::PermissionDenied),
            GixError::Io {
                kind: io::ErrorKind::Other,
                ..
            }
        ));
    }

    #[test]
    fn an_io_error_keeps_its_kind() {
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        assert!(matches!(
            Err::<(), _>(denied).or_gix(),
            Err(GixError::Io {
                kind: io::ErrorKind::PermissionDenied,
                ..
            })
        ));
        let missing = io::Error::from(io::ErrorKind::NotFound);
        assert!(matches!(
            Err::<(), _>(missing).or_gix(),
            Err(GixError::Io {
                kind: io::ErrorKind::NotFound,
                ..
            })
        ));
    }

    #[test]
    fn knows_where_the_directory_is_as_git_does() {
        use crate::tests::commit_helper::{commit_file, init_repo, run};
        let tmp = init_repo();
        commit_file(&tmp, "a.txt", b"a");
        let root = tmp.path();
        std::fs::create_dir_all(root.join("sub/dir")).unwrap();
        run(root, &["worktree", "add", "-q", "wt"]);
        std::fs::create_dir_all(root.join("wt/sub")).unwrap();
        let bare = tempfile::tempdir().unwrap();
        run(bare.path(), &["init", "-q", "--bare"]);
        for dir in [
            root.to_path_buf(),
            root.join("sub"),
            root.join("sub/dir"),
            root.join(".git"),
            root.join(".git/objects"),
            root.join("wt"),
            root.join("wt/sub"),
            bare.path().to_path_buf(),
        ] {
            let (gitoxide, _) = Gitoxide::open(&dir).unwrap();
            let shell = Shell::open(&dir).0;
            let shown = dir.display();
            assert_eq!(gitoxide.prefix(), shell.prefix(), "prefix in {shown}");
            assert_eq!(
                gitoxide.inside_work_tree(),
                shell.inside_work_tree(),
                "inside the working tree in {shown}"
            );
            assert_eq!(
                gitoxide.inside_git_dir(),
                shell.inside_git_dir(),
                "inside the Git directory in {shown}"
            );
        }
    }

    #[test]
    fn writes_config_where_git_does() {
        use crate::tests::commit_helper::init_repo;
        let tmp = init_repo();
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let (mut gitoxide, _) = Gitoxide::open(&sub).unwrap();
        gitoxide.falls_back = false;
        let shell = Shell::open(&sub).0;
        let relative = ConfigScope::File("rel".into());
        for (backend, value) in [(&gitoxide as &dyn Backend, "gix"), (&shell, "git")] {
            backend.config_set(&relative, "a.b", value).unwrap();
            backend
                .config_set(&ConfigScope::Local, "a.b", value)
                .unwrap();
            let read = |path: &Path| std::fs::read_to_string(path).unwrap();
            assert_eq!(read(&sub.join("rel")), format!("[a]\n\tb = {value}\n"));
            assert!(read(&tmp.path().join(".git/config")).ends_with(&format!("\tb = {value}\n")));
            backend.config_unset(&relative, "a.b").unwrap();
            backend.config_unset(&ConfigScope::Local, "a.b").unwrap();
            assert_eq!(read(&sub.join("rel")), "");
            assert!(!read(&tmp.path().join(".git/config")).contains("[a]"));
            // Nothing to remove isn't an error.
            backend.config_unset(&ConfigScope::Local, "a.b").unwrap();
        }
    }

    #[test]
    fn reads_config_where_git_does() {
        use crate::tests::commit_helper::{init_repo, run};
        let tmp = init_repo();
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(
            sub.join("rel"),
            "[a]\n\tb = one\n\tB = \" two \"\n[c \"D\"]\n\te = x\n",
        )
        .unwrap();
        std::fs::write(sub.join("included"), "[include]\n\tpath = rel\n").unwrap();
        run(tmp.path(), &["config", "a.b", "local"]);
        let (mut gitoxide, _) = Gitoxide::open(&sub).unwrap();
        let shell = Shell::open(&sub).0;
        let absolute = ConfigScope::File(sub.join("rel"));
        let scopes = [
            ConfigScope::File("rel".into()),
            absolute,
            ConfigScope::File("missing".into()),
            ConfigScope::Local,
        ];
        for scope in &scopes {
            for key in ["a.b", "A.B", "c.D.e", "c.d.e", "nothing.here", "nosection"] {
                gitoxide.falls_back = false;
                assert_eq!(
                    gitoxide.config_get(scope, key).unwrap(),
                    shell.config_get(scope, key).unwrap(),
                    "{key} in {scope:?}"
                );
            }
        }
        // Git reads what gix leaves to it.
        for scope in [ConfigScope::File("included".into()), ConfigScope::Worktree] {
            gitoxide.falls_back = false;
            assert!(gitoxide.config_get(&scope, "a.b").is_err(), "{scope:?}");
            gitoxide.falls_back = true;
            assert_eq!(
                gitoxide.config_get(&scope, "a.b").unwrap(),
                shell.config_get(&scope, "a.b").unwrap(),
                "{scope:?}"
            );
        }
        gitoxide.falls_back = false;
        assert!(
            gitoxide
                .config_get(&ConfigScope::File("-".into()), "a.b")
                .is_err()
        );
        assert!(
            gitoxide
                .config_set(&ConfigScope::File("-".into()), "a.b", "c")
                .is_err()
        );
        assert!(!sub.join("-").exists());
    }

    #[test]
    fn gitoxide_only_refuses_to_run_git() {
        use crate::tests::commit_helper::{commit_file, init_repo};
        let tmp = init_repo();
        commit_file(&tmp, "a.txt", b"a");
        let (mut gitoxide, _) = Gitoxide::open(tmp.path()).unwrap();
        gitoxide.falls_back = false;
        let refused = |e: BackendError| {
            matches!(
                e,
                BackendError::Gix(GixError::Unsupported {
                    what: Unsupported::Operation("refreshing the index"),
                    ..
                })
            )
        };
        assert!(refused(gitoxide.refresh_index(None).unwrap_err()));
        // gix writes config itself.
        gitoxide
            .config_set(&ConfigScope::Local, "a.b", "c")
            .unwrap();
        assert_eq!(
            gitoxide.config_get(&ConfigScope::Local, "a.b").unwrap(),
            Some("c".to_owned())
        );
        // Where gix fails, its own error, not `git`'s answer.
        assert!(matches!(
            gitoxide.resolve(OsStr::new("HEAD@{1}")),
            Err(BackendError::Gix(_))
        ));
        assert_eq!(gitoxide.git_version(), None);
        assert!(!gitoxide.remote_exists("origin"));
        // gix still answers what it can.
        assert!(gitoxide.resolve(OsStr::new("HEAD")).unwrap().is_some());
    }

    #[test]
    fn a_missing_object_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init(dir.path()).unwrap();
        let id = repo.object_hash().empty_blob();
        assert!(matches!(
            repo.find_object(id).or_gix(),
            Err(GixError::NotFound { .. })
        ));
    }

    /// The backend a directory gets, as its name in the debug output.
    fn backend_at(dir: &Path) -> String {
        let (backend, _) = crate::backend::open(dir);
        let shown = format!("{backend:?}");
        if shown.starts_with("Gitoxide") {
            let falls_back = shown.contains("falls_back: true");
            return format!("Gitoxide {}", if falls_back { "with git" } else { "only" });
        }
        shown.split([' ', '(', '{']).next().unwrap().to_owned()
    }

    /// Directories for the backend tests: a repository that asks for
    /// `gitoxide-only`, one that asks for nothing, and one outside both.
    fn backend_dirs() -> tempfile::TempDir {
        use crate::tests::commit_helper::run;
        let tmp = tempfile::tempdir().unwrap();
        for name in ["only", "plain"] {
            run(tmp.path(), &["init", "-q", name]);
        }
        run(
            &tmp.path().join("only"),
            &["config", "lfs.gitBackend", "gitoxide-only"],
        );
        std::fs::create_dir(tmp.path().join("outside")).unwrap();
        tmp
    }

    #[test]
    fn git_lfs_backend_wins_over_the_setting() {
        if !crate::tests::in_child(
            module_path!(),
            "git_lfs_backend_wins_over_the_setting",
            |c| {
                let tmp = backend_dirs();
                c.env("GIT_LFS_BACKEND", "gitoxide").env("DIRS", tmp.path());
                tmp
            },
        ) {
            return;
        }
        let dirs = PathBuf::from(std::env::var_os("DIRS").unwrap());
        assert_eq!(super::super::env_setting().as_deref(), Some("gitoxide"));
        assert_eq!(backend_at(&dirs.join("only")), "Gitoxide with git");
        assert_eq!(backend_at(&dirs.join("plain")), "Gitoxide with git");
        // Without a repository, gitoxide leaves it to `git`.
        assert_eq!(backend_at(&dirs.join("outside")), "Shell");
        let config = crate::Config::from_entries([], []);
        assert_eq!(GitBackend::of(&config), GitBackend::Gitoxide);
    }

    #[test]
    fn git_lfs_backend_can_ask_for_git() {
        if !crate::tests::in_child(module_path!(), "git_lfs_backend_can_ask_for_git", |c| {
            let tmp = backend_dirs();
            c.env("GIT_LFS_BACKEND", "git").env("DIRS", tmp.path());
            tmp
        }) {
            return;
        }
        let dirs = PathBuf::from(std::env::var_os("DIRS").unwrap());
        assert_eq!(backend_at(&dirs.join("only")), "Shell");
    }

    #[test]
    fn an_empty_git_lfs_backend_leaves_it_to_the_setting() {
        if !crate::tests::in_child(
            module_path!(),
            "an_empty_git_lfs_backend_leaves_it_to_the_setting",
            |c| {
                let tmp = backend_dirs();
                c.env("GIT_LFS_BACKEND", "").env("DIRS", tmp.path());
                tmp
            },
        ) {
            return;
        }
        let dirs = PathBuf::from(std::env::var_os("DIRS").unwrap());
        assert_eq!(super::super::env_setting(), None);
        assert_eq!(backend_at(&dirs.join("only")), "Gitoxide only");
        assert_eq!(backend_at(&dirs.join("plain")), "Shell");
        let setting = [("lfs.gitbackend".to_owned(), "gitoxide".to_owned())];
        let config = crate::Config::from_entries(setting, []);
        assert_eq!(GitBackend::of(&config), GitBackend::Gitoxide);
    }

    #[test]
    fn a_directory_outside_a_repository_is_not_one() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(
            Gitoxide::open(tmp.path()),
            Err(Refused::NotARepository)
        ));
    }

    #[test]
    fn refs_in_files_are_read_and_reftable_is_not() {
        let tmp = crate::tests::commit_helper::init_repo();
        let config = tmp.path().join(".git/config");
        let base = std::fs::read_to_string(&config).unwrap();
        let base = base.replace("repositoryformatversion = 0", "repositoryformatversion = 1");
        for (storage, opens) in [("FILES", true), ("reftable", false)] {
            let extension = format!("[extensions]\n\trefStorage = {storage}\n");
            std::fs::write(&config, format!("{base}{extension}")).unwrap();
            assert_eq!(Gitoxide::open(tmp.path()).is_ok(), opens, "{storage}");
        }
    }

    /// In a partial clone, Git fetches an object that's missing, so gix
    /// can't say it doesn't exist.
    #[test]
    fn a_missing_object_in_a_partial_clone_goes_to_git() {
        use crate::tests::commit_helper::{init_repo, run};
        let tmp = init_repo();
        let missing = "0".repeat(40);
        let gix = || {
            let (mut gitoxide, _) = Gitoxide::open(tmp.path()).unwrap();
            gitoxide.falls_back = false;
            gitoxide
        };
        assert!(!gix().object_exists(&missing).unwrap());
        run(tmp.path(), &["config", "remote.origin.url", "../nowhere"]);
        run(tmp.path(), &["config", "remote.origin.promisor", "true"]);
        assert!(gix().object_exists(&missing).is_err());
    }

    /// A config file that can't be read is left to `git`, which says why.
    #[test]
    fn an_unreadable_config_file_goes_to_git() {
        use crate::tests::commit_helper::init_repo;
        let tmp = init_repo();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        let (mut gitoxide, _) = Gitoxide::open(tmp.path()).unwrap();
        gitoxide.falls_back = false;
        let scope = ConfigScope::File("dir".into());
        assert!(gitoxide.config_get(&scope, "a.b").is_err());
        let scope = ConfigScope::File("missing".into());
        assert_eq!(gitoxide.config_get(&scope, "a.b").unwrap(), None);
    }

    /// Where gix and `git` find the repository and the working tree for
    /// the environment `vars` sets, run from `cwd` under a repository
    /// with a subdirectory `sub`.
    fn layout_in_child(test: &str, cwd: &str, vars: &[(&str, &str)]) {
        use crate::tests::commit_helper::{commit_file, init_repo};
        if !crate::tests::in_child(module_path!(), test, |c| {
            let tmp = init_repo();
            commit_file(&tmp, "a.txt", b"a");
            std::fs::create_dir(tmp.path().join("sub")).unwrap();
            let root = tmp.path().to_str().unwrap();
            c.env("ROOT", root);
            for (name, value) in vars {
                c.env(name, value.replace("$ROOT", root));
            }
            tmp
        }) {
            return;
        }
        let dir = PathBuf::from(std::env::var_os("ROOT").unwrap()).join(cwd);
        let (gitoxide, gix_layout) = Gitoxide::open(&dir).unwrap();
        let (shell, git_layout) = Shell::open(&dir);
        let git_layout = git_layout.unwrap();
        assert_eq!(gix_layout.git_dir, git_layout.git_dir);
        assert_eq!(gix_layout.work_tree.ok(), git_layout.work_tree.ok());
        assert_eq!(gitoxide.prefix(), shell.prefix());
        assert_eq!(gitoxide.inside_work_tree(), shell.inside_work_tree());
    }

    /// With `GIT_DIR` alone, the current directory is the working tree.
    #[test]
    fn git_dir_alone_makes_the_current_directory_the_work_tree() {
        layout_in_child(
            "git_dir_alone_makes_the_current_directory_the_work_tree",
            "sub",
            &[("GIT_DIR", "$ROOT/.git")],
        );
    }

    #[test]
    fn git_work_tree_sets_the_work_tree() {
        layout_in_child(
            "git_work_tree_sets_the_work_tree",
            "sub",
            &[("GIT_DIR", "$ROOT/.git"), ("GIT_WORK_TREE", "$ROOT")],
        );
    }

    /// Git refuses an empty `GIT_WORK_TREE`, and so does gix.
    #[test]
    fn an_empty_git_work_tree_is_refused() {
        if !crate::tests::in_child(module_path!(), "an_empty_git_work_tree_is_refused", |c| {
            let tmp = crate::tests::commit_helper::init_repo();
            c.env("ROOT", tmp.path())
                .env("GIT_DIR", tmp.path().join(".git"))
                .env("GIT_WORK_TREE", "");
            tmp
        }) {
            return;
        }
        let root = PathBuf::from(std::env::var_os("ROOT").unwrap());
        assert!(Gitoxide::open(&root).is_err());
        assert!(Shell::open(&root).1.is_err());
    }

    /// `core.worktree` sets the working tree even inside the Git
    /// directory, where there's none otherwise.
    #[test]
    fn core_worktree_sets_the_work_tree() {
        use crate::tests::commit_helper::{init_repo, run};
        let tmp = init_repo();
        let root = tmp.path().to_str().unwrap();
        run(tmp.path(), &["config", "core.worktree", root]);
        let dir = tmp.path().join(".git");
        let (gitoxide, gix_layout) = Gitoxide::open(&dir).unwrap();
        let (shell, git_layout) = Shell::open(&dir);
        assert_eq!(
            gix_layout.work_tree.ok(),
            git_layout.unwrap().work_tree.ok()
        );
        assert_eq!(gitoxide.inside_work_tree(), shell.inside_work_tree());
    }

    /// gix doesn't read `GIT_OBJECT_DIRECTORY`, so it leaves a repository
    /// to `git` where it's set, but not where it's empty.
    #[test]
    fn git_object_directory_goes_to_git() {
        if !crate::tests::in_child(module_path!(), "git_object_directory_goes_to_git", |c| {
            let tmp = crate::tests::commit_helper::init_repo();
            c.env("ROOT", tmp.path()).env("GIT_OBJECT_DIRECTORY", "");
            tmp
        }) {
            return;
        }
        let root = PathBuf::from(std::env::var_os("ROOT").unwrap());
        assert!(Gitoxide::open(&root).is_ok());
        let objects = root.join(".git/objects");
        // SAFETY: this process runs this test alone, on one thread.
        unsafe { std::env::set_var("GIT_OBJECT_DIRECTORY", objects) };
        assert!(matches!(
            Gitoxide::open(&root),
            Err(Refused::Unsupported(_))
        ));
    }

    /// The global config file is `~/.gitconfig`, unless only the one under
    /// `XDG_CONFIG_HOME` exists. An empty `XDG_CONFIG_HOME` is as if it
    /// weren't set.
    #[test]
    fn finds_the_global_config_as_git_does() {
        if !crate::tests::in_child(module_path!(), "finds_the_global_config_as_git_does", |c| {
            let tmp = crate::tests::commit_helper::init_repo();
            let home = tempfile::tempdir().unwrap();
            c.env("ROOT", tmp.path())
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", "");
            (tmp, home)
        }) {
            return;
        }
        let root = PathBuf::from(std::env::var_os("ROOT").unwrap());
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let xdg = home.join(".config/git/config");
        std::fs::create_dir_all(xdg.parent().unwrap()).unwrap();
        std::fs::write(&xdg, "[a]\n\tb = xdg\n").unwrap();
        let (mut gitoxide, _) = Gitoxide::open(&root).unwrap();
        gitoxide.falls_back = false;
        let shell = Shell::open(&root).0;
        let global = ConfigScope::Global;
        assert_eq!(
            gitoxide.config_get(&global, "a.b").unwrap().as_deref(),
            Some("xdg")
        );
        assert_eq!(
            gitoxide.config_get(&global, "a.b").unwrap(),
            shell.config_get(&global, "a.b").unwrap()
        );
        std::fs::write(home.join(".gitconfig"), "[a]\n\tb = home\n").unwrap();
        assert_eq!(
            gitoxide.config_get(&global, "a.b").unwrap().as_deref(),
            Some("home")
        );
        assert_eq!(
            gitoxide.config_get(&global, "a.b").unwrap(),
            shell.config_get(&global, "a.b").unwrap()
        );
    }
}
