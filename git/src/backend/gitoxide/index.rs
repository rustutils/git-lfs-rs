//! The index, read with gix.

use std::ffi::{OsStr, OsString};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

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

/// The index, after checking that `git ls-files` lists each entry once:
/// not sparse, and without unmerged paths.
fn listable_index(repo: &gix::Repository) -> Result<gix::worktree::Index, GixError> {
    let index = repo.index_or_empty().or_gix()?;
    if index.is_sparse() {
        return unsupported(Unsupported::SparseIndex);
    }
    if index
        .entries()
        .iter()
        .any(|entry| entry.stage() != gix::index::entry::Stage::Unconflicted)
    {
        return unsupported(Unsupported::UnmergedPaths);
    }
    Ok(index)
}

/// The paths of the index entries under `prefix` that `keep` keeps, as
/// `git ls-files` lists them: in index order, relative to `prefix`.
fn list_under(
    index: &gix::index::State,
    prefix: &str,
    mut keep: impl FnMut(&gix::bstr::BStr, &gix::index::Entry) -> Result<bool, GixError>,
) -> Result<Vec<PathBuf>, GixError> {
    let mut paths = Vec::new();
    for entry in index.entries() {
        let path = entry.path(index);
        let Some(rest) = path.strip_prefix(prefix.as_bytes()) else {
            continue;
        };
        if keep(path, entry)? {
            paths.push(crate::path_from_bytes(rest));
        }
    }
    Ok(paths)
}

/// The paths in the index under the current directory, at `prefix` from
/// the root, that `pathspec` matches, or all of them, as `git ls-files
/// -- <pathspec>` lists them.
///
/// Unsupported for a pathspec with magic, one outside the current
/// directory, the variables that change how Git reads a pathspec, and an
/// index that Git lists differently.
pub(super) fn ls_files(
    repo: &gix::Repository,
    prefix: &str,
    pathspec: Option<&OsStr>,
) -> Result<Vec<PathBuf>, GixError> {
    let Some(root) = repo.workdir() else {
        // Git says why it needs one.
        return unsupported(Unsupported::Operation(
            "a repository without a working tree",
        ));
    };
    let mut patterns = Vec::new();
    if let Some(pathspec) = pathspec {
        for name in super::status::PATHSPEC_VARIABLES {
            if std::env::var_os(name).is_some() {
                return unsupported(Unsupported::Variable(name));
            }
        }
        let bytes = pathspec.as_encoded_bytes();
        if bytes.is_empty() || bytes.starts_with(b":") || bytes.starts_with(b"/") {
            return unsupported(Unsupported::Operation("pathspec magic"));
        }
        let pattern = gix::pathspec::parse(bytes, Default::default()).or_gix()?;
        patterns.push(pattern);
    }
    let index = listable_index(repo)?;
    let dir = Path::new(prefix.trim_end_matches('/'));
    let search_for = |patterns, dir| {
        gix::pathspec::Search::from_specs(patterns, dir, root)
            // Git says why, as for a path outside the working tree.
            .map_err(|e| GixError::Unsupported {
                what: Unsupported::Operation("this pathspec"),
                source: Some(std::sync::Arc::new(e)),
            })
    };
    let mut search = search_for(patterns, Some(dir))?;
    if search.patterns().any(|p| p.is_nil()) {
        // The root, which gix matches nothing with.
        search = search_for(Vec::new(), None)?;
    }
    let mut no_attributes = |_: &_, _, _, _: &mut _| false;
    let mut outside = false;
    let paths = list_under(&index, "", |path, entry| {
        // Git matches a submodule as a directory.
        let is_dir = Some(entry.mode.is_submodule());
        let matched = search
            .pattern_matching_relative_path(path, is_dir, &mut no_attributes)
            .is_some();
        if matched && !path.starts_with(prefix.as_bytes()) {
            outside = true;
        }
        Ok(matched)
    })?;
    if outside {
        // Git lists it with `../`.
        return unsupported(Unsupported::Operation(
            "paths outside the current directory",
        ));
    }
    Ok(paths
        .into_iter()
        .map(|path| {
            path.strip_prefix(prefix)
                .map(Path::to_owned)
                .unwrap_or(path)
        })
        .collect())
}

/// The paths in the index under the current directory, at `prefix` from
/// the root, that the exclude pattern `pattern` matches, as `git ls-files
/// --ignored --cached -x <pattern>` lists them. A file is excluded where
/// the pattern matches it or a directory it's in, as in a `.gitignore`.
///
/// Unsupported for a pattern Git reads differently from a line of a
/// `.gitignore`: empty, a comment, or with whitespace at the end.
pub(super) fn ls_files_excluded(
    repo: &gix::Repository,
    prefix: &str,
    pattern: &OsStr,
) -> Result<Vec<PathBuf>, GixError> {
    let bytes = pattern.as_encoded_bytes();
    if bytes.is_empty()
        || bytes.starts_with(b"#")
        || bytes.last().is_some_and(u8::is_ascii_whitespace)
        || bytes.contains(&b'\n')
    {
        return unsupported(Unsupported::Operation("this exclude pattern"));
    }
    let search = gix::ignore::Search::from_overrides(
        [pattern],
        gix::ignore::search::Ignore {
            support_precious: false,
        },
    );
    let case = if repo.config_snapshot().boolean("core.ignoreCase") == Some(true) {
        gix::glob::pattern::Case::Fold
    } else {
        gix::glob::pattern::Case::Sensitive
    };
    let excluded = |path: &gix::bstr::BStr, is_dir: bool| {
        search
            .pattern_matching_relative_path(path, Some(is_dir), case)
            .is_some_and(|m| !m.pattern.is_negative())
    };
    let index = listable_index(repo)?;
    list_under(&index, prefix, |path, _| {
        // Git excludes everything in an excluded directory.
        let dirs = path
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'/')
            .map(|(at, _)| &path[..at]);
        for dir in dirs {
            if excluded(dir, true) {
                return Ok(true);
            }
        }
        // A submodule isn't a directory here.
        Ok(excluded(path, false))
    })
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

    /// A repository with files of many kinds of names, and a submodule,
    /// in the index.
    fn listing_repo() -> tempfile::TempDir {
        let tmp = init_repo();
        let dir = tmp.path();
        for path in [
            "a",
            "a.txt",
            "A.TXT",
            "a*b",
            "b.bin",
            "d/c.txt",
            "d/e/f",
            "d/e/g.txt",
            "d.txt/h",
            "x/y.bin",
            "#a",
            "sp ace",
        ] {
            let full = dir.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, path).unwrap();
        }
        run(dir, &["add", "-A"]);
        let blob = "2e65efe2a145dda7ee51d1741299f848e5bf752e";
        // A gitlink needs an ID, not an object.
        for sub in ["sub", "d/sub"] {
            run(
                dir,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{blob},{sub}"),
                ],
            );
        }
        tmp
    }

    #[test]
    fn lists_files_as_git_does() {
        let tmp = listing_repo();
        let dir = tmp.path();
        let pathspecs = [
            None,
            Some("*.txt"),
            Some("*.TXT"),
            Some("d"),
            Some("d/"),
            Some("d/*"),
            Some("*"),
            Some("?"),
            Some("[ab]*"),
            Some("*/c.txt"),
            Some("e"),
            Some("e/f"),
            Some("a*b"),
            Some("a\\*b"),
            Some("sub"),
            Some("sub/"),
            Some("*sub"),
            Some("missing"),
            Some("x/"),
            Some("d.txt"),
            Some("#a"),
            Some("sp ace"),
            Some("**/f"),
            Some("../a"),
            Some("../*.txt"),
            Some("."),
            Some("./e"),
            Some("e/../c.txt"),
        ];
        let (mut ours, mut total) = (0, 0);
        for at in ["", "d", "d/e"] {
            let cwd = dir.join(at);
            let (mut gitoxide, _) = super::super::Gitoxide::open(&cwd).unwrap();
            gitoxide.falls_back = false;
            let shell = Shell::open(&cwd).0;
            for pathspec in pathspecs {
                let pathspec = pathspec.map(std::ffi::OsStr::new);
                total += 1;
                match gitoxide.ls_files(pathspec) {
                    Ok(files) => {
                        ours += 1;
                        assert_eq!(
                            files,
                            shell.ls_files(pathspec).unwrap(),
                            "{pathspec:?} in {at:?}"
                        );
                    }
                    Err(crate::BackendError::Gix(GixError::Unsupported { .. })) => {}
                    Err(e) => panic!("{pathspec:?} in {at:?}: {e}"),
                }
            }
        }
        assert!(ours * 10 > total * 8, "{ours} of {total}");
    }

    #[test]
    fn lists_excluded_files_as_git_does() {
        let tmp = listing_repo();
        let dir = tmp.path();
        let patterns = [
            "*.txt", "*.TXT", "d", "d/", "/d", "c.txt", "e/", "*", "!a", "d/*", "**/f", "e/f",
            "d/e/f", "sub", "sub/", "x/", "\\#a", "a*b", "a\\*b", "?", "d.txt", "*.txt/", "**/e",
            "d/**", "sp ace", "[ab]", "A*",
        ];
        let (mut ours, mut total) = (0, 0);
        for ignore_case in ["false", "true"] {
            run(dir, &["config", "core.ignoreCase", ignore_case]);
            for at in ["", "d"] {
                let cwd = dir.join(at);
                let (mut gitoxide, _) = super::super::Gitoxide::open(&cwd).unwrap();
                gitoxide.falls_back = false;
                let shell = Shell::open(&cwd).0;
                for pattern in patterns {
                    let pattern = std::ffi::OsStr::new(pattern);
                    total += 1;
                    match gitoxide.ls_files_excluded(pattern) {
                        Ok(files) => {
                            ours += 1;
                            assert_eq!(
                                files,
                                shell.ls_files_excluded(pattern).unwrap(),
                                "{pattern:?} in {at:?}, ignoreCase {ignore_case}"
                            );
                        }
                        Err(e) => panic!("{pattern:?} in {at:?}: {e}"),
                    }
                }
            }
        }
        assert_eq!(ours, total);
        // Git reads these differently from a `.gitignore` line.
        let (mut gitoxide, _) = super::super::Gitoxide::open(dir).unwrap();
        gitoxide.falls_back = false;
        for pattern in ["#a", "a ", ""] {
            assert!(
                gitoxide
                    .ls_files_excluded(std::ffi::OsStr::new(pattern))
                    .is_err()
            );
        }
    }

    /// Git lists an unmerged path once for each stage, so it lists them.
    #[test]
    fn leaves_unmerged_paths_to_git() {
        let tmp = listing_repo();
        let dir = tmp.path();
        let blob = "2e65efe2a145dda7ee51d1741299f848e5bf752e";
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let info = format!("0 {blob}\tz\n100644 {blob} 2\tz\n100644 {blob} 3\tz\n");
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), info.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
        let (mut gitoxide, _) = super::super::Gitoxide::open(dir).unwrap();
        gitoxide.falls_back = false;
        assert!(gitoxide.ls_files(None).is_err());
        assert!(
            gitoxide
                .ls_files_excluded(std::ffi::OsStr::new("z"))
                .is_err()
        );
        gitoxide.falls_back = true;
        let shell = Shell::open(dir).0;
        assert_eq!(
            gitoxide.ls_files(None).unwrap(),
            shell.ls_files(None).unwrap()
        );
    }
}
