//! How the index or the working tree differs from a tree, as
//! `git diff-index` reports it, read with gix.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::diff::index::ChangeRef;
use gix::diff::rewrites::tracker::{self, ChangeKind};
use gix::filter::plumbing::pipeline::convert::ToGitOutcome;
use gix::index::entry::{Flags, Mode, Stage};
use gix::objs::tree::EntryMode;
use gix::status::plumbing::index_as_worktree::traits::{FastEq, SubmoduleStatus};
use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
use gix::status::plumbing::index_as_worktree_with_renames::{Entry, Recorder};
use gix::{ObjectId, oid};

use super::{OrGix, io_error, unsupported};
use crate::diff_index::DiffEntry;
use crate::{GixError, Unsupported};

/// Git's default for `diff.renameLimit`.
const RENAME_LIMIT: usize = 1000;

/// How the index differs from `treeish`, or with `cached` false, how the
/// working tree does, as `git diff-index -z` lists it.
///
/// A file in the working tree that differs from the index has no ID, as
/// Git doesn't hash it, unless it's new and `renames` has deletions to
/// pair it with. Without `lfs_filter`, the LFS filter isn't run on a file
/// whose content has to be read.
///
/// Unlike Git, this reads a file whose stat data changed, so a file whose
/// content didn't change isn't listed, even before the index is refreshed.
///
/// Unsupported where this doesn't answer as Git would: a sparse index,
/// an unmerged path, a path added with `--intent-to-add`, or, for the
/// working tree, a submodule or a path outside a sparse checkout.
pub(super) fn diff_index(
    mut repo: gix::Repository,
    treeish: &str,
    cached: bool,
    renames: bool,
    lfs_filter: bool,
) -> Result<Vec<DiffEntry>, GixError> {
    let Some(workdir) = repo.workdir().map(ToOwned::to_owned) else {
        // Git says why it needs one.
        return unsupported(Unsupported::Operation(
            "a repository without a working tree",
        ));
    };
    if !lfs_filter {
        without_lfs_filter(&mut repo).or_gix()?;
    }
    let tree = repo
        .rev_parse_single(format!("{treeish}^{{tree}}").as_str())
        .or_gix()?
        .detach();
    let index = repo.index_or_empty().or_gix()?;
    if index.is_sparse() {
        return unsupported(Unsupported::SparseIndex);
    }
    for entry in index.entries() {
        if entry.stage() != Stage::Unconflicted {
            return unsupported(Unsupported::UnmergedPaths);
        }
        if entry.flags.contains(Flags::INTENT_TO_ADD) {
            return unsupported(Unsupported::IntentToAdd);
        }
        if !cached && entry.mode.is_submodule() {
            return unsupported(Unsupported::Submodules);
        }
        if !cached && entry.flags.contains(Flags::SKIP_WORKTREE) {
            return unsupported(Unsupported::SparseCheckout);
        }
    }

    let null = ObjectId::null(repo.object_hash());
    // Every path, as Git compares without a pathspec. gix's default would
    // only match the current directory.
    let mut everything = repo
        .pathspec(
            false,
            None::<&str>,
            false,
            &index,
            gix::worktree::stack::state::attributes::Source::IdMapping,
        )
        .or_gix()?;
    let mut changes = BTreeMap::new();
    let outcome = repo.tree_index_status(
        &tree,
        &index,
        Some(&mut everything),
        gix::status::tree_index::TrackRenames::Disabled,
        |change, _, _| {
            let (path, raw) = Raw::from_index_change(&change);
            changes.insert(path, raw);
            Ok(gix::diff::index::Action::Continue(()))
        },
    );
    let tree_index = outcome.or_gix()?.tree_index;
    if !cached {
        let worktree = worktree_changes(&repo, &index).or_gix()?;
        for (path, change) in worktree {
            let src = tree_index
                .entry_by_path(path.as_bstr())
                .map(|e| (e.mode, e.id));
            match (change, src) {
                (Worktree::Removed, Some(src)) => {
                    changes.insert(path, Raw::deleted(src));
                }
                // Added to the index and gone from the working tree, which
                // Git doesn't list.
                (Worktree::Removed, None) => {
                    changes.remove(&path);
                }
                (Worktree::Changed(mode), src) => {
                    changes.insert(path, Raw::changed(src, mode));
                }
            }
        }
    }

    let changes: Vec<(BString, Raw)> = changes.into_iter().collect();
    let mut entries = if renames {
        pair_renames(&mut repo, &index, &workdir, changes, cached)?
    } else {
        changes
            .iter()
            .map(|(path, raw)| (path.clone(), Pending::new(raw, path.as_bstr())))
            .collect()
    };
    // Git lists a rename where its new path sorts.
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries
        .into_iter()
        .map(|(_, entry)| entry.finish(null))
        .collect())
}

/// Drop the LFS filter from `repo`'s config, as upstream runs
/// `git diff-index` with `-c filter.lfs.clean=` and the like.
fn without_lfs_filter(repo: &mut gix::Repository) -> gix::Result<()> {
    let mut config = repo.config_snapshot_mut();
    while config
        .remove_section("filter", Some("lfs".into()))
        .is_some()
    {}
    config.commit().map(drop)
}

/// `changes` with each addition that a deletion was renamed to listed as
/// one rename, as `git diff-index -M` pairs them, by the path of each
/// entry.
fn pair_renames(
    repo: &mut gix::Repository,
    index: &gix::index::State,
    workdir: &Path,
    mut changes: Vec<(BString, Raw)>,
    cached: bool,
) -> Result<Vec<(BString, Pending)>, GixError> {
    let rewrites = gix::diff::Rewrites {
        copies: None,
        percentage: Some(0.5),
        limit: rename_limit(repo),
        // Git pairs empty files too.
        track_empty: true,
    };
    // Where there's a rename to look for, Git hashes each added file in
    // the working tree, and lists it with that ID, renamed or not.
    let has = |status| changes.iter().any(|(_, raw)| raw.status == status);
    if !cached && has('D') && has('A') {
        // Pairing reads the files from the object database.
        repo.objects.enable_object_memory();
        let (mut pipeline, _) = repo.filter_pipeline(None).or_gix()?;
        for (path, raw) in &mut changes {
            if raw.status == 'A'
                && let Some((mode, id @ None)) = &mut raw.dst
            {
                let content = read_file(&mut pipeline, index, workdir, path.as_bstr(), *mode)?;
                *id = Some(repo.write_blob(content).or_gix()?.detach());
            }
        }
    }

    let mut platform = repo.diff_resource_cache_for_tree_diff().or_gix()?;
    let mut tracker = gix::diff::rewrites::Tracker::new(rewrites);
    let mut kept = Vec::new();
    for (at, (path, raw)) in changes.iter().enumerate() {
        let item = Tracked { at, raw: *raw };
        if item.kind().is_none() || tracker.try_push_change(item, path.as_bstr()).is_some() {
            kept.push(at);
        }
    }
    let mut entries = Vec::with_capacity(changes.len());
    tracker
        .emit(
            |dst, src| {
                match src {
                    Some(src) => {
                        let ((from_path, from), (to_path, to)) =
                            (&changes[src.change.at], &changes[dst.change.at]);
                        let similarity = src.similarity.map_or(100, |s| u16::from(s.percentage()));
                        entries.push((
                            to_path.clone(),
                            Pending::renamed(
                                from,
                                from_path.as_bstr(),
                                to,
                                to_path.as_bstr(),
                                similarity,
                            ),
                        ));
                    }
                    // Paired sources aren't given again.
                    None => kept.push(dst.change.at),
                }
                std::ops::ControlFlow::Continue(())
            },
            &mut platform,
            &repo.objects,
            |_| Ok::<_, std::convert::Infallible>(()),
            Default::default(),
        )
        .or_gix()?;
    for at in kept {
        let (path, raw) = &changes[at];
        entries.push((path.clone(), Pending::new(raw, path.as_bstr())));
    }
    Ok(entries)
}

/// The content of the file at `path` in the working tree, as `git add`
/// would store it with `mode`.
fn read_file(
    pipeline: &mut gix::filter::Pipeline<'_>,
    index: &gix::index::State,
    workdir: &Path,
    path: &BStr,
    mode: Mode,
) -> Result<Vec<u8>, GixError> {
    let rela = gix::path::from_bstr(path).or_gix()?;
    let full = workdir.join(&rela);
    let mut data = Vec::new();
    if mode == Mode::SYMLINK {
        let target = std::fs::read_link(&full).map_err(io_error)?;
        data.extend_from_slice(&gix::path::into_bstr(target).or_gix()?);
    } else {
        let file = std::fs::File::open(&full).map_err(io_error)?;
        let read = match pipeline.convert_to_git(file, &rela, index).or_gix()? {
            ToGitOutcome::Unchanged(mut file) => file.read_to_end(&mut data),
            ToGitOutcome::Process(mut read) => read.read_to_end(&mut data),
            ToGitOutcome::Buffer(buf) => {
                data.extend_from_slice(buf);
                Ok(buf.len())
            }
        };
        read.map_err(io_error)?;
    }
    Ok(data)
}

/// `diff.renameLimit`, or Git's default.
pub(super) fn rename_limit(repo: &gix::Repository) -> usize {
    repo.config_snapshot()
        .integer("diff.renameLimit")
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(RENAME_LIMIT)
}

/// How a file in the working tree differs from the index.
enum Worktree {
    Removed,
    /// Its content or mode differs, and it has this mode.
    Changed(Mode),
}

/// The files in the working tree that differ from the index, by path.
fn worktree_changes(
    repo: &gix::Repository,
    index: &gix::index::State,
) -> Result<BTreeMap<BString, Worktree>, gix::Error> {
    let mut recorder = Recorder::<(), ()>::default();
    repo.index_worktree_status(
        index,
        None::<&str>,
        &mut recorder,
        FastEq,
        NoSubmodules,
        &mut gix::progress::Discard,
        &AtomicBool::new(false),
        Default::default(),
    )?;
    let mut changes = BTreeMap::new();
    for record in recorder.records {
        let Entry::Modification {
            entry,
            rela_path,
            status,
            ..
        } = record
        else {
            continue;
        };
        let change = match status {
            EntryStatus::Change(Change::Removed) => Worktree::Removed,
            EntryStatus::Change(Change::Type { worktree_mode }) => Worktree::Changed(worktree_mode),
            EntryStatus::Change(Change::Modification {
                executable_bit_changed,
                ..
            }) => {
                let mut mode = entry.mode;
                if executable_bit_changed {
                    mode = if mode == Mode::FILE_EXECUTABLE {
                        Mode::FILE
                    } else {
                        Mode::FILE_EXECUTABLE
                    };
                }
                Worktree::Changed(mode)
            }
            // Ruled out before, as is a conflict.
            EntryStatus::Change(Change::SubmoduleModification(())) => continue,
            EntryStatus::NeedsUpdate(_)
            | EntryStatus::Conflict { .. }
            | EntryStatus::IntentToAdd => {
                continue;
            }
        };
        changes.insert(rela_path.to_owned(), change);
    }
    Ok(changes)
}

/// Submodules aren't compared, as the caller hands an index with one to
/// Git.
#[derive(Clone)]
struct NoSubmodules;

impl SubmoduleStatus for NoSubmodules {
    type Output = ();

    fn status(&mut self, _entry: &gix::index::Entry, _rela_path: &BStr) -> gix::Result<Option<()>> {
        Ok(None)
    }
}

/// One changed path, before renames are paired.
#[derive(Debug, Clone, Copy)]
struct Raw {
    status: char,
    /// Mode and ID in the tree.
    src: Option<(Mode, ObjectId)>,
    /// Mode and ID in the index or working tree. No ID for a file in the
    /// working tree that differs from the index.
    dst: Option<(Mode, Option<ObjectId>)>,
}

impl Raw {
    fn from_index_change(change: &ChangeRef<'_, '_>) -> (BString, Self) {
        match change {
            ChangeRef::Addition {
                location,
                entry_mode,
                id,
                ..
            } => (
                location.as_ref().to_owned(),
                Self {
                    status: 'A',
                    src: None,
                    dst: Some((*entry_mode, Some(id.as_ref().to_owned()))),
                },
            ),
            ChangeRef::Deletion {
                location,
                entry_mode,
                id,
                ..
            } => (
                location.as_ref().to_owned(),
                Self::deleted((*entry_mode, id.as_ref().to_owned())),
            ),
            ChangeRef::Modification {
                location,
                previous_entry_mode,
                previous_id,
                entry_mode,
                id,
                ..
            } => (
                location.as_ref().to_owned(),
                Self {
                    status: modified(*previous_entry_mode, *entry_mode),
                    src: Some((*previous_entry_mode, previous_id.as_ref().to_owned())),
                    dst: Some((*entry_mode, Some(id.as_ref().to_owned()))),
                },
            ),
            ChangeRef::Rewrite { .. } => unreachable!("renames aren't tracked here"),
        }
    }

    fn deleted(src: (Mode, ObjectId)) -> Self {
        Self {
            status: 'D',
            src: Some(src),
            dst: None,
        }
    }

    /// A file in the working tree with `mode` that differs from the
    /// index, and was `src` in the tree.
    fn changed(src: Option<(Mode, ObjectId)>, mode: Mode) -> Self {
        Self {
            status: src.map_or('A', |(src_mode, _)| modified(src_mode, mode)),
            src,
            dst: Some((mode, None)),
        }
    }
}

/// An entry to list, with its paths.
struct Pending {
    raw: Raw,
    /// The path in the tree, or the only path.
    src_name: BString,
    /// The new path, for a rename.
    dst_name: Option<BString>,
    similarity: Option<u16>,
}

impl Pending {
    fn new(raw: &Raw, path: &BStr) -> Self {
        Self {
            raw: *raw,
            src_name: path.to_owned(),
            dst_name: None,
            similarity: None,
        }
    }

    /// The deletion `from` and the addition `to` as one rename.
    fn renamed(from: &Raw, from_path: &BStr, to: &Raw, to_path: &BStr, similarity: u16) -> Self {
        Self {
            raw: Raw {
                status: 'R',
                src: from.src,
                dst: to.dst,
            },
            src_name: from_path.to_owned(),
            dst_name: Some(to_path.to_owned()),
            similarity: Some(similarity),
        }
    }

    fn finish(self, null: ObjectId) -> DiffEntry {
        let mode = |m: Option<Mode>| format!("{:06o}", m.map_or(0, |m| m.bits()));
        let hex = |id: Option<ObjectId>| id.unwrap_or(null).to_hex().to_string();
        let lossy = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        let dst_name = self.dst_name;
        DiffEntry {
            dst_mode: mode(self.raw.dst.map(|(m, _)| m)),
            src_sha: hex(self.raw.src.map(|(_, id)| id)),
            dst_sha: hex(self.raw.dst.and_then(|(_, id)| id)),
            status: self.raw.status,
            similarity: self.similarity,
            src_name: lossy(&self.src_name),
            dst_name: dst_name.as_deref().map(|n| lossy(n)),
            src_name_bytes: self.src_name.into(),
            dst_name_bytes: dst_name.map(Into::into),
        }
    }
}

/// `M`, or `T` where the kind of entry changed, such as from a file to a
/// symbolic link.
fn modified(from: Mode, to: Mode) -> char {
    const KIND: u32 = 0o170000;
    if from.bits() & KIND == to.bits() & KIND {
        'M'
    } else {
        'T'
    }
}

/// A deletion or addition, for pairing renames.
#[derive(Clone)]
struct Tracked {
    /// Where the change is in the list of changes.
    at: usize,
    raw: Raw,
}

impl Tracked {
    fn kind(&self) -> Option<ChangeKind> {
        match self.raw.status {
            'D' => Some(ChangeKind::Deletion),
            'A' => Some(ChangeKind::Addition),
            _ => None,
        }
    }
}

impl tracker::Change for Tracked {
    fn id(&self) -> Option<&oid> {
        match self.raw.status {
            'D' => self.raw.src.as_ref().map(|(_, id)| id.as_ref()),
            _ => self.raw.dst.as_ref().and_then(|(_, id)| id.as_deref()),
        }
    }

    fn kind(&self) -> ChangeKind {
        Tracked::kind(self).expect("only deletions and additions are tracked")
    }

    fn entry_mode(&self) -> EntryMode {
        let mode = match self.raw.status {
            'D' => self.raw.src.map(|(m, _)| m),
            _ => self.raw.dst.map(|(m, _)| m),
        };
        mode.and_then(|m| m.to_tree_entry_mode())
            .unwrap_or(EntryMode::from(gix::objs::tree::EntryKind::Blob))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::super::Gitoxide;
    use crate::backend::{Backend, Shell};
    use crate::tests::commit_helper::{init_repo, run};
    use crate::{GixError, Unsupported};

    fn write(dir: &Path, path: &str, content: &str) {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// Lines that a rename can be detected by.
    fn lines(n: usize, tag: &str) -> String {
        (0..n).map(|i| format!("line {i} of {tag}\n")).collect()
    }

    /// Both backends give the same answer for every mode.
    fn check(dir: &Path, treeish: &str, when: &str) {
        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let shell = Shell::open(dir).0;
        for cached in [true, false] {
            for renames in [true, false] {
                for lfs_filter in [true, false] {
                    let repo = gitoxide.repo.to_thread_local();
                    let ours = super::diff_index(repo, treeish, cached, renames, lfs_filter)
                        .unwrap_or_else(|e| panic!("fell back to git {when}: {e}"));
                    let theirs = shell
                        .diff_index(treeish, cached, renames, lfs_filter)
                        .unwrap();
                    assert_eq!(
                        ours, theirs,
                        "{when}: cached {cached}, renames {renames}, lfs filter {lfs_filter}"
                    );
                }
            }
        }
    }

    #[test]
    fn compares_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        // A filter that changes the content, so it matters whether it ran.
        run(dir, &["config", "filter.lfs.clean", "tr a-z A-Z"]);
        run(dir, &["config", "filter.lfs.smudge", "cat"]);
        write(dir, ".gitattributes", "*.up filter=lfs\n");
        for name in [
            "staged",
            "unstaged",
            "both",
            "removed",
            "deleted",
            "exact",
            "similar",
            "moved-then-edited",
            "mode",
            "kind",
        ] {
            write(dir, &format!("{name}.txt"), &lines(20, name));
        }
        write(dir, "empty", "");
        write(dir, "filtered.up", "lower case\n");
        write(dir, "sub/deep.txt", &lines(20, "deep"));
        run(dir, &["add", "-A"]);
        run(dir, &["commit", "--quiet", "-m", "base"]);
        check(dir, "HEAD", "with no changes");

        // Staged, unstaged, and both.
        write(dir, "staged.txt", "staged\n");
        write(dir, "both.txt", "staged\n");
        run(dir, &["add", "staged.txt", "both.txt"]);
        write(dir, "both.txt", "then changed\n");
        write(dir, "unstaged.txt", "unstaged\n");
        // Removed from the index, and from the working tree only.
        run(dir, &["rm", "--quiet", "--cached", "removed.txt"]);
        std::fs::remove_file(dir.join("deleted.txt")).unwrap();
        // Added, added then changed, and added then deleted.
        write(dir, "new.txt", "new\n");
        write(dir, "new-changed.txt", "new\n");
        write(dir, "new-gone.txt", "new\n");
        run(dir, &["add", "new.txt", "new-changed.txt", "new-gone.txt"]);
        write(dir, "new-changed.txt", "changed\n");
        std::fs::remove_file(dir.join("new-gone.txt")).unwrap();
        // Renamed exactly, with an edit, and edited after the rename.
        std::fs::create_dir(dir.join("z")).unwrap();
        run(dir, &["mv", "exact.txt", "z/exact.txt"]);
        run(dir, &["mv", "similar.txt", "similar-renamed.txt"]);
        write(
            dir,
            "similar-renamed.txt",
            &(lines(20, "similar") + "one more\n"),
        );
        run(dir, &["add", "similar-renamed.txt"]);
        run(dir, &["mv", "moved-then-edited.txt", "a-moved.txt"]);
        write(
            dir,
            "a-moved.txt",
            &(lines(20, "moved-then-edited") + "edited\n"),
        );
        run(dir, &["mv", "empty", "empty-renamed"]);
        // The executable bit, and a file that became a link.
        let mode = dir.join("mode.txt");
        std::fs::set_permissions(&mode, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(dir.join("kind.txt")).unwrap();
        std::os::unix::fs::symlink("staged.txt", dir.join("kind.txt")).unwrap();
        // The filtered file rewritten as it was, and one added and then
        // changed, whose ID depends on whether the filter runs.
        write(dir, "filtered.up", "lower case\n");
        write(dir, "new.up", "new\n");
        run(dir, &["add", "new.up"]);
        write(dir, "new.up", "changed\n");
        write(dir, "sub/deep.txt", "changed\n");
        // Git reads a file whose stat data changed only after a refresh.
        run(dir, &["update-index", "-q", "--refresh"]);
        check(dir, "HEAD", "with changes");

        // From a subdirectory, and against another tree.
        check(&dir.join("sub"), "HEAD", "from a subdirectory");
        let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        check(dir, empty, "against the empty tree");
    }

    #[test]
    fn hands_an_unmerged_index_to_git() {
        let tmp = init_repo();
        let dir = tmp.path();
        write(dir, "a.txt", "base\n");
        run(dir, &["add", "a.txt"]);
        run(dir, &["commit", "--quiet", "-m", "base"]);
        run(dir, &["checkout", "--quiet", "-b", "other"]);
        write(dir, "a.txt", "other\n");
        run(dir, &["commit", "--quiet", "-am", "other"]);
        run(dir, &["checkout", "--quiet", "main"]);
        write(dir, "a.txt", "main\n");
        run(dir, &["commit", "--quiet", "-am", "main"]);
        let merge = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["merge", "--quiet", "other"])
            .output()
            .unwrap();
        assert!(!merge.status.success(), "the merge should conflict");
        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let repo = gitoxide.repo.to_thread_local();
        assert!(matches!(
            super::diff_index(repo, "HEAD", true, true, true),
            Err(GixError::Unsupported {
                what: Unsupported::UnmergedPaths,
                ..
            })
        ));
    }
}
