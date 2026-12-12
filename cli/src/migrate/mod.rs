//! `git lfs migrate`: report on or rewrite history for LFS.
//!
//! [`info()`] walks history read-only and reports file sizes by
//! extension. [`import()`] and [`export()`] rewrite history by piping
//! `git fast-export` through a [`transform`] into `git fast-import`,
//! converting matching blobs to or from LFS pointers. This module holds
//! the ref selection, path filtering, and size helpers they share.

mod export;
mod fast_export;
mod fast_import;
mod import;
mod info;
mod pipeline;
mod rewritten;
mod transform;

pub use export::{ExportOptions, export};
pub use import::{ImportOptions, import};
pub use info::{InfoOptions, PointerMode, info};
pub(crate) use pipeline::working_tree_dirty;

use std::ffi::{OsStr, OsString};

use git_lfs_git::attr::PathPatterns;

/// Print the line upstream's task log ends a step with, such as
/// `Sorting commits: ..., done.`, on stderr.
///
/// Upstream also updates a step's line on a terminal while it runs. As
/// with the transfer meters, only the last line is printed here.
fn step_done(step: &str) {
    eprintln!("{step}: ..., done.");
}

/// Print the line upstream ends a step over `n` commits with, such as
/// `Rewriting commits: 100% (2/2), done.`, on stderr.
fn commits_done(step: &str, n: usize) {
    eprintln!("{step}: 100% ({n}/{n}), done.");
}

#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error(transparent)]
    Fetcher(#[from] crate::fetcher::FetcherError),
    #[error(transparent)]
    Git(#[from] git_lfs_git::Error),
    #[error(transparent)]
    File(#[from] crate::error::FileError),
    /// A temporary file for the marks of `git fast-import` couldn't be
    /// made.
    #[error("can't create a temporary file for the marks")]
    MarksFile(#[source] std::io::Error),
    /// The question about the working copy couldn't be asked.
    #[error("can't ask whether to override the working copy")]
    Prompt(#[source] std::io::Error),
    #[error(transparent)]
    Store(#[from] git_lfs_store::StoreError),
    /// The attributes files couldn't be read.
    #[error("can't read the attributes files")]
    Attributes(#[from] git_lfs_git::FileError),
    /// A Git command the migration ran failed.
    #[error("{step}")]
    Step {
        step: Step,
        #[source]
        source: git_lfs_git::BackendError,
    },
    /// The history couldn't be rewritten.
    #[error("can't rewrite the history")]
    Rewrite(#[source] std::io::Error),
    /// `git fast-export` stopped early without saying why.
    #[error("git fast-export stopped before the end of the history")]
    ExportStopped,
    /// The marks of `git fast-import` couldn't be read, so there's no
    /// telling which refs to move.
    #[error("could not read the marks of git fast-import")]
    Marks(#[source] std::io::Error),
    /// The `--object-map` file couldn't be created.
    #[error("could not create object map file")]
    ObjectMap(#[source] crate::error::FileError),
    /// The `--object-map` file couldn't be written.
    #[error("could not write the object map file")]
    WriteObjectMap(#[source] std::io::Error),
    /// Some refs couldn't be moved to their rewritten commits. The source
    /// is the first failure.
    #[error("could not move every ref to its rewritten commit: {}", refs.join(", "))]
    MoveRefs {
        refs: Vec<String>,
        #[source]
        source: Box<MigrateError>,
    },
    /// An annotated tag has no `object` or `type` header.
    #[error("tag {id} has no target")]
    TagNoTarget { id: String },
    /// The objects to export couldn't be downloaded.
    #[error("can't download the objects to export")]
    Download(#[source] git_lfs_filter::FetchError),
    /// An object to export failed to download.
    #[error("can't download object {oid}")]
    DownloadObject {
        oid: git_lfs_pointer::Oid,
        #[source]
        source: Box<git_lfs_transfer::TransferError>,
    },
    /// The objects to keep after an export couldn't be worked out.
    #[error("can't work out which objects to keep")]
    Retained(#[source] Box<crate::prune::PruneError>),
    /// No ref was named and HEAD is detached.
    #[error("HEAD is detached: name a branch to migrate, or use --everything")]
    DetachedHead,
    /// A ref to include or exclude isn't a commit.
    #[error("Git can't resolve ref: {0:?}")]
    UnresolvedRef(OsString),
    /// `.gitattributes` is a symbolic link, which migrate won't write
    /// through.
    #[error("expected '.gitattributes' to be a file, got a symbolic link")]
    AttributesSymlink,
    /// The refs to migrate don't resolve to any commit.
    #[error("no resolvable refs to migrate (empty repo?)")]
    NoRefs,
    /// `migrate import --no-rewrite` and `--fixup` were both given.
    #[error("--no-rewrite and --fixup cannot be combined")]
    NoRewriteWithFixup,
    /// `--fixup` was given with `--include` or `--exclude`.
    #[error("Cannot use --fixup with --include, --exclude")]
    FixupWithFilters,
    /// `--above` was given with `--include`, `--exclude` or `--fixup`.
    #[error("Cannot use --above with --include, --exclude, --fixup")]
    AboveWithFilters,
    /// `migrate export` needs `--include`.
    #[error("One or more files must be specified with --include")]
    ExportNeedsInclude,
    /// `--remote` names a remote that isn't configured.
    #[error("Invalid remote {0} provided")]
    InvalidRemote(String),
    /// `migrate import --no-rewrite` needs paths.
    #[error("Expected one or more files with --no-rewrite")]
    NoRewriteNeedsPaths,
    /// `migrate import --no-rewrite` needs a commit to add to.
    #[error("--no-rewrite requires an existing HEAD commit")]
    NoRewriteNeedsHead,
    /// `.gitattributes` tracks nothing with Git LFS.
    #[error("No Git LFS filters found in '.gitattributes'")]
    NoLfsFilters,
    /// A `--no-rewrite` path isn't a regular file.
    #[error("path is not a regular file: {0}")]
    NotAFile(String),
    /// A `--no-rewrite` path is outside the repository.
    #[error("path outside repo: {0}")]
    OutsideRepo(String),
    /// A `--no-rewrite` path isn't tracked with Git LFS.
    #[error("File {0} did not match any Git LFS filters in '.gitattributes'")]
    NotTracked(String),
    /// Run outside any repository.
    #[error("Not in a Git repository.")]
    NotInRepo,
    /// `--everything` was given with refs to migrate.
    #[error("Cannot use --everything with explicit reference arguments")]
    EverythingWithRefs,
    /// `--everything` was given with `--include-ref` or `--exclude-ref`.
    #[error("Cannot use --everything with --include-ref or --exclude-ref")]
    EverythingWithRefFilters,
    /// `migrate info --fixup` was given with a `--pointers` mode that
    /// reads pointers.
    #[error("Cannot use --fixup with --pointers={0}")]
    FixupWithPointers(&'static str),
    /// The working tree has changes, and the user didn't agree to lose
    /// them.
    #[error("working copy must not be dirty")]
    DirtyWorkingCopy,
    /// The `--pointers` value isn't one of `follow`, `no-follow` and
    /// `ignore`.
    #[error("Unsupported --pointers option value: {0:?}")]
    PointersValue(String),
    /// `--above` for `migrate import` isn't a size. Upstream's wording,
    /// which starts in lowercase for `migrate info`.
    #[error("Cannot parse --above=<n>: {0}")]
    ImportAbove(#[source] crate::humanize::ParseBytesError),
    #[error("cannot parse --above=<n>: {0}")]
    InfoAbove(#[source] crate::humanize::ParseBytesError),
    #[error("cannot parse --unit=<unit>: {0}")]
    InfoUnit(#[source] crate::humanize::ParseBytesError),
}

/// What a Git command a migration ran was for.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Step {
    #[error("can't read the history")]
    ReadHistory,
    #[error("can't write the rewritten history")]
    WriteHistory,
    #[error("can't list the commits to scan")]
    ListCommits,
    #[error("can't check the working tree for changes")]
    CheckWorkTree,
    #[error("can't check out the rewritten files")]
    CheckOut,
    #[error("can't list the tags on {0}")]
    ListRemoteTags(String),
    #[error("can't fetch from the remotes")]
    Fetch,
    #[error("can't read tag {0}")]
    ReadTag(String),
    #[error("can't write the rewritten tag {0}")]
    WriteTag(String),
    #[error("can't move {0}")]
    MoveRef(String),
    #[error("can't stage the converted files")]
    Stage,
    #[error("can't commit the converted files")]
    Commit,
}

impl MigrateError {
    /// The error for a failed Git command that was run for `step`.
    pub(crate) fn step(step: Step) -> impl FnOnce(git_lfs_git::BackendError) -> Self {
        |source| Self::Step { step, source }
    }
}

/// Which refs a subcommand walks.
///
/// Explicit branches, the current branch by default, or every local ref
/// with `--everything`.
#[derive(Debug, Clone, Default)]
pub struct RefSelection {
    pub branches: Vec<OsString>,
    pub everything: bool,
    /// `--include-ref`.
    pub include_ref: Vec<OsString>,
    /// `--exclude-ref`.
    pub exclude_ref: Vec<OsString>,
    /// `--skip-fetch`: don't fetch the remotes before leaving out what
    /// they have.
    pub skip_fetch: bool,
}

impl RefSelection {
    /// The refs to include in the walk and those to exclude.
    ///
    /// Adds `--include-ref` and `--exclude-ref` to the refs from
    /// [`resolve_refs`], checks that each is a commit, and leaves out
    /// commits already on a remote as [`exclude_remote_refs`] says. The
    /// included refs can be empty, as on an unborn branch.
    pub(super) fn select(
        &self,
        repo: &git_lfs_git::Repo,
    ) -> Result<(Vec<OsString>, Vec<OsString>), MigrateError> {
        let (mut include_refs, mut exclude_refs) = resolve_refs(repo, self)?;
        for r in &self.include_ref {
            if !include_refs.contains(r) {
                include_refs.push(r.clone());
            }
        }
        for r in &self.exclude_ref {
            if !exclude_refs.contains(r) {
                exclude_refs.push(r.clone());
            }
        }
        validate_refs(repo, &include_refs, &exclude_refs)?;
        exclude_remote_refs(repo, self, &mut exclude_refs)?;
        Ok((include_refs, exclude_refs))
    }

    /// Fail if no ref was named and HEAD is detached.
    ///
    /// Import and export rewrite branches. Upstream rewrites the commits
    /// from a detached HEAD but moves no ref, so nothing visibly changes.
    pub(super) fn require_branch(&self, repo: &git_lfs_git::Repo) -> Result<(), MigrateError> {
        if self.everything
            || !self.branches.is_empty()
            || !git_lfs_git::refs::head_exists(repo)?
            || repo.current_branch()?.is_some()
        {
            return Ok(());
        }
        Err(MigrateError::DetachedHead)
    }
}

/// Resolve the refs to include and exclude in the walk.
///
/// A `^name` argument is an exclude. With no arguments this is the
/// current branch, `HEAD` when it's detached, or nothing on an unborn
/// branch.
fn resolve_refs(
    repo: &git_lfs_git::Repo,
    sel: &RefSelection,
) -> Result<(Vec<OsString>, Vec<OsString>), MigrateError> {
    if sel.everything {
        if !sel.branches.is_empty() {
            return Err(MigrateError::EverythingWithRefs);
        }
        return Ok((all_local_refs(repo)?, Vec::new()));
    }

    if sel.branches.is_empty() {
        // An unborn HEAD still has a branch name, which rev-list would
        // reject.
        if !git_lfs_git::refs::head_exists(repo)? {
            return Ok((Vec::new(), Vec::new()));
        }
        let Some(head) = repo.current_branch()? else {
            return Ok((vec!["HEAD".into()], Vec::new()));
        };
        return Ok((vec![head.into()], Vec::new()));
    }

    let mut include = Vec::new();
    let mut exclude = Vec::new();
    for arg in &sel.branches {
        match arg.as_encoded_bytes().strip_prefix(b"^") {
            Some(rest) => {
                let rest = crate::ref_args::from_bytes(rest);
                exclude.push(full_ref_name(repo, &rest));
            }
            None => include.push(full_ref_name(repo, arg)),
        }
    }
    Ok((include, exclude))
}

/// The full name of the ref that `name` means, such as `refs/heads/main`
/// for `main`.
///
/// A short name can also be a path, which Git then refuses as ambiguous,
/// and the rewritten ref is written under the name given. Git picks the
/// ref, so a tag wins over a branch of the same name. Anything that isn't
/// a ref, such as a commit ID, is returned as it is.
fn full_ref_name(repo: &git_lfs_git::Repo, name: &OsStr) -> OsString {
    if let Ok(full) = git_lfs_git::refs::full_name(repo, name)
        && full.starts_with(b"refs/")
    {
        return crate::ref_args::from_bytes(&full);
    }
    // Git prints no name when several refs match. Take the first in the
    // order Git itself looks them up.
    ["refs/", "refs/tags/", "refs/heads/", "refs/remotes/"]
        .iter()
        .map(|prefix| {
            let mut candidate = OsString::from(prefix);
            candidate.push(name);
            candidate
        })
        .find(|candidate| git_lfs_git::refs::exists(repo, candidate))
        .unwrap_or_else(|| name.to_owned())
}

/// Fail if any ref doesn't resolve to a commit.
///
/// The message is upstream's, which the shell tests grep.
fn validate_refs(
    repo: &git_lfs_git::Repo,
    include: &[OsString],
    exclude: &[OsString],
) -> Result<(), MigrateError> {
    for r in include.iter().chain(exclude.iter()) {
        let mut commit = r.clone();
        commit.push("^{commit}");
        if git_lfs_git::refs::resolve(repo, commit).is_none() {
            return Err(MigrateError::UnresolvedRef(r.clone()));
        }
    }
    Ok(())
}

/// Exclude the remote-tracking refs from the walk, so commits already
/// on a remote aren't rewritten.
///
/// As upstream, this applies unless the refs were chosen with
/// `--everything`, `--include-ref`, or `--exclude-ref`, so also with
/// branch arguments, and not in a bare repository. Unless `skip_fetch`,
/// every remote is fetched first, so that the refs are current, and a
/// fetch that fails is an error. The commits of each remote's tags are
/// excluded then too, as [`remote_tag_commits`] finds them.
fn exclude_remote_refs(
    repo: &git_lfs_git::Repo,
    sel: &RefSelection,
    exclude_refs: &mut Vec<OsString>,
) -> Result<(), MigrateError> {
    if sel.everything
        || !sel.include_ref.is_empty()
        || !sel.exclude_ref.is_empty()
        || repo.is_bare()
    {
        return Ok(());
    }
    if !sel.skip_fetch {
        // Upstream ends the step's line before it reports an error.
        let fetched = fetch_remotes(repo);
        step_done("Fetching remote refs");
        fetched?;
    }
    let mut excluded = list_remote_tracking_refs(repo);
    if !sel.skip_fetch {
        excluded.extend(remote_tag_commits(repo)?.into_iter().map(OsString::from));
    }
    for r in excluded {
        if !exclude_refs.contains(&r) {
            exclude_refs.push(r);
        }
    }
    Ok(())
}

/// The commits that the remotes' tags point at, and that this repository
/// has.
///
/// Upstream lists the tags with `git ls-remote` too, and excludes the
/// local tags of the same names. The remote's own commits are used here,
/// so a local tag that points elsewhere doesn't matter. A commit this
/// repository doesn't have can't be in the walk.
fn remote_tag_commits(repo: &git_lfs_git::Repo) -> Result<Vec<String>, MigrateError> {
    use git_lfs_git::cat_file::{CatFileBatchCheck, CatFileHeader};
    // By tag name, with the peeled commit of an annotated tag in place of
    // the tag object.
    let mut tags: std::collections::BTreeMap<String, String> = Default::default();
    for remote in repo.remotes()? {
        let listing = git_lfs_git::remote::ls_tags(repo, remote)
            .map_err(MigrateError::step(Step::ListRemoteTags(remote.clone())))?;
        for line in listing.lines() {
            let Some((oid, name)) = line.split_once('\t') else {
                continue;
            };
            let key = format!("{remote}\t{}", name.trim_end_matches("^{}"));
            if name.ends_with("^{}") || !tags.contains_key(&key) {
                tags.insert(key, oid.to_owned());
            }
        }
    }
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let mut check = CatFileBatchCheck::spawn(repo)?;
    let mut commits = Vec::new();
    for oid in tags.into_values() {
        if matches!(check.check(&oid)?, CatFileHeader::Found { .. }) && !commits.contains(&oid) {
            commits.push(oid);
        }
    }
    Ok(commits)
}

/// Run `git fetch` for every remote.
fn fetch_remotes(repo: &git_lfs_git::Repo) -> Result<(), MigrateError> {
    let remotes = repo.remotes()?;
    if remotes.is_empty() {
        return Ok(());
    }
    git_lfs_git::remote::fetch(repo, remotes).map_err(MigrateError::step(Step::Fetch))
}

/// Every ref under `refs/remotes/`, or none if `git` fails.
pub(super) fn list_remote_tracking_refs(repo: &git_lfs_git::Repo) -> Vec<OsString> {
    crate::ref_args::names(repo, &["refs/remotes/"]).unwrap_or_default()
}

/// The refs `--everything` rewrites.
///
/// Every ref except remote-tracking ones and the special refs upstream's
/// `isSpecialGitRef` skips: the stash, notes, bisect, and replace refs.
/// Upstream also rewrites remote-tracking branches.
pub(super) fn all_local_refs(repo: &git_lfs_git::Repo) -> Result<Vec<OsString>, MigrateError> {
    Ok(git_lfs_git::refs::list(repo, &[])?
        .into_iter()
        .filter_map(|r| {
            let lossy = String::from_utf8_lossy(&r.name);
            if lossy.starts_with("refs/remotes/") || is_special_ref(&lossy) {
                return None;
            }
            // The name keeps its bytes, which `lossy` may not have.
            let name = crate::ref_args::from_bytes(&r.name);
            // A tag of a tree or a blob has no history to rewrite.
            (r.kind == "commit" || peels_to_commit(repo, &name)).then_some(name)
        })
        .collect())
}

/// The revisions `refs` name, as the scanners take them.
pub(super) fn revs(repo: &git_lfs_git::Repo, refs: &[OsString]) -> Vec<String> {
    refs.iter().map(|r| crate::ref_args::rev(repo, r)).collect()
}

/// Whether `refname`, a tag object, leads to a commit.
fn peels_to_commit(repo: &git_lfs_git::Repo, refname: &OsStr) -> bool {
    let mut commit = refname.to_owned();
    commit.push("^{commit}");
    git_lfs_git::refs::resolve(repo, commit).is_some()
}

/// Whether `refname` isn't history, and so mustn't be rewritten.
fn is_special_ref(refname: &str) -> bool {
    refname == "refs/stash"
        || ["refs/notes/", "refs/bisect/", "refs/replace/"]
            .iter()
            .any(|prefix| refname.starts_with(prefix))
}

// An `--include` or `--exclude` pattern is escaped like one for
// `git lfs track`.
pub(super) use crate::track::escape_attr_pattern;

/// The `--include` or `--exclude` patterns, or `None` if there are none.
///
/// They match like `.gitattributes` patterns, as upstream: `a.txt`
/// matches `a.txt` in any directory, and `/a.txt` only at the root. They
/// ignore case if `core.ignorecase` is set.
pub(super) fn build_patterns(
    config: &git_lfs_git::Config,
    patterns: &[String],
) -> Option<PathPatterns> {
    if patterns.is_empty() {
        return None;
    }
    let ignore_case = config.bool("core.ignorecase", false);
    Some(PathPatterns::new(patterns, ignore_case))
}

pub(super) fn path_matches(
    path: &str,
    include: &Option<PathPatterns>,
    exclude: &Option<PathPatterns>,
) -> bool {
    if let Some(ex) = exclude
        && ex.is_match(path)
    {
        return false;
    }
    match include {
        Some(inc) => inc.is_match(path),
        None => true,
    }
}

/// The group `migrate info` reports a path under.
///
/// `assets/foo.png` becomes `*.png` and `.gitattributes` becomes
/// `*.gitattributes`. A file name with no dot, or ending in one, is its
/// own group.
pub(super) fn ext_group(path: &str) -> String {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    if let Some(idx) = leaf.rfind('.')
        && idx < leaf.len() - 1
    {
        return format!("*{}", &leaf[idx..]);
    }
    leaf.to_owned()
}

/// Whether the top-level `.gitattributes` is a symlink at the tip of
/// any of `refs`.
///
/// Earlier commits aren't checked. A ref that `git ls-tree` fails on
/// counts as no symlink.
pub(super) fn any_attrs_symlink(repo: &git_lfs_git::Repo, refs: &[OsString]) -> bool {
    for r in refs {
        let entry = git_lfs_git::object::tree_entry(repo, r, ".gitattributes");
        if entry.is_some_and(|entry| entry.mode == "120000") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_group_uses_extension() {
        assert_eq!(ext_group("foo.png"), "*.png");
        assert_eq!(ext_group("a/b/c.jpg"), "*.jpg");
        assert_eq!(ext_group("path/with.many.dots/file.tar.gz"), "*.gz");
    }

    #[test]
    fn ext_group_no_extension_uses_basename() {
        assert_eq!(ext_group("README"), "README");
        assert_eq!(ext_group("path/Makefile"), "Makefile");
    }

    #[test]
    fn ext_group_dotfiles_use_leading_dot_as_extension() {
        // Matches upstream, which reports `.gitattributes` as
        // `*.gitattributes`.
        assert_eq!(ext_group(".gitignore"), "*.gitignore");
        assert_eq!(ext_group("path/.env"), "*.env");
    }

    #[test]
    fn path_matches_include_and_exclude() {
        let inc = Some(PathPatterns::new(["*.bin"], false));
        let exc = Some(PathPatterns::new(["skip.bin"], false));
        assert!(path_matches("foo.bin", &inc, &exc));
        assert!(!path_matches("foo.txt", &inc, &exc));
        assert!(!path_matches("dir/skip.bin", &inc, &exc));
    }
}
