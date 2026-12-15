//! `t-credentials.sh`.
//!
//! These tests use the shell suites' `lfstest` credential helper, which
//! reads its answers from files that a test writes to [`Test::creds_dir`].

use crate::harness::{Repo, Run, Test, oid};

/// A clone of a new remote `name` in `dir`, on a new branch `branch`, with
/// `file` committed under `*.dat` tracking.
fn branch_with_file<'a>(
    t: &'a Test,
    name: &str,
    dir: &str,
    branch: &str,
    file: (&str, &str),
) -> Repo<'a> {
    t.remote(name);
    let repo = t.clone(name, dir);
    repo.git(["checkout", "-b", branch]).ok();
    repo.lfs(["track", "*.dat"]).ok().has("Tracking \"*.dat\"");
    repo.write(file.0, file.1);
    repo.git(["add", file.0, ".gitattributes"]).ok();
    repo.git(["commit", "-m", &format!("add {}", file.0)]).ok();
    repo
}

/// Run `git` with `args`, traced, with `env` set.
fn traced(repo: &Repo, args: &[&str], env: &[(&str, &str)]) -> Run {
    let mut cmd = repo
        .command("git")
        .args(args)
        .env("GIT_TRACE", "1")
        .env("GIT_TRANSFER_TRACE", "1")
        .env("GIT_CURL_VERBOSE", "1");
    for (key, value) in env {
        cmd = cmd.env(key, value);
    }
    cmd.merged().run()
}

/// The `creds: git credential` trace lines.
fn credential_calls(run: &Run) -> Vec<String> {
    run.output()
        .lines()
        .filter(|l| l.contains("creds: git credential"))
        .map(str::to_owned)
        .collect()
}

/// Check how many times the push filled and approved credentials.
#[track_caller]
fn assert_fills(run: &Run, fills: usize, approvals: usize) {
    assert_eq!(run.count("creds: git credential fill"), fills, "{run}");
    assert_eq!(
        run.count("creds: git credential approve"),
        approvals,
        "{run}"
    );
}

/// Check that multistage credentials were never rejected, since a stage
/// that isn't the last isn't wrong.
#[track_caller]
fn assert_no_rejects(run: &Run) {
    assert_eq!(run.count("creds: git credential reject"), 0, "{run}");
}

/// Check that a push uploaded `a` or `b`, filling and approving
/// credentials once, with the repository's path in each call.
#[track_caller]
fn assert_pushed_with_path(run: Run, name: &str) {
    let run = run.has("Uploading LFS objects: 100% (1/1), 1 B");
    assert_fills(&run, 1, 1);
    let calls = credential_calls(&run);
    assert!(
        calls
            .iter()
            .all(|c| !c.contains("\", \"\")") && c.contains(name)),
        "{run}"
    );
}

/// Check that each API ran out of authentication attempts.
#[track_caller]
fn assert_too_many_attempts(run: &Run) {
    assert_eq!(run.count("Uploading LFS objects: 100% (1/1)"), 0, "{run}");
    assert_eq!(
        run.count("api: too many authentication attempts"),
        2,
        "{run}"
    );
    assert_eq!(
        run.count("batch response: too many authentication attempts"),
        1,
        "{run}"
    );
}

/// Whether Git's credential protocol has `authtype`, and `state` too if
/// `state` is set.
fn git_has_capabilities(t: &Test, state: bool) -> bool {
    let out = t
        .command(t.dir(), "git")
        .args(["credential", "capability"])
        .run()
        .stdout();
    out.contains("capability authtype") && (!state || out.contains("capability state"))
}

#[test]
fn credentials_with_url_specific_helper_skips_askpass() {
    let t = Test::new();
    let name = "url-specific-helper";
    t.remote(name);
    let repo = t.clone(name, name);
    repo.git(["config", "credential.useHttpPath", "false"]).ok();
    repo.git(["config", "credential.helper", ""]).ok();
    let key = format!("credential.{}.helper", t.server().url());
    repo.git(["config", &key, "lfstest"]).ok();
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "hello\n");
    repo.git(["add", ".gitattributes", "a.dat"]).ok();
    repo.git(["commit", "-m", "initial commit"]).ok();

    traced(
        &repo,
        &["push", "origin", "main"],
        &[("GIT_ASKPASS", "lfs-bad-cmd")],
    )
    .ok()
    .lacks("filling with GIT_ASKPASS");
}

/// Without `useHttpPath`, the helper isn't asked about the path, so the
/// wrong password for it doesn't matter.
#[test]
fn credentials_without_usehttppath_with_bad_path_password() {
    let t = Test::new();
    let name = "no-httppath-bad-password";
    t.write_creds(&format!("127.0.0.1--{name}"), ":path:wrong");
    t.remote(name);
    let repo = t.clone(name, "without-path");
    repo.git(["config", "credential.useHttpPath", "false"]).ok();
    repo.git(["checkout", "-b", "without-path"]).ok();
    repo.lfs(["track", "*.dat"]).ok().has("Tracking \"*.dat\"");
    repo.write("a.dat", "a");
    repo.git(["add", "a.dat", ".gitattributes"]).ok();
    repo.git(["commit", "-m", "add a.dat"]).ok();

    let run = traced(&repo, &["push", "origin", "without-path"], &[])
        .has("Uploading LFS objects: 100% (1/1), 1 B");
    assert_fills(&run, 1, 1);
    let calls = credential_calls(&run);
    assert!(
        calls
            .iter()
            .all(|c| !c.contains(name) && c.contains("\", \"\")")),
        "{run}"
    );
}

#[test]
fn credentials_with_url_specific_usehttppath_with_bad_path_password() {
    let t = Test::new();
    let name = "url-specific-httppath-bad-password";
    t.write_creds(&format!("127.0.0.1--{name}"), ":path:wrong");
    t.remote(name);
    let repo = t.clone(name, "with-url-specific-path");
    let key = format!("credential.{}.useHttpPath", t.server().url());
    repo.git(["config", &key, "false"]).ok();
    repo.git(["config", "lfs.locksverify", "false"]).ok();
    repo.git(["checkout", "-b", "without-path"]).ok();
    repo.lfs(["track", "*.dat"]).ok().has("Tracking \"*.dat\"");
    repo.write("a.dat", "a");
    repo.git(["add", "a.dat", ".gitattributes"]).ok();
    repo.git(["commit", "-m", "add a.dat"]).ok();

    let run = traced(&repo, &["push", "origin", "without-path"], &[])
        .has("Uploading LFS objects: 100% (1/1), 1 B");
    assert_fills(&run, 1, 1);
}

/// A wrong password gets a 403 from the locking and batch APIs.
#[test]
fn credentials_with_usehttppath_with_wrong_password() {
    let t = Test::new();
    let name = "httppath-bad-password";
    t.write_creds(&format!("127.0.0.1--{name}"), ":path:wrong");
    let branch = "with-path-wrong-pass";
    let repo = branch_with_file(&t, name, branch, branch, ("a.dat", "a"));

    let run = traced(&repo, &["push", "origin", branch], &[]);
    let url = t.remote_url(name);
    assert_eq!(run.count("Uploading LFS objects: 100% (1/1)"), 0, "{run}");
    let locks = run
        .output()
        .lines()
        .filter(|l| {
            l.contains(&format!("Authorization error: {url}")) && l.contains("/locks/verify")
        })
        .count();
    assert_eq!(locks, 1, "{run}");
    assert_eq!(
        run.count(&format!("batch response: Authorization error: {url}")),
        1,
        "{run}"
    );
    assert_fills(&run, 2, 0);
    t.assert_server_objects(name, &[], &[&oid("a")]);
}

/// With 401s instead, each API asks again until it reaches the limit on
/// authentication attempts. The first locking request has no credentials,
/// so it doesn't ask or count toward the limit.
#[test]
fn credentials_with_usehttppath_with_wrong_password_and_401_response() {
    let t = Test::new();
    let name = "httppath-bad-password-401-unauth";
    t.write_creds(&format!("127.0.0.1--{name}"), ":path:wrong");
    let branch = "with-path-wrong-pass-401-unauth";
    let repo = branch_with_file(&t, name, branch, branch, ("a.dat", "a"));

    let run = traced(&repo, &["push", "origin", branch], &[]);
    assert_too_many_attempts(&run);
    assert_fills(&run, 6, 0);
    t.assert_server_objects(name, &[], &[&oid("a")]);
}

#[test]
fn credentials_with_usehttppath_with_correct_password() {
    let t = Test::new();
    let name = "t-credentials";
    t.write_creds(&format!("127.0.0.1--{name}"), &format!(":path:{name}"));
    let branch = "with-path-correct-pass";
    let repo = branch_with_file(&t, name, branch, branch, ("b.dat", "b"));

    let run = traced(&repo, &["push", "origin", branch], &[]);
    assert_pushed_with_path(run, name);
}

/// With `LFS_TEST_CREDS_WWWAUTH` set to `required`, the helper fails
/// unless it gets the server's `WWW-Authenticate` header.
#[test]
fn credentials_send_wwwauth_by_default() {
    let t = Test::new();
    // Git before 2.41 doesn't send `wwwauth[]` to the helper for its own
    // push, as upstream's test notes.
    if t.git_version() < (2, 41) {
        return;
    }
    let name = "t-credentials-wwwauth-required";
    t.write_creds(&format!("127.0.0.1--{name}"), &format!(":path:{name}"));
    let repo = branch_with_file(&t, name, name, "new-branch", ("b.dat", "b"));

    let env = [("LFS_TEST_CREDS_WWWAUTH", "required")];
    let run = traced(&repo, &["push", "origin", "new-branch"], &env);
    assert_pushed_with_path(run, name);
}

/// With `LFS_TEST_CREDS_WWWAUTH` set to `forbidden`, the helper fails when
/// it gets the header.
#[test]
fn credentials_sends_wwwauth_and_fails_with_finicky_helper() {
    let t = Test::new();
    // Git before 2.41 doesn't send `wwwauth[]` to the helper for its own
    // push, as upstream's test notes.
    if t.git_version() < (2, 41) {
        return;
    }
    let name = "t-credentials-wwwauth-forbidden-finicky";
    t.write_creds(&format!("127.0.0.1--{name}"), &format!(":path:{name}"));
    let repo = branch_with_file(&t, name, name, "new-branch", ("b.dat", "b"));

    let env = [("LFS_TEST_CREDS_WWWAUTH", "forbidden")];
    let run = traced(&repo, &["push", "origin", "new-branch"], &env);
    assert_fills(&run, 2, 0);
}

#[test]
fn credentials_skips_wwwauth_with_option() {
    let t = Test::new();
    let name = "t-credentials-wwwauth-skip";
    t.git_config_global(
        &format!("credential.{}.skipwwwauth", t.server().url()),
        "true",
    );
    t.write_creds(&format!("127.0.0.1--{name}"), &format!(":path:{name}"));
    let repo = branch_with_file(&t, name, name, "new-branch", ("b.dat", "b"));

    let env = [("LFS_TEST_CREDS_WWWAUTH", "forbidden")];
    let run = traced(&repo, &["push", "origin", "new-branch"], &env);
    assert_pushed_with_path(run, name);
}

#[test]
fn credentials_can_authenticate_with_bearer_auth() {
    let t = Test::new();
    if !git_has_capabilities(&t, false) {
        return;
    }
    let name = "auth-bearer-token";
    t.write_creds(&format!("127.0.0.1--{name}"), "Bearer::token");
    let repo = branch_with_file(&t, name, name, "new-branch", ("b.dat", "b"));

    let run = traced(&repo, &["push", "origin", "new-branch"], &[])
        .has("Uploading LFS objects: 100% (1/1), 1 B");
    assert_fills(&run, 1, 1);
}

/// The entry with an empty match state must come after the others, or it
/// would match every request.
#[test]
fn credentials_can_authenticate_with_multistage_auth() {
    let t = Test::new();
    if !git_has_capabilities(&t, true) {
        return;
    }
    let name = "auth-multistage-token";
    t.write_creds(
        &format!("127.0.0.1--{name}"),
        "Multistage::cred2of2:state1:state2:\nMultistage::cred1of2::state1:true\n",
    );
    let repo = branch_with_file(&t, name, name, "new-branch", ("b.dat", "b"));

    let run = traced(&repo, &["push", "origin", "new-branch"], &[])
        .has("Uploading LFS objects: 100% (1/1), 1 B");
    assert_fills(&run, 2, 1);
    assert_no_rejects(&run);
}

/// A helper that keeps going from `state1` back to `state1` never gets
/// past the first stage.
#[test]
fn credentials_with_multistage_auth_loop_fails() {
    let t = Test::new();
    if !git_has_capabilities(&t, true) {
        return;
    }
    let name = "auth-multistage-loop";
    t.write_creds(
        &format!("127.0.0.1--{name}"),
        "Multistage::cred1of2:state1:state1:true\nMultistage::cred1of2::state1:true\n",
    );
    let repo = branch_with_file(&t, name, name, "new-branch", ("b.dat", "b"));

    let run = traced(&repo, &["push", "origin", "new-branch"], &[]);
    assert_too_many_attempts(&run);
    assert_eq!(run.count("Authorization: Multistage cred1"), 6, "{run}");
    assert_fills(&run, 6, 0);
    assert_no_rejects(&run);
    t.assert_server_objects(name, &[], &[&oid("b")]);
}

/// Four stages are more than the attempt limit allows, and each API starts
/// again from the first stage.
#[test]
fn credentials_with_multistage_auth_above_limit_fails_and_resets() {
    let t = Test::new();
    if !git_has_capabilities(&t, true) {
        return;
    }
    let name = "auth-multistage-limit-reset";
    t.write_creds(
        &format!("127.0.0.1--{name}"),
        "Multistage::cred4of4:state3:state4:true\n\
         Multistage::cred3of4:state2:state3:true\n\
         Multistage::cred2of4:state1:state2:true\n\
         Multistage::cred1of4::state1:true\n",
    );
    let repo = branch_with_file(&t, name, name, "new-branch", ("b.dat", "b"));

    let run = traced(&repo, &["push", "origin", "new-branch"], &[]);
    assert_too_many_attempts(&run);
    for (cred, count) in [
        ("cred1of4", 2),
        ("cred2of4", 2),
        ("cred3of4", 2),
        ("cred4of4", 0),
    ] {
        let header = format!("Authorization: Multistage {cred}");
        assert_eq!(run.count(&header), count, "{cred}\n{run}");
    }
    assert_fills(&run, 6, 0);
    assert_no_rejects(&run);
    t.assert_server_objects(name, &[], &[&oid("b")]);
}

/// The helper itself, through `git credential fill`.
#[test]
fn git_credential() {
    let t = Test::new();
    t.write_creds("credential-test.com", ":git:server");
    t.write_creds("credential-test.com--some-path", ":git:path");
    t.write_creds(
        "example.com",
        "Multistage::bazquux:state1:state2:\nMultistage::foobar::state1:true",
    );
    let repo = t.init("empty");
    let fill = |input: &str, expected: &str| {
        let run = repo
            .command("git")
            .args(["credential", "fill"])
            .stdin(input)
            .run()
            .ok();
        assert_eq!(run.stdout().trim_end(), expected, "{run}");
    };

    fill(
        "protocol=http\nhost=credential-test.com\npath=some/path\n",
        "protocol=http\nhost=credential-test.com\npath=some/path\n\
         username=git\npassword=path",
    );
    repo.git(["config", "credential.useHttpPath", "false"]).ok();
    fill(
        "protocol=http\nhost=credential-test.com\n",
        "protocol=http\nhost=credential-test.com\nusername=git\npassword=server",
    );
    fill(
        "protocol=http\nhost=credential-test.com\npath=some/path\n",
        "protocol=http\nhost=credential-test.com\nusername=git\npassword=server",
    );

    if !git_has_capabilities(&t, true) {
        return;
    }
    fill(
        "capability[]=authtype\ncapability[]=state\nprotocol=http\nhost=example.com\n",
        "capability[]=authtype\ncapability[]=state\nauthtype=Multistage\n\
         credential=foobar\nprotocol=http\nhost=example.com\ncontinue=1\n\
         state[]=lfstest:state1",
    );
    fill(
        "capability[]=authtype\ncapability[]=state\nprotocol=http\nhost=example.com\n\
         state[]=lfstest:state1\n",
        "capability[]=authtype\ncapability[]=state\nauthtype=Multistage\n\
         credential=bazquux\nprotocol=http\nhost=example.com\n\
         state[]=lfstest:state2",
    );
}

/// A clone of a new remote `name` in `dir`, with `a.dat` committed and the
/// remote `netrc` pointing at the server by its host name, which `.netrc`
/// in the home directory has credentials for.
fn netrc_repo<'a>(t: &'a Test, netrc: &str, name: &str, dir: &str) -> Repo<'a> {
    std::fs::write(t.home().join(".netrc"), netrc).unwrap();
    t.remote(name);
    let repo = t.clone(name, dir);
    // With the IP address, the helper's credentials would get in the way.
    let url = format!("{}/netrctest", t.localhost_url());
    repo.git(["remote", "add", "netrc", &url]).ok();
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "push a\n");
    repo.git(["add", ".gitattributes", "a.dat"]).ok();
    repo.git(["commit", "-m", "add a.dat"]).ok();
    repo
}

/// Check that `git lfs push netrc main` uploads with the `.netrc`
/// credentials, filling and approving them once for each API.
#[track_caller]
fn assert_netrc_push(repo: &Repo) {
    let run = repo
        .lfs_command()
        .args(["push", "netrc", "main"])
        .env("GIT_TRACE", "1")
        .env("SSH_ASKPASS", "")
        .merged()
        .run()
        .has("Uploading LFS objects: 100% (1/1), 7 B");
    assert_eq!(run.count("netrc: git credential"), 4, "{run}");
    assert_eq!(run.count("netrc: git credential fill"), 2, "{run}");
    assert_eq!(run.count("netrc: git credential approve"), 2, "{run}");
}

#[test]
fn credentials_from_netrc() {
    let t = Test::new();
    let netrc = "machine localhost\nlogin netrcuser\npassword netrcpass\n";
    let repo = netrc_repo(&t, netrc, "netrctest-.netrc", "netrctest-.netrc-assert");
    assert_netrc_push(&repo);
}

/// When `.netrc` has several logins for a host, the username in the URL picks
/// one.
#[test]
fn credentials_from_netrc_for_the_username_in_the_url() {
    let t = Test::new();
    let netrc = "machine localhost login other password badpass\n\
                 machine localhost login netrcuser password netrcpass\n";
    let repo = netrc_repo(&t, netrc, "netrctest", "netrc-username");
    let url = format!("{}/netrctest", t.localhost_url()).replacen("://", "://netrcuser@", 1);
    repo.git(["remote", "set-url", "netrc", &url]).ok();
    assert_netrc_push(&repo);
}

#[test]
fn credentials_from_netrc_with_unknown_keyword() {
    let t = Test::new();
    let netrc = "machine localhost\nlogin netrcuser\nnot-a-key something\npassword netrcpass\n";
    let repo = netrc_repo(&t, netrc, "netrctest", "repo2");
    assert_netrc_push(&repo);
}

#[test]
fn credentials_from_netrc_with_bad_password() {
    let t = Test::new();
    let netrc = "machine localhost\nlogin netrcuser\npassword badpass\n";
    let repo = netrc_repo(&t, netrc, "netrctest", "repo3");
    let run = repo
        .command("git")
        .args(["push", "netrc", "main"])
        .env("SSH_ASKPASS", "")
        .merged()
        .run();
    assert_eq!(
        run.count("Uploading LFS objects: 100% (1/1), 7 B"),
        0,
        "{run}"
    );
}

/// When the `.netrc` password is rejected, the credential helpers are
/// asked next, and their answer is cached for the batch request.
#[test]
fn credentials_with_bad_netrc_creds_will_retry() {
    let t = Test::new();
    let netrc = "machine localhost\nlogin netrcuser\npassword badpassretry\n";
    let repo = netrc_repo(&t, netrc, "netrctest", "repo4");
    let run = repo
        .command("git")
        .args(["push", "netrc", "main"])
        .env("GIT_TRACE", "1")
        .env("SSH_ASKPASS", "")
        .env("GIT_ASKPASS", "lfs-askpass")
        .env("LFS_ASKPASS_USERNAME", "netrcuser")
        .env("LFS_ASKPASS_PASSWORD", "netrcpass")
        .merged()
        .run()
        .has("Uploading LFS objects: 100% (1/1), 7 B");
    for (line, count) in [
        ("netrc: git credential fill", 1),
        ("netrc: git credential reject", 1),
        ("creds: git credential fill", 1),
        ("creds: git credential approve", 1),
        ("creds: git credential cache", 1),
    ] {
        assert_eq!(run.count(line), count, "{line}\n{run}");
    }
}

/// Run `git lfs` with `args`, traced, with stderr merged into stdout.
fn lfs_traced(repo: &Repo, args: &[&str]) -> Run {
    repo.lfs_command()
        .args(args)
        .env("GIT_TRACE", "1")
        .merged()
        .run()
}

/// Check that a fetch with credentials in `key`'s URL works, first with
/// the storage endpoint's access mode already known from the push, then
/// with it reset to none.
#[track_caller]
fn assert_good_fetches(t: &Test, repo: &Repo, key: &str, url: &str) {
    repo.remove_local_objects();
    repo.git(["config", key, url]).ok();
    lfs_traced(repo, &["fetch", "--all"]).lacks("HTTP: 401");
    repo.lfs(["fsck"]).ok();

    repo.remove_local_objects();
    let host = t.server().url().trim_start_matches("http://").to_owned();
    let access = format!("lfs.http://{host}/storage/.access");
    repo.git(["config", &access, "None"]).ok();
    // A 401 means the storage endpoint got its own access mode, rather than
    // the API's. A second batch request would mean the retry wasn't done
    // internally.
    lfs_traced(repo, &["fetch", "--all"])
        .has("HTTP: 401")
        .lacks("tq: retrying object");
    repo.lfs(["fsck"]).ok();
}

/// The `requirecreds` repositories need credentials from a URL, here in
/// `lfs.url`.
#[test]
fn credentials_from_lfs_url() {
    let t = Test::new();
    let name = "requirecreds-lfsurl";
    t.remote(name);
    let repo = t.clone(name, name);
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "push a\n");
    repo.git(["add", ".gitattributes", "a.dat"]).ok();
    repo.git(["commit", "-m", "add a.dat"]).ok();

    repo.lfs_command()
        .args(["push", "origin", "main"])
        .merged()
        .run()
        .has("Uploading LFS objects:   0% (0/1), 0 B");

    let host = t.server().url().trim_start_matches("http://").to_owned();
    let good = format!("http://requirecreds:pass@{host}/{name}.git/info/lfs");
    repo.git(["config", "lfs.url", &good]).ok();
    lfs_traced(&repo, &["push", "origin", "main"])
        .has("HTTP: 401")
        .lacks("tq: retrying object")
        .has("Uploading LFS objects:   0% (0/1), 0 B");

    repo.remove_local_objects();
    let bad = format!("http://{host}/{name}.git/info/lfs");
    repo.git(["config", "lfs.url", &bad]).ok();
    repo.lfs_command()
        .args(["fetch", "--all"])
        .merged()
        .run()
        .has("Downloading LFS objects:   0% (0/1), 0 B");

    assert_good_fetches(&t, &repo, "lfs.url", &good);
}

/// The same with credentials in `remote.origin.url`.
#[test]
fn credentials_from_remote_origin_url() {
    let t = Test::new();
    let name = "requirecreds-remoteurl";
    t.remote(name);
    let repo = t.clone(name, name);
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("b.dat", "push b\n");
    repo.git(["add", ".gitattributes", "b.dat"]).ok();
    repo.git(["commit", "-m", "add b.dat"]).ok();

    repo.lfs_command()
        .args(["push", "origin", "main"])
        .merged()
        .run()
        .has("Uploading LFS objects:   0% (0/1), 0 B");

    let host = t.server().url().trim_start_matches("http://").to_owned();
    let good = format!("http://requirecreds:pass@{host}/{name}.git");
    repo.git(["config", "remote.origin.url", &good]).ok();
    lfs_traced(&repo, &["push", "origin", "main"])
        .has("HTTP: 401")
        .lacks("tq: retrying object")
        .has("Uploading LFS objects: 100% (1/1), 7 B");

    // Without credentials, the fetch fails before it shows progress.
    repo.remove_local_objects();
    let bad = format!("http://{host}/{name}.git");
    repo.git(["config", "remote.origin.url", &bad]).ok();
    repo.lfs(["fetch", "--all"]);

    assert_good_fetches(&t, &repo, "remote.origin.url", &good);
}

/// The credential helper's stderr reaches the user, as it does from Git.
///
/// Reading it instead would also wait on any process that keeps it open, such
/// as the daemon `git credential-cache` starts.
#[test]
fn credential_helper_stderr_passes_through() {
    let t = Test::new();
    let name = "helper-stderr";
    t.remote(name);
    let repo = t.clone(name, name);
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "a");
    repo.git(["add", ".gitattributes", "a.dat"]).ok();
    repo.git(["commit", "-m", "add a.dat"]).ok();

    repo.lfs(["push", "origin", "main"])
        .ok()
        .has("CREDS SEND: password=pass")
        .has("CREDS received command: store (ignored)");
}

/// Without a remote on the command line, the credential query is for the
/// default remote's URL, as Git's own is, not for the LFS endpoint.
#[test]
fn credentials_query_uses_the_default_remote_url() {
    let t = Test::new();
    let name = "creds-default-remote";
    let repo = t.remote_with_file(name, "a.dat");
    repo.git(["config", "credential.useHttpPath", "true"]).ok();
    repo.remove_local_objects();

    let run = lfs_traced(&repo, &["fetch"]).ok();
    let host = t.server().url().trim_start_matches("http://").to_owned();
    let fill = format!(r#"creds: git credential fill ("http", "{host}", "{name}")"#);
    assert_eq!(run.count(&fill), 1, "{run}");
    assert_eq!(run.count("CREDS RECV: username="), 0, "{run}");
    repo.assert_local_object(&oid("a.dat\n"), 6);
}

/// A username in the remote's URL is sent with the credential query, to get
/// that user's password. One in `lfs.url` isn't, when the remote's URL is on
/// the same host.
#[test]
fn credentials_query_sends_the_username_from_the_url() {
    let t = Test::new();
    let name = "creds-username-in-url";
    let repo = t.remote_with_file(name, "a.dat");
    let host = t.server().url().trim_start_matches("http://").to_owned();

    repo.remove_local_objects();
    let with_user = format!("http://user@{host}/{name}");
    repo.git(["config", "remote.origin.url", &with_user]).ok();
    let run = lfs_traced(&repo, &["fetch"]).ok();
    assert_eq!(run.count("CREDS RECV: username=user"), 1, "{run}");
    repo.assert_local_object(&oid("a.dat\n"), 6);

    repo.remove_local_objects();
    repo.git(["config", "remote.origin.url", &t.remote_url(name)])
        .ok();
    let lfs_url = format!("http://user@{host}/{name}.git/info/lfs");
    repo.git(["config", "lfs.url", &lfs_url]).ok();
    let run = lfs_traced(&repo, &["fetch"]).ok();
    assert_eq!(run.count("CREDS RECV: username="), 0, "{run}");
    repo.assert_local_object(&oid("a.dat\n"), 6);
}

/// Once the endpoint's access is known to be `basic`, credentials are sent with
/// the first request, with no 401 first.
#[test]
fn credentials_are_sent_up_front_with_basic_access() {
    let t = Test::new();
    let name = "creds-up-front";
    // The push stores the access mode.
    let repo = t.remote_with_file(name, "a.dat");
    let access = format!("lfs.{}.access", t.endpoint(name));
    let stored = repo.git(["config", &access]).ok().stdout();
    assert_eq!(stored.trim(), "basic");

    repo.remove_local_objects();
    let run = lfs_traced(&repo, &["fetch"]).ok();
    assert_eq!(run.count("HTTP: 401"), 0, "{run}");
    assert_fills(&run, 1, 1);
    repo.assert_local_object(&oid("a.dat\n"), 6);

    // Without the setting, the server's 401 comes first.
    repo.git(["config", "--unset", &access]).ok();
    repo.remove_local_objects();
    let run = lfs_traced(&repo, &["fetch"]).ok();
    assert_eq!(run.count("HTTP: 401"), 1, "{run}");
    assert_fills(&run, 1, 1);
}

/// With `useHttpPath`, the helper gets a path whose percent escapes decode to
/// bytes that aren't UTF-8 as those bytes, as Git and upstream send it.
#[cfg(unix)]
#[test]
fn credentials_with_a_path_that_is_not_utf8() {
    use std::os::unix::fs::PermissionsExt;

    let t = Test::new();
    let name = "creds-path-not-utf8";
    t.remote(name);
    let repo = t.clone(name, name);
    let seen = repo.path().with_file_name(format!("{name}-seen"));
    let helper = repo.path().with_file_name(format!("{name}-helper"));
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\n[ \"$1\" = get ] || exit 0\ncat >> '{}'\necho username=user\necho password=pass\n",
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    repo.git(["config", "credential.helper", ""]).ok();
    repo.git([
        "config",
        "--add",
        "credential.helper",
        &helper.display().to_string(),
    ])
    .ok();
    repo.git(["config", "credential.useHttpPath", "true"]).ok();
    // Upstream asks for the remote's credentials when the LFS server is
    // on the same host.
    let url = format!("{}/{name}%FF", t.server().url());
    repo.git(["config", "remote.origin.url", &url]).ok();
    let lfs_url = format!("{url}.git/info/lfs");
    repo.git(["config", &format!("lfs.{lfs_url}.access"), "basic"])
        .ok();
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "a");
    repo.commit_all("add a.dat");

    // Only the query matters, not whether the push succeeds.
    repo.lfs(["push", "origin", "main"]);

    let seen = std::fs::read(&seen).unwrap();
    let want = [&b"path="[..], name.as_bytes(), b"\xff\n"].concat();
    assert!(
        seen.windows(want.len()).any(|w| w == want),
        "{}",
        String::from_utf8_lossy(&seen)
    );
}

/// The `requirecreds` repositories get their credentials from the helper
/// when no URL has them, for the batch API and for storage, and the helper
/// is told they worked.
#[test]
fn credentials_from_the_helper_for_storage() {
    let t = Test::new();
    let name = "requirecreds-helper";
    t.remote(name);
    let repo = t.clone(name, name);
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "push a\n");
    repo.commit_all("add a.dat");
    t.write_creds("127.0.0.1", ":requirecreds:pass");

    let run = lfs_traced(&repo, &["push", "origin", "main"]).ok();
    t.assert_server_objects(name, &[&oid("push a\n")], &[]);
    assert!(run.count("creds: git credential approve") > 0, "{run}");

    repo.remove_local_objects();
    let host = t.server().url().trim_start_matches("http://").to_owned();
    let access = format!("lfs.http://{host}/storage/.access");
    repo.git(["config", &access, "None"]).ok();
    lfs_traced(&repo, &["fetch", "--all"]).ok().has("HTTP: 401");
    repo.assert_local_object(&oid("push a\n"), 7);
}

/// A wrong password from the helper fails the push. The server answers
/// 403, not 401, so the helper isn't told to forget it, as in upstream.
#[test]
fn wrong_credentials_from_the_helper() {
    let t = Test::new();
    let name = "requirecreds-helper-wrong";
    t.remote(name);
    let repo = t.clone(name, name);
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "push a\n");
    repo.commit_all("add a.dat");
    t.write_creds("127.0.0.1", ":requirecreds:wrong");

    let run = lfs_traced(&repo, &["push", "origin", "main"]);
    assert_ne!(run.code(), Some(0), "{run}");
    assert_eq!(run.count("creds: git credential reject"), 0, "{run}");
    t.assert_server_objects(name, &[], &[&oid("push a\n")]);
}

/// A Git remote on another port of the endpoint's host is another origin,
/// so its `credential.<url>.useHttpPath` doesn't apply to storage requests.
#[test]
fn credentials_for_storage_ignore_remote_on_another_port() {
    let t = Test::new();
    let name = "requirecreds-other-port";
    t.write_creds(
        &format!("127.0.0.1--{name}.git-info-lfs"),
        ":requirecreds:pass",
    );
    let repo = branch_with_file(&t, name, name, "main", ("a.dat", "a"));
    let endpoint = format!("{}/{name}.git/info/lfs", t.server().url());
    repo.git(["config", "lfs.url", &endpoint]).ok();
    repo.git(["config", "lfs.locksverify", "false"]).ok();
    let other = "http://127.0.0.1:1";
    repo.git(["config", "remote.origin.url", &format!("{other}/{name}")])
        .ok();
    repo.git([
        "config",
        &format!("credential.{other}.useHttpPath"),
        "false",
    ])
    .ok();

    repo.lfs(["push", "origin", "main"])
        .ok()
        .has("Uploading LFS objects: 100% (1/1), 1 B");
    t.assert_server_objects(name, &[&oid("a")], &[]);
}

/// A batch request redirected to another host gets that host's
/// credentials, as in upstream since #3028. `localhost` redirects to
/// 127.0.0.1, which wants `user:pass`, and has credentials of its own.
#[test]
fn credentials_for_the_host_a_request_is_redirected_to() {
    let t = Test::new();
    let name = "redirect-credentials";
    let repo = t.remote_and_clone(name);
    repo.lfs(["track", "*.dat"]).ok();
    repo.write("a.dat", "redirected");
    repo.git(["add", ".gitattributes", "a.dat"]).ok();
    repo.git(["commit", "-m", "initial commit"]).ok();
    t.write_creds("localhost", ":someone:else");
    let url = format!("{}/redirect307/abs/{name}.git/info/lfs", t.localhost_url());
    repo.git(["config", "lfs.url", &url]).ok();

    repo.lfs(["push", "origin", "main"]).ok();
    t.assert_server_objects(name, &[&oid("redirected")], &[]);
}
