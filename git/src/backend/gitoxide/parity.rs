//! gix's answers, checked against `git`'s on one repository.
//!
//! Each test asks the gitoxide backend, without falling back to `git`,
//! and the shell backend the same question, and expects the same answer.

use std::ffi::{OsStr, OsString};
use std::fmt::Debug;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use super::Gitoxide;
use crate::BackendError;
use crate::backend::{Backend, DiffSide, Shell};
use crate::rev_list::Limits;

/// When the first commit is made, in seconds since the Unix epoch.
const START: i64 = 1_700_000_000;

/// Run `git` in `dir` at the time `at`, and return what it prints.
fn git_at(dir: &Path, at: i64, args: &[&str]) -> String {
    let date = format!("{at} +0000");
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn pointer(oid_char: char, size: u32) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {size}\n",
        oid_char.to_string().repeat(64)
    )
}

/// A repository with history to ask about.
///
/// `main` has a first commit, a second that renames and edits files, and
/// a merge of `feature`, which branched off the first. There are a
/// lightweight tag and an annotated tag, and
/// remote-tracking branches for two remotes. The working tree has an
/// unstaged change, a staged file, an untracked file and an ignored file
/// that was added anyway.
struct Fixture {
    dir: TempDir,
    first: String,
    second: String,
    feature: String,
    merge: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = crate::tests::commit_helper::init_repo();
        let root = dir.path();
        let write = |path: &str, content: &[u8]| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        let lines: String = (1..=20).map(|i| format!("line {i}\n")).collect();

        write(".gitattributes", b"*.bin lfstest=yes -text\n");
        write(".gitignore", b"*.log\n");
        write("a.txt", b"one\n");
        write("dir/b.txt", lines.as_bytes());
        write("data.dat", &[0, 1, 2, 0, 255]);
        write("lfs.bin", pointer('a', 10).as_bytes());
        // A pointer with a line of 2 MB, which is still text, as Git
        // takes any file below 512 MB without a NUL.
        let huge = "x".repeat(2 << 20);
        write(
            "huge.bin",
            format!("{}{huge}\n", pointer('f', 70)).as_bytes(),
        );
        write("link.bin", pointer('d', 40).as_bytes());
        // Longer than the diff's context, so Git shows it whole when it
        // becomes a symlink.
        let filler: String = (0..12).map(|n| format!("filler {n}\n")).collect();
        write(
            "long.bin",
            format!("{}{filler}", pointer('e', 60)).as_bytes(),
        );
        git_at(root, START, &["add", "-A"]);
        git_at(root, START, &["commit", "-q", "-m", "first"]);
        let first = git_at(root, START, &["rev-parse", "HEAD"]);
        git_at(root, START, &["tag", "v1"]);

        git_at(root, START, &["checkout", "-q", "-b", "feature"]);
        write("f.txt", b"feature\n");
        write("other.bin", pointer('b', 20).as_bytes());
        git_at(root, START + 50, &["add", "-A"]);
        git_at(root, START + 50, &["commit", "-q", "-m", "feature"]);
        let feature = git_at(root, START, &["rev-parse", "HEAD"]);
        git_at(root, START, &["checkout", "-q", "main"]);

        write("a.txt", b"two\n");
        git_at(root, START, &["mv", "dir/b.txt", "dir/c.txt"]);
        write("dir/c.txt", format!("{lines}line 21\n").as_bytes());
        write("tab\tname.txt", b"tab\n");
        write("\u{fc}n\u{ef}.txt", b"unicode\n");
        write("quote\"name.txt", b"quote\n");
        write("lfs.bin", pointer('c', 30).as_bytes());
        write(
            "huge.bin",
            format!("{}{huge}\n", pointer('g', 80)).as_bytes(),
        );
        // Pointers whose paths Git quotes in its diffs.
        for (i, name) in [
            "tab\tp",
            "quote\"p",
            "\u{fc}p",
            "bell\x07p",
            "back\\p",
            "del\x7fp",
            "\u{fc}\tp",
        ]
        .into_iter()
        .enumerate()
        {
            let oid = char::from_digit(i as u32, 10).unwrap();
            write(&format!("{name}.bin"), pointer(oid, 50).as_bytes());
        }
        // A pointer that becomes a symlink.
        std::fs::remove_file(root.join("link.bin")).unwrap();
        std::os::unix::fs::symlink("a.txt", root.join("link.bin")).unwrap();
        std::fs::remove_file(root.join("long.bin")).unwrap();
        std::os::unix::fs::symlink("a.txt", root.join("long.bin")).unwrap();
        git_at(root, START + 100, &["add", "-A"]);
        git_at(root, START + 100, &["commit", "-q", "-m", "second"]);
        let second = git_at(root, START, &["rev-parse", "HEAD"]);
        git_at(root, START + 110, &["tag", "-a", "v2", "-m", "two"]);

        git_at(
            root,
            START + 200,
            &["merge", "-q", "--no-ff", "-m", "merge", "feature"],
        );
        let merge = git_at(root, START, &["rev-parse", "HEAD"]);

        git_at(root, START, &["remote", "add", "origin", "../nowhere"]);
        for (name, id) in [
            ("refs/remotes/origin/main", &second),
            ("refs/remotes/origin/feature", &feature),
            ("refs/remotes/upstream/old", &first),
        ] {
            git_at(root, START, &["update-ref", name, id]);
        }

        write("a.txt", b"three\n");
        write("staged.txt", b"staged\n");
        git_at(root, START, &["add", "staged.txt"]);
        write("untracked.txt", b"untracked\n");
        write("x.log", b"log\n");
        git_at(root, START, &["add", "-f", "x.log"]);

        Self {
            dir,
            first,
            second,
            feature,
            merge,
        }
    }

    /// Tag the tree of `HEAD`, a ref that doesn't point at a commit.
    fn tag_tree(&self) {
        git_at(self.dir.path(), START, &["tag", "tree", "HEAD^{tree}"]);
    }

    /// The backends, opened at `path` under the root.
    fn backends(&self, path: &str) -> Backends {
        let dir = self.dir.path().join(path);
        let (mut gix, _) = Gitoxide::open(&dir).unwrap();
        gix.falls_back = false;
        let (lenient, _) = Gitoxide::open(&dir).unwrap();
        Backends {
            gix,
            lenient,
            git: Shell::open(&dir).0,
        }
    }
}

/// The backends a test compares.
struct Backends {
    /// gitoxide, which refuses what gix can't do.
    gix: Gitoxide,
    /// gitoxide, which runs `git` for what gix can't do.
    lenient: Gitoxide,
    git: Shell,
}

/// Assert that gix answers `ask` itself, as `git` does.
fn same<T: PartialEq + Debug>(
    b: &Backends,
    what: &str,
    ask: impl Fn(&dyn Backend) -> Result<T, BackendError>,
) {
    match (ask(&b.gix), ask(&b.git)) {
        (Ok(gix), Ok(git)) => assert_eq!(gix, git, "{what}"),
        (gix, git) => panic!("{what}: gitoxide gave {gix:?}, git {git:?}"),
    }
}

/// Assert that gix leaves `ask` to `git`: it fails on its own, and
/// answers as `git` does when it falls back.
fn to_git<T: PartialEq + Debug>(
    b: &Backends,
    what: &str,
    ask: impl Fn(&dyn Backend) -> Result<T, BackendError>,
) {
    assert!(ask(&b.gix).is_err(), "{what}: gix answered");
    match (ask(&b.lenient), ask(&b.git)) {
        (Ok(lenient), Ok(git)) => assert_eq!(lenient, git, "{what}"),
        (lenient, git) => panic!("{what}: gitoxide gave {lenient:?}, git {git:?}"),
    }
}

/// [`same`] where gix answers, and [`to_git`] where it doesn't.
fn check<T: PartialEq + Debug>(
    b: &Backends,
    gix_answers: bool,
    what: &str,
    ask: impl Fn(&dyn Backend) -> Result<T, BackendError>,
) {
    if gix_answers {
        same(b, what, ask);
    } else {
        to_git(b, what, ask);
    }
}

fn os(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

#[test]
fn refs_as_git_has_them() {
    let f = Fixture::new();
    f.tag_tree();
    let b = f.backends("");
    same(&b, "current branch", |b| b.current_branch());
    same(&b, "remotes", |b| b.remotes());
    same(&b, "all refs", |b| b.refs(&[]));
    for prefixes in [&["refs/heads/"][..], &["refs/tags/", "refs/remotes/"]] {
        same(&b, &format!("refs in {prefixes:?}"), |b| b.refs(prefixes));
    }
    same(&b, "refs by date", |b| b.refs_by_date());
    same(&b, "worktrees", |b| b.worktrees());
    same(&b, "reflog of main", |b| b.reflog("refs/heads/main"));
    to_git(&b, "reflog of HEAD", |b| b.reflog("HEAD"));
    for name in ["refs/heads/main", "refs/tags/v2", "refs/heads/nothing"] {
        let name = OsStr::new(name);
        same(&b, &format!("{name:?} exists"), |b| b.ref_exists(name));
    }
    to_git(&b, "main exists", |b| b.ref_exists(OsStr::new("main")));
    for rev in [
        "HEAD",
        "main",
        "v1",
        "v2",
        "tree",
        "origin/main",
        "upstream/old",
        "feature",
        "HEAD~1",
        "nothing",
    ] {
        same(&b, &format!("full name of {rev}"), |b| {
            b.full_ref_name(OsStr::new(rev))
        });
        let gix_answers = rev != "nothing";
        for short in [false, true] {
            check(
                &b,
                gix_answers,
                &format!("name of {rev}, short {short}"),
                |b| b.ref_name(rev, short),
            );
        }
    }
    for commit in [&f.first, &f.second, &f.feature, &f.merge] {
        same(&b, &format!("remote branches containing {commit}"), |b| {
            b.remote_branches_containing(commit)
        });
    }
}

#[test]
fn revisions_resolve_as_git_resolves_them() {
    let f = Fixture::new();
    f.tag_tree();
    let b = f.backends("");
    for rev in [
        "HEAD",
        "HEAD~1",
        "HEAD^2",
        "main",
        "v1",
        "v2",
        "v2^{}",
        "tree",
        "feature",
        "origin/main",
        "HEAD:a.txt",
        "HEAD:dir",
        &f.first[..10],
    ] {
        same(&b, &format!("resolve {rev}"), |b| {
            b.resolve(OsStr::new(rev))
        });
        same(&b, &format!("committer time of {rev}"), |b| {
            b.committer_time(rev)
        });
    }
    // gix can't tell a name that means nothing from one it can't read.
    to_git(&b, "resolve nothing", |b| b.resolve(OsStr::new("nothing")));
    to_git(&b, "committer time of nothing", |b| {
        b.committer_time("nothing")
    });
}

#[test]
fn objects_read_as_git_reads_them() {
    let f = Fixture::new();
    let b = f.backends("");
    same(&b, "empty tree", |b| b.empty_tree());
    same(&b, "sha256", |b| b.uses_sha256());
    let blob = b.git.resolve(OsStr::new("HEAD:a.txt")).unwrap().unwrap();
    let tag = b.git.resolve(OsStr::new("v2")).unwrap().unwrap();
    let missing = "0".repeat(40);
    for id in [&blob, &tag, &f.merge, &missing] {
        same(&b, &format!("{id} exists"), |b| b.object_exists(id));
    }
    for (kind, id) in [("blob", &blob), ("tag", &tag), ("commit", &f.merge)] {
        same(&b, &format!("read {kind} {id}"), |b| {
            let mut content = Vec::new();
            b.read_object(kind, id, &mut |r| r.read_to_end(&mut content).map(drop))?;
            Ok(content)
        });
    }
    for name in [
        &blob[..],
        &tag,
        &f.merge,
        "HEAD:dir",
        "HEAD:nothing",
        &missing,
    ] {
        let gix_answers = name != "HEAD:nothing";
        check(&b, gix_answers, &format!("header of {name}"), |b| {
            Ok(format!("{:?}", b.header_reader()?.header(name)?))
        });
        for limit in [None, Some(4)] {
            check(
                &b,
                gix_answers,
                &format!("read {name} below {limit:?}"),
                |b| b.object_reader()?.read(name, limit),
            );
        }
        check(
            &b,
            gix_answers,
            &format!("read {name} with a callback"),
            |b| {
                let mut seen = Vec::new();
                let found = b.object_reader()?.read_with(name, &mut |kind, r| {
                    seen.push(kind.to_owned());
                    let mut content = Vec::new();
                    r.read_to_end(&mut content).unwrap();
                    seen.push(String::from_utf8_lossy(&content).into_owned());
                })?;
                Ok((found, seen))
            },
        );
    }
    for path in ["a.txt", "dir", "dir/c.txt", "lfs.bin", "nothing"] {
        for treeish in ["HEAD", "v1"] {
            same(&b, &format!("{path} in {treeish}"), |b| {
                b.tree_entry(OsStr::new(treeish), path)
            });
        }
    }
    for treeish in ["HEAD", "v1", "feature"] {
        same(&b, &format!("blobs of {treeish}"), |b| {
            b.tree_blobs(treeish)
        });
    }
    // Each writes the same object, which the other can then read.
    for (kind, content) in [("blob", &b"new\n"[..]), ("blob", b"")] {
        same(&b, &format!("write {kind} {content:?}"), |b| {
            b.write_object(kind, content)
        });
    }
}

#[test]
fn history_walks_as_git_walks_it() {
    let f = Fixture::new();
    let b = f.backends("");
    let range = format!("{}..HEAD", f.first);
    for (include, exclude) in [
        (&["HEAD"][..], &[][..]),
        (&["HEAD"], &["feature"]),
        (&[&range[..]], &[]),
        (&["feature", "v2"], &[&f.first[..]]),
    ] {
        same(&b, &format!("commits {include:?} not {exclude:?}"), |b| {
            b.commits(&os(include), &os(exclude))
        });
        for limits in [
            Limits::default(),
            Limits::all(),
            Limits::no_walk(),
            Limits::not_remote("origin"),
        ] {
            let what = format!("{include:?} not {exclude:?} within {limits:?}");
            // gix walks only the commits given when nothing is excluded.
            let excludes = !exclude.is_empty() || include.iter().any(|i| i.contains(".."));
            let gix_answers = !(limits.no_walk && excludes);
            check(&b, gix_answers, &format!("objects of {what}"), |b| {
                let mut entries = b.rev_list_objects(include, exclude, &limits)?;
                entries.sort_by(|a, b| a.oid.cmp(&b.oid));
                Ok(entries)
            });
            check(&b, gix_answers, &format!("changed paths of {what}"), |b| {
                b.changed_paths(include, exclude, &limits)
            });
        }
    }
    for (from, to) in [
        (&f.first, Some(&f.second)),
        (&f.second, None),
        (&f.first, None),
        (&f.merge, None),
        (&f.first, Some(&f.feature)),
    ] {
        same(&b, &format!("changed files from {from} to {to:?}"), |b| {
            b.changed_files(from, to.map(String::as_str))
        });
    }
    log_pointers_as_git(&b);
    // Without `core.quotePath`, Git quotes fewer paths.
    git_at(f.dir.path(), START, &["config", "core.quotePath", "false"]);
    log_pointers_as_git(&f.backends(""));
}

/// Assert that gix finds the pointers in the history as `git log` does.
fn log_pointers_as_git(b: &Backends) {
    let revs = ["main".to_owned(), "feature".to_owned()];
    for since in [None, Some(START + 75)] {
        for first_parent in [false, true] {
            for side in [DiffSide::Added, DiffSide::Removed] {
                let what = format!("pointers since {since:?}, first {first_parent}, {side:?}");
                same(b, &what, |b| {
                    let found = b.log_pointers(&revs, since, first_parent, side)?;
                    Ok(format!("{:?}", found.entries))
                });
            }
        }
    }
}

/// Git compares a submodule's line with the file it replaces, which gix
/// leaves to it.
#[test]
fn a_pointer_replaced_by_a_submodule_goes_to_git() {
    let f = Fixture::new();
    let root = f.dir.path();
    git_at(root, START, &["rm", "-q", "--cached", "lfs.bin"]);
    let gitlink = format!("160000,{},lfs.bin", f.first);
    git_at(
        root,
        START,
        &["update-index", "--add", "--cacheinfo", &gitlink],
    );
    git_at(root, START + 300, &["commit", "-q", "-m", "submodule"]);
    let b = f.backends("");
    let revs = ["main".to_owned()];
    for side in [DiffSide::Added, DiffSide::Removed] {
        to_git(&b, &format!("pointers, {side:?}"), |b| {
            let found = b.log_pointers(&revs, None, false, side)?;
            Ok(format!("{:?}", found.entries))
        });
    }
}

/// gix leaves a diff of the working tree to `git` where the index has a
/// submodule or a file outside a sparse checkout, but not a diff of the
/// index itself.
#[test]
fn a_diff_of_submodules_and_sparse_files_goes_to_git() {
    let f = Fixture::new();
    let root = f.dir.path();
    let gitlink = format!("160000,{},sub", f.first);
    git_at(
        root,
        START,
        &["update-index", "--add", "--cacheinfo", &gitlink],
    );
    check_diffs(&f);
    git_at(root, START, &["update-index", "--force-remove", "sub"]);
    git_at(
        root,
        START,
        &["update-index", "--skip-worktree", "dir/c.txt"],
    );
    check_diffs(&f);
}

/// The diffs of the fixture's index, which gix answers, and of its
/// working tree, which it leaves to `git`.
fn check_diffs(f: &Fixture) {
    let b = f.backends("");
    same(&b, "diff of the index", |b| {
        b.diff_index(&f.first, true, true, false)
    });
    to_git(&b, "diff of the working tree", |b| {
        b.diff_index(&f.first, false, true, false)
    });
}

/// With more files than `diff.renameLimit` allows, the index's renames
/// aren't found.
#[test]
fn renames_in_the_index_keep_to_the_limit() {
    let f = Fixture::new();
    let root = f.dir.path();
    for name in ["r1", "r2"] {
        let lines: String = (1..=20).map(|i| format!("{name} line {i}\n")).collect();
        std::fs::write(root.join(format!("{name}.txt")), lines).unwrap();
    }
    git_at(root, START, &["add", "r1.txt", "r2.txt"]);
    git_at(root, START + 300, &["commit", "-q", "-m", "more"]);
    // Moved and edited, so they aren't exact renames, which Git finds
    // past the limit.
    for name in ["r1", "r2"] {
        let (from, to) = (format!("{name}.txt"), format!("moved-{name}.txt"));
        git_at(root, START, &["mv", &from, &to]);
        let content = std::fs::read_to_string(root.join(&to)).unwrap();
        std::fs::write(root.join(&to), format!("{content}edit\n")).unwrap();
        git_at(root, START, &["add", &to]);
    }
    for limit in ["1", "1000"] {
        git_at(root, START, &["config", "diff.renameLimit", limit]);
        let b = f.backends("");
        same(&b, &format!("renames within {limit}"), |b| {
            b.diff_index("HEAD", true, true, false)
        });
    }
}

/// gix leaves a walk of every ref to `git` where a ref points at a tree.
#[test]
fn a_walk_of_a_ref_to_a_tree_goes_to_git() {
    let f = Fixture::new();
    f.tag_tree();
    let b = f.backends("");
    to_git(&b, "objects of all refs", |b| {
        let mut entries = b.rev_list_objects(&["HEAD"], &[], &Limits::all())?;
        entries.sort_by(|a, b| a.oid.cmp(&b.oid));
        Ok(entries)
    });
    to_git(&b, "changed paths of all refs", |b| {
        b.changed_paths(&["HEAD"], &[], &Limits::all())
    });
}

#[test]
fn the_index_reads_as_git_reads_it() {
    let f = Fixture::new();
    let b = f.backends("");
    same(&b, "entries with lfstest", |b| {
        b.index_entries_with_attr("lfstest", "yes")
    });
    for pathspec in [None, Some("dir"), Some("*.txt"), Some("nothing")] {
        same(&b, &format!("files in {pathspec:?}"), |b| {
            b.ls_files(pathspec.map(OsStr::new))
        });
    }
    same(&b, "files excluded by *.log", |b| {
        b.ls_files_excluded(OsStr::new("*.log"))
    });
    for cached in [false, true] {
        for renames in [false, true] {
            same(
                &b,
                &format!("diff, cached {cached}, renames {renames}"),
                |b| b.diff_index(&f.first, cached, renames, false),
            );
        }
    }
    same(&b, "tracked changes", |b| b.has_tracked_changes());
    for path in [
        "a.txt",
        "dir/c.txt",
        "untracked.txt",
        "staged.txt",
        "nothing",
    ] {
        same(&b, &format!("changes to {path}"), |b| {
            b.has_changes(&[Path::new(path)])
        });
        same(&b, &format!("staged changes to {path}"), |b| {
            b.has_staged_changes(&os(&[path]))
        });
    }

    let sub = f.backends("dir");
    for pathspec in [None, Some("c.txt")] {
        same(&sub, &format!("files in dir, in {pathspec:?}"), |b| {
            b.ls_files(pathspec.map(OsStr::new))
        });
    }
    to_git(&sub, "files in ../a.txt", |b| {
        b.ls_files(Some(OsStr::new("../a.txt")))
    });
    same(&sub, "staged changes in dir", |b| {
        b.has_staged_changes(&os(&["c.txt"]))
    });
}

/// What gix can't do goes to `git` when the backend falls back, and is
/// refused when it doesn't.
#[test]
fn what_gix_cannot_do_goes_to_git() {
    let f = Fixture::new();
    let root = f.dir.path();
    let remote = TempDir::new().unwrap();
    git_at(remote.path(), START, &["init", "-q", "--bare"]);
    git_at(
        root,
        START,
        &["push", "-q", remote.path().to_str().unwrap(), "v1"],
    );
    git_at(
        root,
        START,
        &["remote", "add", "local", remote.path().to_str().unwrap()],
    );
    let Backends {
        gix,
        lenient: gitoxide,
        git: shell,
    } = f.backends("");

    let remotes = ["local".to_owned()];
    assert!(gitoxide.remote_exists("local"));
    assert_eq!(
        gitoxide.remote_tags("local").unwrap(),
        shell.remote_tags("local").unwrap()
    );
    assert!(
        gitoxide
            .remote_tags("local")
            .unwrap()
            .contains("refs/tags/v1")
    );
    gitoxide.fetch(&remotes).unwrap();
    assert_eq!(gitoxide.git_version(), shell.git_version());
    assert!(gitoxide.git_version().unwrap().starts_with("git version "));
    assert_eq!(
        gitoxide.system_attributes_var(),
        shell.system_attributes_var()
    );
    assert_eq!(
        gitoxide.git_dir_at(remote.path()).unwrap(),
        shell.git_dir_at(remote.path()).unwrap()
    );
    let clones = TempDir::new().unwrap();
    let clone = clones.path().join("clone");
    let clone_args = [
        "-q".to_owned(),
        remote.path().display().to_string(),
        clone.display().to_string(),
    ];
    assert!(
        gitoxide
            .clone_repository(&[], &clone_args)
            .unwrap()
            .success()
    );
    assert!(clone.join(".git").is_dir());
    assert!(gitoxide.submodule_foreach("true").unwrap().success());

    std::fs::write(root.join("added.txt"), b"added\n").unwrap();
    gitoxide.add(&os(&["added.txt"])).unwrap();
    assert!(gitoxide.has_staged_changes(&os(&["added.txt"])).unwrap());
    gitoxide
        .commit_only(OsStr::new("only"), &os(&["added.txt"]))
        .unwrap();
    assert!(!gitoxide.has_staged_changes(&os(&["added.txt"])).unwrap());
    assert!(gitoxide.has_staged_changes(&os(&["staged.txt"])).unwrap());
    std::fs::remove_file(root.join("added.txt")).unwrap();
    gitoxide.checkout_head().unwrap();
    assert!(root.join("added.txt").is_file());

    let gitoxide = gix;
    assert!(!gitoxide.remote_exists("nothing"));
    assert!(gitoxide.remote_tags("local").is_err());
    assert!(gitoxide.fetch(&remotes).is_err());
    assert_eq!(gitoxide.git_version(), None);
    assert_eq!(gitoxide.system_attributes_var(), None);
    assert!(gitoxide.git_dir_at(remote.path()).is_err());
    assert!(gitoxide.clone_repository(&[], &clone_args).is_err());
    assert!(gitoxide.submodule_foreach("true").is_err());
    assert!(gitoxide.add(&os(&["a.txt"])).is_err());
    assert!(gitoxide.commit_only(OsStr::new("x"), &[]).is_err());
    assert!(gitoxide.checkout_head().is_err());
    assert!(gitoxide.fast_export(&os(&["HEAD"]), &[]).is_err());
    assert!(gitoxide.fast_import(None).is_err());
}

/// gix answers in a subdirectory as `git` does there, and refuses the
/// tree paths `git ls-tree` would take from it.
#[test]
fn a_subdirectory_reads_as_git_reads_it() {
    let f = Fixture::new();
    let b = f.backends("dir");
    same(&b, "files excluded in dir", |b| {
        b.ls_files_excluded(OsStr::new("*.txt"))
    });
    assert!(b.gix.tree_entry(OsStr::new("HEAD"), "c.txt").is_err());
}
