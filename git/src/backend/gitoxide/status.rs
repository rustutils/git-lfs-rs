//! Whether `git status --porcelain` has anything to say, read with gix.

use std::path::Path;

use gix::bstr::BString;
use gix::index::entry::{Flags, Stage};

use super::{OrGix, unsupported};
use crate::{GixError, Unsupported};

/// The variables that change how Git reads a pathspec.
pub(super) const PATHSPEC_VARIABLES: [&str; 4] = [
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

/// Whether `git status --porcelain -- <paths>`, run at the root of the
/// working tree, prints anything: a staged or unstaged change, or an
/// untracked file. With `paths` `None`, whether `git status --porcelain
/// --untracked-files=no` does, for the whole working tree.
///
/// Unsupported where gix may answer differently: a sparse index or
/// checkout, an unmerged path, a path added with `--intent-to-add`, a
/// submodule, `status.showUntrackedFiles` set to anything but `no`,
/// `normal` or `all`, a path that a pathspec matches as a pattern, and
/// paths matched case-insensitively.
pub(super) fn has_changes(
    repo: &gix::Repository,
    paths: Option<&[&Path]>,
) -> Result<bool, GixError> {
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
    for entry in index.entries() {
        if entry.stage() != Stage::Unconflicted {
            return unsupported(Unsupported::UnmergedPaths);
        }
        if entry.flags.contains(Flags::INTENT_TO_ADD) {
            return unsupported(Unsupported::IntentToAdd);
        }
        if entry.flags.contains(Flags::SKIP_WORKTREE) {
            return unsupported(Unsupported::SparseCheckout);
        }
        if entry.mode.is_submodule() {
            return unsupported(Unsupported::Submodules);
        }
    }
    let config = repo.config_snapshot();
    let patterns = match paths {
        None => Vec::new(),
        Some([]) => return Ok(false),
        Some(paths) => {
            for name in PATHSPEC_VARIABLES {
                if std::env::var_os(name).is_some() {
                    return unsupported(Unsupported::Variable(name));
                }
            }
            if config.boolean("core.ignoreCase") == Some(true) {
                // gix matches the paths without case then, and Git
                // doesn't.
                return unsupported(Unsupported::Config);
            }
            paths
                .iter()
                .map(|path| pattern(path))
                .collect::<Result<_, _>>()?
        }
    };
    let untracked = if paths.is_none() {
        gix::status::UntrackedFiles::None
    } else {
        let value = config.string("status.showUntrackedFiles");
        match value.as_ref().map(|v| v.as_slice()) {
            None | Some(b"normal" | b"all") => gix::status::UntrackedFiles::Collapsed,
            Some(b"no") => gix::status::UntrackedFiles::None,
            Some(_) => return unsupported(Unsupported::Config),
        }
    };
    let mut platform = repo
        .status(gix::progress::Discard)
        .or_gix()?
        .index(index.into())
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .index_worktree_rewrites(None)
        .untracked_files(untracked);
    if untracked != gix::status::UntrackedFiles::None {
        platform = platform
            .dirwalk_options(|options| options.emit_ignored(None).emit_empty_directories(false));
    }
    for item in platform.into_iter(patterns).or_gix()? {
        if shown(&item.or_gix()?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether Git shows `item` in its status: anything but a file whose
/// stat data alone changed, which gix doesn't yield, and a file the
/// directory walk found that isn't untracked.
fn shown(item: &gix::status::Item) -> bool {
    match item {
        gix::status::Item::TreeIndex(_) => true,
        gix::status::Item::IndexWorktree(item) => item.summary().is_some(),
    }
}

/// `path`, from the root of the working tree, as a pathspec gix reads as
/// Git reads `path`: from the root, whatever directory gix takes for the
/// current one.
fn pattern(path: &Path) -> Result<BString, GixError> {
    let Some(path) = path.to_str() else {
        return unsupported(Unsupported::Operation("paths that aren't UTF-8"));
    };
    if path.is_empty() || path.starts_with([':', '/']) || path.contains(['*', '?', '[', '\\']) {
        return unsupported(Unsupported::Operation("pathspec magic"));
    }
    let mut parts: Vec<&str> = Vec::new();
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
    let mut pattern = format!(":(top){}", parts.join("/"));
    // `d/` matches only a directory.
    if path.ends_with('/') && !parts.is_empty() {
        pattern.push('/');
    }
    Ok(pattern.into())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::Gitoxide;
    use crate::backend::{Backend, Shell};
    use crate::tests::Rng;
    use crate::tests::commit_helper::init_repo;
    use crate::{BackendError, GixError};

    /// Run `git` in `dir`, whether or not it succeeds.
    fn git(dir: &Path, args: &[&str]) {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
    }

    const FILES: [&str; 6] = ["a", "b.txt", "d/c", "d/e/f", "d/g.bin", "x/y"];
    const CONTENTS: [&str; 5] = ["", "one", "two", "one\n", "a longer line\n"];

    /// Write `content` at `path` in `dir`, with its directories.
    fn write(dir: &Path, path: &str, content: &str) {
        let path = dir.join(path);
        if path.is_dir() {
            return;
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, content).unwrap();
    }

    /// A random change to the working tree or the index of `dir`.
    fn change(dir: &Path, rng: &mut Rng) {
        let file = FILES[rng.below(FILES.len())];
        let full = dir.join(file);
        match rng.below(10) {
            // Often the same content, which only changes the stat data.
            0 | 1 => write(dir, file, CONTENTS[rng.below(CONTENTS.len())]),
            2 => {
                let _ = std::fs::remove_file(&full);
            }
            3 => {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&full) {
                    let mode = meta.permissions().mode() ^ 0o111;
                    std::fs::set_permissions(&full, std::fs::Permissions::from_mode(mode)).unwrap();
                }
            }
            4 => git(dir, &["add", "-A", "--", file]),
            5 => git(dir, &["rm", "-q", "--cached", "--", file]),
            6 => write(
                dir,
                ["new", "u/v", "u/w.bin", "d/e/new"][rng.below(4)],
                "untracked",
            ),
            7 => {
                let _ = std::fs::create_dir_all(dir.join(["empty", "d/empty"][rng.below(2)]));
            }
            8 => {
                let _ = std::os::unix::fs::symlink(file, dir.join("l"));
            }
            _ => git(dir, &["update-index", "--assume-unchanged", "--", file]),
        }
    }

    #[test]
    fn finds_changes_as_git_does() {
        let queries: &[&[&str]] = &[
            &["a"],
            &["d"],
            &["d/"],
            &["."],
            &["x/y"],
            &["new"],
            &["u"],
            &["u/v"],
            &["empty"],
            &["missing"],
            &["d/c", "b.txt"],
            &["d/../a"],
            &["l"],
            &["d/e"],
            &["a/"],
        ];
        let (mut ours, mut total) = (0, 0);
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for round in 0..120 {
            let tmp = init_repo();
            let dir = tmp.path();
            match rng.below(3) {
                0 => {}
                1 => write(dir, ".gitignore", "*.bin\n"),
                _ => write(dir, ".gitignore", "u/\nempty\n"),
            }
            if rng.below(4) == 0 {
                let value = ["no", "normal", "all", "false"][rng.below(4)];
                git(dir, &["config", "status.showUntrackedFiles", value]);
            }
            if rng.below(6) != 0 {
                for file in FILES {
                    if rng.below(3) != 0 {
                        write(dir, file, CONTENTS[rng.below(CONTENTS.len())]);
                    }
                }
                git(dir, &["add", "-A"]);
                git(dir, &["commit", "-q", "-m", "files"]);
            }
            for _ in 0..rng.below(5) {
                change(dir, &mut rng);
            }
            if rng.below(2) == 0 {
                write(dir, "new", "untracked");
            }
            let (mut gitoxide, _) = Gitoxide::open(dir).unwrap();
            gitoxide.falls_back = false;
            let shell = Shell::open(dir).0;
            let state = || {
                let out = std::process::Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(["status", "--porcelain", "--ignored"])
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            let mut check = |what: &str, gix: Result<bool, BackendError>, git: bool| {
                total += 1;
                match gix {
                    Ok(gix) => {
                        ours += 1;
                        assert_eq!(gix, git, "round {round}: {what} with\n{}", state());
                    }
                    Err(BackendError::Gix(GixError::Unsupported { .. })) => {}
                    Err(e) => panic!("round {round}: {what}: {e}"),
                }
            };
            // gix first, as `git status` refreshes the index.
            let gix = gitoxide.has_tracked_changes();
            check("tracked changes", gix, shell.has_tracked_changes().unwrap());
            for paths in queries {
                let paths: Vec<&Path> = paths.iter().map(Path::new).collect();
                let gix = gitoxide.has_changes(&paths);
                check(
                    &format!("changes in {paths:?}"),
                    gix,
                    shell.has_changes(&paths).unwrap(),
                );
            }
        }
        // Most are gix's to answer.
        assert!(ours * 10 > total * 9, "{ours} of {total}");
    }
}
