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
mod diff_index;
mod index;
mod objects;
mod refs;

use super::{Backend, DiffSide, HeaderReader, LogPointers, ObjectReader, Shell};
use crate::config::{ConfigList, ConfigScope};
use crate::diff_index::DiffEntry;
use crate::object::TreeEntry;
use crate::refs::{Ref, WorktreeEntry};
use crate::repo::Layout;
use crate::rev_list::{Limits, RevListEntry};
use crate::{BackendError, Error, GitCommand, GixError, Unsupported};

/// Git's message where there's no working tree.
const NO_WORK_TREE: &str = "fatal: this operation must be run in a work tree";

/// gix's answer, or where gix failed, `git`'s.
fn or_git<T>(
    operation: &str,
    gix: Result<T, GixError>,
    git: impl FnOnce() -> Result<T, BackendError>,
) -> Result<T, BackendError> {
    gix.or_else(|e| {
        trace_fallback(operation, &e);
        git()
    })
}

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

/// Reads with gix, and hands everything else to [`Shell`].
#[derive(Debug)]
pub(crate) struct Gitoxide {
    repo: gix::ThreadSafeRepository,
    layout: Layout,
    shell: Shell,
    /// Whether this is a partial clone, where Git fetches a missing
    /// object, and gix doesn't.
    promisor: bool,
    /// Whether the directory is the root of the working tree, which
    /// `git ls-tree` takes paths from.
    at_top: bool,
}

impl Gitoxide {
    /// A backend for the repository containing `cwd`, and its layout.
    ///
    /// `None` if gix can't open it, or it's a kind of repository gix
    /// doesn't read the way Git does. The caller uses [`Shell`] then.
    pub(crate) fn open(cwd: &Path) -> Option<(Self, Layout)> {
        // gix doesn't read these, so it would look in the wrong place.
        for name in [
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
        ] {
            if std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
                log::trace!("gitoxide: {name} is set");
                return None;
            }
        }
        let Some(parameters) = config::parameters() else {
            log::trace!("gitoxide: can't parse GIT_CONFIG_PARAMETERS");
            return None;
        };
        let repo = match gix::ThreadSafeRepository::discover_with_environment_overrides_opts(
            cwd,
            Default::default(),
            |options, _| options.cli_overrides(parameters),
        ) {
            Ok(repo) => repo,
            Err(e) => {
                log::trace!("gitoxide: can't open {}: {e}", cwd.display());
                return None;
            }
        };
        let local = repo.to_thread_local();
        // Git refuses a repository it doesn't trust, which gix would open
        // with part of its config.
        if local.git_dir_trust() != gix::sec::Trust::Full {
            log::trace!("gitoxide: the repository isn't trusted");
            return None;
        }
        let refs = local.config_snapshot().string("extensions.refStorage");
        if refs.is_some_and(|value| !value.eq_ignore_ascii_case(b"files")) {
            log::trace!("gitoxide: refs in another format than files");
            return None;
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
            log::trace!("gitoxide: no working tree at {}", root.display());
            return None;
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
            repo,
            layout: layout.clone(),
            shell: Shell::new(cwd, &top),
            promisor,
        };
        Some((backend, layout))
    }
}

impl Backend for Gitoxide {
    fn layout(&self) -> Result<Layout, Error> {
        Ok(self.layout.clone())
    }

    fn inside_work_tree(&self) -> Option<bool> {
        self.shell.inside_work_tree()
    }

    fn inside_git_dir(&self) -> Option<bool> {
        self.shell.inside_git_dir()
    }

    fn prefix(&self) -> Option<String> {
        self.shell.prefix()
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
        or_git("config --file", entries, || self.shell.config_file(path))
    }

    fn config_blob(&self, revision: &str) -> Result<Option<ConfigList>, BackendError> {
        let entries = config::blob(&self.repo.to_thread_local(), revision);
        or_git("config --blob", entries, || {
            self.shell.config_blob(revision)
        })
    }

    fn current_branch(&self) -> Result<Option<String>, BackendError> {
        let branch = refs::current_branch(&self.repo.to_thread_local());
        or_git("symbolic-ref HEAD", branch, || self.shell.current_branch())
    }

    fn remotes(&self) -> Result<Vec<String>, BackendError> {
        Ok(refs::remotes(&self.repo.to_thread_local()))
    }

    fn config_get(&self, scope: &ConfigScope, key: &str) -> Result<Option<String>, BackendError> {
        if *scope != ConfigScope::Local {
            return self.shell.config_get(scope, key);
        }
        let value = config::local_value(&self.layout.common_dir, key);
        or_git("config --local --get", value, || {
            self.shell.config_get(scope, key)
        })
    }

    fn config_set(&self, scope: &ConfigScope, key: &str, value: &str) -> Result<(), BackendError> {
        self.shell.config_set(scope, key, value)
    }

    fn config_unset(&self, scope: &ConfigScope, key: &str) -> Result<(), BackendError> {
        self.shell.config_unset(scope, key)
    }

    fn config_matching(&self, pattern: &str) -> Result<Vec<(String, String)>, BackendError> {
        self.shell.config_matching(pattern)
    }

    fn resolve(&self, rev: &OsStr) -> Result<Option<String>, BackendError> {
        let id = refs::resolve(&self.repo.to_thread_local(), rev);
        or_git("rev-parse", id, || self.shell.resolve(rev))
    }

    fn ref_name(&self, rev: &str, short: bool) -> Result<Option<String>, BackendError> {
        self.shell.ref_name(rev, short)
    }

    fn full_ref_name(&self, name: &OsStr) -> Result<Vec<u8>, BackendError> {
        self.shell.full_ref_name(name)
    }

    fn ref_exists(&self, name: &OsStr) -> Result<bool, BackendError> {
        let exists = refs::exists(&self.repo.to_thread_local(), name);
        or_git("show-ref", exists, || self.shell.ref_exists(name))
    }

    fn update_ref(&self, name: &OsStr, new: &str, old: &str) -> Result<(), BackendError> {
        self.shell.update_ref(name, new, old)
    }

    fn refs(&self, prefixes: &[&str]) -> Result<Vec<Ref>, BackendError> {
        let refs = refs::list(&self.repo.to_thread_local(), prefixes);
        or_git("for-each-ref", refs, || self.shell.refs(prefixes))
    }

    fn refs_by_date(&self) -> Result<Vec<(String, String, Option<i64>)>, BackendError> {
        self.shell.refs_by_date()
    }

    fn committer_time(&self, rev: &str) -> Result<Option<i64>, BackendError> {
        self.shell.committer_time(rev)
    }

    fn remote_branches_containing(&self, commit: &str) -> Result<Vec<String>, BackendError> {
        self.shell.remote_branches_containing(commit)
    }

    fn worktrees(&self) -> Result<Vec<WorktreeEntry>, BackendError> {
        self.shell.worktrees()
    }

    fn header_reader(&self) -> Result<Box<dyn HeaderReader>, BackendError> {
        let repo = self.repo.to_thread_local();
        let shell = self.shell.clone();
        Ok(Box::new(objects::Headers::new(repo, self.promisor, shell)))
    }

    fn object_reader(&self) -> Result<Box<dyn ObjectReader>, BackendError> {
        let repo = self.repo.to_thread_local();
        let shell = self.shell.clone();
        Ok(Box::new(objects::Objects::new(repo, self.promisor, shell)))
    }

    fn object_exists(&self, id: &str) -> Result<bool, BackendError> {
        let exists = objects::exists(&self.repo.to_thread_local(), self.promisor, id);
        or_git("cat-file -e", exists, || self.shell.object_exists(id))
    }

    fn read_object(
        &self,
        kind: &str,
        id: &str,
        consume: &mut dyn FnMut(&mut dyn Read) -> io::Result<()>,
    ) -> Result<(), BackendError> {
        match objects::content(&self.repo.to_thread_local(), kind, id) {
            Ok(data) => Ok(consume(&mut data.as_slice()).map_err(io_error)?),
            Err(e) => {
                trace_fallback("cat-file", &e);
                self.shell.read_object(kind, id, consume)
            }
        }
    }

    fn write_object(&self, kind: &str, content: &[u8]) -> Result<String, BackendError> {
        self.shell.write_object(kind, content)
    }

    fn uses_sha256(&self) -> Result<bool, BackendError> {
        Ok(self.repo.to_thread_local().object_hash() == gix::hash::Kind::Sha256)
    }

    fn tree_entry(&self, treeish: &OsStr, path: &str) -> Result<Option<TreeEntry>, BackendError> {
        // `git ls-tree` takes the path from the current directory.
        if !self.at_top {
            return self.shell.tree_entry(treeish, path);
        }
        let entry = objects::tree_entry(&self.repo.to_thread_local(), treeish, path);
        or_git("ls-tree", entry, || self.shell.tree_entry(treeish, path))
    }

    fn tree_blobs(&self, treeish: &str) -> Result<Vec<(String, String, PathBuf)>, BackendError> {
        let blobs = objects::tree_blobs(&self.repo.to_thread_local(), treeish);
        or_git("ls-tree -r", blobs, || self.shell.tree_blobs(treeish))
    }

    fn index_entries_with_attr(
        &self,
        attr: &str,
        value: &str,
    ) -> Result<Vec<(String, String, PathBuf)>, BackendError> {
        let entries = index::entries_with_attr(&self.repo.to_thread_local(), attr, value);
        or_git("ls-files --stage", entries, || {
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
        or_git("diff-index", entries, || {
            self.shell.diff_index(treeish, cached, renames, lfs_filter)
        })
    }

    fn refresh_index(&self, paths: Option<&[PathBuf]>) -> Result<(), BackendError> {
        self.shell.refresh_index(paths)
    }

    fn ls_files(&self, pathspec: Option<&OsStr>) -> Result<Vec<PathBuf>, BackendError> {
        self.shell.ls_files(pathspec)
    }

    fn ls_files_excluded(&self, pattern: &OsStr) -> Result<Vec<PathBuf>, BackendError> {
        self.shell.ls_files_excluded(pattern)
    }

    fn changed_files(&self, from: &str, to: Option<&str>) -> Result<Vec<PathBuf>, BackendError> {
        self.shell.changed_files(from, to)
    }

    fn has_changes(&self, path: &Path) -> Result<bool, BackendError> {
        self.shell.has_changes(path)
    }

    fn has_tracked_changes(&self) -> Result<bool, BackendError> {
        self.shell.has_tracked_changes()
    }

    fn rev_list_objects(
        &self,
        include: &[&str],
        exclude: &[&str],
        limits: &Limits,
    ) -> Result<Vec<RevListEntry>, BackendError> {
        self.shell.rev_list_objects(include, exclude, limits)
    }

    fn commits(
        &self,
        include: &[OsString],
        exclude: &[OsString],
    ) -> Result<Vec<String>, BackendError> {
        self.shell.commits(include, exclude)
    }

    fn changed_paths(
        &self,
        include: &[&str],
        exclude: &[&str],
        limits: &Limits,
    ) -> Result<Vec<String>, BackendError> {
        self.shell.changed_paths(include, exclude, limits)
    }

    fn reflog(&self, name: &str) -> Result<Vec<String>, BackendError> {
        self.shell.reflog(name)
    }

    fn log_pointers(
        &self,
        revs: &[String],
        since: Option<i64>,
        first_parent: bool,
        side: DiffSide,
    ) -> Result<LogPointers, BackendError> {
        self.shell.log_pointers(revs, since, first_parent, side)
    }

    fn git_version(&self) -> Option<String> {
        self.shell.git_version()
    }

    fn git_dir_at(&self, path: &Path) -> Result<PathBuf, BackendError> {
        self.shell.git_dir_at(path)
    }

    fn system_attributes_var(&self) -> Option<String> {
        self.shell.system_attributes_var()
    }

    fn remote_exists(&self, name: &str) -> bool {
        self.shell.remote_exists(name)
    }

    fn remote_tags(&self, remote: &str) -> Result<String, BackendError> {
        self.shell.remote_tags(remote)
    }

    fn fetch(&self, remotes: &[String]) -> Result<(), BackendError> {
        self.shell.fetch(remotes)
    }

    fn clone_repository(
        &self,
        config: &[&str],
        args: &[String],
    ) -> Result<ExitStatus, BackendError> {
        self.shell.clone_repository(config, args)
    }

    fn submodule_foreach(&self, command: &str) -> Result<ExitStatus, BackendError> {
        self.shell.submodule_foreach(command)
    }

    fn fast_export(
        &self,
        include: &[OsString],
        exclude: &[OsString],
    ) -> Result<(Child, GitCommand), BackendError> {
        self.shell.fast_export(include, exclude)
    }

    fn fast_import(&self, marks: Option<&Path>) -> Result<(Child, GitCommand), BackendError> {
        self.shell.fast_import(marks)
    }

    fn checkout_head(&self) -> Result<(), BackendError> {
        self.shell.checkout_head()
    }

    fn add(&self, paths: &[OsString]) -> Result<(), BackendError> {
        self.shell.add(paths)
    }

    fn has_staged_changes(&self, paths: &[OsString]) -> Result<bool, BackendError> {
        self.shell.has_staged_changes(paths)
    }

    fn commit_only(&self, message: &OsStr, paths: &[OsString]) -> Result<(), BackendError> {
        self.shell.commit_only(message, paths)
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
    fn a_missing_object_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init(dir.path()).unwrap();
        let id = repo.object_hash().empty_blob();
        assert!(matches!(
            repo.find_object(id).or_gix(),
            Err(GixError::NotFound { .. })
        ));
    }
}
