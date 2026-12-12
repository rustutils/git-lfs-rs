//! `git lfs migrate export`: replace LFS pointers in history with their
//! objects.
//!
//! The inverse of import, through the same [`pipeline`](super::pipeline).
//! `--include` is required, as upstream. Each commit's `.gitattributes`
//! gets lines turning LFS off for the included patterns. Missing objects
//! are downloaded first, and one that can't be stops the export before
//! any ref moves. Afterwards, other local branches and tags that pointed
//! at a rewritten commit are moved, local objects no longer referenced
//! are deleted, and HEAD is force-checked out.

use git_lfs_git::attr::PathPatterns;
use std::ffi::OsString;
use std::path::PathBuf;

use git_lfs_store::Store;

use super::pipeline::{ensure_working_copy_clean, refresh_working_tree, run_pipeline};
use super::transform::{Mode, Stats};
use super::{MigrateError, RefSelection, build_patterns, escape_attr_pattern};

#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// The refs to walk.
    pub refs: RefSelection,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub object_map: Option<PathBuf>,
    pub verbose: bool,
    pub remote: Option<String>,
    /// Rewrite a dirty working tree without asking.
    pub yes: bool,
}

pub fn export(repo: &git_lfs_git::Repo, opts: &ExportOptions) -> Result<Stats, MigrateError> {
    // Before the dirty check: t-migrate-export expects this error even
    // on a dirty tree.
    if opts.include.is_empty() {
        return Err(MigrateError::ExportNeedsInclude);
    }
    if let Some(remote) = opts.remote.as_deref()
        && !remote_exists(repo, remote)
    {
        return Err(MigrateError::InvalidRemote(remote.to_owned()));
    }

    // Before the dirty check, since Git reports a symlinked
    // `.gitattributes` as modified. Only HEAD is checked.
    if super::any_attrs_symlink(repo, &["HEAD".into()]) {
        return Err(MigrateError::AttributesSymlink);
    }

    ensure_working_copy_clean(repo, opts.yes)?;

    opts.refs.require_branch(repo)?;
    let (include_refs, exclude_refs) = opts.refs.select(repo)?;
    if include_refs.is_empty() {
        return Err(MigrateError::NoRefs);
    }

    let store = crate::open_store_with_alternates(repo)?;
    let include = build_patterns(repo.config(), &opts.include);
    let exclude = build_patterns(repo.config(), &opts.exclude);
    download_missing(
        repo,
        &store,
        (&include_refs, &exclude_refs),
        (&include, &exclude),
        opts.remote.as_deref(),
    )?;
    let (attrs_add_initial, attrs_remove_initial) =
        build_export_attrs(&opts.include, &opts.exclude);

    // The marks are needed to move other refs, not just for
    // `--object-map`.
    let marks_tmp = tempfile::NamedTempFile::new().map_err(MigrateError::MarksFile)?;

    let mut object_map = super::rewritten::create_object_map(opts.object_map.as_deref())?;

    let stats = run_pipeline(
        repo,
        &include_refs,
        &exclude_refs,
        super::transform::Options {
            include,
            exclude,
            above: 0,
            attrs_add_initial,
            attrs_remove_initial,
            verbose: opts.verbose,
            skip_path_derived_attrs: false,
            ..Default::default()
        },
        Mode::Export,
        &store,
        Some(marks_tmp.path()),
    )?;

    let oid_map = super::rewritten::move_refs(repo, marks_tmp.path(), &stats.commit_marks)?;
    if let Some(out) = &mut object_map {
        super::rewritten::write_object_map(out, &oid_map, &stats.commit_marks)
            .map_err(MigrateError::WriteObjectMap)?;
    }

    refresh_working_tree(repo)?;

    // Upstream prunes here too, and t-migrate-export checks that the
    // exported objects are gone. It comes after the checkout, so the
    // index no longer has the exported pointers.
    prune_unreferenced(repo, &store)?;
    Ok(stats)
}

/// Delete the local objects that `git lfs prune` would, with no days of
/// recent refs, like upstream. Errors deleting a file are ignored.
fn prune_unreferenced(repo: &git_lfs_git::Repo, store: &Store) -> Result<(), MigrateError> {
    let local = store.objects().map_err(MigrateError::Store)?;
    if local.is_empty() {
        return Ok(());
    }
    let retained = crate::prune::retained_after_export(repo)
        .map_err(|e| MigrateError::Retained(Box::new(e)))?;
    for (oid, _) in local {
        if !retained.contains(&oid) && oid != git_lfs_pointer::Oid::EMPTY {
            let _ = std::fs::remove_file(store.object_path(oid));
        }
    }
    Ok(())
}

/// Whether `remote` is a configured remote.
pub(super) fn remote_exists(repo: &git_lfs_git::Repo, remote: &str) -> bool {
    git_lfs_git::remote::exists(repo, remote)
}

/// The `.gitattributes` lines to add and to remove for export.
///
/// Each `--include` pattern adds `<pat> !text !filter !merge !diff` and
/// removes `<pat> filter=lfs diff=lfs merge=lfs -text`. Each `--exclude`
/// pattern adds `<pat> filter=lfs diff=lfs merge=lfs -text`, so a broad
/// include doesn't untrack it. The patterns are escaped with
/// [`escape_attr_pattern`].
fn build_export_attrs(include: &[String], exclude: &[String]) -> (Vec<String>, Vec<String>) {
    let mut adds: Vec<String> = Vec::new();
    let mut removes: Vec<String> = Vec::new();
    for pat in include {
        let pat = escape_attr_pattern(pat);
        adds.push(format!("{pat} !text !filter !merge !diff"));
        removes.push(format!("{pat} filter=lfs diff=lfs merge=lfs -text"));
    }
    for pat in exclude {
        let pat = escape_attr_pattern(pat);
        adds.push(format!("{pat} filter=lfs diff=lfs merge=lfs -text"));
    }
    (adds, removes)
}

/// Download the objects the export will expand that aren't local, as
/// upstream does before rewriting.
///
/// Those are the objects of every pointer in the selected history at a
/// path the patterns match. A repository whose remote has no LFS endpoint
/// skips this, and its objects must already be local.
fn download_missing(
    repo: &git_lfs_git::Repo,
    store: &Store,
    (include_refs, exclude_refs): (&[OsString], &[OsString]),
    (include, exclude): (&Option<PathPatterns>, &Option<PathPatterns>),
    remote: Option<&str>,
) -> Result<(), MigrateError> {
    use git_lfs_git::endpoint::Operation;

    if git_lfs_git::endpoint::resolve_endpoint_for(repo, remote, Operation::Download).is_err() {
        return Ok(());
    }
    let include_revs = super::revs(repo, include_refs);
    let exclude_revs = super::revs(repo, exclude_refs);
    let inc: Vec<&str> = include_revs.iter().map(String::as_str).collect();
    let exc: Vec<&str> = exclude_revs.iter().map(String::as_str).collect();
    let pointers = git_lfs_git::scanner::scan_pointers(repo, &inc, &exc)?;
    let specs: Vec<git_lfs_api::ObjectSpec> = pointers
        .into_iter()
        .filter(|p| {
            p.paths
                .iter()
                .any(|path| super::path_matches(&path.to_string_lossy(), include, exclude))
        })
        .filter(|p| !store.contains_with_size(p.oid, p.size))
        .map(|p| git_lfs_api::ObjectSpec::new(p.oid, p.size))
        .collect();
    if specs.is_empty() {
        return Ok(());
    }

    let fetcher =
        crate::fetcher::LfsFetcher::from_repo_with_remote(repo, store, remote, Operation::Download)
            .map_err(MigrateError::Fetcher)?;
    let report = fetcher
        .download_many(specs)
        .map_err(MigrateError::Download)?;
    if let Some((oid, source)) = report.failed.into_iter().next() {
        return Err(MigrateError::DownloadObject {
            oid,
            source: Box::new(source),
        });
    }
    Ok(())
}
