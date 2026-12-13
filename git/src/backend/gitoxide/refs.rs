//! Refs read with gix.
//!
//! Each function returns a [`GixError`] where gix can't give Git's
//! answer, and the caller asks [`Shell`](crate::backend::Shell) then.

use std::ffi::OsStr;

use gix::bstr::ByteSlice;

use super::{OrGix, unsupported};
use crate::refs::{Ref, WorktreeEntry};
use crate::{GixError, Unsupported};

/// The short name of the branch `HEAD` points at, or `None` when it's
/// detached.
pub(super) fn current_branch(repo: &gix::Repository) -> Result<Option<String>, GixError> {
    let name = repo.head_name().or_gix()?;
    Ok(name.map(|name| name.shorten().to_str_lossy().into_owned()))
}

/// The names of the remotes, sorted as `git remote` lists them.
pub(super) fn remotes(repo: &gix::Repository) -> Vec<String> {
    repo.remote_names()
        .into_iter()
        .map(|name| name.to_str_lossy().into_owned())
        .collect()
}

/// The ID of the object `rev` names, as `git rev-parse --verify` gives
/// it.
///
/// `None` for `HEAD` on a branch without commits. An error for syntax gix
/// may read differently from Git, and where gix finds nothing else, which
/// Git may still resolve, such as an object a partial clone fetches.
pub(super) fn resolve(repo: &gix::Repository, rev: &OsStr) -> Result<Option<String>, GixError> {
    let Some(rev) = rev.to_str() else {
        return unsupported(Unsupported::Operation("revisions that aren't UTF-8"));
    };
    if rev.starts_with('-') || rev.starts_with(":/") || rev.contains("@{") {
        return unsupported(Unsupported::Operation("this revision syntax"));
    }
    match repo.rev_parse_single(rev) {
        Ok(id) => Ok(Some(id.to_hex().to_string())),
        Err(_) if rev == "HEAD" && repo.head().or_gix()?.is_unborn() => Ok(None),
        Err(e) => Err(e).or_gix(),
    }
}

/// The full names Git tries for a short name, in its order: each is the
/// name between a prefix and a suffix.
const RULES: [(&str, &str); 6] = [
    ("", ""),
    ("refs/", ""),
    ("refs/tags/", ""),
    ("refs/heads/", ""),
    ("refs/remotes/", ""),
    ("refs/remotes/", "/HEAD"),
];

/// What a name means as a ref.
enum Named {
    /// The ref it means, after any symbolic refs.
    Ref(String),
    /// More than one ref, which Git names none of.
    Ambiguous,
    /// No ref.
    None,
}

/// What `name` means as a ref, as `git rev-parse --symbolic-full-name`
/// reads it.
///
/// Unsupported for names Git reads with more than these rules, such as
/// `@{u}`, for a file in the Git directory that Git may take for a ref,
/// and where Git takes the first ref without checking for others.
fn named(repo: &gix::Repository, name: &str) -> Result<Named, GixError> {
    if name.contains('@') || name.contains("..") || name.starts_with(['-', '^']) {
        return unsupported(Unsupported::Operation("this revision syntax"));
    }
    if repo.config_snapshot().boolean("core.warnAmbiguousRefs") == Some(false) {
        return unsupported(Unsupported::Config);
    }
    let mut found = Vec::new();
    for (prefix, suffix) in RULES {
        if let Some(target) = resolve_ref(repo, &format!("{prefix}{name}{suffix}"))? {
            found.push(target);
        }
    }
    Ok(match found.len() {
        0 => Named::None,
        1 => Named::Ref(found.remove(0)),
        _ => Named::Ambiguous,
    })
}

/// The ref that the ref with the full name `name` ends at, after any
/// symbolic refs, or `None` if there's no such ref or it ends nowhere.
fn resolve_ref(repo: &gix::Repository, name: &str) -> Result<Option<String>, GixError> {
    let mut name = name.to_owned();
    // Git's limit.
    for _ in 0..=5 {
        if !name.starts_with("refs/") && name != "HEAD" {
            // Git reads any file in the Git directory as a ref.
            let file = |dir: &std::path::Path| dir.join(&name).is_file();
            if file(repo.git_dir()) || file(repo.common_dir()) {
                return unsupported(Unsupported::Operation("refs outside refs/"));
            }
            return Ok(None);
        }
        let Ok(partial) = <&gix::refs::PartialNameRef>::try_from(name.as_str()) else {
            return Ok(None);
        };
        // gix tries other names where this one doesn't exist.
        let Some(reference) = repo
            .try_find_reference(partial)
            .or_gix()?
            .filter(|r| r.name().as_bstr() == name.as_str())
        else {
            return Ok(None);
        };
        match reference.target() {
            gix::refs::TargetRef::Object(_) => return Ok(Some(name)),
            gix::refs::TargetRef::Symbolic(target) => match target.as_bstr().to_str() {
                Ok(target) => name = target.to_owned(),
                Err(_) => {
                    return unsupported(Unsupported::Operation("ref names that aren't UTF-8"));
                }
            },
        }
    }
    unsupported(Unsupported::Operation("symbolic refs this deep"))
}

/// The shortest name for the ref `full` that no other ref could mean, as
/// `git rev-parse --abbrev-ref` gives it, or `full` if there's none.
fn shorten(repo: &gix::Repository, full: &str) -> Result<String, GixError> {
    for (i, (prefix, suffix)) in RULES.iter().enumerate().skip(1).rev() {
        let Some(short) = full
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .filter(|short| !short.is_empty())
        else {
            continue;
        };
        let mut clashes = false;
        for (j, (prefix, suffix)) in RULES.iter().enumerate() {
            if j != i && resolve_ref(repo, &format!("{prefix}{short}{suffix}"))?.is_some() {
                clashes = true;
                break;
            }
        }
        if !clashes {
            return Ok(short.to_owned());
        }
    }
    Ok(full.to_owned())
}

/// The full name of the ref `rev` means, or its short name with `short`,
/// as `git rev-parse --symbolic-full-name` or `--abbrev-ref` gives it.
///
/// Empty for a revision that isn't a ref, or means several. `None` if
/// `rev` names nothing.
pub(super) fn ref_name(
    repo: &gix::Repository,
    rev: &str,
    short: bool,
) -> Result<Option<String>, GixError> {
    match named(repo, rev)? {
        Named::Ref(full) if short => Ok(Some(shorten(repo, &full)?)),
        Named::Ref(full) => Ok(Some(full)),
        Named::Ambiguous => Ok(Some(String::new())),
        Named::None => Ok(resolve(repo, OsStr::new(rev))?.map(|_| String::new())),
    }
}

/// The full name of the ref `name` means, as `git rev-parse
/// --symbolic-full-name <name> --` prints it. Empty when `name` isn't a
/// ref, or means several.
pub(super) fn full_name(repo: &gix::Repository, name: &OsStr) -> Result<Vec<u8>, GixError> {
    let Some(name) = name.to_str() else {
        return unsupported(Unsupported::Operation("ref names that aren't UTF-8"));
    };
    Ok(match named(repo, name)? {
        Named::Ref(full) => full.into_bytes(),
        Named::Ambiguous | Named::None => Vec::new(),
    })
}

/// The commits in the reflog of the ref with the full name `name`,
/// newest first, as `git log -g --format=%H <name>` lists them. Empty if
/// it has no reflog.
///
/// Unsupported for a ref that doesn't exist, and a reflog with an entry
/// Git would show otherwise, or refuse: one that deletes the ref, or
/// points at a missing object or one that isn't a commit.
pub(super) fn reflog(repo: &gix::Repository, name: &str) -> Result<Vec<String>, GixError> {
    let Some(reference) = repo
        .try_find_reference(name)
        .or_gix()?
        .filter(|r| name.starts_with("refs/") && r.name().as_bstr() == name)
    else {
        // Git says it's a bad revision.
        return unsupported(Unsupported::Operation("refs that don't exist"));
    };
    let mut platform = reference.log_iter();
    let Some(lines) = platform.rev().map_err(super::io_error)? else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    for line in lines {
        let id = line.or_gix()?.new_oid;
        let is_commit = !id.is_null()
            && repo
                .try_find_header(id)
                .or_gix()?
                .is_some_and(|header| header.kind() == gix::object::Kind::Commit);
        if !is_commit {
            return unsupported(Unsupported::Operation(
                "reflogs with entries that aren't commits",
            ));
        }
        ids.push(id.to_hex().to_string());
    }
    Ok(ids)
}

/// The remote-tracking branches whose history has the commit `commit`
/// names, as `git branch -r --contains <commit>` lists them, trimmed: in
/// name order, without `refs/remotes/`, and a symbolic ref as `origin/HEAD
/// -> origin/main`.
///
/// Unsupported with config that changes how Git lists them, for a commit
/// that names nothing, which Git says is bad, and for a branch that isn't
/// a commit.
pub(super) fn remote_branches_containing(
    repo: &gix::Repository,
    commit: &str,
) -> Result<Vec<String>, GixError> {
    let config = repo.config_snapshot();
    let always = |key| {
        config
            .string(key)
            .is_some_and(|v| v.eq_ignore_ascii_case(b"always"))
    };
    if config.string("branch.sort").is_some()
        || config.string("column.ui").is_some()
        || config.string("column.branch").is_some()
        || always("color.ui")
        || always("color.branch")
    {
        return unsupported(Unsupported::Config);
    }
    let Some(id) = resolve(repo, OsStr::new(commit))? else {
        return unsupported(Unsupported::Operation("revisions that name nothing"));
    };
    let id = gix::ObjectId::from_hex(id.as_bytes()).or_gix()?;
    let Ok(target) = repo.find_object(id).or_gix()?.peel_to_commit() else {
        return unsupported(Unsupported::Operation("--contains of what isn't a commit"));
    };
    let target = target.id;

    let mut containing = Vec::new();
    let mut reaches = Reaches {
        repo,
        target,
        known_not: std::collections::HashSet::new(),
    };
    for r in list(repo, &["refs/remotes/"])? {
        if r.kind != "commit" {
            return unsupported(Unsupported::Operation(
                "remote-tracking branches that aren't commits",
            ));
        }
        let tip = gix::ObjectId::from_hex(r.id.as_bytes()).or_gix()?;
        if !reaches.from(tip)? {
            continue;
        }
        let Ok(name) = std::str::from_utf8(&r.name) else {
            return unsupported(Unsupported::Operation("ref names that aren't UTF-8"));
        };
        let short = name.strip_prefix("refs/remotes/").unwrap_or(name);
        let reference = repo.find_reference(name).or_gix()?;
        match reference.target() {
            gix::refs::TargetRef::Symbolic(to) => {
                let Ok(to) = to.as_bstr().to_str() else {
                    return unsupported(Unsupported::Operation("ref names that aren't UTF-8"));
                };
                containing.push(format!("{short} -> {}", shorten(repo, to)?));
            }
            gix::refs::TargetRef::Object(_) => containing.push(short.to_owned()),
        }
    }
    Ok(containing)
}

/// Whether commits reach `target` through their parents.
struct Reaches<'r> {
    repo: &'r gix::Repository,
    target: gix::ObjectId,
    /// Commits whose history doesn't have `target`.
    known_not: std::collections::HashSet<gix::ObjectId>,
}

impl Reaches<'_> {
    /// Whether `tip`'s history has the target, `tip` included.
    fn from(&mut self, tip: gix::ObjectId) -> Result<bool, GixError> {
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![tip];
        while let Some(commit) = stack.pop() {
            if commit == self.target {
                return Ok(true);
            }
            if self.known_not.contains(&commit) || !seen.insert(commit) {
                continue;
            }
            let found = self.repo.find_commit(commit).or_gix()?;
            stack.extend(found.parent_ids().map(|p| p.detach()));
        }
        // Everything looked at leads elsewhere.
        self.known_not.extend(seen);
        Ok(false)
    }
}

/// Whether the ref with the full name `name` exists.
pub(super) fn exists(repo: &gix::Repository, name: &OsStr) -> Result<bool, GixError> {
    let Some(name) = name.to_str().filter(|name| name.starts_with("refs/")) else {
        return unsupported(Unsupported::Operation("refs outside refs/"));
    };
    match repo.try_find_reference(name).or_gix()? {
        None => Ok(false),
        Some(reference) => match reference.target() {
            gix::refs::TargetRef::Object(_) => Ok(true),
            // Git checks the target exists, too.
            gix::refs::TargetRef::Symbolic(_) => {
                unsupported(Unsupported::Operation("symbolic refs"))
            }
        },
    }
}

/// The refs under any of `prefixes`, or all refs under `refs/`, sorted by
/// name, as `git for-each-ref` lists them.
///
/// Only for prefixes that end in `/`. A pattern with a glob or a partial
/// component is matched differently by Git.
pub(super) fn list(repo: &gix::Repository, prefixes: &[&str]) -> Result<Vec<Ref>, GixError> {
    let plain =
        |p: &&str| p.starts_with("refs/") && p.ends_with('/') && !p.contains(['*', '?', '[']);
    if !prefixes.iter().all(plain) {
        return unsupported(Unsupported::Operation("ref patterns"));
    }
    let platform = repo.references().or_gix()?;
    let mut refs = Vec::new();
    for reference in platform.all().or_gix()? {
        let mut reference = reference.or_gix()?;
        let name = reference.name().as_bstr().to_vec();
        let wanted = if prefixes.is_empty() {
            name.starts_with(b"refs/")
        } else {
            prefixes.iter().any(|p| name.starts_with(p.as_bytes()))
        };
        if !wanted {
            continue;
        }
        let id = reference.follow_to_object().or_gix()?;
        let kind = repo.find_header(id).or_gix()?.kind();
        refs.push(Ref {
            name,
            id: id.to_hex().to_string(),
            kind: kind.to_string(),
        });
    }
    refs.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(refs)
}

/// Every ref under `refs/`, with its committer time if it points at a
/// commit, newest first, as `git for-each-ref --sort=-committerdate`
/// lists them. Refs with the same time, or none, are in name order.
pub(super) fn by_date(
    repo: &gix::Repository,
) -> Result<Vec<(String, String, Option<i64>)>, GixError> {
    let mut refs = Vec::new();
    for r in list(repo, &[])? {
        let time = if r.kind == "commit" {
            let id = gix::ObjectId::from_hex(r.id.as_bytes()).or_gix()?;
            Some(repo.find_commit(id).or_gix()?.time().or_gix()?.seconds)
        } else {
            None
        };
        let Ok(name) = String::from_utf8(r.name) else {
            return unsupported(Unsupported::Operation("ref names that aren't UTF-8"));
        };
        refs.push((name, r.id, time));
    }
    // Git takes a missing time as 0. The sort is stable, so the name
    // order of `list` breaks ties.
    refs.sort_by_key(|(_, _, time)| std::cmp::Reverse(time.unwrap_or(0)));
    Ok(refs)
}

/// The committer time of the commit `rev` names, or peels to, in seconds
/// since the Unix epoch. `None` if it names none.
pub(super) fn committer_time(repo: &gix::Repository, rev: &str) -> Result<Option<i64>, GixError> {
    let Some(id) = resolve(repo, OsStr::new(rev))? else {
        return Ok(None);
    };
    let id = gix::ObjectId::from_hex(id.as_bytes()).or_gix()?;
    let Ok(commit) = repo.find_object(id).or_gix()?.peel_to_commit() else {
        return Ok(None);
    };
    Ok(Some(commit.time().or_gix()?.seconds))
}

/// The main worktree, unless it's bare, then each linked worktree, as
/// `git worktree list` lists them.
pub(super) fn worktrees(repo: &gix::Repository) -> Result<Vec<WorktreeEntry>, GixError> {
    let main = repo.main_repo().or_gix()?;
    let mut entries = Vec::new();
    if let Some(dir) = main.workdir() {
        entries.push(WorktreeEntry {
            dir: dir.to_path_buf(),
            head: Some(head_id(&main)?),
            prunable: false,
        });
    }
    for proxy in repo.worktrees().or_gix()? {
        let prunable = proxy.is_prunable();
        let dir = proxy.base().or_gix()?;
        let linked = proxy
            .into_repo_with_possibly_inaccessible_worktree()
            .or_gix()?;
        entries.push(WorktreeEntry {
            dir,
            head: Some(head_id(&linked)?),
            prunable,
        });
    }
    Ok(entries)
}

/// The commit `HEAD` points at in `repo`, or all zeros on an unborn
/// branch, as `git worktree list` shows it.
fn head_id(repo: &gix::Repository) -> Result<String, GixError> {
    let id = repo.head().or_gix()?.id().map(|id| id.detach());
    Ok(id
        .unwrap_or_else(|| gix::ObjectId::null(repo.object_hash()))
        .to_hex()
        .to_string())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::super::Gitoxide;
    use crate::backend::{Backend, Shell};
    use crate::tests::commit_helper::{commit_file, init_repo, run};

    /// gix answers for an unborn `HEAD` itself, rather than asking Git.
    #[test]
    fn resolves_an_unborn_head() {
        let tmp = init_repo();
        let repo = gix::open(tmp.path()).unwrap();
        assert_eq!(super::resolve(&repo, OsStr::new("HEAD")).unwrap(), None);
    }

    #[test]
    fn reads_refs_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        let check = |when: &str| {
            let (gitoxide, _) = Gitoxide::open(dir).unwrap();
            let shell = Shell::open(dir).0;
            assert_eq!(
                gitoxide.current_branch().unwrap(),
                shell.current_branch().unwrap(),
                "current branch {when}"
            );
            assert_eq!(
                gitoxide.remotes().unwrap(),
                shell.remotes().unwrap(),
                "remotes {when}"
            );
            for rev in [
                "HEAD",
                "main",
                "side",
                "v1",
                "v2",
                "refs/tags/v2",
                "HEAD~1",
                "HEAD^{tree}",
                "v2^{commit}",
                "HEAD:a.txt",
                ":a.txt",
                "origin/main",
                "origin",
                "nothing",
                "refs/stash",
            ] {
                assert_eq!(
                    gitoxide.resolve(OsStr::new(rev)).unwrap(),
                    shell.resolve(OsStr::new(rev)).unwrap(),
                    "resolve {rev} {when}"
                );
            }
            for name in [
                "refs/heads/main",
                "refs/heads/nothing",
                "refs/tags/v2",
                "main",
            ] {
                assert_eq!(
                    gitoxide.ref_exists(OsStr::new(name)).unwrap(),
                    shell.ref_exists(OsStr::new(name)).unwrap(),
                    "exists {name} {when}"
                );
            }
            for prefixes in [
                &[][..],
                &["refs/heads/"][..],
                &["refs/heads/", "refs/tags/"][..],
                &["refs/remotes/origin/"][..],
                &["refs/"][..],
            ] {
                assert_eq!(
                    gitoxide.refs(prefixes).unwrap(),
                    shell.refs(prefixes).unwrap(),
                    "refs {prefixes:?} {when}"
                );
            }
        };
        check("in an empty repository");

        commit_file(&tmp, "a.txt", b"a");
        commit_file(&tmp, "b.txt", b"b");
        run(dir, &["branch", "side"]);
        run(dir, &["tag", "v1"]);
        run(dir, &["tag", "-a", "-m", "annotated", "v2", "HEAD~1"]);
        run(
            dir,
            &["remote", "add", "origin", "https://example.com/r.git"],
        );
        run(dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run(
            dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        check("with loose refs");

        run(dir, &["pack-refs", "--all"]);
        run(
            dir,
            &["remote", "add", "alpha", "https://example.com/a.git"],
        );
        check("with packed refs");

        run(dir, &["checkout", "-q", "--detach", "HEAD~1"]);
        check("detached");
    }

    #[test]
    fn names_refs_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        let check = |when: &str| {
            let (gitoxide, _) = Gitoxide::open(dir).unwrap();
            let shell = Shell::open(dir).0;
            // gix itself, since the backend would hide a failure behind
            // `git`'s answer. An unknown name is left to Git.
            let repo = gitoxide.repo.to_thread_local();
            for name in [
                "HEAD",
                "main",
                "v1",
                "tags/v1",
                "remotes/origin",
                "origin",
                "origin/main",
                "refs/remotes/origin/HEAD",
                "refs/heads/main",
                "heads/main",
                "a/b",
                "both",
                "tags/x",
                "dangle",
                "HEAD~0",
                "HEAD^{tree}",
                "nothing",
            ] {
                assert_eq!(
                    super::full_name(&repo, OsStr::new(name)).unwrap(),
                    shell.full_ref_name(OsStr::new(name)).unwrap(),
                    "full name of {name} {when}"
                );
                if ["dangle", "nothing", "remotes/origin"].contains(&name) {
                    continue;
                }
                for short in [false, true] {
                    assert_eq!(
                        super::ref_name(&repo, name, short).unwrap(),
                        shell.ref_name(name, short).unwrap(),
                        "name of {name}, short {short}, {when}"
                    );
                }
            }
            for name in ["dangle", "nothing", "remotes/origin", "@{-1}", "FOO_HEAD"] {
                assert_eq!(
                    gitoxide.ref_name(name, false).unwrap(),
                    shell.ref_name(name, false).unwrap(),
                    "name of {name} {when}"
                );
            }
        };
        commit_file(&tmp, "a.txt", b"a");
        run(dir, &["tag", "v1"]);
        run(dir, &["tag", "both"]);
        run(dir, &["branch", "both"]);
        run(dir, &["update-ref", "refs/heads/a/b", "HEAD"]);
        run(dir, &["update-ref", "refs/tags/x", "HEAD"]);
        run(dir, &["update-ref", "refs/heads/tags/x", "HEAD"]);
        run(dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run(
            dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        run(
            dir,
            &["symbolic-ref", "refs/heads/dangle", "refs/heads/gone"],
        );
        std::fs::copy(dir.join(".git/HEAD"), dir.join(".git/FOO_HEAD")).unwrap();
        check("with loose refs");

        run(dir, &["tag", "main"]);
        check("with a tag named as the branch");

        run(dir, &["pack-refs", "--all"]);
        check("with packed refs");

        run(dir, &["checkout", "-q", "--detach"]);
        check("detached");
    }

    #[test]
    fn reads_reflogs_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        commit_file(&tmp, "a.txt", b"a");
        commit_file(&tmp, "a.txt", b"b");
        run(dir, &["reset", "-q", "--hard", "HEAD~1"]);
        for content in ["c", "d"] {
            std::fs::write(dir.join("a.txt"), content).unwrap();
            run(dir, &["stash", "-q"]);
        }
        run(dir, &["update-ref", "refs/heads/nolog", "HEAD"]);
        std::fs::remove_file(dir.join(".git/logs/refs/heads/nolog")).unwrap();

        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let shell = Shell::open(dir).0;
        // gix itself, since the backend would hide a failure behind
        // `git`'s answer.
        let repo = gitoxide.repo.to_thread_local();
        for name in ["refs/stash", "refs/heads/main", "refs/heads/nolog"] {
            assert_eq!(
                super::reflog(&repo, name).unwrap(),
                shell.reflog(name).unwrap(),
                "reflog of {name}"
            );
        }
        assert_eq!(super::reflog(&repo, "refs/stash").unwrap().len(), 2);
        assert_eq!(super::reflog(&repo, "refs/heads/main").unwrap().len(), 3);
        assert!(matches!(
            super::reflog(&repo, "refs/nothing"),
            Err(crate::GixError::Unsupported { .. })
        ));
    }

    /// Commit at `time`, in seconds since the Unix epoch.
    fn commit_at(dir: &std::path::Path, file: &str, time: i64) {
        std::fs::write(dir.join(file), time.to_string()).unwrap();
        run(dir, &["add", file]);
        let date = format!("@{time} +0000");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["commit", "-q", "-m", file])
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn reads_dates_worktrees_and_remotes_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        commit_at(dir, "a.txt", 1_600_000_000);
        run(dir, &["branch", "old"]);
        run(dir, &["tag", "-a", "-m", "annotated", "v1"]);
        commit_at(dir, "b.txt", 1_700_000_000);
        // Two refs at the same time, to check the order of ties.
        run(dir, &["branch", "same-b"]);
        run(dir, &["branch", "same-a"]);
        run(dir, &["tag", "light"]);
        run(dir, &["tag", "tree", "HEAD^{tree}"]);
        run(
            dir,
            &["remote", "add", "origin", "https://example.com/repo.git"],
        );
        run(dir, &["update-ref", "refs/remotes/origin/main", "old"]);
        run(
            dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        let trees = tempfile::tempdir().unwrap();
        let [linked, gone, locked, detached] =
            ["linked", "gone", "locked", "detached"].map(|name| trees.path().join(name));
        for name in ["linked", "gone", "locked"] {
            let path = trees.path().join(name);
            run(
                dir,
                &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
            );
        }
        run(
            dir,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                detached.to_str().unwrap(),
            ],
        );
        run(dir, &["worktree", "lock", locked.to_str().unwrap()]);
        std::fs::remove_dir_all(&gone).unwrap();
        std::fs::remove_dir_all(&locked).unwrap();

        for at in [dir.to_path_buf(), linked.clone()] {
            let (gitoxide, _) = Gitoxide::open(&at).unwrap();
            let shell = Shell::open(&at).0;
            let shown = at.display();
            // gix itself, since the backend would hide a failure behind
            // `git`'s answer.
            let repo = gitoxide.repo.to_thread_local();
            assert_eq!(
                super::by_date(&repo).unwrap(),
                shell.refs_by_date().unwrap(),
                "refs by date in {shown}"
            );
            assert_eq!(
                super::worktrees(&repo).unwrap(),
                shell.worktrees().unwrap(),
                "worktrees in {shown}"
            );
            // gix doesn't classify an unknown revision, so the backend
            // asks Git.
            assert_eq!(
                gitoxide.committer_time("nothing").unwrap(),
                shell.committer_time("nothing").unwrap()
            );
            for rev in [
                "HEAD",
                "old",
                "v1",
                "light",
                "tree",
                "HEAD^{tree}",
                "origin/HEAD",
            ] {
                assert_eq!(
                    super::committer_time(&repo, rev).unwrap(),
                    shell.committer_time(rev).unwrap(),
                    "committer time of {rev} in {shown}"
                );
            }
            for remote in ["origin", "nothing"] {
                assert_eq!(
                    gitoxide.remote_exists(remote),
                    shell.remote_exists(remote),
                    "remote {remote} in {shown}"
                );
            }
        }
    }
}
