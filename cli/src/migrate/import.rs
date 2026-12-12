//! `git lfs migrate import`: convert files in history to LFS pointers.
//!
//! By default this rewrites the selected refs through the
//! [`pipeline`](super::pipeline), skipping commits reachable from
//! remote-tracking refs, then moves any other local branch or tag that
//! pointed at a rewritten commit and force-checks out HEAD. `--fixup`
//! rewrites the same way but converts what each commit's own attributes
//! say should be LFS files.
//!
//! `--no-rewrite` leaves history alone: it converts the given working
//! tree files to pointers and commits them on top of HEAD.
//!
//! Every mode refuses to run with uncommitted changes unless `--yes` is
//! given.

use crate::error::{FileAction, FileError};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use git_lfs_pointer::{Oid, Pointer};

use super::pipeline::{ensure_working_copy_clean, refresh_working_tree};
use super::transform::{Mode, Stats};
use super::{MigrateError, RefSelection, Step, build_patterns, escape_attr_pattern};

#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// The refs to walk.
    pub refs: RefSelection,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub above: u64,
    pub no_rewrite: bool,
    pub message: Option<String>,
    pub paths: Vec<OsString>,
    pub fixup: bool,
    pub object_map: Option<PathBuf>,
    pub verbose: bool,
    /// Rewrite even if the working tree is dirty.
    ///
    /// Upstream asks for confirmation instead of refusing, and `--yes`
    /// answers yes.
    pub yes: bool,
}

pub fn import(repo: &git_lfs_git::Repo, opts: &ImportOptions) -> Result<Stats, MigrateError> {
    if opts.fixup && opts.no_rewrite {
        return Err(MigrateError::NoRewriteWithFixup);
    }
    if opts.fixup && (!opts.include.is_empty() || !opts.exclude.is_empty()) {
        return Err(MigrateError::FixupWithFilters);
    }
    if opts.above > 0 && (!opts.include.is_empty() || !opts.exclude.is_empty() || opts.fixup) {
        return Err(MigrateError::AboveWithFilters);
    }
    if opts.refs.everything
        && (!opts.refs.include_ref.is_empty() || !opts.refs.exclude_ref.is_empty())
    {
        return Err(MigrateError::EverythingWithRefFilters);
    }

    // Every mode checks first, as upstream does.
    ensure_working_copy_clean(repo, opts.yes)?;

    if opts.no_rewrite {
        return import_no_rewrite(repo, opts);
    }

    if opts.fixup {
        return import_fixup(repo, opts);
    }

    if super::any_attrs_symlink(repo, &["HEAD".into()]) {
        return Err(MigrateError::AttributesSymlink);
    }

    let (include_refs, exclude_refs) = selected_refs(repo, opts)?;

    let store = crate::open_store(repo)?;
    let include = build_patterns(repo.config(), &opts.include);
    let exclude = build_patterns(repo.config(), &opts.exclude);

    let marks_tmp = tempfile::NamedTempFile::new().map_err(MigrateError::MarksFile)?;

    // `--include` patterns become `.gitattributes` lines as given, but
    // escaped. Deriving them from each path's extension would
    // turn `--include "a file.txt"` into `*.txt`. Each `--exclude`
    // pattern gets a line that turns LFS off, as upstream.
    let mut attrs_add_initial: Vec<String> = opts
        .include
        .iter()
        .map(|p| {
            format!(
                "{} filter=lfs diff=lfs merge=lfs -text",
                escape_attr_pattern(p)
            )
        })
        .collect();
    attrs_add_initial.extend(
        opts.exclude
            .iter()
            .map(|p| format!("{} !text -filter -merge -diff", escape_attr_pattern(p))),
    );

    let skip_path_derived_attrs = !opts.include.is_empty();

    let mut object_map = super::rewritten::create_object_map(opts.object_map.as_deref())?;

    let stats = super::pipeline::run_pipeline(
        repo,
        &include_refs,
        &exclude_refs,
        super::transform::Options {
            include,
            exclude,
            above: opts.above,
            verbose: opts.verbose,
            attrs_add_initial,
            skip_path_derived_attrs,
            ..Default::default()
        },
        Mode::Import,
        &store,
        Some(marks_tmp.path()),
    )?;

    let oid_map = super::rewritten::move_refs(repo, marks_tmp.path(), &stats.commit_marks)?;
    if let Some(out) = &mut object_map {
        super::rewritten::write_object_map(out, &oid_map, &stats.commit_marks)
            .map_err(MigrateError::WriteObjectMap)?;
    }

    refresh_working_tree(repo)?;
    Ok(stats)
}

/// The refs to walk from and the refs to stop at.
///
/// They come from the branch arguments or `--everything`, then
/// `--include-ref` and `--exclude-ref`, and commits already on a remote
/// are left out as [`exclude_remote_refs`](super::exclude_remote_refs)
/// says.
fn selected_refs(
    repo: &git_lfs_git::Repo,
    opts: &ImportOptions,
) -> Result<(Vec<OsString>, Vec<OsString>), MigrateError> {
    opts.refs.require_branch(repo)?;
    let (include_refs, exclude_refs) = opts.refs.select(repo)?;
    if include_refs.is_empty() {
        return Err(MigrateError::NoRefs);
    }
    Ok((include_refs, exclude_refs))
}

// --------------------------------------------------------------------
// --fixup mode
// --------------------------------------------------------------------

/// `--fixup`: convert files that were committed without the LFS filter
/// although their commit's attributes track them.
///
/// Prints nothing when there's nothing to fix: t-migrate-fixup checks
/// that stdout is empty.
fn import_fixup(repo: &git_lfs_git::Repo, opts: &ImportOptions) -> Result<Stats, MigrateError> {
    let (include_refs, exclude_refs) = selected_refs(repo, opts)?;

    // Only the tips are checked for a symlinked `.gitattributes`.
    if super::any_attrs_symlink(repo, &include_refs) {
        return Err(MigrateError::AttributesSymlink);
    }

    let store = crate::open_store(repo)?;
    let marks_tmp = tempfile::NamedTempFile::new().map_err(MigrateError::MarksFile)?;
    let stats = super::pipeline::run_pipeline(
        repo,
        &include_refs,
        &exclude_refs,
        // Fixup also applies the attribute files that aren't in commits.
        super::transform::Options {
            info_attrs: super::pipeline::read_info_attrs(repo).unwrap_or_default(),
            global_attrs: git_lfs_git::attr::read_global_attributes(repo.config())
                .map(|(_, bytes)| bytes)
                .unwrap_or_default(),
            ..Default::default()
        },
        Mode::Fixup,
        &store,
        Some(marks_tmp.path()),
    )?;

    // The other branches and tags on the rewritten commits follow.
    super::rewritten::move_refs(repo, marks_tmp.path(), &stats.commit_marks)?;

    refresh_working_tree(repo)?;
    Ok(stats)
}

// --------------------------------------------------------------------
// --no-rewrite mode
// --------------------------------------------------------------------

fn import_no_rewrite(
    repo: &git_lfs_git::Repo,
    opts: &ImportOptions,
) -> Result<Stats, MigrateError> {
    if opts.paths.is_empty() {
        return Err(MigrateError::NoRewriteNeedsPaths);
    }
    if !git_lfs_git::refs::head_exists(repo)? {
        return Err(MigrateError::NoRewriteNeedsHead);
    }

    let repo_root = crate::work_tree(repo)?;
    let repo_root = repo_root
        .canonicalize()
        .map_err(FileError::at(FileAction::Read, &repo_root))?;
    // Each path must already be tracked by the working tree's
    // attributes. The shell tests grep these errors.
    let attrs = git_lfs_git::AttrSet::from_workdir(repo, &repo_root)?;
    let listing = git_lfs_git::attr::list_lfs_patterns(repo, &repo_root)?;
    if listing.tracked().next().is_none() {
        return Err(MigrateError::NoLfsFilters);
    }

    // Check every path before converting any, so a bad one doesn't
    // leave the earlier files converted and uncommitted.
    let mut files: Vec<PathBuf> = Vec::new();
    for raw in &opts.paths {
        let abs = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            repo.cwd().join(raw)
        };
        if !abs.is_file() {
            return Err(MigrateError::NotAFile(raw.to_string_lossy().into_owned()));
        }
        // Resolve `..` and symlinks first, so a path like `../x` that
        // leaves the repository isn't taken for one inside it.
        let abs = abs
            .canonicalize()
            .map_err(FileError::at(FileAction::Read, &abs))?;

        let rel = abs
            .strip_prefix(&repo_root)
            .map_err(|_| MigrateError::OutsideRepo(raw.to_string_lossy().into_owned()))?;
        let rel_str = rel
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");

        if !attrs.is_lfs_tracked(&rel_str) {
            return Err(MigrateError::NotTracked(raw.to_string_lossy().into_owned()));
        }
        files.push(abs);
    }

    let store = crate::open_store(repo)?;
    let mut stats = Stats::default();

    for abs in &files {
        let bytes = std::fs::read(abs).map_err(FileError::at(FileAction::Read, abs))?;
        if Pointer::parse(&bytes).is_ok() {
            continue;
        }
        let size = bytes.len() as u64;
        let oid = Oid::digest(&bytes);
        store
            .insert_verified(oid, &mut bytes.as_slice())
            .map_err(MigrateError::Store)?;
        let pointer_text = Pointer::new(oid, size).encode();
        std::fs::write(abs, pointer_text.as_bytes())
            .map_err(FileError::at(FileAction::Write, abs))?;
        stats.blobs_converted += 1;
        stats.bytes_converted += size;
    }

    if stats.blobs_converted == 0 {
        // Every file was already a pointer.
        return Ok(stats);
    }

    // `-m ""` gives an empty message, not the default. The default has
    // the paths' bytes, as upstream's does.
    let message = match &opts.message {
        Some(message) => OsString::from(message),
        None => {
            let mut message = opts.paths.join(OsStr::new(","));
            message.push(": convert to Git LFS");
            message
        }
    };

    // Git's message went to stderr already.
    git_lfs_git::index::add(repo, &opts.paths).map_err(MigrateError::step(Step::Stage))?;

    // HEAD may already have the pointers, if the working tree files
    // were committed through the clean filter.
    let staged = git_lfs_git::index::has_staged_changes(repo, &opts.paths)
        .map_err(MigrateError::step(Step::Commit))?;
    if !staged {
        return Ok(stats);
    }

    // Only the converted files, so that anything else that's staged
    // stays staged. Upstream commits only these too, but then drops the
    // other changes.
    git_lfs_git::index::commit_only(repo, &message, &opts.paths)
        .map_err(MigrateError::step(Step::Commit))?;

    Ok(stats)
}
