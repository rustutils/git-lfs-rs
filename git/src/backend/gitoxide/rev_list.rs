//! The objects reachable from some commits and not from others, listed
//! with gix as `git rev-list --objects` lists them.
//!
//! The order and the names matter: the first path a blob is found at is
//! the one its pointer is reported with. So this follows Git's walk in
//! `revision.c` and `list-objects.c` step by step, rather than walking
//! the history some other way. Commits come newest first by committer
//! date, with ties in the order they were found. When commits are
//! excluded, Git stops once only excluded ones are left, which with
//! clock skew can list a commit an excluded one reaches, and so does
//! this. An excluded commit's objects are left out only where it's the
//! parent of a listed one.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::OsString;

use gix::ObjectId;
use gix::bstr::{BString, ByteSlice};

use super::tree_diff::TreeDiff;
use super::{OrGix, refs, unsupported};
use crate::rev_list::{Limits, RevListEntry};
use crate::{GixError, Unsupported};

/// Commits found, but not listed yet.
const SEEN: u8 = 1;
/// Excluded, or reached from an excluded commit.
const UNINTERESTING: u8 = 2;
/// A commit whose parents have been queued.
const ADDED: u8 = 4;

/// How many more excluded commits Git looks at once only excluded ones
/// are left, in case clock skew hides an included one behind them.
const SLOP: u32 = 5;

/// What the walk needs of a commit.
pub(super) struct Commit {
    pub(super) date: i64,
    pub(super) parents: Vec<ObjectId>,
    pub(super) tree: ObjectId,
}

/// A revision to start from, or to exclude.
pub(super) struct Tip {
    id: ObjectId,
    exclude: bool,
}

/// Every object reachable from `include` and not from `exclude`, within
/// `limits`, as `git rev-list --objects --do-walk <limits> --stdin` lists
/// them with `include` and then `exclude` on its input, each `exclude`
/// after a `^`.
///
/// An include can be a range, `a..b`. Unsupported for other revision
/// syntax Git reads differently, a name that names nothing, which Git
/// says is bad, and where Git's history differs from the objects: a
/// shallow clone, grafts and replaced objects. Also for a ref that
/// doesn't lead to a commit, linked worktrees with `limits.all`, whose
/// `HEAD`s Git starts from too, and excludes with `limits.no_walk`.
pub(super) fn objects(
    repo: &gix::Repository,
    include: &[&str],
    exclude: &[&str],
    limits: &Limits,
) -> Result<Vec<RevListEntry>, GixError> {
    trace(limits);
    let tips = tips(repo, include, exclude, limits, true)?;
    let mut walk = Walk::new(repo);
    let commits = walk.list_commits(&tips, limits.no_walk, true)?;
    walk.list_objects(commits)?;
    Ok(walk.out)
}

/// The commits that `include` reaches and `exclude` doesn't, newest
/// first, as `git rev-list <include> ^<exclude>` lists them.
///
/// Unsupported as for [`objects`], and for revisions that aren't UTF-8.
pub(super) fn commits(
    repo: &gix::Repository,
    include: &[OsString],
    exclude: &[OsString],
) -> Result<Vec<String>, GixError> {
    fn utf8(revs: &[OsString]) -> Option<Vec<&str>> {
        revs.iter().map(|r| r.to_str()).collect()
    }
    let (Some(include), Some(exclude)) = (utf8(include), utf8(exclude)) else {
        return unsupported(Unsupported::Operation("revisions that aren't UTF-8"));
    };
    let tips = tips(repo, &include, &exclude, &Limits::default(), true)?;
    let mut walk = Walk::new(repo);
    let commits = walk.list_commits(&tips, false, false)?;
    Ok(commits.iter().map(|id| id.to_hex().to_string()).collect())
}

/// Every path changed by a commit that `include` reaches and `exclude`
/// doesn't, within `limits`, sorted and each once, as `git log
/// --name-only <include> ^<exclude> <limits>` lists them.
///
/// A merge changes nothing, since `git log` shows no diff for one, and a
/// renamed file is only at its new path. Unsupported as for [`objects`]
/// and [`TreeDiff::new`].
pub(super) fn changed_paths(
    repo: &gix::Repository,
    include: &[&str],
    exclude: &[&str],
    limits: &Limits,
) -> Result<Vec<String>, GixError> {
    let show_root = repo
        .config_snapshot()
        .boolean("log.showRoot")
        .unwrap_or(true);
    let index = repo.index_or_empty().or_gix()?;
    let mut diff = TreeDiff::new(repo, &index)?;

    // In Git's order: the revisions, then the options.
    let tips = tips(repo, include, exclude, limits, false)?;
    let mut walk = Walk::new(repo);
    let mut paths = BTreeSet::new();
    for id in walk.list_commits(&tips, limits.no_walk, false)? {
        let commit = &walk.commits[&id];
        let new = commit.tree;
        let old = match commit.parents.as_slice() {
            [] if show_root => repo.empty_tree().id,
            [parent] => {
                let parent = *parent;
                walk.parse(parent)?.tree
            }
            _ => continue,
        };
        for pair in diff.diff(old, new)? {
            // As the git backend reads `git log`.
            let path = String::from_utf8_lossy(pair.path()).trim().to_owned();
            if !path.is_empty() {
                paths.insert(path);
            }
        }
    }
    Ok(paths.into_iter().collect())
}

/// What to start from and exclude, from `include`, then `exclude` after
/// a `^`, and `limits`, which Git reads first with `limits_first`.
///
/// Unsupported where the walk would differ from Git's, as [`objects`]
/// says.
pub(super) fn tips(
    repo: &gix::Repository,
    include: &[&str],
    exclude: &[&str],
    limits: &Limits,
    limits_first: bool,
) -> Result<Vec<Tip>, GixError> {
    if repo.is_shallow().or_gix()? {
        return unsupported(Unsupported::Operation("shallow clones"));
    }
    if repo.git_dir().join("info/grafts").exists()
        || repo.common_dir().join("info/grafts").exists()
        || !refs::list(repo, &["refs/replace/"])?.is_empty()
    {
        return unsupported(Unsupported::Operation("grafts and replaced objects"));
    }
    let mut tips = Vec::new();
    if limits_first {
        limit_tips(repo, limits, &mut tips)?;
    }
    for rev in include {
        match rev.split_once("..") {
            Some((from, to)) => {
                if to.starts_with('.') {
                    return unsupported(Unsupported::Operation("symmetric ranges"));
                }
                let side = |rev: &str| if rev.is_empty() { "HEAD" } else { rev }.to_owned();
                tips.push(tip(repo, &side(from), true)?);
                tips.push(tip(repo, &side(to), false)?);
            }
            None => match rev.strip_prefix('^') {
                Some(rev) => tips.push(tip(repo, rev, true)?),
                None => tips.push(tip(repo, rev, false)?),
            },
        }
    }
    for rev in exclude {
        tips.push(tip(repo, rev, true)?);
    }
    if !limits_first {
        limit_tips(repo, limits, &mut tips)?;
    }
    if limits.no_walk && tips.iter().any(|t| t.exclude) {
        return unsupported(Unsupported::Operation("--no-walk with excludes"));
    }
    Ok(tips)
}

/// The refs `limits` starts from or excludes, added to `tips`.
fn limit_tips(
    repo: &gix::Repository,
    limits: &Limits,
    tips: &mut Vec<Tip>,
) -> Result<(), GixError> {
    if limits.all {
        if !repo.worktrees().or_gix()?.is_empty() {
            return unsupported(Unsupported::Operation("--all with linked worktrees"));
        }
        for r in refs::list(repo, &[])? {
            tips.push(Tip {
                id: ObjectId::from_hex(r.id.as_bytes()).or_gix()?,
                exclude: false,
            });
        }
        if let Ok(head) = repo.head_id() {
            tips.push(Tip {
                id: head.detach(),
                exclude: false,
            });
        }
    }
    if let Some(remote) = &limits.not_remote {
        if remote.contains(['*', '?', '[', '\\']) {
            return unsupported(Unsupported::Operation("remote names with globs"));
        }
        // Git adds `/*`, and its `*` matches across `/`.
        for r in refs::list(repo, &[&format!("refs/remotes/{remote}/")])? {
            tips.push(Tip {
                id: ObjectId::from_hex(r.id.as_bytes()).or_gix()?,
                exclude: true,
            });
        }
    }
    Ok(())
}

/// Trace the walk as the `git rev-list` it stands in for, so that
/// `GIT_TRACE` shows what was walked as it does with Git.
fn trace(limits: &Limits) {
    let mut line = String::from("gitoxide: rev-list --objects --do-walk");
    if limits.all {
        line.push_str(" --all");
    }
    if limits.no_walk {
        line.push_str(" --no-walk");
    }
    if let Some(remote) = &limits.not_remote {
        line.push_str(" --not --remotes=");
        line.push_str(remote);
    }
    line.push_str(" --stdin --");
    log::trace!("{line}");
}

/// The object `rev` names, to start from or exclude.
fn tip(repo: &gix::Repository, rev: &str, exclude: bool) -> Result<Tip, GixError> {
    if rev.starts_with('-') {
        return unsupported(Unsupported::Operation("options on rev-list's input"));
    }
    match refs::resolve(repo, rev.as_ref())? {
        Some(id) => Ok(Tip {
            id: ObjectId::from_hex(id.as_bytes()).or_gix()?,
            exclude,
        }),
        // Git says it's a bad revision.
        None => unsupported(Unsupported::Operation("revisions that name nothing")),
    }
}

/// The state of a walk: Git's object flags, and what it has read.
pub(super) struct Walk<'r> {
    repo: &'r gix::Repository,
    flags: HashMap<ObjectId, u8>,
    /// The commits read so far. Git only knows a commit's parents once
    /// it has read it, which decides how far an exclusion spreads.
    pub(super) commits: HashMap<ObjectId, Commit>,
    /// Tags, then root trees, to list after the commits, with names.
    pending: Vec<(ObjectId, BString)>,
    out: Vec<RevListEntry>,
    /// Follow only the first parent of a commit, as `--first-parent`.
    pub(super) first_parent: bool,
    /// Leave out commits older than this, as `--since`, in seconds since
    /// the Unix epoch.
    pub(super) since: Option<i64>,
}

impl<'r> Walk<'r> {
    pub(super) fn new(repo: &'r gix::Repository) -> Self {
        Walk {
            repo,
            flags: HashMap::new(),
            commits: HashMap::new(),
            pending: Vec::new(),
            out: Vec::new(),
            first_parent: false,
            since: None,
        }
    }

    /// Whether `id` is older than [`since`](Self::since).
    fn too_old(&self, id: ObjectId) -> bool {
        self.since.is_some_and(|since| self.date(id) < since)
    }

    fn has(&self, id: ObjectId, flag: u8) -> bool {
        self.flags.get(&id).is_some_and(|f| f & flag != 0)
    }

    fn set(&mut self, id: ObjectId, flag: u8) {
        *self.flags.entry(id).or_default() |= flag;
    }

    /// Read the commit `id`, if it hasn't been.
    pub(super) fn parse(&mut self, id: ObjectId) -> Result<&Commit, GixError> {
        if !self.commits.contains_key(&id) {
            let commit = self.repo.find_commit(id).or_gix()?;
            let parsed = Commit {
                date: commit.time().or_gix()?.seconds,
                parents: commit.parent_ids().map(|p| p.detach()).collect(),
                tree: commit.tree_id().or_gix()?.detach(),
            };
            self.commits.insert(id, parsed);
        }
        Ok(&self.commits[&id])
    }

    fn date(&self, id: ObjectId) -> i64 {
        self.commits[&id].date
    }

    /// The parents of `id`, if it has been read.
    fn parents_if_read(&self, id: ObjectId) -> Vec<ObjectId> {
        self.commits
            .get(&id)
            .map(|c| c.parents.clone())
            .unwrap_or_default()
    }

    /// Insert `id` before the first commit in `list` that's older, as
    /// Git's `commit_list_insert_by_date` does.
    fn insert_by_date(&self, list: &mut VecDeque<ObjectId>, id: ObjectId) {
        let date = self.date(id);
        let at = list
            .iter()
            .position(|c| self.date(*c) < date)
            .unwrap_or(list.len());
        list.insert(at, id);
    }

    /// Exclude the ancestors of `id` that have been read, as Git's
    /// `mark_parents_uninteresting` does.
    fn mark_parents_uninteresting(&mut self, id: ObjectId) {
        let mut stack = vec![id];
        while let Some(commit) = stack.pop() {
            for parent in self.parents_if_read(commit) {
                if self.has(parent, UNINTERESTING) {
                    continue;
                }
                self.set(parent, UNINTERESTING);
                stack.push(parent);
            }
        }
    }

    /// Queue the parents of `id` in `list`, as Git's `process_parents`
    /// does.
    fn process_parents(
        &mut self,
        id: ObjectId,
        list: &mut VecDeque<ObjectId>,
    ) -> Result<(), GixError> {
        if self.has(id, ADDED) {
            return Ok(());
        }
        self.set(id, ADDED);
        let excluded = self.has(id, UNINTERESTING);
        for parent in self.commits[&id].parents.clone() {
            if excluded {
                self.set(parent, UNINTERESTING);
            }
            self.parse(parent)?;
            if excluded {
                self.mark_parents_uninteresting(parent);
            }
            if !self.has(parent, SEEN) {
                self.set(parent, SEEN);
                self.insert_by_date(list, parent);
            }
            if self.first_parent && !excluded {
                break;
            }
        }
        Ok(())
    }

    /// Whether every commit in `list` is excluded.
    fn everybody_uninteresting(&self, list: &VecDeque<ObjectId>) -> bool {
        list.iter().all(|c| self.has(*c, UNINTERESTING))
    }

    /// The commits to list, as Git's `limit_list` finds them where some
    /// are excluded.
    fn limit_list(&mut self, mut list: VecDeque<ObjectId>) -> Result<Vec<ObjectId>, GixError> {
        let mut found = Vec::new();
        let mut date = i64::MAX;
        let mut slop = SLOP;
        while let Some(commit) = list.pop_front() {
            if self.too_old(commit) {
                self.set(commit, UNINTERESTING);
            }
            self.process_parents(commit, &mut list)?;
            if self.has(commit, UNINTERESTING) {
                self.mark_parents_uninteresting(commit);
                // Git's `still_interesting`.
                slop = match list.front() {
                    None => 0,
                    Some(next) if date <= self.date(*next) => SLOP,
                    Some(_) if !self.everybody_uninteresting(&list) => SLOP,
                    Some(_) => slop - 1,
                };
                if slop == 0 {
                    break;
                }
                continue;
            }
            date = self.date(commit);
            found.push(commit);
        }
        Ok(found)
    }

    /// Exclude everything in the tree `id`, as Git's
    /// `mark_tree_uninteresting` does.
    fn mark_tree_uninteresting(&mut self, id: ObjectId) -> Result<(), GixError> {
        if self.has(id, UNINTERESTING) {
            return Ok(());
        }
        self.set(id, UNINTERESTING);
        for (mode, entry, _) in self.entries(id)? {
            if mode.is_tree() {
                self.mark_tree_uninteresting(entry)?;
            } else if !mode.is_commit() {
                self.set(entry, UNINTERESTING);
            }
        }
        Ok(())
    }

    /// The entries of the tree `id`, in its order.
    fn entries(
        &self,
        id: ObjectId,
    ) -> Result<Vec<(gix::objs::tree::EntryMode, ObjectId, BString)>, GixError> {
        let tree = self.repo.find_tree(id).or_gix()?;
        let decoded = tree.decode().or_gix()?;
        Ok(decoded
            .entries
            .iter()
            .map(|e| (e.mode, e.oid.to_owned(), e.filename.to_owned()))
            .collect())
    }

    fn show(&mut self, id: ObjectId, name: Option<&[u8]>) {
        // Git stops a name at a newline.
        let name = name.map(|name| {
            let end = name.find_byte(b'\n').unwrap_or(name.len());
            crate::path_from_bytes(&name[..end])
        });
        self.out.push(RevListEntry {
            oid: id.to_hex().to_string(),
            name,
        });
    }

    /// List the tree `id` at `path`, then what's in it, as Git's
    /// `process_tree` does.
    fn process_tree(&mut self, id: ObjectId, path: &[u8]) -> Result<(), GixError> {
        if self.has(id, UNINTERESTING | SEEN) {
            return Ok(());
        }
        let entries = self.entries(id)?;
        self.set(id, SEEN);
        self.show(id, Some(path));
        for (mode, entry, name) in entries {
            let mut child = path.to_vec();
            if !child.is_empty() {
                child.push(b'/');
            }
            child.extend_from_slice(&name);
            if mode.is_tree() {
                self.process_tree(entry, &child)?;
            } else if !mode.is_commit() && !self.has(entry, UNINTERESTING | SEEN) {
                self.set(entry, SEEN);
                self.show(entry, Some(&child));
            }
        }
        Ok(())
    }

    /// The commits to list, in Git's order. With `edges`, the objects in
    /// the trees of excluded parents are excluded too, as Git does where
    /// it lists objects.
    pub(super) fn list_commits(
        &mut self,
        tips: &[Tip],
        no_walk: bool,
        edges: bool,
    ) -> Result<Vec<ObjectId>, GixError> {
        // Git flags each object as it reads the arguments, before it
        // handles any of them.
        for tip in tips {
            if tip.exclude {
                self.set(tip.id, UNINTERESTING);
            }
        }
        // Git's `handle_commit`, for each in turn.
        let mut list = Vec::new();
        let mut limited = false;
        for tip in tips {
            let mut id = tip.id;
            // As Git does, by the flags of the object given, all along
            // a chain of tags.
            let excluded = self.has(id, UNINTERESTING);
            loop {
                let object = self.repo.find_object(id).or_gix()?;
                match object.kind {
                    gix::object::Kind::Tag => {
                        let tag = object.into_tag();
                        let decoded = tag.decode().or_gix()?;
                        if !excluded {
                            self.pending.push((id, decoded.name.to_owned()));
                        }
                        id = ObjectId::from_hex(decoded.target).or_gix()?;
                        if excluded {
                            self.set(id, UNINTERESTING);
                        }
                    }
                    gix::object::Kind::Commit => break,
                    _ => return unsupported(Unsupported::Operation("refs to trees and blobs")),
                }
            }
            self.parse(id)?;
            if excluded {
                self.mark_parents_uninteresting(id);
                limited = true;
            }
            if !self.has(id, SEEN) {
                self.set(id, SEEN);
                list.push(id);
            }
        }
        // Newest first. The sort is stable, as Git's is.
        list.sort_by_key(|id| std::cmp::Reverse(self.date(*id)));
        let mut list: VecDeque<ObjectId> = list.into();

        let mut listed = Vec::new();
        if no_walk {
            listed.extend(list);
        } else if limited {
            let found = self.limit_list(list)?;
            // Git's `mark_edges_uninteresting`: the trees of excluded
            // parents.
            for &commit in found.iter().filter(|_| edges) {
                if self.has(commit, UNINTERESTING) {
                    let tree = self.commits[&commit].tree;
                    self.mark_tree_uninteresting(tree)?;
                    continue;
                }
                for parent in self.commits[&commit].parents.clone() {
                    if self.has(parent, UNINTERESTING) {
                        let tree = self.parse(parent)?.tree;
                        self.mark_tree_uninteresting(tree)?;
                    }
                }
            }
            listed.extend(found);
        } else {
            while let Some(commit) = list.pop_front() {
                // Git doesn't look past it.
                if self.too_old(commit) {
                    continue;
                }
                self.process_parents(commit, &mut list)?;
                listed.push(commit);
            }
        }

        // Less those excluded since they were found.
        listed.retain(|commit| !self.has(*commit, UNINTERESTING));
        Ok(listed)
    }

    /// List `commits`, then the tags given and what's in the commits'
    /// trees.
    fn list_objects(&mut self, commits: Vec<ObjectId>) -> Result<(), GixError> {
        for commit in commits {
            let tree = self.commits[&commit].tree;
            self.pending.push((tree, BString::default()));
            self.show(commit, None);
        }
        for (id, name) in std::mem::take(&mut self.pending) {
            if self.has(id, UNINTERESTING | SEEN) {
                continue;
            }
            if self.repo.find_header(id).or_gix()?.kind() == gix::object::Kind::Tag {
                self.set(id, SEEN);
                self.show(id, Some(&name));
            } else {
                self.process_tree(id, &name)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use super::super::Gitoxide;
    use crate::backend::{Backend, DiffSide, Shell};
    use crate::rev_list::Limits;
    use crate::tests::commit_helper::{init_repo, run};

    /// A small deterministic generator, so a failure can be run again.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn chance(&mut self, percent: usize) -> bool {
            self.below(100) < percent
        }
    }

    /// Build a random history in `dir` with `git fast-import`, and return
    /// its commits, oldest first, and the names of its tags.
    ///
    /// Merges, commit dates that tie or go back in time, the same content
    /// at several paths, deletions, a submodule, annotated tags and a tag
    /// of a tag, branches and remote-tracking branches.
    fn random_history(dir: &Path, rng: &mut Rng, count: usize) -> (Vec<String>, Vec<String>) {
        // The files of each commit, by mark, to rename and copy from.
        let mut trees: Vec<BTreeSet<String>> = Vec::new();
        // A file replaces a directory of the same name, and the other way
        // around.
        fn remove(tree: &mut BTreeSet<String>, path: &str) {
            tree.retain(|p| p != path && !p.starts_with(&format!("{path}/")));
        }
        fn add(tree: &mut BTreeSet<String>, path: &str) {
            remove(tree, path);
            tree.retain(|p| !path.starts_with(&format!("{p}/")));
            tree.insert(path.to_owned());
        }
        let paths = [
            "a", "d/b", "d/e/c", "f", "g/h", "g/i/j", "g", "s p/a b", "ü", "x/b", "x/a", "g/f",
        ];
        // fast-import reads a path with a space in quotes.
        let q = |path: &str| {
            if path.contains(' ') {
                format!("\"{path}\"")
            } else {
                path.to_owned()
            }
        };
        let pointer = |n: u32, ext: &str| {
            format!(
                "version https://git-lfs.github.com/spec/v1\n{ext}oid sha256:{n:064x}\nsize {n}\n"
            )
        };
        // Short and empty content, and longer content that differs in
        // a line, which Git finds renames of by how similar it is.
        let long: String = (0..12).map(|n| format!("line {n}\n")).collect();
        let contents = [
            String::new(),
            "1".to_owned(),
            "2".to_owned(),
            long.clone(),
            long.replace("line 3", "changed"),
            long.replace("line 3", "changed").replace("line 9", "other"),
            (0..12).map(|n| format!("else {n}\n")).collect(),
            // The same with CRLF, which Git counts as LF in text, and
            // lines longer than the 64 bytes Git hashes at most.
            long.replace("line 3", "changed").replace('\n', "\r\n"),
            (0..6).map(|n| format!("{}{n}\n", "x".repeat(70))).collect(),
            (0..6)
                .map(|n| format!("{}{n}\n", "x".repeat(70)))
                .collect::<String>()
                .replace("x0", "y0"),
            // Pointers, one with an extension, one with CRLF, one that
            // isn't valid, and a binary file.
            pointer(1, ""),
            pointer(2, ""),
            pointer(3, ""),
            pointer(4, &format!("ext-0-foo sha256:{:064x}\n", 9)),
            pointer(5, "").replace('\n', "\r\n"),
            pointer(6, "").replace("version https://git-lfs.github.com/spec/v1\n", ""),
            // A line with `oid sha256:` twice, which `-G` counts as a change
            // from once.
            pointer(1, &format!("oid sha256:{:064x}\n", 1)),
            "bin\0ary oid sha256:".to_owned(),
        ];
        let mut stream = String::new();
        let mut date = 1_600_000_000;
        for i in 1..=count {
            date = match rng.below(10) {
                0 | 1 => date,
                2 => date - 1000 - rng.below(5000) as i64,
                _ => date + 100,
            };
            let branch = if rng.chance(30) { "side" } else { "main" };
            writeln!(stream, "commit refs/heads/{branch}").unwrap();
            writeln!(stream, "mark :{i}").unwrap();
            writeln!(stream, "committer A <a@example.com> {date} +0000").unwrap();
            writeln!(stream, "data 2\nc\n").unwrap();
            let mut parent = None;
            if i > 1 {
                // Mostly recent parents, so the history is long and thin.
                let first = i - 1 - rng.below((i - 1).min(4));
                writeln!(stream, "from :{first}").unwrap();
                parent = Some(first);
                if i > 2 && rng.chance(20) {
                    let other = 1 + rng.below(i - 1);
                    if other != first {
                        writeln!(stream, "merge :{other}").unwrap();
                    }
                }
            }
            // The files the commit starts from, as fast-import takes them
            // from the first parent.
            let mut tree = parent.map(|p| trees[p - 1].clone()).unwrap_or_default();
            for _ in 0..1 + rng.below(3) {
                let path = paths[rng.below(paths.len())];
                let existing: Vec<&String> = tree.iter().collect();
                let from =
                    (!existing.is_empty()).then(|| existing[rng.below(existing.len())].clone());
                match (rng.below(20), from) {
                    (0..=2, _) => {
                        writeln!(stream, "D {}", q(path)).unwrap();
                        remove(&mut tree, path);
                    }
                    (3..=5, Some(from)) if !path.starts_with(&from) && !from.starts_with(path) => {
                        writeln!(stream, "R {} {}", q(&from), q(path)).unwrap();
                        remove(&mut tree, &from);
                        add(&mut tree, path);
                    }
                    (6, Some(from)) if !path.starts_with(&from) && !from.starts_with(path) => {
                        writeln!(stream, "C {} {}", q(&from), q(path)).unwrap();
                        add(&mut tree, path);
                    }
                    _ => {
                        add(&mut tree, path);
                        let content = &contents[rng.below(contents.len())];
                        let mode = match rng.below(20) {
                            0 | 1 => "100755",
                            2 if !content.contains('\0') => "120000",
                            _ => "100644",
                        };
                        writeln!(
                            stream,
                            "M {mode} inline {}\ndata {}\n{content}",
                            q(path),
                            content.len()
                        )
                        .unwrap();
                    }
                }
            }
            if i == 3 {
                let submodule = "1".repeat(40);
                writeln!(stream, "M 160000 {submodule} sub").unwrap();
            }
            trees.push(tree);
            writeln!(stream).unwrap();
        }
        let mut tags = Vec::new();
        for (n, name) in ["t1", "t2"].iter().enumerate() {
            let mark = 1 + rng.below(count);
            writeln!(
                stream,
                "tag {name}\nfrom :{mark}\ntagger A <a@example.com> {} +0000\ndata 2\nt\n",
                date + n as i64
            )
            .unwrap();
            tags.push((*name).to_owned());
        }
        for name in ["b1", "b2"] {
            let mark = 1 + rng.below(count);
            writeln!(stream, "reset refs/heads/{name}\nfrom :{mark}\n").unwrap();
        }
        for name in ["main", "old"] {
            let mark = 1 + rng.below(count);
            writeln!(stream, "reset refs/remotes/origin/{name}\nfrom :{mark}\n").unwrap();
        }
        let marks = dir.join(".git/marks");
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["fast-import", "--quiet", "--date-format=raw"])
            .arg(format!("--export-marks={}", marks.display()))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stream.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        // A tag of a tag.
        run(dir, &["tag", "-a", "-m", "t", "t3", "t1"]);
        run(
            dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        tags.push("t3".to_owned());

        let mut commits = vec![String::new(); count];
        for line in std::fs::read_to_string(marks).unwrap().lines() {
            let (mark, id) = line.split_once(' ').unwrap();
            let mark: usize = mark.trim_start_matches(':').parse().unwrap();
            commits[mark - 1] = id.to_owned();
        }
        (commits, tags)
    }

    fn check(dir: &Path, include: &[&str], exclude: &[&str], limits: &Limits) {
        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let shell = Shell::open(dir).0;
        // gix itself, since the backend would hide a failure behind
        // `git`'s answer.
        let repo = gitoxide.repo.to_thread_local();
        let gix = super::objects(&repo, include, exclude, limits).unwrap();
        let git = shell.rev_list_objects(include, exclude, limits).unwrap();
        assert_eq!(gix, git, "{include:?} ^{exclude:?} {limits:?}");
    }

    #[test]
    fn hands_git_what_it_reads_differently() {
        let tmp = init_repo();
        let dir = tmp.path();
        crate::tests::commit_helper::commit_file(&tmp, "a.txt", b"a");
        crate::tests::commit_helper::commit_file(&tmp, "a.txt", b"b");
        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let repo = gitoxide.repo.to_thread_local();
        // The backend asks Git on any failure.
        let unsupported = |include: &[&str], exclude: &[&str], limits: &Limits| {
            super::objects(&repo, include, exclude, limits).is_err()
        };
        assert!(unsupported(&["nothing"], &[], &Limits::default()));
        assert!(unsupported(&["HEAD~1...HEAD"], &[], &Limits::default()));
        assert!(unsupported(&["--all"], &[], &Limits::default()));
        assert!(unsupported(&["HEAD"], &["HEAD~1"], &Limits::no_walk()));
        assert!(unsupported(&["HEAD"], &[], &Limits::not_remote("*")));
        // A tree isn't a commit.
        assert!(unsupported(&["HEAD^{tree}"], &[], &Limits::default()));
        run(dir, &["replace", "HEAD~1", "HEAD"]);
        assert!(unsupported(&["HEAD"], &[], &Limits::default()));
    }

    #[test]
    fn lists_changed_paths_as_git_log_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        let write = |path: &str, content: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        let long: String = (0..12).map(|n| format!("line {n}\n")).collect();
        write("empty", "");
        write("long", &long);
        write("d/a", "a");
        // Only the root commit has it.
        write("untouched", "u");
        run(dir, &["add", "."]);
        run(dir, &["commit", "-q", "-m", "root"]);
        // An empty file and a similar one renamed, a directory replaced
        // by a file.
        run(dir, &["mv", "empty", "moved"]);
        run(dir, &["rm", "-q", "long"]);
        write("similar", &long.replace("line 3", "changed"));
        run(dir, &["rm", "-q", "-r", "d"]);
        write("d", "now a file");
        run(dir, &["add", "."]);
        run(dir, &["commit", "-q", "-m", "renames"]);
        // A merge, which changes nothing in `git log`.
        run(dir, &["checkout", "-q", "-b", "side", "HEAD~1"]);
        write("side", "side");
        run(dir, &["add", "."]);
        run(dir, &["commit", "-q", "-m", "side"]);
        run(dir, &["checkout", "-q", "main"]);
        run(dir, &["merge", "-q", "--no-edit", "side"]);

        let check = |when: &str| {
            let (gitoxide, _) = Gitoxide::open(dir).unwrap();
            let shell = Shell::open(dir).0;
            let repo = gitoxide.repo.to_thread_local();
            for (include, exclude) in [
                (&["main"][..], &[][..]),
                (&["main"][..], &["main~1"][..]),
                (&["main~1"][..], &["main~2"][..]),
            ] {
                let limits = Limits::default();
                assert_eq!(
                    super::changed_paths(&repo, include, exclude, &limits).unwrap(),
                    shell.changed_paths(include, exclude, &limits).unwrap(),
                    "{include:?} ^{exclude:?} {when}"
                );
            }
        };
        check("by default");
        run(dir, &["config", "diff.renames", "false"]);
        run(dir, &["config", "log.showRoot", "false"]);
        check("without renames or the root commit");
    }

    #[test]
    fn lists_random_histories_as_git_does() {
        for seed in 1..=12u64 {
            let tmp = init_repo();
            let dir = tmp.path();
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let (commits, tags) = random_history(dir, &mut rng, 40);
            let mut names: Vec<&str> = commits.iter().map(String::as_str).collect();
            names.extend(tags.iter().map(String::as_str));
            names.extend(["main", "side", "b1", "origin/old"]);
            for _ in 0..25 {
                let include: Vec<&str> = (0..1 + rng.below(3))
                    .map(|_| names[rng.below(names.len())])
                    .collect();
                let exclude: Vec<&str> = (0..rng.below(3))
                    .map(|_| names[rng.below(names.len())])
                    .collect();
                let limits = match rng.below(4) {
                    0 => Limits::all(),
                    1 => Limits::not_remote("origin"),
                    _ => Limits::default(),
                };
                check(dir, &include, &exclude, &limits);
            }
            for _ in 0..10 {
                let include: Vec<_> = (0..1 + rng.below(2))
                    .map(|_| std::ffi::OsString::from(names[rng.below(names.len())]))
                    .collect();
                let exclude: Vec<_> = (0..rng.below(2))
                    .map(|_| std::ffi::OsString::from(names[rng.below(names.len())]))
                    .collect();
                let include_str: Vec<&str> = include.iter().map(|r| r.to_str().unwrap()).collect();
                let exclude_str: Vec<&str> = exclude.iter().map(|r| r.to_str().unwrap()).collect();
                let limits = if rng.chance(30) {
                    Limits::not_remote("origin")
                } else {
                    Limits::default()
                };
                let (gitoxide, _) = Gitoxide::open(dir).unwrap();
                let shell = Shell::open(dir).0;
                let repo = gitoxide.repo.to_thread_local();
                assert_eq!(
                    super::commits(&repo, &include, &exclude).unwrap(),
                    shell.commits(&include, &exclude).unwrap(),
                    "commits {include:?} ^{exclude:?}"
                );
                assert_eq!(
                    super::changed_paths(&repo, &include_str, &exclude_str, &limits).unwrap(),
                    shell
                        .changed_paths(&include_str, &exclude_str, &limits)
                        .unwrap(),
                    "changed paths {include:?} ^{exclude:?} {limits:?}"
                );
                let commit = names[rng.below(names.len())];
                assert_eq!(
                    super::super::refs::remote_branches_containing(&repo, commit).unwrap(),
                    shell.remote_branches_containing(commit).unwrap(),
                    "branches containing {commit}"
                );
            }
            // Attributes from the working tree, as Git reads them.
            std::fs::write(dir.join(".gitattributes"), "g/** -diff\n").unwrap();
            if seed % 3 == 0 {
                run(dir, &["config", "log.showRoot", "false"]);
            }
            // Renames between any two commits, as Git finds them.
            {
                let (gitoxide, _) = Gitoxide::open(dir).unwrap();
                let repo = gitoxide.repo.to_thread_local();
                let index = repo.index_or_empty().unwrap();
                let mut diff = super::TreeDiff::new(&repo, &index).unwrap();
                for _ in 0..30 {
                    let [old, new] = [(); 2].map(|_| &commits[rng.below(commits.len())]);
                    let tree = |c: &str| {
                        let id = gix::ObjectId::from_hex(c.as_bytes()).unwrap();
                        repo.find_commit(id).unwrap().tree_id().unwrap().detach()
                    };
                    let ours: Vec<_> = diff
                        .diff(tree(old), tree(new))
                        .unwrap()
                        .iter()
                        .map(|pair| {
                            [&pair.old, &pair.new]
                                .map(|side| side.as_ref().map(|side| side.path.to_string()))
                        })
                        .collect();
                    let out = Command::new("git")
                        .arg("-C")
                        .arg(dir)
                        .args(["diff-tree", "-r", "-M", "-z", old, new])
                        .output()
                        .unwrap();
                    let out = String::from_utf8(out.stdout).unwrap();
                    let mut fields = out.split('\0').filter(|f| !f.is_empty());
                    let mut git = Vec::new();
                    while let Some(meta) = fields.next() {
                        let status = meta.rsplit(' ').next().unwrap();
                        let path = fields.next().unwrap().to_owned();
                        git.push(match &status[..1] {
                            "A" => [None, Some(path)],
                            "D" => [Some(path), None],
                            "R" => [Some(path), Some(fields.next().unwrap().to_owned())],
                            _ => [Some(path.clone()), Some(path)],
                        });
                    }
                    assert_eq!(ours, git, "diff {old} {new}");
                }
            }
            for _ in 0..12 {
                let commit = &commits[1 + rng.below(commits.len() - 1)];
                let revs = match rng.below(3) {
                    0 => vec![format!("{commit}^..{commit}")],
                    1 => vec![names[rng.below(names.len())].to_owned()],
                    _ => vec![commit.clone(), names[rng.below(names.len())].to_owned()],
                };
                let since = rng
                    .chance(40)
                    .then(|| 1_600_000_000 + 100 * rng.below(45) as i64);
                let first_parent = rng.chance(50);
                let side = if rng.chance(50) {
                    DiffSide::Added
                } else {
                    DiffSide::Removed
                };
                let (gitoxide, _) = Gitoxide::open(dir).unwrap();
                let shell = Shell::open(dir).0;
                let repo = gitoxide.repo.to_thread_local();
                let gix = super::super::log_scan::pointers(&repo, &revs, since, first_parent, side)
                    .unwrap();
                let git = shell
                    .log_pointers(&revs, since, first_parent, side)
                    .unwrap();
                assert!(git.failure.is_none(), "{revs:?}");
                assert_eq!(
                    format!("{gix:?}"),
                    format!("{:?}", git.entries),
                    "log {revs:?} since {since:?} first parent {first_parent} {side:?}"
                );
            }
            let range = format!("{}..{}", commits[5], commits[30]);
            check(dir, &[&range], &[], &Limits::default());
            check(dir, &["t3", "main"], &[], &Limits::no_walk());
            check(dir, &[], &[], &Limits::all());
        }
    }
}
