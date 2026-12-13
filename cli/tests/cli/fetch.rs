//! `t-fetch.sh`.

use serde_json::{Value, json};

use crate::harness::{Commit, Repo, Run, Test, oid};

const NAME: &str = "t-fetch";

/// The shell suite's "init for fetch tests": the remote `t-fetch` with
/// `a.dat` and `empty.dat` on main and `b.dat` on newbranch, the
/// repository `repo` that pushed them, a clone in `clone`, and a shared
/// clone of that in `shared`.
fn setup(t: &Test) {
    let a = oid("a");
    let b = oid("b");
    t.remote(NAME);
    let repo = t.clone(NAME, "repo");
    repo.lfs(["track", "*.dat"]).ok().has(r#"Tracking "*.dat""#);
    repo.write("a.dat", "a");
    repo.git(["add", "a.dat", ".gitattributes"]).ok();
    repo.git(["commit", "-m", "add a.dat"])
        .ok()
        .has("main (root-commit)")
        .has("2 files changed")
        .has("create mode 100644 a.dat")
        .has("create mode 100644 .gitattributes");
    assert_eq!(repo.read("a.dat"), "a");
    repo.assert_local_object(&a, 1);
    assert!(t.server().object(NAME, &a).is_none());

    repo.git(["push", "origin", "main"])
        .ok()
        .has("Uploading LFS objects: 100% (1/1), 1 B")
        .has("main -> main");
    assert!(t.server().object(NAME, &a).is_some());

    repo.write("empty.dat", "");
    repo.git(["add", "empty.dat"]).ok();
    repo.git(["commit", "-m", "empty"]).ok();

    repo.git(["checkout", "-b", "newbranch"]).ok();
    repo.write("b.dat", "b");
    repo.git(["add", "b.dat"]).ok();
    repo.git(["commit", "-m", "add b.dat"]).ok();
    repo.assert_local_object(&b, 1);
    repo.git(["push", "origin", "newbranch"]).ok();
    assert!(t.server().object(NAME, &b).is_some());

    t.clone(NAME, "clone");
    t.command(t.dir(), "git")
        .args(["clone", "--shared", "clone", "shared"])
        .run()
        .ok();
}

/// The clone from [`setup`], with its LFS objects removed.
fn clone(t: &Test) -> Repo<'_> {
    setup(t);
    let clone = t.repo("clone");
    clone.remove_local_objects();
    clone
}

/// [`clone`], with a local newbranch, as the shell tests have after "fetch
/// with remote and branches".
fn clone_with_newbranch(t: &Test) -> Repo<'_> {
    let clone = clone(t);
    clone.git(["checkout", "newbranch"]).ok();
    clone.git(["checkout", "main"]).ok();
    clone.remove_local_objects();
    clone
}

#[track_caller]
fn assert_fsck_ok(repo: &Repo) {
    repo.lfs(["fsck"]).ok().has("Git LFS fsck OK");
}

/// The `--json` output for the object `contents`, in `file`.
fn transfer(t: &Test, repo: &Repo, file: &str, contents: &str) -> Value {
    let oid = oid(contents);
    json!({
        "name": file,
        "oid": oid,
        "size": contents.len(),
        "actions": {
            "download": {
                "href": format!("{}/storage/{oid}?r={NAME}", t.server().url()),
                "expires_at": "0001-01-01T00:00:00Z",
            },
        },
        "path": repo.local_object_path(&oid),
    })
}

/// The transfers in `--json` output, sorted by name.
fn transfers(output: &str) -> Vec<Value> {
    let value: Value = serde_json::from_str(output).unwrap();
    let mut transfers = value["transfers"].as_array().unwrap().clone();
    transfers.sort_by_key(|t| t["name"].as_str().unwrap().to_owned());
    transfers
}

#[test]
fn init_for_fetch_tests() {
    let t = Test::new();
    setup(&t);
}

#[test]
fn fetch() {
    let t = Test::new();
    let clone = clone(&t);
    let a = oid("a");

    clone
        .lfs(["fetch", "--dry-run"])
        .ok()
        .has(&format!("fetch {a} => a.dat"));
    clone.refute_local_object(&a);

    clone.lfs(["fetch"]).ok();
    clone.assert_local_object(&a, 1);
    assert_fsck_ok(&clone);

    clone.lfs(["fetch", "--dry-run"]).ok().lacks("=> a.dat");

    // With everything local, there is nothing to download or to show.
    let run = clone.lfs(["fetch"]).ok().lacks("Downloading LFS objects");
    assert_eq!(run.stdout(), "", "{run}");
}

#[test]
fn fetch_json() {
    let t = Test::new();
    let clone = clone(&t);

    let dry_run = clone.lfs(["fetch", "--dry-run", "--json"]).ok();
    let fetch = clone.lfs(["fetch", "--json"]).ok();
    clone.assert_local_object(&oid("a"), 1);
    let expected = [transfer(&t, &clone, "a.dat", "a")];
    assert_eq!(transfers(&dry_run.stdout()), expected);
    assert_eq!(transfers(&fetch.stdout()), expected);

    let fetch = clone.lfs(["fetch", "--json"]).ok();
    assert_eq!(
        serde_json::from_str::<Value>(&fetch.stdout()).unwrap(),
        json!({ "transfers": [] })
    );
}

/// `fetch --json`, with and without `--dry-run`, against an LFS server
/// nothing listens on fails with the batch error and why, and prints no
/// JSON.
#[test]
fn fetch_json_from_a_server_that_is_down_says_why() {
    let t = Test::new();
    let clone = clone(&t);
    let refused = crate::harness::RefusedPort::new();
    let port = refused.port();
    clone
        .git(["config", "lfs.url", &format!("http://127.0.0.1:{port}/")])
        .ok();

    for args in [&["fetch", "--json"][..], &["fetch", "--json", "--dry-run"]] {
        let run = clone.lfs(args);
        assert_eq!(run.code(), Some(2), "{args:?}\n{run}");
        assert_eq!(run.stdout(), "", "{args:?}\n{run}");
        let stderr = run.stderr();
        let lines: Vec<&str> = stderr.lines().collect();
        let headline = lines
            .iter()
            .position(|l| {
                l.contains("batch response: ") && l.contains(&format!("127.0.0.1:{port}"))
            })
            .unwrap_or_else(|| panic!("no headline for {args:?}\n{run}"));
        assert!(
            lines[headline + 1..]
                .iter()
                .any(|l| l.starts_with("  -> Connection refused")),
            "{args:?}\n{run}"
        );
    }
    clone.refute_local_object(&oid("a"));
}

#[test]
fn fetch_refetch() {
    let t = Test::new();
    let clone = clone(&t);
    let a = oid("a");

    clone.lfs(["fetch"]).ok();
    clone.assert_local_object(&a, 1);

    clone.corrupt_local_object(&a);
    clone.lfs(["fetch", "--refetch"]).ok();
    clone.assert_local_object(&a, 1);
    assert_fsck_ok(&clone);
}

#[test]
fn fetch_shared_repository() {
    let t = Test::new();
    setup(&t);
    let shared = t.repo("shared");
    shared.remove_local_objects();

    shared.lfs(["fetch"]).lacks("Could not scan");
    shared.assert_local_object(&oid("a"), 1);
    assert_fsck_ok(&shared);
}

#[test]
fn fetch_with_remote() {
    let t = Test::new();
    let clone = clone(&t);

    clone.lfs(["fetch", "origin"]).ok();
    clone.assert_local_object(&oid("a"), 1);
    clone.refute_local_object(&oid("b"));
    assert_fsck_ok(&clone);
}

#[test]
fn fetch_with_remote_and_branches() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    let (a, b) = (oid("a"), oid("b"));
    let dry_run = || {
        clone
            .lfs(["fetch", "origin", "main", "newbranch", "--dry-run"])
            .ok()
    };
    let stdin_fetch = |extra: &[&str]| {
        clone
            .lfs_command()
            .args(["fetch", "origin", "--stdin"])
            .args(extra)
            .stdin("main\nnewbranch\n")
            .run()
            .ok()
    };

    dry_run()
        .has(&format!("fetch {a} => a.dat"))
        .has(&format!("fetch {b} => b.dat"));
    clone.refute_local_object(&a);
    clone.refute_local_object(&b);

    clone.lfs(["fetch", "origin", "main", "newbranch"]).ok();
    clone.assert_local_object(&a, 1);
    clone.assert_local_object(&b, 1);
    assert_fsck_ok(&clone);
    dry_run().lacks("=> a.dat").lacks("=> b.dat");

    clone.remove_local_objects();

    stdin_fetch(&["--dry-run"])
        .has(&format!("fetch {a} => a.dat"))
        .has(&format!("fetch {b} => b.dat"));
    clone.refute_local_object(&a);
    clone.refute_local_object(&b);

    stdin_fetch(&[]).lacks("Further command line arguments");
    clone.assert_local_object(&a, 1);
    clone.assert_local_object(&b, 1);
    assert_fsck_ok(&clone);
    dry_run().lacks("=> a.dat").lacks("=> b.dat");

    // Beyond the shell test: an argument after the remote stops the
    // fetch, with exit code 2.
    clone.remove_local_objects();
    let run = clone
        .lfs_command()
        .args(["fetch", "origin", "--stdin", "main"])
        .stdin("main\n")
        .run()
        .fails()
        .has("Further command line arguments are ignored with --stdin");
    assert_eq!(run.code(), Some(2), "{run}");
    clone.refute_local_object(&a);
}

#[test]
fn fetch_json_with_remote_and_branches() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);

    let dry_run = clone
        .lfs([
            "fetch",
            "origin",
            "main",
            "newbranch",
            "--json",
            "--dry-run",
        ])
        .ok();
    clone.refute_local_object(&oid("a"));
    clone.refute_local_object(&oid("b"));

    let fetch = clone
        .lfs(["fetch", "origin", "main", "newbranch", "--json"])
        .ok();
    clone.assert_local_object(&oid("a"), 1);
    clone.assert_local_object(&oid("b"), 1);

    // In either order.
    let expected = [
        transfer(&t, &clone, "a.dat", "a"),
        transfer(&t, &clone, "b.dat", "b"),
    ];
    assert_eq!(transfers(&dry_run.stdout()), expected);
    assert_eq!(transfers(&fetch.stdout()), expected);
}

#[test]
fn fetch_refetch_with_remote_and_branches() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    let (a, b) = (oid("a"), oid("b"));

    clone.lfs(["fetch", "origin", "main", "newbranch"]).ok();
    clone.assert_local_object(&a, 1);
    clone.assert_local_object(&b, 1);

    clone.corrupt_local_object(&a);
    clone.corrupt_local_object(&b);

    let run = clone
        .lfs([
            "fetch",
            "--refetch",
            "--json",
            "origin",
            "main",
            "newbranch",
        ])
        .ok();
    clone.assert_local_object(&a, 1);
    clone.assert_local_object(&b, 1);

    // a.dat is fetched only once.
    assert_eq!(run.count(r#""name": "a.dat""#), 1, "{run}");
    assert_fsck_ok(&clone);
}

#[test]
fn fetch_with_main_commit_sha1() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);

    let main = clone.git(["rev-parse", "main"]).ok().stdout();
    clone.lfs(["fetch", "origin", main.trim()]).ok();
    clone.assert_local_object(&oid("a"), 1);
    clone.refute_local_object(&oid("b"));
    assert_fsck_ok(&clone);
}

#[test]
fn fetch_with_newbranch_commit_sha1() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);

    let newbranch = clone.git(["rev-parse", "newbranch"]).ok().stdout();
    clone.lfs(["fetch", "origin", newbranch.trim()]).ok();
    clone.assert_local_object(&oid("a"), 1);
    clone.assert_local_object(&oid("b"), 1);
    assert_fsck_ok(&clone);
}

/// Fetch main and newbranch with `args` and the config `config`, and
/// check which of a.dat and b.dat were fetched.
#[track_caller]
fn filtered_fetch<'a>(
    t: &'a Test,
    config: &[(&str, &str)],
    args: &[&str],
    a: bool,
    b: bool,
) -> Repo<'a> {
    let clone = clone_with_newbranch(t);
    for (key, value) in config {
        clone.git(["config", key, value]).ok();
    }
    let mut fetch = vec!["fetch"];
    fetch.extend(args);
    fetch.extend(["origin", "main", "newbranch"]);
    clone.lfs(fetch).ok();
    for (contents, fetched) in [("a", a), ("b", b)] {
        if fetched {
            clone.assert_local_object(&oid(contents), 1);
        } else {
            clone.refute_local_object(&oid(contents));
        }
    }
    clone
}

#[test]
fn fetch_with_include_filters_in_gitconfig() {
    let t = Test::new();
    let clone = filtered_fetch(&t, &[("lfs.fetchinclude", "a*")], &[], true, false);
    assert_fsck_ok(&clone);
}

#[test]
fn fetch_with_exclude_filters_in_gitconfig() {
    let t = Test::new();
    let clone = filtered_fetch(&t, &[("lfs.fetchexclude", "a*")], &[], false, true);
    assert_fsck_ok(&clone);
}

#[test]
fn fetch_with_include_exclude_filters_in_gitconfig() {
    let t = Test::new();
    let config = [("lfs.fetchinclude", "a*,b*"), ("lfs.fetchexclude", "c*,d*")];
    let clone = filtered_fetch(&t, &config, &[], true, true);

    clone.remove_local_objects();
    clone.git(["config", "lfs.fetchinclude", "c*,d*"]).ok();
    clone.git(["config", "lfs.fetchexclude", "a*,b*"]).ok();
    clone.lfs(["fetch", "origin", "main", "newbranch"]).ok();
    clone.refute_local_object(&oid("a"));
    clone.refute_local_object(&oid("b"));
}

#[test]
fn fetch_with_include_filter_in_cli() {
    let t = Test::new();
    filtered_fetch(&t, &[], &["--include=a*"], true, false);
}

#[test]
fn fetch_with_exclude_filter_in_cli() {
    let t = Test::new();
    filtered_fetch(&t, &[], &["--exclude=a*"], false, true);
}

#[test]
fn fetch_with_include_exclude_filters_in_cli() {
    let t = Test::new();
    let clone = filtered_fetch(&t, &[], &["-I", "a*,b*", "-X", "c*,d*"], true, true);

    clone.remove_local_objects();
    clone
        .lfs([
            "fetch",
            "--include=c*,d*",
            "--exclude=a*,b*",
            "origin",
            "main",
            "newbranch",
        ])
        .ok();
    clone.refute_local_object(&oid("a"));
    clone.refute_local_object(&oid("b"));
}

#[test]
fn fetch_with_include_filter_overriding_exclude_filter() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    clone.git(["config", "lfs.fetchexclude", "b*"]).ok();
    clone
        .lfs([
            "fetch",
            "-I",
            "b.dat",
            "-X",
            "",
            "origin",
            "main",
            "newbranch",
        ])
        .ok();
    clone.assert_local_object(&oid("b"), 1);
}

#[test]
fn fetch_with_missing_object() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    t.server().delete_object(NAME, &oid("b"));

    // It fails, but fetches the other objects.
    let run = clone.lfs(["fetch", "origin", "main", "newbranch"]);
    assert_eq!(run.code(), Some(2), "{run}");
    let last = run.stderr().lines().last().unwrap_or_default().to_owned();
    assert!(
        last.starts_with("error: failed to fetch some objects from '"),
        "{run}"
    );
    clone.assert_local_object(&oid("a"), 1);
    clone.refute_local_object(&oid("b"));
}

/// `--all` can't be combined with `--recent` or with path filters, and a bad
/// argument exits 2.
#[test]
fn fetch_refuses_bad_arguments() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    clone.remove_local_objects();
    let all = "Cannot combine --all with --include or --exclude";
    for (args, message) in [
        (
            &["fetch", "--all", "--recent"][..],
            "Cannot combine --all with --recent",
        ),
        (&["fetch", "--all", "-I", "*.dat"], all),
        (&["fetch", "--all", "-X", "*.dat"], all),
        (
            &["fetch", "--json", "--prune"],
            "Cannot combine --json with --prune",
        ),
        (&["fetch", "origin", "nope"], "Invalid ref argument: "),
    ] {
        let run = clone.lfs(args.iter().copied());
        assert_eq!(run.code(), Some(2), "{args:?}\n{run}");
        assert_eq!(run.stdout(), "", "{args:?}\n{run}");
        let stderr = run.stderr();
        let first = stderr.lines().next().unwrap_or_default();
        assert!(first.starts_with(message), "{args:?}\n{run}");
        clone.refute_local_object(&oid("a"));
    }
}

/// The lines of a run's stderr that start with `Fetching` or `Ignoring`.
fn announcements(run: &Run) -> Vec<String> {
    run.stderr()
        .lines()
        .filter(|l| l.starts_with("Fetching") || l.starts_with("Ignoring"))
        .map(str::to_owned)
        .collect()
}

/// `fetch` names each ref on stderr with its full name, and `pull` doesn't.
#[test]
fn fetch_announces_references() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    let head = clone.rev_parse("HEAD");
    let main = "Fetching reference refs/heads/main";

    assert_eq!(announcements(&clone.lfs(["fetch"]).ok()), [main]);
    let run = clone.lfs(["fetch", "origin", "HEAD", "newbranch", &head]);
    assert_eq!(
        announcements(&run.ok()),
        [
            main,
            "Fetching reference refs/heads/newbranch",
            &format!("Fetching reference {head}"),
        ]
    );
    let run = clone.lfs(["fetch", "origin", "origin/newbranch"]).ok();
    assert_eq!(
        announcements(&run),
        ["Fetching reference refs/remotes/origin/newbranch"]
    );
    assert_eq!(
        announcements(&clone.lfs(["fetch", "--all"]).ok()),
        ["Fetching all references..."]
    );
    assert_eq!(announcements(&clone.lfs(["pull"]).ok()), [""; 0]);

    clone.git(["checkout", "--detach"]).ok();
    assert_eq!(
        announcements(&clone.lfs(["fetch"]).ok()),
        ["Fetching reference HEAD"]
    );
}

/// `--all` fetches every object, whatever `lfs.fetchinclude` and
/// `lfs.fetchexclude` say, and says so.
#[test]
fn fetch_all_ignores_configured_paths() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    clone.git(["config", "lfs.fetchexclude", "*.dat"]).ok();

    clone.lfs(["fetch", "origin", "main", "newbranch"]).ok();
    clone.refute_local_object(&oid("a"));
    clone.refute_local_object(&oid("b"));

    let run = clone.lfs(["fetch", "--all"]).ok();
    assert_eq!(
        announcements(&run),
        [
            "Ignoring global include / exclude paths to fulfil --all",
            "Fetching all references...",
        ]
    );
    clone.assert_local_object(&oid("a"), 1);
    clone.assert_local_object(&oid("b"), 1);
}

#[test]
fn fetch_does_not_crash_on_empty_key_files() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    clone
        .git(["config", "--local", "http.sslKey", "/dev/null"])
        .ok();
    clone
        .git(["config", "--local", "http.sslCert", "/dev/null"])
        .ok();
    clone
        .lfs(["fetch", "origin", "main"])
        .has("Error decoding PEM block");
}

/// A key path under `~` is found.
#[test]
fn fetch_with_key_files_in_the_home_directory() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    std::fs::write(t.home().join("client.crt"), t.server().client_cert_pem()).unwrap();
    std::fs::write(t.home().join("client.key"), t.server().client_key_pem()).unwrap();
    clone
        .git(["config", "--local", "http.sslKey", "~/client.key"])
        .ok();
    clone
        .git(["config", "--local", "http.sslCert", "~/client.crt"])
        .ok();
    clone.lfs(["fetch", "origin", "main"]).ok();
    clone.assert_local_object(&oid("a"), 1);
}

/// The key that is checked is the one set for the server's URL.
#[test]
fn fetch_with_empty_key_files_for_the_url() {
    let t = Test::new();
    let clone = clone_with_newbranch(&t);
    let base = t.server().url();
    clone
        .git([
            "config",
            "--local",
            &format!("http.{base}/.sslKey"),
            "/dev/null",
        ])
        .ok();
    clone
        .git([
            "config",
            "--local",
            &format!("http.{base}/.sslCert"),
            "/dev/null",
        ])
        .ok();
    clone
        .lfs(["fetch", "origin", "main"])
        .has("Error decoding PEM block");
}

#[test]
fn fetch_all() {
    let t = Test::new();
    let name = "fetch-all";
    let repo = t.remote_and_clone(name);
    repo.lfs(["track", "*.dat"]).ok().has(r#"Tracking "*.dat""#);
    let content: Vec<String> = (0..12).map(|i| format!("filecontent{i}")).collect();
    let c = |i: usize| content[i].as_str();
    repo.add_commits(&[
        Commit::new()
            .days_ago(180)
            .file("file1.dat", c(0))
            .file("file2.dat", c(1)),
        Commit::new()
            .new_branch("branch1")
            .days_ago(140)
            .file("file3.dat", c(2)),
        Commit::new()
            .on("main")
            .days_ago(100)
            .file("file1.dat", c(3)),
        Commit::new()
            .new_branch("remote_branch_only")
            .days_ago(80)
            .file("file2.dat", c(4)),
        Commit::new()
            .on("main")
            .days_ago(75)
            .file("file4.dat", c(5)),
        Commit::new()
            .new_branch("tag_only")
            .tag("tag1")
            .days_ago(70)
            .file("file4.dat", c(6)),
        Commit::new()
            .on("main")
            .days_ago(60)
            .file("file1.dat", c(7)),
        Commit::new()
            .new_branch("branch3")
            .days_ago(50)
            .file("file4.dat", c(8)),
        Commit::new()
            .on("main")
            .days_ago(40)
            .file("file1.dat", c(9))
            .file("file2.dat", c(10)),
        Commit::new()
            .on("main")
            .days_ago(30)
            .file("file4.dat", c(11)),
    ]);
    for r in [
        "main",
        "branch1",
        "branch3",
        "remote_branch_only",
        "tag_only",
        "tag1",
    ] {
        repo.git(["push", "origin", r]).ok();
    }
    for contents in &content {
        assert!(t.server().object(name, &oid(contents)).is_some());
    }

    // Objects only on a remote branch, or only reachable from a tag, are
    // fetched too.
    repo.git(["branch", "-D", "remote_branch_only"]).ok();
    repo.git(["branch", "-D", "tag_only"]).ok();

    // Fetch `args`, with `stdin`, and check exactly the objects `fetched`
    // are local.
    let check = |repo: &Repo, args: &[&str], stdin: &str, fetched: &[usize]| {
        repo.remove_local_objects();
        repo.lfs_command().args(args).stdin(stdin).run().ok();
        for (i, contents) in content.iter().enumerate() {
            if fetched.contains(&i) {
                repo.assert_local_object(&oid(contents), contents.len());
            } else {
                repo.refute_local_object(&oid(contents));
            }
        }
    };
    let all: Vec<usize> = (0..12).collect();
    let main = [0, 1, 3, 5, 7, 9, 10, 11];
    let branch1_tag1 = [0, 1, 2, 3, 5, 6];

    check(&repo, &["fetch", "--all", "origin"], "", &all);
    check(&repo, &["fetch", "--all", "origin", "main"], "", &main);
    let args = ["fetch", "--all", "origin", "branch1", "tag1"];
    check(&repo, &args, "", &branch1_tag1);

    // The same, in a bare clone.
    t.command(t.dir(), "git")
        .args(["clone", "--bare", &t.remote_url(name), "fetch-all-bare"])
        .run()
        .ok();
    let bare = t.repo("fetch-all-bare");
    check(&bare, &["fetch", "--all", "origin"], "", &all);
    check(&bare, &["fetch", "--all", "origin", "main"], "", &main);
    check(
        &bare,
        &["fetch", "--all", "--stdin", "origin"],
        "main\n",
        &main,
    );
    check(&bare, &args, "", &branch1_tag1);
    let stdin = "branch1\ntag1\n\n";
    check(
        &bare,
        &["fetch", "--all", "--stdin", "origin"],
        stdin,
        &branch1_tag1,
    );
}

#[test]
fn fetch_outside_git_repository() {
    let t = Test::new();
    let outside = t.repo("outside");
    std::fs::create_dir(outside.path()).unwrap();
    let run = outside.lfs(["fetch"]);
    assert_eq!(run.code(), Some(128), "{run}");
    run.has("Not in a Git repository");
}

#[test]
fn fetch_with_no_origin_remote() {
    let t = Test::new();
    let name = "fetch-no-remote";
    t.remote(name);
    let clone = t.clone(name, "no-remote-clone");
    let repo = t.clone(name, "no-remote-repo");
    repo.lfs(["track", "*.dat"]).ok().has(r#"Tracking "*.dat""#);
    let a = oid("a");
    repo.write("a.dat", "a");
    repo.git(["add", "a.dat", ".gitattributes"]).ok();
    repo.git(["commit", "-m", "add a.dat"])
        .ok()
        .has("main (root-commit)");
    repo.assert_local_object(&a, 1);
    assert!(t.server().object(name, &a).is_none());
    repo.git(["push", "origin", "main"])
        .ok()
        .has("Uploading LFS objects: 100% (1/1), 1 B")
        .has("main -> main");

    clone.git(["pull", "origin", "main"]).ok();
    clone.assert_local_object(&a, 1);

    // Track nothing on the remote, and rename the only remote.
    clone.git(["checkout", "--detach"]).ok();
    std::fs::remove_dir_all(clone.git_dir().join("lfs")).unwrap();
    clone.git(["remote", "rename", "origin", "something"]).ok();

    // Without a tracked remote or origin, the only remote is the default.
    clone.lfs(["fetch"]).ok();
    clone.assert_local_object(&a, 1);
}

#[test]
fn fetch_with_invalid_default_remote_in_lfsconfig() {
    let t = Test::new();
    let name = "fetch-invalid-default-remote";
    let repo = t.remote_and_clone(name);
    repo.lfs(["track", "*.bin"]).ok();
    repo.write("test.bin", "test");
    repo.git(["add", ".gitattributes", "test.bin"]).ok();
    repo.git(["commit", "-m", "initial commit"]).ok();
    repo.git(["push", "origin", "main"]).ok();

    // The branch's remote would take precedence over remote.lfsDefault.
    repo.git(["config", "--local", "--unset", "branch.main.remote"])
        .ok();
    // Both are invalid, so origin is used. The server answers 404 to every
    // batch request for this repository name.
    let url = format!("{}/batchunsupported.git", t.server().url());
    repo.git([
        "config",
        "--file",
        ".lfsconfig",
        "remote.other.origin.url",
        &url,
    ])
    .ok();
    repo.git([
        "config",
        "--file",
        ".lfsconfig",
        "remote.lfsDefault",
        "other.origin",
    ])
    .ok();
    repo.remove_local_objects();

    repo.lfs_command()
        .args(["fetch"])
        .env("GIT_CURL_VERBOSE", "1")
        .run()
        .ok()
        .lacks("batchunsupported")
        .lacks("404 Not Found");
    repo.assert_local_object(&oid("test"), 4);
}

#[test]
fn fetch_prune() {
    let t = Test::new();
    let repo = t.remote_and_clone("remote_fetch_prune");
    repo.lfs(["track", "*.dat"]).ok().has(r#"Tracking "*.dat""#);
    let head = "HEAD content";
    let commit2 = "Content for commit 2 (prune)";
    let commit1 = "Content for commit 1 (prune)";
    repo.add_commits(&[
        Commit::new().days_ago(50).file("file.dat", commit1),
        Commit::new().days_ago(35).file("file.dat", commit2),
        Commit::new().days_ago(25).file("file.dat", head),
    ]);

    // Everything is pushed, so nothing is kept for being unpushed.
    repo.git(["push", "origin", "main"]).ok();
    // Nothing is recent, so as much as possible is pruned.
    repo.git(["config", "lfs.fetchrecentrefsdays", "0"]).ok();
    repo.git(["config", "lfs.fetchrecentcommitsdays", "0"]).ok();

    // Without the HEAD object, the fetch downloads something, and the
    // prune removes everything else.
    repo.delete_local_object(&oid(head));
    repo.lfs(["fetch", "--prune"]).ok();
    repo.assert_local_object(&oid(head), head.len());
    repo.refute_local_object(&oid(commit1));
    repo.refute_local_object(&oid(commit2));
}

/// The prune after a fetch stops, and exits 2, when an object to prune is
/// missing on the remote.
#[test]
fn fetch_prune_missing_on_remote() {
    let t = Test::new();
    let name = "remote_fetch_prune_missing";
    let repo = t.remote_and_clone(name);
    repo.lfs(["track", "*.dat"]).ok().has(r#"Tracking "*.dat""#);
    let old = "Old content (prune)";
    let head = "HEAD content (prune)";
    repo.add_commits(&[
        Commit::new().days_ago(50).file("file.dat", old),
        Commit::new().days_ago(25).file("file.dat", head),
    ]);
    repo.git(["push", "origin", "main"]).ok();
    repo.git(["config", "lfs.fetchrecentrefsdays", "0"]).ok();
    repo.git(["config", "lfs.fetchrecentcommitsdays", "0"]).ok();
    repo.git(["config", "lfs.pruneverifyremotealways", "true"])
        .ok();
    t.server().delete_object(name, &oid(old));

    let run = repo.lfs_command().args(["fetch", "--prune"]).run();
    assert_eq!(run.code(), Some(2), "{run}");
    run.has("missing on remote:").has(&oid(old));
    repo.assert_local_object(&oid(old), old.len());
}

#[test]
fn fetch_raw_remote_url() {
    let t = Test::new();
    setup(&t);
    let raw = t.repo("raw");
    std::fs::create_dir(raw.path()).unwrap();
    let a = oid("a");
    raw.git(["init"]).ok();
    raw.lfs(["install", "--local", "--skip-smudge"]).ok();
    raw.git(["remote", "add", "origin", &t.remote_url(NAME)])
        .ok();
    raw.git(["pull", "origin", "main"]).ok();

    // The working tree has the pointer, and the object isn't downloaded.
    raw.refute_local_object(&a);
    assert!(raw.read("a.dat").contains(&a));

    raw.lfs(["fetch", &t.remote_url(NAME)]).ok();
    raw.assert_local_object(&a, 1);
    assert!(raw.read("a.dat").contains(&a));
}

/// A line of `--stdin` that isn't UTF-8 is an invalid ref. It used to end the
/// input, and the fetch went on with the refs before it or the current branch.
#[test]
fn fetch_via_stdin_with_a_line_that_is_not_utf8() {
    let t = Test::new();
    setup(&t);
    t.repo("repo")
        .lfs_command()
        .args(["fetch", "origin", "--stdin"])
        .stdin(b"b\xffd\nmain\n".to_vec())
        .run()
        .fails()
        .has("Invalid ref argument");
}

#[test]
fn fetch_with_invalid_ref() {
    let t = Test::new();
    setup(&t);
    t.repo("repo")
        .lfs(["fetch", "origin", "jibberish"])
        .fails()
        .has("Invalid ref argument");
}

#[test]
fn fetch_with_invalid_remote() {
    let t = Test::new();
    setup(&t);
    t.repo("repo")
        .lfs(["fetch", "not-a-remote"])
        .has("Invalid remote name");
}

#[test]
fn fetch_fails_when_lfs_directory_has_wrong_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let t = Test::new();
    setup(&t);
    let shared = t.repo("shared");
    // Root ignores permissions.
    if shared.command("id").args(["-u"]).run().ok().stdout().trim() == "0" {
        return;
    }
    let objects = shared.git_dir().join("lfs/objects");
    shared.remove_local_objects();
    std::fs::create_dir(&objects).unwrap();
    std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o400)).unwrap();

    shared
        .lfs(["fetch"])
        .has("error trying to create local storage directory");
    // So the test's directory can be removed.
    std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A branch whose name isn't UTF-8 can be fetched by name, on the command line
/// or with `--stdin`, as in upstream.
#[cfg(target_os = "linux")]
#[test]
fn fetch_a_branch_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let t = Test::new();
    let clone = clone(&t);
    let branch = OsStr::from_bytes(b"br\xff");
    clone
        .git([OsStr::new("branch"), branch, OsStr::new("origin/newbranch")])
        .ok();
    clone
        .lfs([OsStr::new("fetch"), OsStr::new("origin"), branch])
        .ok();
    clone.assert_local_object(&oid("b"), 1);

    clone.remove_local_objects();
    clone
        .lfs_command()
        .args(["fetch", "origin", "--stdin"])
        .stdin(b"br\xff\n".to_vec())
        .run()
        .ok();
    clone.assert_local_object(&oid("b"), 1);
}

/// An object whose download can't be saved fails on its own line, with
/// what failed, the file, and the system's error below it.
#[cfg(unix)]
#[test]
fn fetch_that_cannot_save_a_download_says_why() {
    let t = Test::new();
    let clone = clone(&t);
    // A directory where the partial download goes.
    let partial = clone
        .git_dir()
        .join(format!("lfs/incomplete/{}.part", oid("a")));
    std::fs::create_dir_all(&partial).unwrap();
    let run = clone.lfs(["fetch", "origin", "main"]);
    assert_eq!(run.code(), Some(2), "{run}");
    let stderr = run.stderr();
    let lines: Vec<&str> = stderr.lines().collect();
    let at = lines
        .iter()
        .position(|l| *l == format!("[{}] can't save the download", oid("a")))
        .unwrap_or_else(|| panic!("no line for the object\n{run}"));
    assert_eq!(
        lines[at + 1],
        format!("  -> can't lock the partial download of {}", oid("a")),
        "{run}"
    );
    assert_eq!(
        lines[at + 2],
        format!("  -> opening file at {}", partial.display()),
        "{run}"
    );
    assert!(lines[at + 3].starts_with("  -> Is a directory"), "{run}");
}

/// On a branch that tracks a local branch, whose remote is `.`, `git lfs
/// fetch` fetches from `origin`.
#[test]
fn fetch_on_a_branch_tracking_a_local_branch() {
    let t = Test::new();
    let name = "fetch-dot-remote";
    t.remote_with_file(name, "a.dat");
    let repo = t.clone(name, name);
    repo.git(["checkout", "-b", "feature", "--track", "main"])
        .ok();
    assert_eq!(
        repo.git(["config", "branch.feature.remote"]).ok().stdout(),
        ".\n"
    );
    repo.remove_local_objects();

    repo.lfs(["fetch"]).ok();

    repo.assert_local_object(&oid("a.dat\n"), 6);
}

/// `--include` and `--exclude` patterns that aren't UTF-8 are accepted, as
/// in upstream. Nothing matches the include here, and the exclude leaves
/// everything in.
#[cfg(target_os = "linux")]
#[test]
fn fetch_include_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let t = Test::new();
    let clone = clone(&t);
    clone
        .lfs([OsStr::new("fetch"), OsStr::from_bytes(b"-I\xff*")])
        .ok();
    clone.refute_local_object(&oid("a"));
    clone
        .lfs([OsStr::new("fetch"), OsStr::from_bytes(b"-X\xff*")])
        .ok();
    clone.assert_local_object(&oid("a"), 1);
}

/// `fetch --all` says how many objects it found on stdout, before
/// `Fetching all references...`, counting an object in several files once.
/// With forced progress, as here, it updates the count as it goes, each
/// line padded to 80 columns.
#[test]
fn fetch_all_says_how_many_objects_it_found() {
    let t = Test::new();
    let repo = t.init("fetch-all-count");
    repo.lfs(["track", "*.dat"]).ok();
    for (path, contents) in [("a.dat", "a\n"), ("b.dat", "a\n"), ("c.dat", "c\n")] {
        repo.write(path, contents);
    }
    repo.commit_all("files");

    let run = repo
        .lfs_command()
        .args(["fetch", "--all"])
        .merged()
        .run()
        .ok();
    assert_eq!(
        run.stdout(),
        format!(
            "{:<80}\r{:<80}\r2 objects found, done.\nFetching all references...\n",
            "1 object found", "2 objects found"
        )
    );
}

/// With `--json`, `fetch --all` prints only the JSON on stdout, without the
/// count of objects found. Upstream prints the count before the JSON.
#[test]
fn fetch_all_json_prints_only_json() {
    let t = Test::new();
    let repo = t.init("fetch-all-json-count");
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "a\n");
    repo.commit_all("a");

    let run = repo.lfs(["fetch", "--all", "--json"]).ok();
    assert!(run.stdout().starts_with('{'), "{run}");
    serde_json::from_str::<Value>(&run.stdout()).unwrap();
}

/// An `http.<url>.sslVerify` for the endpoint doesn't turn verification off
/// for a storage host with another name.
#[test]
fn fetch_verifies_a_storage_host_the_endpoint_setting_does_not_name() {
    let t = Test::new();
    let name = "fetch-storage-https-localhost";
    let repo = t.remote_and_clone(name);
    // A certificate that didn't issue the server's, so nothing verifies.
    let ca = t.dir().join("other-ca.pem");
    std::fs::write(&ca, t.server().client_cert_pem()).unwrap();
    repo.git(["config", "http.sslCAInfo", ca.to_str().unwrap()])
        .ok();
    let api = t.server().ssl_url();
    let storage = api.replace("127.0.0.1", "localhost");
    let endpoint = format!("{api}/{name}.git/info/lfs");
    repo.git(["config", "lfs.url", &endpoint]).ok();
    repo.git(["config", "lfs.transfer.maxretries", "1"]).ok();
    let verify = |url: &str, value: &str| {
        let key = format!("http.{url}/.sslVerify");
        repo.git(["config", &key, value]).ok();
    };
    verify(api, "false");
    verify(&storage, "false");

    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "a\n");
    repo.commit_all("add a.dat");
    repo.lfs(["push", "origin", "main"]).ok();
    let a = oid("a\n");
    t.assert_server_objects(name, &[&a], &[]);

    // With verification off for both hosts, the download works.
    repo.remove_local_objects();
    repo.lfs(["fetch", "origin", "main"]).ok();
    repo.assert_local_object(&a, 2);

    repo.remove_local_objects();
    let key = format!("http.{storage}/.sslVerify");
    repo.git(["config", "--unset", &key]).ok();
    repo.lfs(["fetch", "origin", "main"])
        .fails()
        .has("certificate");
    repo.refute_local_object(&a);
}

/// `fetch --prune` prunes when there's nothing to download. With
/// `--dry-run` it lists what it would prune, and a prune that fails makes
/// it exit 2.
#[cfg(unix)]
#[test]
fn fetch_prune_without_downloads() {
    use std::os::unix::fs::PermissionsExt;

    let t = Test::new();
    if t.is_root() {
        return;
    }
    let repo = t.init("fetch-prune-no-downloads");
    repo.git(["commit", "--allow-empty", "-m", "initial commit"])
        .ok();
    // Never asked: there's nothing to fetch.
    let refused = crate::harness::RefusedPort::new();
    let url = format!("http://127.0.0.1:{}/repo", refused.port());
    repo.git(["config", "lfs.url", &url]).ok();
    // No commit refers to this object, so it's pruned.
    let orphan = "orphan\n";
    repo.lfs_command().args(["clean"]).stdin(orphan).run().ok();
    let id = oid(orphan);

    let run = repo.lfs(["fetch", "--prune", "--dry-run"]).ok();
    assert!(run.stdout().contains(&id), "{run}");
    repo.assert_local_object(&id, orphan.len());

    let object = repo.local_object_path(&id);
    let dir = object.parent().unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let run = repo.lfs(["fetch", "--prune"]);
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(run.code(), Some(2), "{run}");
    assert!(
        run.stderr().contains("Prune failed, see errors above"),
        "{run}"
    );
    repo.assert_local_object(&id, orphan.len());

    repo.lfs(["fetch", "--prune"]).ok();
    repo.refute_local_object(&id);
}

/// Two fetches of the same object at once both succeed, and the object
/// is intact. The server sends half the object and pauses, so the second
/// fetch starts while the first is writing. It waits, then finds the
/// object stored. Upstream fixed this in #3813 and #3826.
#[test]
fn fetch_twice_at_once() {
    let t = Test::new();
    let contents = "storage-download-slow";
    let oid = oid(contents);
    let repo =
        crate::transfer_fixtures::pushed(&t, "fetch-twice", "fetch-twice", &[("a.dat", contents)]);
    repo.remove_local_objects();
    let part = repo.git_dir().join(format!("lfs/incomplete/{oid}.part"));

    let first = repo.lfs_command().args(["fetch"]);
    let (first, second) = std::thread::scope(|s| {
        let first = s.spawn(move || first.run());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !part.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the first fetch never started writing"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let second = repo
            .lfs_command()
            .env("GIT_TRACE", "1")
            .args(["fetch"])
            .run();
        (first.join().unwrap(), second)
    });
    first.ok();
    second
        .ok()
        .has(&format!(
            "xfer: waiting for another process downloading \"{oid}\""
        ))
        .has(&format!("xfer: another process downloaded \"{oid}\""));
    repo.assert_local_object(&oid, contents.len());
}
