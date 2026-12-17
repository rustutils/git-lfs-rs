//! The current refspec, recently updated refs, and linked worktrees.

use std::ffi::OsStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{BackendError, Config, Error, Repo};

/// The ref to send with download requests: the branch that the current
/// one merges from.
///
/// This is the current branch's `branch.<name>.merge` if set, or else
/// `refs/heads/<name>`. Returns `None` on a detached HEAD.
pub fn current_refspec(repo: &Repo) -> Result<Option<String>, Error> {
    Ok(repo
        .current_branch()?
        .map(|branch| tracking_ref(repo.config(), branch)))
}

/// The ref to send with lock and upload requests: the one that pushing
/// the current branch to `remote` updates.
///
/// Without `remote`, that's the remote pushes go to. Returns `None` on a
/// detached HEAD.
pub fn push_refspec(repo: &Repo, remote: Option<&str>) -> Result<Option<String>, Error> {
    match repo.current_branch()? {
        Some(branch) => push_refspec_for(repo, remote, branch).map(Some),
        None => Ok(None),
    }
}

/// The ref that pushing `branch` to `remote` updates, by `push.default`.
///
/// As in upstream, `upstream` gives the branch it merges from, and so
/// does `simple`, the default, when `remote` is the one the branch pulls
/// from. Anything else gives the branch of the same name.
pub fn push_refspec_for(repo: &Repo, remote: Option<&str>, branch: &str) -> Result<String, Error> {
    let same_name = format!("refs/heads/{branch}");
    Ok(match config_value(repo.config(), "push.default") {
        None | Some("simple") => {
            let remote = match remote {
                Some(remote) => remote.to_owned(),
                None => match crate::endpoint::push_remote(repo)? {
                    Some(remote) => remote,
                    None => crate::endpoint::default_remote(repo)?,
                },
            };
            let pulls_from = config_value(repo.config(), &format!("branch.{branch}.remote"));
            if pulls_from == Some(remote.as_str()) {
                tracking_ref(repo.config(), branch)
            } else {
                same_name
            }
        }
        Some("upstream" | "tracking") => tracking_ref(repo.config(), branch),
        Some(_) => same_name,
    })
}

/// The ref that `branch` merges from, or its own if none is set.
fn tracking_ref(config: &Config, branch: &str) -> String {
    config_value(config, &format!("branch.{branch}.merge"))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("refs/heads/{branch}"))
}

/// Whether `HEAD` names a commit, which it doesn't before the first one.
///
/// Errors when git can't tell, as outside a repository.
pub fn head_exists(repo: &Repo) -> Result<bool, Error> {
    repo.backend()
        .resolve(OsStr::new("HEAD"))
        .map(|id| id.is_some())
        .map_err(|source| Error::LookUpRef {
            name: "HEAD".to_owned(),
            source,
        })
}

/// The ID of the object that `rev` names.
///
/// `None` if it names none, or Git can't be asked.
pub fn resolve(repo: &Repo, rev: impl AsRef<OsStr>) -> Option<String> {
    repo.backend().resolve(rev.as_ref()).ok().flatten()
}

/// The committer time of the commit that `rev` names, or `None` if it
/// names none.
pub fn committer_time(repo: &Repo, rev: &str) -> Option<SystemTime> {
    let seconds = repo.backend().committer_time(rev).ok().flatten()?;
    Some(UNIX_EPOCH + Duration::from_secs(seconds as u64))
}

/// The full name of the ref that `rev` means, such as `refs/heads/main`
/// for `main`, or for a `HEAD` or an `@{u}` that is it.
///
/// Empty for a revision that isn't a ref, such as a commit ID. `None` if
/// Git fails, as it does when `rev` names nothing.
pub fn symbolic_full_name(repo: &Repo, rev: &str) -> Option<String> {
    repo.backend().ref_name(rev, false).ok().flatten()
}

/// The short name of the ref that `rev` means, such as `main` for
/// `refs/heads/main`. Otherwise like [`symbolic_full_name`].
pub fn abbrev_ref(repo: &Repo, rev: &str) -> Option<String> {
    repo.backend().ref_name(rev, true).ok().flatten()
}

/// The full name of the ref that `name` means, with its bytes kept, even
/// when a file has the same name.
///
/// Empty when `name` isn't a ref, or when several refs match. Errors only
/// if Git can't be run.
pub fn full_name(repo: &Repo, name: &OsStr) -> Result<Vec<u8>, BackendError> {
    repo.backend().full_ref_name(name)
}

/// Whether there is a ref with the full name `name`.
pub fn exists(repo: &Repo, name: &OsStr) -> bool {
    repo.backend().ref_exists(name).unwrap_or(false)
}

/// Point the ref `name` at `new`, if it points at `old` now.
pub fn update(repo: &Repo, name: &OsStr, new: &str, old: &str) -> Result<(), BackendError> {
    repo.backend().update_ref(name, new, old)
}

/// The remote-tracking branches that contain `treeish`, such as
/// `origin/main`, in Git's order. `None` if Git fails.
pub fn remote_branches_containing(repo: &Repo, treeish: &str) -> Option<Vec<String>> {
    repo.backend().remote_branches_containing(treeish).ok()
}

/// The value of `key`, if it's set and not empty.
fn config_value<'a>(config: &'a Config, key: &str) -> Option<&'a str> {
    config.get(key).filter(|v| !v.is_empty())
}

/// One ref returned by [`recent_branches`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecentRef {
    /// Full ref name, such as `refs/heads/main`.
    ///
    /// Bytes that aren't UTF-8 are replaced, so name the ref to Git by
    /// [`oid`](Self::oid) instead.
    pub full: String,
    /// Object ID the ref points at, in hex.
    pub oid: String,
    /// Which namespace the ref is in.
    pub kind: RefKind,
    /// Committer date of the ref's commit, in seconds since the Unix epoch.
    pub committer_unix: i64,
}

/// Which namespace a ref is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefKind {
    /// Under `refs/heads/`.
    LocalBranch,
    /// Under `refs/remotes/`.
    RemoteBranch,
    /// Under `refs/tags/`.
    Tag,
    /// Anything else (`refs/notes/`, `refs/stash`, custom namespaces).
    Other,
}

/// A ref, from [`list`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Ref {
    /// The full name, such as `refs/heads/main`, with its bytes kept,
    /// which needn't be UTF-8.
    pub name: Vec<u8>,
    /// The ID of the object it points at, in hex.
    pub id: String,
    /// That object's type: `commit`, `tag`, `tree` or `blob`.
    pub kind: String,
}

/// The refs whose full names start with one of `prefixes`, such as
/// `refs/heads/`, or every ref if there are none, sorted by name.
pub fn list(repo: &Repo, prefixes: &[&str]) -> Result<Vec<Ref>, Error> {
    repo.backend()
        .refs(prefixes)
        .map_err(|source| Error::ListRefs { source })
}

/// Refs whose commit was committed at or after `since`, newest first.
///
/// Like upstream's `RecentBranches` in `git/git.go`. Remote-tracking refs
/// are left out unless `include_remote_branches` is set, and with
/// `only_remote` only those of that remote are kept. Refs that don't
/// point directly at a commit, such as annotated tags, are left out.
pub fn recent_branches(
    repo: &Repo,
    since: SystemTime,
    include_remote_branches: bool,
    only_remote: Option<&str>,
) -> Result<Vec<RecentRef>, Error> {
    let since_unix: i64 = since
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let refs = repo
        .backend()
        .refs_by_date()
        .map_err(|source| Error::ListRefs { source })?;
    let mut result = Vec::new();
    for (full, oid, committer_unix) in refs {
        let Some(committer_unix) = committer_unix else {
            continue;
        };
        // Sorted newest first, so every remaining ref is older too.
        if committer_unix < since_unix {
            break;
        }
        let kind = classify_ref(&full);
        if matches!(kind, RefKind::RemoteBranch) {
            if !include_remote_branches {
                continue;
            }
            if let Some(remote) = only_remote {
                let prefix = format!("refs/remotes/{remote}/");
                if !full.starts_with(&prefix) {
                    continue;
                }
            }
        }
        result.push(RecentRef {
            full,
            oid,
            kind,
            committer_unix,
        });
    }
    Ok(result)
}

/// One worktree from [`worktrees`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorktreeEntry {
    /// Absolute path to the worktree's directory.
    pub dir: std::path::PathBuf,
    /// Commit the worktree's HEAD points at, or `None` if git didn't
    /// report one.
    ///
    /// On an unborn branch git reports the all-zero object ID, which is
    /// returned as is.
    pub head: Option<String>,
    /// Whether git considers the worktree prunable, usually because its
    /// directory was deleted and `git worktree prune` hasn't run since.
    pub prunable: bool,
}

/// The main worktree and every linked worktree.
///
/// A bare main repository is left out.
pub fn worktrees(repo: &Repo) -> Result<Vec<WorktreeEntry>, Error> {
    repo.backend()
        .worktrees()
        .map_err(|source| Error::ListWorktrees { source })
}

fn classify_ref(full: &str) -> RefKind {
    if full.starts_with("refs/heads/") {
        RefKind::LocalBranch
    } else if full.starts_with("refs/remotes/") {
        RefKind::RemoteBranch
    } else if full.starts_with("refs/tags/") {
        RefKind::Tag
    } else {
        RefKind::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::commit_helper;
    use std::process::Command;

    #[test]
    fn refspec_falls_back_to_current_branch() {
        let tmp = commit_helper::init_repo();
        commit_helper::commit_file(&tmp, "a.txt", b"hi");
        // init_repo uses --initial-branch=main.
        assert_eq!(
            current_refspec(&crate::Repo::open(tmp.path()).unwrap())
                .unwrap()
                .as_deref(),
            Some("refs/heads/main"),
        );
    }

    #[test]
    fn refspec_prefers_tracked_upstream() {
        let tmp = commit_helper::init_repo();
        commit_helper::commit_file(&tmp, "a.txt", b"hi");
        std::process::Command::new("git")
            .arg("-C")
            .arg(tmp.path())
            .args(["config", "branch.main.merge", "refs/heads/tracked"])
            .status()
            .unwrap();
        assert_eq!(
            current_refspec(&crate::Repo::open(tmp.path()).unwrap())
                .unwrap()
                .as_deref(),
            Some("refs/heads/tracked"),
        );
    }

    #[test]
    fn recent_branches_returns_main_for_fresh_repo() {
        let tmp = commit_helper::init_repo();
        commit_helper::commit_file(&tmp, "a.txt", b"hi");
        let refs = recent_branches(
            &crate::Repo::open(tmp.path()).unwrap(),
            UNIX_EPOCH,
            true,
            None,
        )
        .unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].full, "refs/heads/main");
        assert_eq!(refs[0].kind, RefKind::LocalBranch);
    }

    #[test]
    fn recent_branches_drops_remotes_when_excluded() {
        let tmp = commit_helper::init_repo();
        commit_helper::commit_file(&tmp, "a.txt", b"hi");
        // Synthesize a remote-tracking ref by pointing it at HEAD.
        let head = commit_helper::head_oid(&tmp);
        Command::new("git")
            .arg("-C")
            .arg(tmp.path())
            .args(["update-ref", "refs/remotes/origin/main", &head])
            .status()
            .unwrap();
        let with_remotes = recent_branches(
            &crate::Repo::open(tmp.path()).unwrap(),
            UNIX_EPOCH,
            true,
            None,
        )
        .unwrap();
        let without = recent_branches(
            &crate::Repo::open(tmp.path()).unwrap(),
            UNIX_EPOCH,
            false,
            None,
        )
        .unwrap();
        assert!(
            with_remotes
                .iter()
                .any(|r| r.full == "refs/remotes/origin/main")
        );
        assert!(!without.iter().any(|r| r.full == "refs/remotes/origin/main"));
        // Local branch always survives.
        assert!(without.iter().any(|r| r.full == "refs/heads/main"));
    }

    #[test]
    fn recent_branches_only_remote_filter() {
        let tmp = commit_helper::init_repo();
        commit_helper::commit_file(&tmp, "a.txt", b"hi");
        let head = commit_helper::head_oid(&tmp);
        for r in ["refs/remotes/origin/main", "refs/remotes/upstream/main"] {
            Command::new("git")
                .arg("-C")
                .arg(tmp.path())
                .args(["update-ref", r, &head])
                .status()
                .unwrap();
        }
        let only_origin = recent_branches(
            &crate::Repo::open(tmp.path()).unwrap(),
            UNIX_EPOCH,
            true,
            Some("origin"),
        )
        .unwrap();
        assert!(
            only_origin
                .iter()
                .any(|r| r.full == "refs/remotes/origin/main")
        );
        assert!(
            !only_origin
                .iter()
                .any(|r| r.full == "refs/remotes/upstream/main")
        );
    }

    #[test]
    fn recent_branches_skips_old_refs() {
        let tmp = commit_helper::init_repo();
        commit_helper::commit_file(&tmp, "a.txt", b"hi");
        // Cutoff strictly in the future, so no refs qualify.
        let future = SystemTime::now() + std::time::Duration::from_secs(86400);
        let refs =
            recent_branches(&crate::Repo::open(tmp.path()).unwrap(), future, true, None).unwrap();
        assert!(refs.is_empty());
    }

    #[test]
    fn refspec_none_on_detached_head() {
        let tmp = commit_helper::init_repo();
        commit_helper::commit_file(&tmp, "a.txt", b"hi");
        let head = commit_helper::head_oid(&tmp);
        std::process::Command::new("git")
            .arg("-C")
            .arg(tmp.path())
            .args(["checkout", "--quiet", &head])
            .status()
            .unwrap();
        assert_eq!(
            current_refspec(&crate::Repo::open(tmp.path()).unwrap()).unwrap(),
            None
        );
    }

    /// Commit `a.txt` with `content`, committed at `seconds` after the epoch.
    fn commit_at(dir: &std::path::Path, content: &str, seconds: u64) -> String {
        std::fs::write(dir.join("a.txt"), content).unwrap();
        commit_helper::run(dir, &["add", "a.txt"]);
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["commit", "--quiet", "-m", content])
            .env("GIT_COMMITTER_DATE", format!("@{seconds} +0000"))
            .status()
            .unwrap();
        assert!(status.success());
        resolve(&crate::Repo::open(dir).unwrap(), "HEAD").unwrap()
    }

    #[test]
    fn asks_the_backend_about_refs() {
        let tmp = commit_helper::init_repo();
        let dir = tmp.path();
        let first = commit_at(dir, "one", 1_000_000_000);
        let second = commit_at(dir, "two", 1_100_000_000);
        commit_helper::run(dir, &["branch", "feature", &first]);
        commit_helper::run(dir, &["update-ref", "refs/remotes/origin/main", &second]);
        let repo = crate::Repo::open(dir).unwrap();

        assert_eq!(resolve(&repo, "main~1").as_deref(), Some(first.as_str()));
        assert_eq!(resolve(&repo, "nothing"), None);
        assert_eq!(
            committer_time(&repo, "HEAD"),
            Some(UNIX_EPOCH + std::time::Duration::from_secs(1_100_000_000))
        );
        assert_eq!(
            symbolic_full_name(&repo, "HEAD").as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(abbrev_ref(&repo, "HEAD").as_deref(), Some("main"));
        assert_eq!(
            full_name(&repo, OsStr::new("feature")).unwrap(),
            b"refs/heads/feature"
        );
        assert!(exists(&repo, OsStr::new("refs/heads/feature")));
        assert!(!exists(&repo, OsStr::new("refs/heads/nothing")));
        assert_eq!(
            remote_branches_containing(&repo, &second),
            Some(vec!["origin/main".to_owned()])
        );
        let names: Vec<Vec<u8>> = list(&repo, &["refs/heads/"])
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(
            names,
            [b"refs/heads/feature".to_vec(), b"refs/heads/main".to_vec()]
        );

        let feature = OsStr::new("refs/heads/feature");
        assert!(update(&repo, feature, &second, &second).is_err());
        update(&repo, feature, &second, &first).unwrap();
        assert_eq!(resolve(&repo, "feature"), Some(second));

        let other = tempfile::TempDir::new().unwrap();
        let wt = other.path().join("wt");
        commit_helper::run(
            dir,
            &[
                "worktree",
                "add",
                "--quiet",
                wt.to_str().unwrap(),
                "feature",
            ],
        );
        let dirs: Vec<_> = worktrees(&repo)
            .unwrap()
            .into_iter()
            .map(|w| w.dir.canonicalize().unwrap())
            .collect();
        assert_eq!(
            dirs,
            [dir.canonicalize().unwrap(), wt.canonicalize().unwrap()]
        );
    }

    /// A ref committed at exactly `since` is recent.
    #[test]
    fn recent_branches_keeps_a_ref_from_the_cutoff() {
        let tmp = commit_helper::init_repo();
        commit_at(tmp.path(), "one", 1_000_000_000);
        let since = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let refs =
            recent_branches(&crate::Repo::open(tmp.path()).unwrap(), since, true, None).unwrap();
        assert_eq!(refs.len(), 1);
    }

    /// Pushing goes to the branch it merges from where `push.default`
    /// says so, and else to the branch of the same name.
    #[test]
    fn push_refspec_follows_push_default() {
        let tmp = commit_helper::init_repo();
        let dir = tmp.path();
        commit_helper::commit_file(&tmp, "a.txt", b"a");
        commit_helper::run(dir, &["remote", "add", "origin", "https://example.com/a"]);
        commit_helper::run(dir, &["remote", "add", "other", "https://example.com/b"]);
        commit_helper::run(dir, &["config", "branch.main.remote", "origin"]);
        commit_helper::run(dir, &["config", "branch.main.merge", "refs/heads/up"]);
        let refspec =
            |remote| push_refspec_for(&crate::Repo::open(dir).unwrap(), remote, "main").unwrap();

        assert_eq!(refspec(Some("origin")), "refs/heads/up");
        assert_eq!(refspec(Some("other")), "refs/heads/main");
        commit_helper::run(dir, &["config", "remote.pushDefault", "other"]);
        assert_eq!(refspec(None), "refs/heads/main");
        commit_helper::run(dir, &["config", "push.default", "upstream"]);
        assert_eq!(refspec(Some("other")), "refs/heads/up");
        commit_helper::run(dir, &["config", "push.default", "current"]);
        assert_eq!(refspec(Some("origin")), "refs/heads/main");
    }
}
