//! `t-batch-transfer.sh`.

use crate::harness::{Repo, Run, Test, oid};

/// The default of `lfs.concurrentTransfers`.
const CONCURRENT_TRANSFERS: usize = 8;

#[test]
fn batch_transfer() {
    let t = Test::new();
    let name = "t-batch-transferCAPITALLETTERS";
    t.remote(name);
    let clone = t.clone(name, "clone");
    let repo = t.clone(name, "repo");

    repo.lfs(["track", "*.dat"]).ok().has("Tracking \"*.dat\"");
    repo.write("a.dat", "a");
    repo.git(["add", "a.dat", ".gitattributes"]).ok();
    repo.git(["commit", "-m", "add a.dat"])
        .ok()
        .has("main (root-commit)")
        .has("2 files changed")
        .has("create mode 100644 a.dat")
        .has("create mode 100644 .gitattributes");
    assert_eq!(repo.read("a.dat"), "a");
    repo.assert_pointer("main", "a.dat", &oid("a"), 1);
    t.assert_server_objects(name, &[], &[&oid("a")]);

    repo.git(["push", "origin", "main"])
        .ok()
        .has("Uploading LFS objects: 100% (1/1), 1 B")
        .has("main -> main");
    t.assert_server_objects(name, &[&oid("a")], &[]);

    clone.git(["pull", "origin", "main"]).ok();
    assert_eq!(clone.read("a.dat"), "a");
    clone.assert_pointer("main", "a.dat", &oid("a"), 1);
}

#[test]
fn batch_transfers_occur_in_reverse_order_by_size() {
    let t = Test::new();
    let repo = t.remote_and_clone("batch-order-test");
    repo.lfs(["track", "*.dat"]).ok();
    repo.git(["add", ".gitattributes"]).ok();
    repo.git(["commit", "-m", "initial commit"]).ok();
    repo.write("small.dat", "small");
    repo.write("bigger.dat", "bigger");
    repo.git(["add", "small.dat", "bigger.dat"]).ok();
    repo.git(["commit", "-m", "add small and large objects"])
        .ok();

    let run = repo
        .command("git")
        .args(["push", "origin", "main"])
        .env("GIT_CURL_VERBOSE", "1")
        .merged()
        .run();
    let output = run.output();
    let batch = output
        .lines()
        .find(|l| l.contains(r#"{"operation":"upload""#))
        .unwrap_or_else(|| panic!("no batch request\n{run}"));
    let small = batch.find(&oid("small")).expect("small.dat in the batch");
    let bigger = batch.find(&oid("bigger")).expect("bigger.dat in the batch");
    assert!(bigger < small, "{batch}");
}

/// Commit `good.dat` and `special.dat`, whose contents the server gives a
/// special batch reply for, and push.
fn push_special(t: &Test, name: &str, contents: &str) -> Run {
    let repo = t.remote_and_clone(name);
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("good.dat", "hi");
    repo.write("special.dat", contents);
    repo.git(["add", ".gitattributes", "good.dat", "special.dat"])
        .ok();
    repo.git(["commit", "-m", "hi"]).ok();
    repo.command("git")
        .args(["push", "origin", "main"])
        .merged()
        .run()
}

#[test]
fn batch_transfers_succeed_with_an_empty_hash_algorithm() {
    let t = Test::new();
    let (name, contents) = ("batch-test-empty-algo", "batch-hash-algo-empty");
    push_special(&t, name, contents).ok();
    t.assert_server_objects(name, &[&oid(contents)], &[]);
}

#[test]
fn batch_transfers_fail_with_an_unknown_hash_algorithm() {
    let t = Test::new();
    let (name, contents) = ("batch-test-invalid-algo", "batch-hash-algo-invalid");
    push_special(&t, name, contents).has("unsupported hash algorithm");
    t.assert_server_objects(name, &[], &[&oid(contents)]);
}

/// Commit `files` to a clone of the new remote `name`, each tracked and
/// with its own name as its contents.
fn commit_files<'a>(t: &'a Test, name: &str, files: &[&str]) -> Repo<'a> {
    let repo = t.remote_and_clone(name);
    repo.lfs(["track", "*.dat"]).ok();
    for file in files {
        repo.write(file, file);
    }
    repo.git(["add", ".gitattributes"]).ok();
    repo.command("git").args(["add"]).args(files).run().ok();
    repo.git(["commit", "-m", "initial commit"]).ok();
    repo
}

#[test]
fn batch_transfers_with_ssh_endpoint_git_lfs_authenticate() {
    let t = Test::new();
    let name = "batch-ssh";
    let repo = t.remote_and_clone(name);
    let url = t.remote_url(name).replace("http://", "ssh://git@");
    repo.git(["config", "lfs.url", &url]).ok();
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("test.dat", "test");
    repo.git(["add", ".gitattributes", "test.dat"]).ok();
    repo.git(["commit", "-m", "initial commit"]).ok();

    let run = traced(&repo, &["push", "origin", "main"]);
    let command = format!("git-lfs-authenticate /{name} upload");
    let execs = run.lines_with(&["exec: lfs-ssh-echo", &command]);
    assert_eq!(execs.len(), 1, "{run}");
    t.assert_server_objects(name, &[&oid("test")], &[]);
}

/// Run `git` with `args` and `GIT_TRACE`, and check it succeeds.
fn traced(repo: &Repo<'_>, args: &[&str]) -> Run {
    repo.command("git")
        .args(args)
        .env("GIT_TRACE", "1")
        .merged()
        .run()
        .ok()
}

/// Check the SSH connections `run` made to transfer `objects` objects in
/// `direction` with at most `concurrency` workers: one control master,
/// and the rest sharing its connection.
#[track_caller]
fn assert_ssh_transfer_sessions(
    run: &Run,
    name: &str,
    direction: &str,
    objects: usize,
    concurrency: usize,
) {
    let most = objects.min(concurrency);
    let repo = format!("{name}.git");
    let direction = format!(" {direction}");
    let execs = run.lines_with(&["exec: lfs-ssh-echo", "git-lfs-transfer ", &repo, &direction]);
    let with = |option: &str| execs.iter().filter(|l| l.contains(option)).count();
    assert_eq!(with("-oControlMaster=yes"), 1, "{run}");
    assert!(with("-oControlMaster=no") < most, "{run}");
    for message in [
        "spawning pure SSH connection",
        "pure SSH connection successful",
        "terminating pure SSH connection",
    ] {
        let count = run.count(message);
        assert!((1..=most).contains(&count), "{count} of {message:?}\n{run}");
    }
}

/// Push the files of `repo` to the remote `name` over pure SSH, then clone
/// it over SSH, checking the connections of each.
fn push_and_clone_over_ssh(t: &Test, repo: &Repo<'_>, name: &str, files: &[&str], workers: usize) {
    let url = t.ssh_remote(name);
    repo.git(["config", "lfs.url", &url]).ok();
    // Windows doesn't share SSH connections by default.
    t.git_config_global("lfs.ssh.autoMultiplex", "true");

    let run = traced(repo, &["push", "origin", "main"]);
    assert_ssh_transfer_sessions(&run, name, "upload", files.len(), workers);
    for file in files {
        t.assert_remote_object(name, &oid(file), file.len() as u64);
    }

    let dir = format!("{name}-2");
    let run = t
        .command(t.dir(), "git")
        .args(["clone", &url, &dir])
        .env("GIT_TRACE", "1")
        .merged()
        .run()
        .ok();
    assert_ssh_transfer_sessions(&run, name, "download", files.len(), workers);
    t.repo(&dir).lfs(["fsck"]).ok();
}

#[test]
fn batch_transfers_with_ssh_endpoint_git_lfs_transfer() {
    let t = Test::new();
    t.pure_ssh();
    let name = "batch-ssh-transfer";
    let files = ["test.dat"];
    let repo = commit_files(&t, name, &files);
    push_and_clone_over_ssh(&t, &repo, name, &files, CONCURRENT_TRANSFERS);
}

#[test]
fn batch_transfers_with_ssh_endpoint_and_multiple_objects_git_lfs_transfer() {
    let t = Test::new();
    t.pure_ssh();
    let name = "batch-ssh-transfer-multiple";
    let files = ["test1.dat", "test2.dat", "test3.dat"];
    let repo = commit_files(&t, name, &files);
    push_and_clone_over_ssh(&t, &repo, name, &files, CONCURRENT_TRANSFERS);
}

#[test]
fn batch_transfers_with_ssh_endpoint_and_multiple_objects_exceeding_workers_git_lfs_transfer() {
    let t = Test::new();
    t.pure_ssh();
    let name = "batch-ssh-transfer-multiple-exceeding-workers";
    let files = ["test1.dat", "test2.dat", "test3.dat"];
    let repo = commit_files(&t, name, &files);
    t.git_config_global("lfs.concurrentTransfers", "2");
    push_and_clone_over_ssh(&t, &repo, name, &files, 2);
}

/// Without multiplexing, each connection would be its own SSH login, so
/// pure SSH transfers over one connection, as upstream has since #5136.
#[test]
fn batch_transfers_with_ssh_endpoint_without_multiplexing_use_one_connection() {
    let t = Test::new();
    t.pure_ssh();
    let name = "batch-ssh-transfer-no-multiplex";
    let files: Vec<String> = (1..=8).map(|i| format!("test{i}.dat")).collect();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let repo = commit_files(&t, name, &files);
    let url = t.ssh_remote(name);
    repo.git(["config", "lfs.url", &url]).ok();
    t.git_config_global("lfs.ssh.autoMultiplex", "false");

    let sessions = |run: &Run, direction: &str| {
        let repo = format!("{name}.git");
        let direction = format!(" {direction}");
        let execs = run.lines_with(&["exec: lfs-ssh-echo", "git-lfs-transfer ", &repo, &direction]);
        assert!(execs.iter().all(|l| !l.contains("ControlMaster")), "{run}");
        execs.len()
    };
    let run = traced(&repo, &["push", "origin", "main"]);
    assert_eq!(sessions(&run, "upload"), 1, "{run}");
    for file in &files {
        t.assert_remote_object(name, &oid(file), file.len() as u64);
    }

    let dir = format!("{name}-2");
    let run = t
        .command(t.dir(), "git")
        .args(["clone", &url, &dir])
        .env("GIT_TRACE", "1")
        .merged()
        .run()
        .ok();
    assert_eq!(sessions(&run, "download"), 1, "{run}");
    t.repo(&dir).lfs(["fsck"]).ok();
}

/// When the server refuses an object, the SSH connection is kept for the next
/// one.
#[cfg(unix)]
#[test]
fn batch_transfers_with_ssh_endpoint_keep_the_connection_after_a_failure() {
    use std::os::unix::fs::PermissionsExt;

    let t = Test::new();
    if t.is_root() {
        return;
    }
    t.pure_ssh();
    let name = "batch-ssh-transfer-failure";
    let files = ["test1.dat", "test2.dat", "test3.dat"];
    let repo = commit_files(&t, name, &files);
    repo.git(["config", "lfs.url", &t.ssh_remote(name)]).ok();
    repo.git(["config", "lfs.concurrentTransfers", "1"]).ok();
    repo.git(["config", "lfs.transfer.maxRetries", "1"]).ok();
    // The server takes each object, and then can't store it.
    let lfs = t.remote_dir(name).join("lfs");
    for dir in ["objects", "incomplete", "tmp", "locks"] {
        std::fs::create_dir_all(lfs.join(dir)).unwrap();
    }
    let storage = lfs.join("objects");
    std::fs::set_permissions(&storage, std::fs::Permissions::from_mode(0o555)).unwrap();

    let run = repo
        .lfs_command()
        .args(["push", "origin", "main"])
        .env("GIT_TRACE", "1")
        .merged()
        .run();
    std::fs::set_permissions(&storage, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run = run.fails();
    assert_eq!(run.count("spawning pure SSH connection"), 1, "{run}");
}

/// Pure SSH uploads are retried as in upstream: a `put-object` answered with
/// 403 or 429, and not one answered with another error status, nor a failed
/// `verify-object`.
#[test]
fn batch_transfers_with_ssh_endpoint_retry_as_upstream() {
    for (command, status, retried) in [
        ("put-object", 400, false),
        ("put-object", 429, true),
        ("verify-object", 500, false),
    ] {
        let t = Test::new();
        t.pure_ssh();
        let name = format!("batch-ssh-retry-{command}-{status}");
        let repo = commit_files(&t, &name, &["test.dat"]);
        repo.git(["config", "lfs.url", &t.ssh_remote(&name)]).ok();
        repo.git(["config", "lfs.transfer.maxRetries", "2"]).ok();

        let run = repo
            .lfs_command()
            .args(["push", "origin", "main"])
            .env("GIT_TRACE", "1")
            .env("LFSTEST_TRANSFER_FAIL", format!("{command} {status}"))
            .merged()
            .run();
        // The server keeps what it was sent, so a retry finds the object
        // there and succeeds.
        let run = if retried { run.ok() } else { run.fails() };
        assert_eq!(
            run.count("tq: retrying object") > 0,
            retried,
            "{command} {status}\n{run}"
        );
    }
}

#[test]
fn batch_transfers_with_ssh_endpoint_and_multiple_branches_git_lfs_transfer() {
    let t = Test::new();
    t.pure_ssh();
    let name = "batch-ssh-transfer-multiple-branches";
    let repo = commit_files(&t, name, &["test1.dat"]);
    repo.git(["checkout", "-b", "second", "main"]).ok();
    repo.write("test2.dat", "test2.dat");
    repo.git(["add", "test2.dat"]).ok();
    repo.git(["commit", "-m", "second"]).ok();
    repo.git(["config", "lfs.url", &t.ssh_remote(name)]).ok();
    t.git_config_global("lfs.ssh.autoMultiplex", "true");

    let run = traced(&repo, &["push", "--all", "origin"]);
    assert_ssh_transfer_sessions(&run, name, "upload", 2, CONCURRENT_TRANSFERS);
    for file in ["test1.dat", "test2.dat"] {
        t.assert_remote_object(name, &oid(file), file.len() as u64);
    }

    repo.remove_local_objects();
    let run = repo
        .lfs_command()
        .args(["fetch", "--all"])
        .env("GIT_TRACE", "1")
        .merged()
        .run()
        .ok();
    assert_ssh_transfer_sessions(&run, name, "download", 2, CONCURRENT_TRANSFERS);
    repo.lfs(["fsck"]).ok();
}

/// An error status from a pure SSH server is reported with upstream's
/// wording and the server's message, for each command.
#[test]
fn batch_transfers_with_ssh_endpoint_report_error_statuses() {
    for (fetch, command, expected) in [
        (
            false,
            "batch",
            "batch response: status 500 from server (injected failure)",
        ),
        (
            true,
            "batch",
            "batch response: status 500 from server (injected failure)",
        ),
        (true, "get-object", "got status 500 when fetching OID"),
        (false, "put-object", "got status 500 when uploading OID"),
        (
            false,
            "verify-object",
            "got status 500 when verifying upload OID",
        ),
    ] {
        let t = Test::new();
        t.pure_ssh();
        let name = format!("batch-ssh-status-{command}-{fetch}");
        let repo = commit_files(&t, &name, &["test.dat"]);
        repo.git(["config", "lfs.url", &t.ssh_remote(&name)]).ok();
        repo.git(["config", "lfs.transfer.maxRetries", "1"]).ok();
        let args: &[&str] = if fetch {
            repo.lfs(["push", "origin", "main"]).ok();
            repo.remove_local_objects();
            &["fetch"]
        } else {
            &["push", "origin", "main"]
        };
        repo.lfs_command()
            .args(args)
            .env("LFSTEST_TRANSFER_FAIL", format!("{command} 500"))
            .merged()
            .run()
            .fails()
            .has(expected);
    }
}

/// With `lfs.sshtransfer=always`, a pure SSH connection that fails stops
/// the transfer, with no fallback to HTTP as with `negotiate`, and its
/// error is reported. Upstream reports that `git-lfs-authenticate` is
/// disabled instead, as NOTES.md records.
#[test]
fn batch_transfers_with_ssh_transfer_always_do_not_fall_back() {
    for (setting, transfer, expected) in [
        ("negotiate", "version 500", None),
        (
            "always",
            "version 500",
            Some("Unable to negotiate version with remote side (unexpected status 500"),
        ),
        ("always", "missing", Some("git-lfs-transfer")),
    ] {
        let t = Test::new();
        let fail = match transfer {
            "missing" => "",
            fail => {
                t.pure_ssh();
                fail
            }
        };
        let name = format!("batch-ssh-transfer-{setting}");
        let repo = commit_files(&t, &name, &["test.dat"]);
        repo.lfs(["push", "origin", "main"]).ok();
        repo.remove_local_objects();
        repo.git(["config", "lfs.url", &t.ssh_remote(&name)]).ok();
        repo.git(["config", "lfs.sshtransfer", setting]).ok();

        let run = repo
            .lfs_command()
            .args(["fetch"])
            .env("GIT_TRACE", "1")
            .env("LFSTEST_TRANSFER_FAIL", fail)
            .merged()
            .run()
            .fails();
        match expected {
            None => assert!(run.count("HTTP: POST") > 0, "{run}"),
            Some(expected) => {
                assert_eq!(run.count("HTTP: POST"), 0, "{run}");
                run.has(expected);
            }
        }
    }
}
