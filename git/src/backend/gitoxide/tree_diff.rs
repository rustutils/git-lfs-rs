//! How two trees differ, with renames found as `git log` and `git diff`
//! find them.
//!
//! gix finds renames too, but measures how similar two files are its own
//! way, and pairs files Git doesn't, such as two small pointer files. So
//! this follows Git's `diffcore-rename.c`: exact renames first, then
//! files whose name is the only one of its kind on each side, then the
//! best of the rest, each scored as Git scores them.

use std::collections::HashMap;

use gix::ObjectId;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::tree::EntryMode;
use gix::worktree::stack::state::attributes::Source;

use super::{OrGix, unsupported};
use crate::{GixError, Unsupported};

/// Git's similarity score of identical files.
const MAX_SCORE: u64 = 60_000;
/// Git's default `-M`: half.
const MINIMUM_SCORE: u64 = MAX_SCORE / 2;
/// What a file whose name is the only one of its kind on both sides needs:
/// halfway from the minimum to identical.
const BASENAME_SCORE: u64 = MINIMUM_SCORE + (MAX_SCORE - MINIMUM_SCORE) / 2;
/// How many sources Git keeps in mind for each destination.
const CANDIDATES: usize = 4;
/// How much of a file Git looks at for a NUL, to tell it's binary.
const FIRST_FEW_BYTES: usize = 8000;
/// Git's default `core.bigFileThreshold`, above which a file is binary.
pub(super) const BIG_FILE: u64 = 512 * 1024 * 1024;
/// Git's default `diff.renameLimit`.
const RENAME_LIMIT: i64 = 1000;

/// One side of a file in a diff.
#[derive(Clone)]
pub(super) struct Side {
    pub(super) path: BString,
    pub(super) mode: EntryMode,
    pub(super) id: ObjectId,
}

/// A file in a diff: what it was and what it became.
pub(super) struct Pair {
    pub(super) old: Option<Side>,
    pub(super) new: Option<Side>,
}

impl Pair {
    /// The path Git lists the file at: where it went, unless it's gone.
    pub(super) fn path(&self) -> &BStr {
        match (&self.old, &self.new) {
            (_, Some(new)) => new.path.as_bstr(),
            (Some(old), None) => old.path.as_bstr(),
            (None, None) => unreachable!("a pair has a side"),
        }
    }
}

/// The paths of the files that differ between the trees of `from` and
/// `to`, or with `to` `None`, that the commit `from` changed from its
/// parent, as `git diff-tree --name-only -r --root <from> [<to>]` lists
/// them: by path, with submodules. A root commit changed all of its files
/// and a merge none.
///
/// Unsupported where gix can't find a revision, which Git may resolve.
pub(super) fn changed_files(
    repo: &gix::Repository,
    from: &str,
    to: Option<&str>,
) -> Result<Vec<std::path::PathBuf>, GixError> {
    use gix::object::tree::diff::ChangeDetached as Change;
    let id = |rev: &str| match super::refs::resolve(repo, std::ffi::OsStr::new(rev))? {
        Some(hex) => ObjectId::from_hex(hex.as_bytes()).or_gix(),
        None => unsupported(Unsupported::Operation("revisions gix can't find")),
    };
    let tree = |id: ObjectId| -> Result<ObjectId, GixError> {
        Ok(repo.find_object(id).or_gix()?.peel_to_tree().or_gix()?.id)
    };
    let (old, new) = match to {
        Some(to) => (tree(id(from)?)?, tree(id(to)?)?),
        None => {
            let commit = repo
                .find_object(id(from)?)
                .or_gix()?
                .peel_to_commit()
                .or_gix()?;
            let parents: Vec<ObjectId> = commit.parent_ids().map(|id| id.detach()).collect();
            let old = match parents.as_slice() {
                [] => repo.empty_tree().id,
                [parent] => tree(*parent)?,
                // Git shows no diff for a merge without `-m` or `-c`.
                _ => return Ok(Vec::new()),
            };
            (old, commit.tree_id().or_gix()?.detach())
        }
    };
    let old = repo.find_tree(old).or_gix()?;
    let new = repo.find_tree(new).or_gix()?;
    let mut options = gix::diff::Options::default();
    options.track_path().track_rewrites(None);
    let mut paths = Vec::new();
    for change in repo.diff_tree_to_tree(&old, &new, options).or_gix()? {
        let (location, modes) = match change {
            Change::Addition {
                location,
                entry_mode,
                ..
            }
            | Change::Deletion {
                location,
                entry_mode,
                ..
            } => (location, [entry_mode, entry_mode]),
            Change::Modification {
                location,
                previous_entry_mode,
                entry_mode,
                ..
            } => (location, [previous_entry_mode, entry_mode]),
            Change::Rewrite { .. } => unreachable!("renames aren't tracked"),
        };
        // A directory isn't listed, but a file it replaced is.
        if modes.iter().any(|mode| !mode.is_tree()) {
            paths.push(location);
        }
    }
    paths.sort();
    Ok(paths
        .iter()
        .map(|path| crate::path_from_bytes(path))
        .collect())
}

/// Compares trees as Git does.
pub(super) struct TreeDiff<'r> {
    repo: &'r gix::Repository,
    attributes: gix::AttributeStack<'r>,
    /// `diff.renameLimit`, or `None` without renames.
    rename_limit: Option<i64>,
}

impl<'r> TreeDiff<'r> {
    /// For `repo`, with renames as `diff.renames` says.
    ///
    /// Unsupported for copies, for config that changes which files Git
    /// shows or which it takes for binary, and where Git reads attributes
    /// from somewhere other than the working tree: a repository without
    /// one, `attr.tree` and `GIT_ATTR_SOURCE`.
    pub(super) fn new(
        repo: &'r gix::Repository,
        index: &gix::index::State,
    ) -> Result<Self, GixError> {
        let config = repo.config_snapshot();
        let renames = match config.string("diff.renames") {
            None => true,
            Some(value)
                if [&b"copy"[..], b"copies"].contains(&value.to_ascii_lowercase().as_slice()) =>
            {
                return unsupported(Unsupported::Config);
            }
            Some(_) => match config.boolean("diff.renames") {
                Some(renames) => renames,
                None => return unsupported(Unsupported::Config),
            },
        };
        if config.boolean("diff.relative") == Some(true) {
            return unsupported(Unsupported::Config);
        }
        for key in [
            "diff.ignoreSubmodules",
            "core.bigFileThreshold",
            "attr.tree",
        ] {
            if config.string(key).is_some() {
                return unsupported(Unsupported::Config);
            }
        }
        if std::env::var_os("GIT_ATTR_SOURCE").is_some() {
            return unsupported(Unsupported::Variable("GIT_ATTR_SOURCE"));
        }
        if repo.workdir().is_none() {
            return unsupported(Unsupported::Operation(
                "a repository without a working tree",
            ));
        }
        let limit = config.integer("diff.renameLimit").unwrap_or(RENAME_LIMIT);
        Ok(TreeDiff {
            repo,
            attributes: repo
                .attributes_only(index, Source::WorktreeThenIdMapping)
                .or_gix()?,
            rename_limit: renames.then_some(limit),
        })
    }

    /// How the tree `new` differs from `old`, file by file, in Git's
    /// order: by path, a rename where it went. Submodules are included,
    /// directories aren't.
    pub(super) fn diff(&mut self, old: ObjectId, new: ObjectId) -> Result<Vec<Pair>, GixError> {
        use gix::object::tree::diff::ChangeDetached as Change;
        let old = self.repo.find_tree(old).or_gix()?;
        let new = self.repo.find_tree(new).or_gix()?;
        let mut options = gix::diff::Options::default();
        options.track_path().track_rewrites(None);
        let file = |path: BString, mode: EntryMode, id| {
            (!mode.is_tree()).then_some(Side { path, mode, id })
        };
        let mut pairs = Vec::new();
        for change in self.repo.diff_tree_to_tree(&old, &new, options).or_gix()? {
            let (old, new) = match change {
                Change::Addition {
                    location,
                    entry_mode,
                    id,
                    ..
                } => (None, file(location, entry_mode, id)),
                Change::Deletion {
                    location,
                    entry_mode,
                    id,
                    ..
                } => (file(location, entry_mode, id), None),
                Change::Modification {
                    location,
                    previous_entry_mode,
                    previous_id,
                    entry_mode,
                    id,
                } => (
                    file(location.clone(), previous_entry_mode, previous_id),
                    file(location, entry_mode, id),
                ),
                Change::Rewrite { .. } => unreachable!("renames aren't tracked"),
            };
            if old.is_some() || new.is_some() {
                pairs.push(Pair { old, new });
            }
        }
        pairs.sort_by(|a, b| a.path().cmp(b.path()));
        if let Some(limit) = self.rename_limit {
            pairs = self.find_renames(pairs, limit)?;
        }
        Ok(pairs)
    }

    /// `pairs` with each deletion that a file was renamed from joined with
    /// the addition, as Git's `diffcore_rename` does.
    fn find_renames(&mut self, pairs: Vec<Pair>, limit: i64) -> Result<Vec<Pair>, GixError> {
        let sources: Vec<usize> = (0..pairs.len())
            .filter(|&i| pairs[i].new.is_none())
            .collect();
        let dests: Vec<usize> = (0..pairs.len())
            .filter(|&i| pairs[i].old.is_none())
            .collect();
        let source = |s: usize| pairs[sources[s]].old.as_ref().expect("a deletion");
        let dest = |d: usize| pairs[dests[d]].new.as_ref().expect("an addition");
        let mut used = vec![false; sources.len()];
        // The source each destination was renamed from.
        let mut renamed: Vec<Option<usize>> = vec![None; dests.len()];

        // Exact renames, preferring a source with the same name.
        for (d, renamed_from) in renamed.iter_mut().enumerate() {
            let target = dest(d);
            let mut best = None;
            let mut best_score = 0;
            let mut left = 100;
            for (s, &taken) in used.iter().enumerate() {
                let candidate = source(s);
                if candidate.id != target.id || taken {
                    continue;
                }
                let regular = is_regular(candidate.mode) && is_regular(target.mode);
                if !regular && candidate.mode != target.mode {
                    continue;
                }
                let score = 1 + u8::from(basename_same(
                    candidate.path.as_bstr(),
                    target.path.as_bstr(),
                ));
                if score > best_score {
                    best = Some(s);
                    best_score = score;
                    if score == 2 {
                        break;
                    }
                }
                left -= 1;
                if left == 0 {
                    break;
                }
            }
            if let Some(s) = best {
                used[s] = true;
                *renamed_from = Some(s);
            }
        }

        let left_sources =
            |used: &[bool]| (0..sources.len()).filter(|&s| !used[s]).collect::<Vec<_>>();
        let left_dests = |renamed: &[Option<usize>]| {
            (0..dests.len())
                .filter(|&d| renamed[d].is_none())
                .collect::<Vec<_>>()
        };
        let mut scores = Similarity::default();

        // Files whose name is the only one of its kind among the sources
        // and among the destinations left.
        let remaining_sources = left_sources(&used);
        let remaining_dests = left_dests(&renamed);
        if !remaining_sources.is_empty() && !remaining_dests.is_empty() {
            let source_names = unique(
                remaining_sources
                    .iter()
                    .map(|&s| (s, source(s).path.as_bstr()))
                    .collect(),
            );
            let dest_names = unique(
                remaining_dests
                    .iter()
                    .map(|&d| (d, dest(d).path.as_bstr()))
                    .collect(),
            );
            for &s in &remaining_sources {
                let name = basename(source(s).path.as_bstr());
                let Some(d) = dest_names.get(name) else {
                    continue;
                };
                let (Some(Some(_)), Some(d)) = (source_names.get(name), *d) else {
                    continue;
                };
                if renamed[d].is_some() {
                    continue;
                }
                let score = self.similarity(&mut scores, source(s), dest(d))?;
                if score < BASENAME_SCORE {
                    continue;
                }
                used[s] = true;
                renamed[d] = Some(s);
            }
        }

        // The best of the rest, unless there are too many to compare.
        let remaining_sources = left_sources(&used);
        let remaining_dests = left_dests(&renamed);
        let too_many = limit > 0
            && (remaining_sources.len() as u128) * (remaining_dests.len() as u128)
                > (limit as u128) * (limit as u128);
        if !remaining_sources.is_empty() && !remaining_dests.is_empty() && !too_many {
            let mut matrix = Vec::new();
            for &d in &remaining_dests {
                let mut best: [Option<Candidate>; CANDIDATES] = [None; CANDIDATES];
                for &s in &remaining_sources {
                    let candidate = Candidate {
                        score: self.similarity(&mut scores, source(s), dest(d))?,
                        same_name: basename_same(source(s).path.as_bstr(), dest(d).path.as_bstr()),
                        source: s,
                        dest: d,
                    };
                    record_if_better(&mut best, candidate);
                }
                matrix.extend(best);
            }
            matrix.sort_by(compare);
            for candidate in matrix {
                let Some(candidate) = candidate else {
                    break;
                };
                if candidate.score < MINIMUM_SCORE {
                    break;
                }
                if renamed[candidate.dest].is_some() || used[candidate.source] {
                    continue;
                }
                used[candidate.source] = true;
                renamed[candidate.dest] = Some(candidate.source);
            }
        }

        // Each renamed destination takes its source's old side, and the
        // source's deletion goes.
        let mut old_of: HashMap<usize, Side> = HashMap::new();
        let mut gone = vec![false; pairs.len()];
        for (d, s) in renamed.iter().enumerate() {
            if let Some(s) = s {
                old_of.insert(dests[d], source(*s).clone());
                gone[sources[*s]] = true;
            }
        }
        Ok(pairs
            .into_iter()
            .enumerate()
            .filter(|(at, _)| !gone[*at])
            .map(|(at, mut pair)| {
                if let Some(old) = old_of.remove(&at) {
                    pair.old = Some(old);
                }
                pair
            })
            .collect())
    }

    /// How similar `dst` is to `src`, as Git's `estimate_similarity`
    /// scores it.
    fn similarity(
        &mut self,
        cache: &mut Similarity,
        src: &Side,
        dst: &Side,
    ) -> Result<u64, GixError> {
        if !is_regular(src.mode) || !is_regular(dst.mode) {
            return Ok(0);
        }
        let src_size = self.repo.find_header(src.id).or_gix()?.size();
        let dst_size = self.repo.find_header(dst.id).or_gix()?.size();
        let max_size = src_size.max(dst_size);
        let base_size = src_size.min(dst_size);
        // Git doesn't consider a change in size this large.
        if u128::from(max_size) * u128::from(MAX_SCORE - MINIMUM_SCORE)
            < u128::from(max_size - base_size) * u128::from(MAX_SCORE)
        {
            return Ok(0);
        }
        if max_size > BIG_FILE {
            return unsupported(Unsupported::Operation("renames of big files"));
        }
        let src_key = self.count(cache, src)?;
        let dst_key = self.count(cache, dst)?;
        let (src_spans, dst_spans) = (&cache.spans[&src_key], &cache.spans[&dst_key]);
        let copied: u64 = src_spans
            .iter()
            .map(|(hash, count)| (*count).min(dst_spans.get(hash).copied().unwrap_or(0)))
            .sum();
        if dst_size == 0 {
            return Ok(0);
        }
        Ok(copied * MAX_SCORE / max_size)
    }

    /// Counts the chunks of `file` into `cache`, unless they're there,
    /// and gives where.
    fn count(
        &mut self,
        cache: &mut Similarity,
        file: &Side,
    ) -> Result<(BString, ObjectId), GixError> {
        let key = (file.path.clone(), file.id);
        if !cache.spans.contains_key(&key) {
            let data = self.repo.find_object(file.id).or_gix()?.detach().data;
            let text = !self.is_binary(file, &data)?;
            cache.spans.insert(key.clone(), spans(&data, text));
        }
        Ok(key)
    }

    /// Whether Git takes `file`, with `data`, for binary: by its `diff`
    /// attribute, which only a regular file has, or else a NUL near the
    /// start.
    pub(super) fn is_binary(&mut self, file: &Side, data: &[u8]) -> Result<bool, GixError> {
        let nul = data[..data.len().min(FIRST_FEW_BYTES)].contains(&0);
        if !is_regular(file.mode) {
            return Ok(nul);
        }
        let mut outcome = self.attributes.attribute_matches();
        outcome.initialize_with_selection(&Default::default(), ["diff"]);
        self.attributes
            .at_entry(file.path.as_bstr(), Some(gix::index::entry::Mode::FILE))
            .or_gix()?
            .matching_attributes(&mut outcome);
        if let Some(found) = outcome.iter_selected().next() {
            match found.assignment.state {
                gix::attrs::StateRef::Set => return Ok(false),
                gix::attrs::StateRef::Unset => return Ok(true),
                gix::attrs::StateRef::Value(driver) => {
                    let key = format!("diff.{}.binary", driver.as_bstr());
                    if self.repo.config_snapshot().string(key.as_str()).is_some() {
                        return unsupported(Unsupported::Config);
                    }
                }
                _ => {}
            }
        }
        Ok(nul)
    }
}

/// The chunks counted of each file, by path and ID, as they're needed.
/// The path matters: its attributes say whether the file is text.
#[derive(Default)]
struct Similarity {
    spans: HashMap<(BString, ObjectId), HashMap<u32, u64>>,
}

/// A source that a destination may have been renamed from, with its
/// score.
#[derive(Clone, Copy)]
struct Candidate {
    score: u64,
    same_name: bool,
    source: usize,
    dest: usize,
}

/// Git's `score_compare`: better candidates first, and none last.
fn compare(a: &Option<Candidate>, b: &Option<Candidate>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => b
            .score
            .cmp(&a.score)
            .then_with(|| b.same_name.cmp(&a.same_name)),
    }
}

/// Keep `candidate` among `best` if it's better than the worst there, as
/// Git's `record_if_better` does.
fn record_if_better(best: &mut [Option<Candidate>; CANDIDATES], candidate: Candidate) {
    let mut worst = 0;
    for i in 1..CANDIDATES {
        if compare(&best[i], &best[worst]).is_gt() {
            worst = i;
        }
    }
    if compare(&best[worst], &Some(candidate)).is_gt() {
        best[worst] = Some(candidate);
    }
}

/// The index of each name among `paths`, or `None` for a name more
/// than one has.
fn unique(paths: Vec<(usize, &BStr)>) -> HashMap<&[u8], Option<usize>> {
    let mut by_name: HashMap<&[u8], Option<usize>> = HashMap::new();
    for (at, path) in paths {
        by_name
            .entry(basename(path))
            .and_modify(|v| *v = None)
            .or_insert(Some(at));
    }
    by_name
}

/// Whether `mode` is a regular file, executable or not.
fn is_regular(mode: EntryMode) -> bool {
    mode.is_blob()
}

/// The part of `path` after its last `/`.
fn basename(path: &BStr) -> &[u8] {
    path.rfind_byte(b'/').map_or(path, |at| &path[at + 1..])
}

/// Whether `a` and `b` have the same name, as Git's `basename_same`
/// says.
fn basename_same(a: &BStr, b: &BStr) -> bool {
    basename(a) == basename(b)
}

/// How many bytes of `data` are in chunks with each hash, as Git's
/// `hash_chars` counts them: a chunk ends at a newline or after 64 bytes.
/// In `text`, a carriage return before a newline isn't counted.
fn spans(data: &[u8], text: bool) -> HashMap<u32, u64> {
    const HASHBASE: u32 = 107_927;
    let mut spans: HashMap<u32, u64> = HashMap::new();
    let (mut accum1, mut accum2, mut n) = (0u32, 0u32, 0u64);
    for (at, &c) in data.iter().enumerate() {
        if text && c == b'\r' && data.get(at + 1) == Some(&b'\n') {
            continue;
        }
        let old1 = accum1;
        accum1 = (accum1 << 7) ^ (accum2 >> 25);
        accum2 = (accum2 << 7) ^ (old1 >> 25);
        accum1 = accum1.wrapping_add(u32::from(c));
        n += 1;
        if n < 64 && c != b'\n' {
            continue;
        }
        let hash = accum1.wrapping_add(accum2.wrapping_mul(0x61)) % HASHBASE;
        *spans.entry(hash).or_default() += n;
        (accum1, accum2, n) = (0, 0, 0);
    }
    if n > 0 {
        let hash = accum1.wrapping_add(accum2.wrapping_mul(0x61)) % HASHBASE;
        *spans.entry(hash).or_default() += n;
    }
    spans
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use crate::tests::commit_helper::{init_repo, run};

    /// The renames between the trees `old` and `new`, with `attributes`,
    /// as this finds them and as `git diff-tree -M` does.
    fn renames(
        config: &[&str],
        attributes: &str,
        old: &[(&str, Vec<u8>)],
        new: &[(&str, Vec<u8>)],
    ) -> [Vec<(String, String)>; 2] {
        let tmp = init_repo();
        let dir = tmp.path();
        std::fs::write(dir.join(".gitattributes"), attributes).unwrap();
        for setting in config {
            let (key, value) = setting.split_once('=').unwrap();
            run(dir, &["config", key, value]);
        }
        let commit = |files: &[(&str, Vec<u8>)]| {
            run(dir, &["rm", "-rq", "--ignore-unmatch", "--", "*/*"]);
            for (path, content) in files {
                let path = dir.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
            }
            run(dir, &["add", "-A"]);
            run(dir, &["commit", "-qm", "c", "--allow-empty"]);
            tree(dir, "HEAD")
        };
        let (old, new) = (commit(old), commit(new));

        let repo = gix::open(dir).unwrap();
        let index = repo.index_or_empty().unwrap();
        let mut diff = super::TreeDiff::new(&repo, &index).unwrap();
        let ours = diff
            .diff(old, new)
            .unwrap()
            .into_iter()
            .filter_map(|pair| Some((pair.old?.path.to_string(), pair.new?.path.to_string())))
            .filter(|(old, new)| old != new)
            .collect();
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["diff-tree", "-r", "-M", "--name-status", "HEAD^", "HEAD"])
            .output()
            .unwrap();
        let git = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with('R'))
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                (fields[1].to_owned(), fields[2].to_owned())
            })
            .collect();
        [ours, git]
    }

    fn tree(dir: &Path, rev: &str) -> gix::ObjectId {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", &format!("{rev}^{{tree}}")])
            .output()
            .unwrap();
        gix::ObjectId::from_hex(String::from_utf8(out.stdout).unwrap().trim().as_bytes()).unwrap()
    }

    /// 20 lines, of which the first `changed` differ from `base`.
    fn text(base: &str, changed: usize) -> Vec<u8> {
        (0..20)
            .map(|n| {
                let word = if n < changed { "changed" } else { base };
                format!("{word} line {n:02}\n")
            })
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn finds_renames_as_git_does() {
        let check_with = |config: &[&str],
                          attributes,
                          old: &[(&str, Vec<u8>)],
                          new: &[(&str, Vec<u8>)],
                          expected: &[(&str, &str)]| {
            let [ours, git] = renames(config, attributes, old, new);
            let expected: Vec<_> = expected
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect();
            assert_eq!(git, expected, "the case itself");
            assert_eq!(ours, git);
        };
        let check = |attributes,
                     old: &[(&str, Vec<u8>)],
                     new: &[(&str, Vec<u8>)],
                     expected: &[(&str, &str)]| {
            check_with(&[], attributes, old, new, expected)
        };
        // A file with the same name, the only one, is renamed to if it's
        // three quarters the same, even where another is more alike.
        check(
            "",
            &[("d/file", text("same", 0))],
            &[("e/file", text("same", 4)), ("z/other", text("same", 1))],
            &[("d/file", "e/file")],
        );
        // Less alike than that, it's left to the best match.
        check(
            "",
            &[("d/file", text("same", 0))],
            &[("e/file", text("same", 8)), ("z/other", text("same", 1))],
            &[("d/file", "z/other")],
        );
        // That's only so for a name no other source has.
        check(
            "",
            &[("d/file", text("same", 0)), ("e/file", text("else", 0))],
            &[("y/file", text("same", 4)), ("z/other", text("same", 1))],
            &[("d/file", "z/other")],
        );
        // Of two sources as alike, the one with the same name wins.
        check(
            "",
            &[("a/other", text("same", 0)), ("x/name", text("same", 0))],
            &[("y/name", text("same", 8))],
            &[("x/name", "y/name")],
        );
        // A file whose `diff` attribute is set is text, even with a NUL,
        // so a carriage return before a newline doesn't count.
        let lf: Vec<u8> = [&b"\0"[..], &text("same", 0)].concat();
        let crlf = String::from_utf8(lf.clone()).unwrap().replace('\n', "\r\n");
        check(
            "t/* diff\n",
            &[("t/a", crlf.into_bytes())],
            &[("t/b", lf)],
            &[("t/a", "t/b")],
        );
        // A file half the size of the other, which it's all of, is just
        // similar enough.
        let half = b"abcdefghi\n".repeat(2);
        check(
            "",
            &[("d/a", half.clone())],
            &[("e/b", [half, b"zzzzzzzzz\n".repeat(2)].concat())],
            &[("d/a", "e/b")],
        );
        // With more sources and destinations than `diff.renameLimit`
        // allows, there's no renaming but by content or name.
        let renamed = [("a/x", text("same", 0)), ("b/y", text("else", 0))];
        let edited = [("c/x2", text("same", 2)), ("d/y2", text("else", 2))];
        check_with(&["diff.renameLimit=1"], "", &renamed, &edited, &[]);
        check_with(
            &["diff.renameLimit=0"],
            "",
            &renamed,
            &edited,
            &[("a/x", "c/x2"), ("b/y", "d/y2")],
        );
    }

    /// Lines in different chunks with the same hash count as the same, as
    /// they do for Git, which hashes them the same way.
    #[test]
    fn chunks_with_the_same_hash_match_as_in_git() {
        use std::collections::HashMap;
        // Lines that look random, so their hashes spread out.
        let line = |n: u64| format!("{:016x}\n", n.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut seen = HashMap::new();
        // Enough lines for two to share a hash modulo Git's base, which
        // two hashes alike in all their bits wouldn't be.
        let (a, b) = (0..10_000)
            .find_map(|n| {
                let spans = super::spans(line(n).as_bytes(), true);
                let hash = *spans.keys().next().unwrap();
                seen.insert(hash, n).map(|other| (other, n))
            })
            .unwrap();
        let file = |n: u64| line(n).repeat(20).into_bytes();
        let [ours, git] = renames(&[], "", &[("d/old", file(a))], &[("e/new", file(b))]);
        assert_eq!(git, [("d/old".to_owned(), "e/new".to_owned())]);
        assert_eq!(ours, git);
    }

    /// `files` with each path borrowed.
    fn borrowed(files: &[(String, Vec<u8>)]) -> Vec<(&str, Vec<u8>)> {
        files.iter().map(|(p, c)| (p.as_str(), c.clone())).collect()
    }

    /// Renames found among files of random sizes, made from each other by
    /// random edits, so that their scores land on Git's thresholds.
    #[test]
    fn finds_renames_as_git_does_at_random() {
        let mut rng = crate::tests::Rng(0x5851_f42d_4c95_7f2d);
        let file = |rng: &mut crate::tests::Rng, from: Option<&[u8]>| -> Vec<u8> {
            let mut lines: Vec<String> = match from {
                Some(from) => String::from_utf8(from.to_vec())
                    .unwrap()
                    .split_inclusive('\n')
                    .map(str::to_owned)
                    .collect(),
                None => (0..1 + rng.below(24))
                    .map(|n| format!("line {n:02} of {}\n", rng.below(3)))
                    .collect(),
            };
            for _ in 0..rng.below(6) {
                let at = rng.below(lines.len() + 1);
                match rng.below(3) {
                    0 if at < lines.len() => drop(lines.remove(at)),
                    1 if at < lines.len() => lines[at] = format!("edit {}\n", rng.below(100)),
                    _ => lines.insert(at, format!("new {}\n", rng.below(100))),
                }
            }
            if rng.below(6) == 0 {
                lines.push("x".repeat(60 + rng.below(80)));
            }
            let mut text = lines.concat();
            if rng.below(4) == 0 {
                text.pop();
            }
            text.into_bytes()
        };
        let names = ["file", "other", "name"];
        for case in 0..40 {
            let old: Vec<(String, Vec<u8>)> = (0..1 + rng.below(3))
                .map(|i| {
                    let path = format!("o{i}/{}", names[rng.below(names.len())]);
                    (path, file(&mut rng, None))
                })
                .collect();
            let new: Vec<(String, Vec<u8>)> = (0..1 + rng.below(3))
                .map(|i| {
                    let path = format!("n{i}/{}", names[rng.below(names.len())]);
                    let from = (rng.below(4) != 0).then(|| &old[rng.below(old.len())].1[..]);
                    (path, file(&mut rng, from))
                })
                .collect();
            let [ours, git] = renames(&[], "", &borrowed(&old), &borrowed(&new));
            assert_eq!(ours, git, "case {case}: {old:?} to {new:?}");
        }
    }

    /// The ID that `git rev-parse` gives for `rev` in `dir`.
    fn rev_parse(dir: &Path, rev: &str) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", rev])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn lists_changed_files_as_git_does() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        use crate::backend::{Backend, Shell};
        let tmp = init_repo();
        let dir = tmp.path();
        let write = |path: &str, content: &str| {
            let full = dir.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        };
        let commit = |message: &str| {
            run(dir, &["add", "-A"]);
            run(dir, &["commit", "-q", "--allow-empty", "-m", message]);
            rev_parse(dir, "HEAD")
        };
        write("a", "a");
        write("d/b", "b");
        write("x", "x");
        write("a.b/c", "c");
        symlink("a", dir.join("l")).unwrap();
        let root = commit("root");
        write("a", "changed");
        let b = dir.join("d/b");
        std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(dir.join("x")).unwrap();
        write("x/inner", "now a directory");
        std::fs::remove_file(dir.join("l")).unwrap();
        write("l", "now a file");
        let second = commit("second");
        std::fs::remove_dir_all(dir.join("d")).unwrap();
        write("d", "now a file");
        let blob = "2e65efe2a145dda7ee51d1741299f848e5bf752e";
        // After `git add -A`, which would remove a submodule without a
        // directory.
        run(dir, &["add", "-A"]);
        run(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{blob},sub"),
            ],
        );
        run(dir, &["commit", "-q", "-m", "third"]);
        let third = rev_parse(dir, "HEAD");
        run(dir, &["checkout", "-q", "-b", "side", &root]);
        write("side", "side");
        let side = commit("side");
        run(dir, &["checkout", "-q", "main"]);
        run(dir, &["merge", "-q", "--no-edit", "side"]);
        let merge = rev_parse(dir, "HEAD");
        run(
            dir,
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{},sub", "1".repeat(40)),
            ],
        );
        run(dir, &["commit", "-q", "-m", "submodule moved"]);
        let last = rev_parse(dir, "HEAD");
        run(dir, &["tag", "-a", "-m", "tag", "v1", &second]);

        let (mut gitoxide, _) = super::super::Gitoxide::open(dir).unwrap();
        gitoxide.falls_back = false;
        let shell = Shell::open(dir).0;
        let commits = [&root, &second, &third, &side, &merge, &last];
        let mut queries: Vec<(&str, Option<&str>)> = Vec::new();
        for from in commits {
            queries.push((from, None));
            for to in commits {
                queries.push((from, Some(to)));
            }
        }
        queries.extend([
            ("HEAD", None),
            ("main~2", Some("v1")),
            ("v1", None),
            ("HEAD^{tree}", Some("side^{tree}")),
        ]);
        for (from, to) in queries {
            assert_eq!(
                gitoxide.changed_files(from, to).unwrap(),
                shell.changed_files(from, to).unwrap(),
                "{from} {to:?}"
            );
        }
        // What Git refuses, gix doesn't answer.
        for (from, to) in [("nothing", None), (blob, None), ("HEAD", Some("nothing"))] {
            assert!(gitoxide.changed_files(from, to).is_err(), "{from} {to:?}");
        }
    }
}
