//! Tests of [`GitCredentialHelper`] against a fake `git`.
//!
//! The fake is a shell script that prints canned credentials for `fill`,
//! exits with 128 as Git does when it has none, or records its input for
//! the test to check. That way no credential helper has to be configured
//! on the test machine. These run on Unix only.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use git_lfs_creds::{
    CommandFailure, Credentials, FillContext, GitCredentialHelper, Helper, HelperError, Query,
};
use tempfile::TempDir;

/// Write a script that runs `body` to `dir/git`, and return its path
/// for [`GitCredentialHelper::with_program`].
fn install_fake_git(dir: &Path, body: &str) -> String {
    let path = dir.join("git");
    let mut f = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o755)
        .open(&path)
        .unwrap();
    f.write_all(body.as_bytes()).unwrap();
    f.sync_all().unwrap();
    drop(f);
    path.to_string_lossy().into_owned()
}

/// Run `op`, again if it fails with "text file busy" (`ETXTBSY`).
///
/// Linux refuses to run a file that's open for writing. A child that
/// another test's thread starts can hold a copy of the script's handle
/// for a moment after it's closed here.
fn with_etxtbsy_retry<T>(mut op: impl FnMut() -> Result<T, HelperError>) -> Result<T, HelperError> {
    let mut delay_ms = 10;
    for _ in 0..6 {
        match op() {
            Err(HelperError::Command(e)) if matches!(e.failure(), CommandFailure::Spawn(e) if e.raw_os_error() == Some(26)) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                delay_ms *= 2;
            }
            other => return other,
        }
    }
    op()
}

fn q() -> Query {
    Query::new("https", "git.example.com", "")
}

#[test]
fn fill_parses_credentials_from_fake_git() {
    let tmp = TempDir::new().unwrap();
    // The fake `git` ignores stdin and prints a canned response.
    let git = install_fake_git(
        tmp.path(),
        "#!/bin/sh\n\
         cat > /dev/null\n\
         printf 'protocol=https\\nhost=git.example.com\\nusername=alice\\npassword=hunter2\\n'\n",
    );
    let h = GitCredentialHelper::new().with_program(git);
    assert_eq!(
        with_etxtbsy_retry(|| h.fill(&q())).unwrap(),
        Some(Credentials::new("alice", "hunter2")),
    );
}

#[test]
fn fill_returns_none_when_git_exits_128() {
    let tmp = TempDir::new().unwrap();
    let git = install_fake_git(
        tmp.path(),
        "#!/bin/sh\n\
         cat > /dev/null\n\
         exit 128\n",
    );
    let h = GitCredentialHelper::new().with_program(git);
    assert_eq!(with_etxtbsy_retry(|| h.fill(&q())).unwrap(), None);
}

#[test]
fn fill_writes_protocol_host_to_stdin() {
    let tmp = TempDir::new().unwrap();
    let input_log = tmp.path().join("input").to_string_lossy().into_owned();
    let git = install_fake_git(
        tmp.path(),
        &format!(
            "#!/bin/sh\n\
             cat > {input_log}\n\
             printf 'username=u\\npassword=p\\n'\n",
        ),
    );
    let h = GitCredentialHelper::new().with_program(git);
    with_etxtbsy_retry(|| h.fill(&q())).unwrap();

    let captured = fs::read_to_string(&input_log).unwrap();
    assert!(captured.contains("protocol=https\n"));
    assert!(captured.contains("host=git.example.com\n"));
    // Trailing blank line per git-credential protocol.
    assert!(captured.ends_with("\n\n"));
}

#[test]
fn approve_passes_credentials_to_git() {
    let tmp = TempDir::new().unwrap();
    let input_log = tmp.path().join("input").to_string_lossy().into_owned();
    let git = install_fake_git(tmp.path(), &format!("#!/bin/sh\ncat > {input_log}\n"));
    let h = GitCredentialHelper::new().with_program(git);
    with_etxtbsy_retry(|| h.approve(&q(), &Credentials::new("alice", "hunter2"))).unwrap();

    let captured = fs::read_to_string(&input_log).unwrap();
    assert!(captured.contains("username=alice\n"));
    assert!(captured.contains("password=hunter2\n"));
}

#[test]
fn nonzero_exit_other_than_128_is_an_error() {
    let tmp = TempDir::new().unwrap();
    let git = install_fake_git(tmp.path(), "#!/bin/sh\ncat > /dev/null\nexit 1\n");
    let h = GitCredentialHelper::new().with_program(git);
    assert!(with_etxtbsy_retry(|| h.fill(&q())).is_err());
}

#[test]
fn fill_with_context_sends_the_username() {
    let tmp = TempDir::new().unwrap();
    let input_log = tmp.path().join("input").to_string_lossy().into_owned();
    let git = install_fake_git(
        tmp.path(),
        &format!("#!/bin/sh\ncat > {input_log}\nprintf 'username=bob\\npassword=p\\n'\n"),
    );
    let h = GitCredentialHelper::new().with_program(git);
    let mut ctx = FillContext::default();
    ctx.username = Some("bob".into());
    assert_eq!(
        with_etxtbsy_retry(|| h.fill_with_context(&q(), &ctx)).unwrap(),
        Some(Credentials::new("bob", "p")),
    );
    let captured = fs::read_to_string(&input_log).unwrap();
    assert!(captured.contains("username=bob\n"), "{captured}");
}

#[test]
fn carriage_return_is_sent_only_without_protection() {
    let tmp = TempDir::new().unwrap();
    let git = install_fake_git(
        tmp.path(),
        "#!/bin/sh\ncat > /dev/null\nprintf 'username=u\\npassword=p\\n'\n",
    );
    let q = Query::new("https", "git.example.com", "repo\r");
    let protected = GitCredentialHelper::new().with_program(git.clone());
    assert!(matches!(
        protected.fill(&q),
        Err(HelperError::InvalidValue { .. })
    ));
    let unprotected = GitCredentialHelper::new()
        .with_program(git)
        .with_protect_protocol(false);
    assert!(
        with_etxtbsy_retry(|| unprotected.fill(&q))
            .unwrap()
            .is_some()
    );
}
