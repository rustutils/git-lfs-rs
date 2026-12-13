//! The backend for `gitoxide-only` where gix can't open a repository:
//! outside one, or in one gix can't read as Git does.
//!
//! It reads the system and global config with gix, and refuses the rest.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};

use gix::bstr::{BString, ByteSlice};
use gix::config::{File, Source, file::Metadata};

use super::{OrGix, config};
use crate::backend::{Backend, DiffSide, HeaderReader, LogPointers, ObjectReader};
use crate::config::{ConfigList, ConfigScope};
use crate::diff_index::DiffEntry;
use crate::object::TreeEntry;
use crate::refs::{Ref, WorktreeEntry};
use crate::repo::Layout;
use crate::rev_list::{Limits, RevListEntry};
use crate::scanner::TreeBlob;
use crate::{BackendError, Error, GitCommand, GixError, Unsupported};

/// Refuses everything but the config outside the repository.
#[derive(Debug)]
pub(super) struct NoGit {
    /// Why there's no repository.
    pub(super) layout: Result<Layout, Error>,
}

/// What `NoGit` refuses.
fn unsupported() -> BackendError {
    GixError::unsupported(Unsupported::Operation(
        "this without a repository it can open",
    ))
    .into()
}

/// `lfs.gitBackend` in the system and global config and the overrides,
/// for where gix can't open a repository.
pub(super) fn setting() -> Option<String> {
    let file = globals().ok()?;
    let value = file.string("lfs.gitBackend")?;
    Some(value.to_str_lossy().into_owned())
}

/// The system and global config, then `GIT_CONFIG_COUNT` and
/// `GIT_CONFIG_PARAMETERS`, as Git reads them outside a repository.
///
/// Not the config of Git's installation: gix runs `git` to find it.
fn globals() -> Result<File, GixError> {
    let home = gix::path::env::home_dir();
    let metas = [Source::System, Source::Git, Source::User]
        .into_iter()
        .filter_map(|source| {
            let path = source.storage_location(&mut gix::path::env::var)?;
            path.is_file().then_some(Metadata {
                path: Some(path),
                source,
                level: 0,
                trust: gix::sec::Trust::Full,
            })
        });
    let options = gix::config::file::init::Options {
        includes: gix::config::file::includes::Options::follow_without_conditional(home.as_deref()),
        ..Default::default()
    };
    let mut file = File::from_paths_metadata(metas, options)
        .or_gix()?
        .unwrap_or_default();
    file.append(File::from_environment_overrides().or_gix()?)
        .or_gix()?;
    let Some(parameters) = config::parameters() else {
        return Err(GixError::unsupported(Unsupported::Variable(
            "GIT_CONFIG_PARAMETERS",
        )));
    };
    let mut cli = File::new(Metadata::from(Source::Cli));
    for setting in parameters {
        let setting = BString::from(setting);
        let (key, value) = match setting.split_once_str("=") {
            Some((key, value)) => (key, value),
            None => (setting.as_slice(), &b"true"[..]),
        };
        cli.set_raw_value(key.to_str_lossy().as_ref(), value.as_bstr())
            .or_gix()?;
    }
    file.append(cli).or_gix()?;
    Ok(file)
}

impl Backend for NoGit {
    fn layout(&self) -> Result<Layout, Error> {
        self.layout.clone()
    }

    fn config(&self) -> Result<ConfigList, BackendError> {
        Ok(config::list(&globals()?))
    }

    fn inside_work_tree(&self) -> Option<bool> {
        None
    }

    fn inside_git_dir(&self) -> Option<bool> {
        None
    }

    fn prefix(&self) -> Option<String> {
        None
    }

    fn empty_tree(&self) -> Result<String, BackendError> {
        Err(unsupported())
    }

    fn config_file(&self, _path: &Path) -> Result<ConfigList, BackendError> {
        Err(unsupported())
    }

    fn config_blob(&self, _revision: &str) -> Result<Option<ConfigList>, BackendError> {
        Err(unsupported())
    }

    fn current_branch(&self) -> Result<Option<String>, BackendError> {
        Err(unsupported())
    }

    fn remotes(&self) -> Result<Vec<String>, BackendError> {
        Err(unsupported())
    }

    fn config_get(&self, _scope: &ConfigScope, _key: &str) -> Result<Option<String>, BackendError> {
        Err(unsupported())
    }

    fn config_set(
        &self,
        _scope: &ConfigScope,
        _key: &str,
        _value: &str,
    ) -> Result<(), BackendError> {
        Err(unsupported())
    }

    fn config_unset(&self, _scope: &ConfigScope, _key: &str) -> Result<(), BackendError> {
        Err(unsupported())
    }

    fn config_matching(&self, _pattern: &str) -> Result<Vec<(String, String)>, BackendError> {
        Err(unsupported())
    }

    fn resolve(&self, _rev: &OsStr) -> Result<Option<String>, BackendError> {
        Err(unsupported())
    }

    fn ref_name(&self, _rev: &str, _short: bool) -> Result<Option<String>, BackendError> {
        Err(unsupported())
    }

    fn full_ref_name(&self, _name: &OsStr) -> Result<Vec<u8>, BackendError> {
        Err(unsupported())
    }

    fn ref_exists(&self, _name: &OsStr) -> Result<bool, BackendError> {
        Err(unsupported())
    }

    fn update_ref(&self, _name: &OsStr, _new: &str, _old: &str) -> Result<(), BackendError> {
        Err(unsupported())
    }

    fn refs(&self, _prefixes: &[&str]) -> Result<Vec<Ref>, BackendError> {
        Err(unsupported())
    }

    fn refs_by_date(&self) -> Result<Vec<(String, String, Option<i64>)>, BackendError> {
        Err(unsupported())
    }

    fn committer_time(&self, _rev: &str) -> Result<Option<i64>, BackendError> {
        Err(unsupported())
    }

    fn remote_branches_containing(&self, _commit: &str) -> Result<Vec<String>, BackendError> {
        Err(unsupported())
    }

    fn worktrees(&self) -> Result<Vec<WorktreeEntry>, BackendError> {
        Err(unsupported())
    }

    fn header_reader(&self) -> Result<Box<dyn HeaderReader>, BackendError> {
        Err(unsupported())
    }

    fn object_reader(&self) -> Result<Box<dyn ObjectReader>, BackendError> {
        Err(unsupported())
    }

    fn object_exists(&self, _id: &str) -> Result<bool, BackendError> {
        Err(unsupported())
    }

    fn read_object(
        &self,
        _kind: &str,
        _id: &str,
        _consume: &mut dyn FnMut(&mut dyn Read) -> io::Result<()>,
    ) -> Result<(), BackendError> {
        Err(unsupported())
    }

    fn write_object(&self, _kind: &str, _content: &[u8]) -> Result<String, BackendError> {
        Err(unsupported())
    }

    fn uses_sha256(&self) -> Result<bool, BackendError> {
        Err(unsupported())
    }

    fn tree_entry(&self, _treeish: &OsStr, _path: &str) -> Result<Option<TreeEntry>, BackendError> {
        Err(unsupported())
    }

    fn tree_blobs(&self, _treeish: &str) -> Result<Vec<TreeBlob>, BackendError> {
        Err(unsupported())
    }

    fn index_entries_with_attr(
        &self,
        _attr: &str,
        _value: &str,
    ) -> Result<Vec<(String, String, PathBuf)>, BackendError> {
        Err(unsupported())
    }

    fn diff_index(
        &self,
        _treeish: &str,
        _cached: bool,
        _renames: bool,
        _lfs_filter: bool,
    ) -> Result<Vec<DiffEntry>, BackendError> {
        Err(unsupported())
    }

    fn refresh_index(&self, _paths: Option<&[PathBuf]>) -> Result<(), BackendError> {
        Err(unsupported())
    }

    fn ls_files(&self, _pathspec: Option<&OsStr>) -> Result<Vec<PathBuf>, BackendError> {
        Err(unsupported())
    }

    fn ls_files_excluded(&self, _pattern: &OsStr) -> Result<Vec<PathBuf>, BackendError> {
        Err(unsupported())
    }

    fn changed_files(&self, _from: &str, _to: Option<&str>) -> Result<Vec<PathBuf>, BackendError> {
        Err(unsupported())
    }

    fn has_changes(&self, _paths: &[&Path]) -> Result<bool, BackendError> {
        Err(unsupported())
    }

    fn has_tracked_changes(&self) -> Result<bool, BackendError> {
        Err(unsupported())
    }

    fn rev_list_objects(
        &self,
        _include: &[&str],
        _exclude: &[&str],
        _limits: &Limits,
    ) -> Result<Vec<RevListEntry>, BackendError> {
        Err(unsupported())
    }

    fn commits(
        &self,
        _include: &[OsString],
        _exclude: &[OsString],
    ) -> Result<Vec<String>, BackendError> {
        Err(unsupported())
    }

    fn changed_paths(
        &self,
        _include: &[&str],
        _exclude: &[&str],
        _limits: &Limits,
    ) -> Result<Vec<String>, BackendError> {
        Err(unsupported())
    }

    fn reflog(&self, _name: &str) -> Result<Vec<String>, BackendError> {
        Err(unsupported())
    }

    fn log_pointers(
        &self,
        _revs: &[String],
        _since: Option<i64>,
        _first_parent: bool,
        _side: DiffSide,
    ) -> Result<LogPointers, BackendError> {
        Err(unsupported())
    }

    fn git_version(&self) -> Option<String> {
        None
    }

    fn git_dir_at(&self, _path: &Path) -> Result<PathBuf, BackendError> {
        Err(unsupported())
    }

    fn system_attributes_var(&self) -> Option<String> {
        None
    }

    fn remote_exists(&self, _name: &str) -> bool {
        false
    }

    fn remote_tags(&self, _remote: &str) -> Result<String, BackendError> {
        Err(unsupported())
    }

    fn fetch(&self, _remotes: &[String]) -> Result<(), BackendError> {
        Err(unsupported())
    }

    fn clone_repository(
        &self,
        _config: &[&str],
        _args: &[String],
    ) -> Result<ExitStatus, BackendError> {
        Err(unsupported())
    }

    fn submodule_foreach(&self, _command: &str) -> Result<ExitStatus, BackendError> {
        Err(unsupported())
    }

    fn fast_export(
        &self,
        _include: &[OsString],
        _exclude: &[OsString],
    ) -> Result<(Child, GitCommand), BackendError> {
        Err(unsupported())
    }

    fn fast_import(&self, _marks: Option<&Path>) -> Result<(Child, GitCommand), BackendError> {
        Err(unsupported())
    }

    fn checkout_head(&self) -> Result<(), BackendError> {
        Err(unsupported())
    }

    fn add(&self, _paths: &[OsString]) -> Result<(), BackendError> {
        Err(unsupported())
    }

    fn has_staged_changes(&self, _paths: &[OsString]) -> Result<bool, BackendError> {
        Err(unsupported())
    }

    fn commit_only(&self, _message: &OsStr, _paths: &[OsString]) -> Result<(), BackendError> {
        Err(unsupported())
    }
}
