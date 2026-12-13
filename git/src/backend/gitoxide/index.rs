//! The index, read with gix.

use std::ffi::OsString;
use std::ops::ControlFlow;
use std::path::PathBuf;

use gix::bstr::ByteSlice;
use gix::worktree::stack::state::attributes::Source;

use super::{OrGix, unsupported};
use crate::{GixError, Unsupported};

/// The index entries whose attribute `attr` is set to `value`, as
/// `git ls-files --stage ':(attr:<attr>=<value>)'` lists them: mode, ID
/// and path from the root, in index order.
///
/// Attributes are read from the working tree, or the index where a
/// `.gitattributes` isn't checked out, as Git does. Unsupported for a
/// sparse index, whose directory entries Git expands first.
pub(super) fn entries_with_attr(
    repo: &gix::Repository,
    attr: &str,
    value: &str,
) -> Result<Vec<(String, String, PathBuf)>, GixError> {
    if repo.workdir().is_none() {
        // Git says why it needs one.
        return unsupported(Unsupported::Operation(
            "a repository without a working tree",
        ));
    }
    let index = repo.index_or_empty().or_gix()?;
    if index.is_sparse() {
        return unsupported(Unsupported::SparseIndex);
    }
    let mut stack = repo
        .attributes_only(&index, Source::WorktreeThenIdMapping)
        .or_gix()?;
    let mut outcome = stack.attribute_matches();
    outcome.initialize_with_selection(&Default::default(), [attr]);
    let mut entries = Vec::new();
    for entry in index.entries() {
        let path = entry.path(&index);
        outcome.reset();
        stack
            .at_entry(path, Some(entry.mode))
            .or_gix()?
            .matching_attributes(&mut outcome);
        let set = outcome.iter_selected().any(|found| {
            found
                .assignment
                .state
                .as_bstr()
                .is_some_and(|v| v == value.as_bytes())
        });
        if set {
            entries.push((
                format!("{:o}", entry.mode.bits()),
                entry.id.to_hex().to_string(),
                crate::path_from_bytes(path.as_bytes()),
            ));
        }
    }
    Ok(entries)
}

/// Whether the index differs from `HEAD` in any of `paths`, or anywhere
/// without paths, as `git diff --cached --quiet -- <paths>` answers.
/// `prefix` is the path from the root of the working tree to the current
/// directory, which `paths` are relative to.
///
/// Only for plain paths. Unsupported for a pathspec with magic or a
/// glob, a path outside the working tree, and an index gix compares
/// differently: a sparse one, or one with unmerged paths or paths added
/// with `--intent-to-add`.
pub(super) fn has_staged_changes(
    repo: &gix::Repository,
    prefix: &str,
    paths: &[OsString],
) -> Result<bool, GixError> {
    let mut specs = Vec::new();
    for path in paths {
        specs.push(from_root(prefix, path)?);
    }
    let index = repo.index_or_empty().or_gix()?;
    if index.is_sparse() {
        return unsupported(Unsupported::SparseIndex);
    }
    for entry in index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            return unsupported(Unsupported::UnmergedPaths);
        }
        if entry
            .flags
            .contains(gix::index::entry::Flags::INTENT_TO_ADD)
        {
            return unsupported(Unsupported::IntentToAdd);
        }
    }
    let tree = repo.head_tree_id_or_empty().or_gix()?.detach();
    // Every path: the paths are matched here, as plain paths.
    let mut everything = repo
        .pathspec(false, None::<&str>, false, &index, Source::IdMapping)
        .or_gix()?;
    let wanted = |path: &[u8]| {
        specs.is_empty()
            || specs.iter().any(|spec| {
                spec.is_empty()
                    || path
                        .strip_prefix(spec.as_bytes())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            })
    };
    let mut changed = false;
    repo.tree_index_status(
        &tree,
        &index,
        Some(&mut everything),
        gix::status::tree_index::TrackRenames::Disabled,
        |change, _, _| {
            if wanted(change.location()) {
                changed = true;
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        },
    )
    .or_gix()?;
    Ok(changed)
}

/// `path`, relative to the directory at `prefix`, as a path from the root
/// of the working tree without a trailing `/`. Empty for the root.
fn from_root(prefix: &str, path: &OsString) -> Result<String, GixError> {
    let Some(path) = path.to_str() else {
        return unsupported(Unsupported::Operation("paths that aren't UTF-8"));
    };
    if path.starts_with([':', '/']) || path.contains(['*', '?', '[', '\\']) {
        return unsupported(Unsupported::Operation("pathspec magic"));
    }
    let mut parts: Vec<&str> = prefix.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    // Git says it's outside the repository.
                    return unsupported(Unsupported::Operation("paths outside the working tree"));
                }
            }
            part => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::super::Gitoxide;
    use crate::backend::{Backend, Shell};
    use crate::tests::commit_helper::{init_repo, run};
    use crate::{GixError, Unsupported};

    #[test]
    fn finds_staged_changes_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        std::fs::create_dir(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        std::fs::write(dir.join("bc.txt"), "bc").unwrap();
        let check = |when: &str| {
            for (at, paths) in [
                ("", &[][..]),
                ("", &["d"][..]),
                ("", &["d/"][..]),
                ("", &["./d/a.txt"][..]),
                ("", &["b.txt"][..]),
                ("", &["b"][..]),
                ("", &["nothing", "b.txt"][..]),
                ("", &["."][..]),
                ("d", &["a.txt"][..]),
                ("d", &["../b.txt"][..]),
                ("d", &["."][..]),
                ("d", &[][..]),
            ] {
                let cwd = dir.join(at);
                let (gitoxide, _) = Gitoxide::open(&cwd).unwrap();
                let shell = Shell::open(&cwd).0;
                let paths: Vec<_> = paths.iter().map(Into::into).collect();
                // gix itself, since the backend would hide a failure
                // behind `git`'s answer.
                let prefix = gitoxide.prefix().unwrap();
                let repo = gitoxide.repo.to_thread_local();
                assert_eq!(
                    super::has_staged_changes(&repo, &prefix, &paths).unwrap(),
                    shell.has_staged_changes(&paths).unwrap(),
                    "{paths:?} in {at:?} {when}"
                );
            }
        };
        run(dir, &["add", "d/a.txt"]);
        check("on an unborn branch");
        run(dir, &["commit", "-q", "-m", "a"]);
        check("with nothing staged");
        run(dir, &["add", "b.txt"]);
        check("with a file staged");
        run(dir, &["commit", "-q", "-m", "b"]);
        run(dir, &["rm", "-q", "--cached", "d/a.txt"]);
        check("with a file removed");

        let (gitoxide, _) = Gitoxide::open(&dir.join("d")).unwrap();
        let repo = gitoxide.repo.to_thread_local();
        for path in ["../../x", "*.txt", ":(top)b.txt"] {
            assert!(
                matches!(
                    super::has_staged_changes(&repo, "d/", &[path.into()]),
                    Err(GixError::Unsupported {
                        what: Unsupported::Operation(_),
                        ..
                    })
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn lists_entries_with_an_attribute_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        let write = |path: &str, content: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write(
            ".gitattributes",
            "*.bin filter=lfs\n[attr]big filter=lfs\n*.big big\nnot/** -filter\n",
        );
        write("sub/.gitattributes", "*.txt filter=lfs\nkeep.bin !filter\n");
        write(".git/info/attributes", "*.info filter=lfs\n");
        for path in [
            "a.bin",
            "b.txt",
            "c.big",
            "d.info",
            "sub/e.txt",
            "sub/keep.bin",
            "sub/f.bin",
            "not/g.bin",
            "other/h.bin",
        ] {
            write(path, path);
        }
        run(dir, &["add", "-A"]);
        let check = |when: &str| {
            let (gitoxide, _) = Gitoxide::open(dir).unwrap();
            let shell = Shell::open(dir).0;
            for (attr, value) in [("filter", "lfs"), ("filter", "other")] {
                assert_eq!(
                    gitoxide.index_entries_with_attr(attr, value).unwrap(),
                    shell.index_entries_with_attr(attr, value).unwrap(),
                    "{attr}={value} {when}"
                );
            }
        };
        check("with the attributes checked out");
        std::fs::remove_file(dir.join("sub/.gitattributes")).unwrap();
        check("with one only in the index");
    }
}
