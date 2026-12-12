//! `t-env.sh`.
//!
//! Like the shell tests, these compare the lines of `git lfs env` in any
//! order, without blank lines or `GIT_EXEC_PATH`. The `GIT_*` lines come
//! from running `env` with the same environment, as the shell tests do.
//!
//! "env with multiple ssh remotes" shows the `GIT_SSH` every test runs
//! with, `lfs-ssh-echo`, but never runs it.
//!
//! "env with ipv6 ssh remotes" isn't from the shell suite. Upstream can't
//! read such URLs, though Git can.

use std::path::{Path, PathBuf};

use crate::harness::{Repo, Test};

/// The shell suite sets this for every test. `git lfs env` should leave it
/// out despite the `GIT_` in its name and value.
const TEST_GIT_EXAMPLE: (&str, &str) = ("TEST_GIT_EXAMPLE", "GIT_EXAMPLE");

/// The settings `git lfs env` shows, with their defaults, in its order.
const SETTINGS: [(&str, &str); 17] = [
    ("ConcurrentTransfers", "8"),
    ("TusTransfers", "false"),
    ("BasicTransfersOnly", "false"),
    ("SkipDownloadErrors", "false"),
    ("FetchRecentAlways", "false"),
    ("FetchRecentRefsDays", "7"),
    ("FetchRecentCommitsDays", "0"),
    ("FetchRecentRefsIncludeRemotes", "true"),
    ("PruneOffsetDays", "3"),
    ("PruneVerifyRemoteAlways", "false"),
    ("PruneVerifyUnreachableAlways", "false"),
    ("PruneRemoteName", "origin"),
    ("AccessDownload", "none"),
    ("AccessUpload", "none"),
    ("DownloadTransfers", "basic,lfs-standalone-file,ssh"),
    ("UploadTransfers", "basic,lfs-standalone-file,ssh"),
    ("LocalReferenceDirs", ""),
];

/// Where `git lfs env` finds the repository.
pub(crate) enum Layout<'a> {
    /// A working tree, if any, and the Git directory.
    Repo(Option<&'a Path>, &'a Path),
    /// A linked worktree, its Git directory, and the main one, which
    /// stores the objects.
    Linked(&'a Path, &'a Path, &'a Path),
    /// No repository, so the paths are relative or empty.
    Outside,
}

/// What one run of `git lfs env` should print.
pub(crate) struct Expected<'a> {
    cwd: &'a Path,
    env: Vec<(&'a str, String)>,
    layout: Layout<'a>,
    endpoints: Vec<String>,
    settings: Vec<(&'a str, &'a str)>,
    /// Whether the filter settings can be read. They print as `""` when
    /// they can't.
    filters: bool,
}

impl<'a> Expected<'a> {
    pub(crate) fn new(cwd: &'a Path, layout: Layout<'a>) -> Self {
        Self {
            cwd,
            env: Vec::new(),
            layout,
            endpoints: Vec::new(),
            settings: Vec::new(),
            filters: true,
        }
    }

    pub(crate) fn env(mut self, key: &'a str, value: impl Into<String>) -> Self {
        self.env.push((key, value.into()));
        self
    }

    pub(crate) fn endpoint(mut self, line: impl Into<String>) -> Self {
        self.endpoints.push(line.into());
        self
    }

    fn setting(mut self, key: &'a str, value: &'a str) -> Self {
        self.settings.push((key, value));
        self
    }

    /// The lines `git lfs env` should print, sorted.
    fn lines(&self, t: &Test) -> Vec<String> {
        let mut lines = Vec::new();
        let run = |program: &str, args: &[&str]| {
            self.command(t, program)
                .args(args)
                .run()
                .ok()
                .stdout()
                .trim_end()
                .to_owned()
        };
        lines.push(run(
            &crate::harness::git_lfs().to_string_lossy(),
            &["version"],
        ));
        lines.push(run("git", &["version"]));
        if crate::harness::gitoxide() {
            lines.push("GitBackend=gitoxide".to_owned());
        }
        lines.extend(self.endpoints.iter().cloned());
        let path = |p: PathBuf| p.to_string_lossy().into_owned();
        let (work, git, common, storage, media, temp) = match &self.layout {
            Layout::Repo(work, git) => (
                work.map(|w| path(canonical(w))).unwrap_or_default(),
                path(canonical(git)),
                path(canonical(git)),
                path(canonical(git).join("lfs")),
                path(canonical(git).join("lfs/objects")),
                path(canonical(git).join("lfs/tmp")),
            ),
            Layout::Linked(work, git, common) => (
                path(canonical(work)),
                path(canonical(git)),
                path(canonical(common)),
                path(canonical(common).join("lfs")),
                path(canonical(common).join("lfs/objects")),
                path(canonical(common).join("lfs/tmp")),
            ),
            Layout::Outside => (
                String::new(),
                String::new(),
                String::new(),
                "lfs".into(),
                "lfs/objects".into(),
                "lfs/tmp".into(),
            ),
        };
        lines.push(format!("LocalWorkingDir={work}"));
        lines.push(format!("LocalGitDir={git}"));
        lines.push(format!("LocalGitStorageDir={common}"));
        lines.push(format!("LocalMediaDir={media}"));
        lines.push(format!("TempDir={temp}"));
        lines.push(format!("LfsStorageDir={storage}"));
        for (key, default) in SETTINGS {
            let value = self
                .settings
                .iter()
                .find(|(k, _)| *k == key)
                .map_or(default, |(_, v)| *v);
            lines.push(format!("{key}={value}"));
        }
        let env = run("env", &[]);
        lines.extend(
            env.lines()
                .filter(|l| l.starts_with("GIT_"))
                .map(str::to_owned),
        );
        for (key, value) in [
            ("process", "git-lfs filter-process"),
            ("smudge", "git-lfs smudge -- %f"),
            ("clean", "git-lfs clean -- %f"),
        ] {
            let value = if self.filters { value } else { "" };
            lines.push(format!("git config filter.lfs.{key} = \"{value}\""));
        }
        sorted(lines.join("\n").as_str())
    }

    /// A command that runs `program` with this run's directory and
    /// environment.
    fn command(&self, t: &Test, program: &str) -> crate::harness::Cmd {
        let mut cmd = t
            .command(self.cwd, program)
            .env(TEST_GIT_EXAMPLE.0, TEST_GIT_EXAMPLE.1);
        for (key, value) in &self.env {
            cmd = cmd.env(key, value);
        }
        cmd
    }

    /// The lines `git lfs env` prints, sorted.
    fn actual(&self, t: &Test) -> Vec<String> {
        let run = self
            .command(t, &crate::harness::git_lfs().to_string_lossy())
            .args(["env"])
            .run()
            .ok();
        sorted(&run.stdout())
    }

    /// Check that `git lfs env` prints what it should.
    #[track_caller]
    pub(crate) fn check(&self, t: &Test) {
        assert_eq!(self.actual(t), self.lines(t), "in {}", self.cwd.display());
    }
}

/// The lines of `text`, without blank ones or `GIT_EXEC_PATH`, sorted.
fn sorted(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("GIT_EXEC_PATH="))
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap()
}

/// A repository `name` with `remotes` added, as (name, remote repository)
/// pairs.
fn with_remotes<'a>(t: &'a Test, name: &str, remotes: &[(&str, &str)]) -> Repo<'a> {
    let repo = t.init(name);
    for (remote, target) in remotes {
        repo.git(["remote", "add", remote, &t.remote_url(target)])
            .ok();
    }
    repo
}

/// The endpoint line for `remote`, `origin` without a name.
fn endpoint(remote: &str, url: &str) -> String {
    if remote == "origin" {
        format!("Endpoint={url} (auth=none)")
    } else {
        format!("Endpoint ({remote})={url} (auth=none)")
    }
}

/// Check `git lfs env` in `repo` with `endpoints` and `settings`, at its
/// top and in its `.git` directory, which has no working tree.
#[track_caller]
fn check_top_and_git_dir(t: &Test, repo: &Repo, endpoints: &[String], settings: &[(&str, &str)]) {
    let git_dir = repo.path().join(".git");
    for (cwd, work) in [(repo.path(), Some(repo.path())), (git_dir.as_path(), None)] {
        let mut expected = Expected::new(cwd, Layout::Repo(work, &git_dir));
        for line in endpoints {
            expected = expected.endpoint(line.clone());
        }
        for (key, value) in settings {
            expected = expected.setting(key, value);
        }
        expected.check(t);
    }
}

#[test]
fn env_with_no_remote() {
    let t = Test::new();
    let repo = t.init("env-no-remote");
    let git_dir = repo.path().join(".git");
    Expected::new(repo.path(), Layout::Repo(Some(repo.path()), &git_dir)).check(&t);
}

#[test]
fn env_with_origin_remote() {
    let t = Test::new();
    let repo = with_remotes(&t, "env-origin-remote", &[("origin", "env-origin-remote")]);
    let origin = endpoint("origin", &t.endpoint("env-origin-remote"));
    check_top_and_git_dir(&t, &repo, &[origin], &[]);
}

#[test]
fn env_with_multiple_remotes() {
    let t = Test::new();
    let repo = with_remotes(
        &t,
        "env-multiple-remotes",
        &[
            ("origin", "env-origin-remote"),
            ("other", "env-other-remote"),
        ],
    );
    let endpoints = [
        endpoint("origin", &t.endpoint("env-origin-remote")),
        endpoint("other", &t.endpoint("env-other-remote")),
    ];
    check_top_and_git_dir(&t, &repo, &endpoints, &[]);
}

#[test]
fn env_with_other_remote() {
    let t = Test::new();
    let repo = with_remotes(&t, "env-other-remote", &[("other", "env-other-remote")]);
    let other = endpoint("other", &t.endpoint("env-other-remote"));
    check_top_and_git_dir(&t, &repo, &[other], &[]);
}

/// Two remotes, with `config` set in the repository.
fn two_remotes_with<'a>(t: &'a Test, name: &str, config: &[(&str, &str)]) -> Repo<'a> {
    let repo = with_remotes(
        t,
        name,
        &[
            ("origin", "env-origin-remote"),
            ("other", "env-other-remote"),
        ],
    );
    for (key, value) in config {
        repo.git(["config", key, value]).ok();
    }
    repo
}

#[test]
fn env_with_multiple_remotes_and_lfs_url_config() {
    let t = Test::new();
    let repo = two_remotes_with(
        &t,
        "env-multiple-remotes-with-lfs-url",
        &[("lfs.url", "http://foo/bar")],
    );
    let endpoints = [
        endpoint("origin", "http://foo/bar"),
        endpoint("other", "http://foo/bar"),
    ];
    check_top_and_git_dir(&t, &repo, &endpoints, &[]);
}

/// `lfs.url` wins over each remote's `lfsurl`.
#[test]
fn env_with_multiple_remotes_and_lfs_configs() {
    let t = Test::new();
    let repo = two_remotes_with(
        &t,
        "env-multiple-remotes-lfs-configs",
        &[
            ("lfs.url", "http://foo/bar"),
            ("remote.origin.lfsurl", "http://custom/origin"),
            ("remote.other.lfsurl", "http://custom/other"),
        ],
    );
    let endpoints = [
        endpoint("origin", "http://foo/bar"),
        endpoint("other", "http://foo/bar"),
    ];
    check_top_and_git_dir(&t, &repo, &endpoints, &[]);
}

#[test]
fn env_with_multiple_remotes_and_batch_configs() {
    let t = Test::new();
    let repo = two_remotes_with(
        &t,
        "env-multiple-remotes-lfs-batch-configs",
        &[
            ("lfs.concurrenttransfers", "5"),
            ("remote.origin.lfsurl", "http://foo/bar"),
            ("remote.other.lfsurl", "http://custom/other"),
        ],
    );
    let endpoints = [
        endpoint("origin", "http://foo/bar"),
        endpoint("other", "http://custom/other"),
    ];
    check_top_and_git_dir(&t, &repo, &endpoints, &[("ConcurrentTransfers", "5")]);
}

/// `.lfsconfig` sets the endpoint, but not `lfs.concurrenttransfers`,
/// which isn't safe there. A `.gitconfig` in the working tree is ignored.
#[test]
fn env_with_lfsconfig() {
    let t = Test::new();
    let repo = with_remotes(&t, "env-with-lfsconfig", &[("origin", "env-origin-remote")]);
    repo.write(
        ".lfsconfig",
        "[remote \"origin\"]\n\tlfsurl = http://foobar:8080/\n\
         [lfs]\n     batch = false\n\tconcurrenttransfers = 5\n",
    );
    repo.write(
        ".gitconfig",
        "[remote \"origin\"]\nlfsurl = http://foobar:5050/\n\
         [lfs]\n   batch = true\nconcurrenttransfers = 50\n",
    );
    std::fs::create_dir(repo.path().join("a")).unwrap();
    let git_dir = repo.path().join(".git");

    for cwd in [repo.path().to_owned(), repo.path().join("a")] {
        Expected::new(&cwd, Layout::Repo(Some(repo.path()), &git_dir))
            .endpoint("Endpoint=http://foobar:8080/ (auth=none)")
            .check(&t);
    }
}

#[test]
fn env_with_environment_variables() {
    let t = Test::new();
    let repo = t.init("env-with-envvars");
    std::fs::create_dir_all(repo.path().join("a/b/c")).unwrap();
    let git_dir = canonical(&repo.path().join(".git"));
    let work_tree = canonical(&repo.path().join("a/b"));
    let git_dir_str = git_dir.to_string_lossy().into_owned();
    let work_tree_str = work_tree.to_string_lossy().into_owned();
    let layout = || Layout::Repo(Some(&work_tree), &git_dir);

    // With both set, from anywhere.
    for cwd in [
        t.dir().to_owned(),
        repo.path().to_owned(),
        repo.path().join(".git"),
        repo.path().join("a/b/c"),
    ] {
        Expected::new(&cwd, layout())
            .env("GIT_DIR", &git_dir_str)
            .env("GIT_WORK_TREE", &work_tree_str)
            .check(&t);
    }

    // `a/b` doesn't exist relative to `a/b/c`, so nothing can be read.
    let c = repo.path().join("a/b/c");
    let mut invalid = Expected::new(&c, Layout::Outside)
        .env("GIT_DIR", &git_dir_str)
        .env("GIT_WORK_TREE", "a/b");
    invalid.filters = false;
    invalid.check(&t);

    // GIT_DIR alone, from the working tree's top.
    let b = repo.path().join("a/b");
    Expected::new(&b, layout())
        .env("GIT_DIR", &git_dir_str)
        .check(&t);

    // GIT_WORK_TREE alone, from inside the repository.
    let a = repo.path().join("a");
    Expected::new(&a, layout())
        .env("GIT_WORK_TREE", &work_tree_str)
        .check(&t);
}

#[test]
fn env_with_bare_repo() {
    let t = Test::new();
    t.repo("")
        .git(["init", "--bare", "env-with-bare-repo"])
        .ok();
    let repo = t.repo("env-with-bare-repo");
    Expected::new(repo.path(), Layout::Repo(None, repo.path())).check(&t);
}

#[test]
fn env_with_multiple_ssh_remotes() {
    let t = Test::new();
    let repo = t.init("env-with-ssh");
    repo.git([
        "remote",
        "add",
        "origin",
        "git@git-server.com:user/repo.git",
    ])
    .ok();
    repo.git([
        "remote",
        "add",
        "other",
        "git@other-git-server.com:user/repo.git",
    ])
    .ok();

    let run = repo.lfs(["env"]).ok();

    let stdout = run.stdout();
    let mut actual: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains("Endpoint") || l.contains("SSH="))
        .collect();
    actual.sort();
    let mut expected = vec![
        "Endpoint=https://git-server.com/user/repo.git/info/lfs (auth=none)",
        "  SSH=git@git-server.com:user/repo.git",
        "Endpoint (other)=https://other-git-server.com/user/repo.git/info/lfs (auth=none)",
        "  SSH=git@other-git-server.com:user/repo.git",
        "GIT_SSH=lfs-ssh-echo",
    ];
    expected.sort();
    assert_eq!(actual, expected);
}

#[test]
fn env_with_skip_download_errors() {
    let t = Test::new();
    let repo = t.init("env-with-skip-dl");
    let git_dir = repo.path().join(".git");
    let expected = || Expected::new(repo.path(), Layout::Repo(Some(repo.path()), &git_dir));

    repo.git(["config", "lfs.skipdownloaderrors", "1"]).ok();
    expected().setting("SkipDownloadErrors", "true").check(&t);

    // It's usually off.
    repo.git(["config", "--unset", "lfs.skipdownloaderrors"])
        .ok();
    expected().check(&t);

    // The variable turns it on.
    expected()
        .env("GIT_LFS_SKIP_DOWNLOAD_ERRORS", "1")
        .setting("SkipDownloadErrors", "true")
        .check(&t);
}

#[test]
fn env_with_extra_transfer_methods() {
    let t = Test::new();
    let repo = t.init("env-with-transfers");
    repo.git(["config", "lfs.tustransfers", "true"]).ok();
    repo.git([
        "config",
        "lfs.customtransfer.supertransfer.path",
        "/path/to/something",
    ])
    .ok();
    let git_dir = repo.path().join(".git");

    Expected::new(repo.path(), Layout::Repo(Some(repo.path()), &git_dir))
        .setting("TusTransfers", "true")
        .setting(
            "DownloadTransfers",
            "basic,lfs-standalone-file,ssh,supertransfer",
        )
        .setting(
            "UploadTransfers",
            "basic,lfs-standalone-file,ssh,supertransfer,tus",
        )
        .check(&t);
}

/// Two remotes and a commit, in a repository named `name`.
fn two_remotes_and_commit<'a>(t: &'a Test, name: &str) -> Repo<'a> {
    let repo = two_remotes_with(t, name, &[]);
    repo.write("a.txt", "");
    repo.git(["add", "a.txt"]).ok();
    repo.git(["commit", "-m", "initial commit"]).ok();
    repo
}

/// Check `git lfs env` at the top of `repo`, which has the two remotes,
/// with `env` set.
#[track_caller]
fn check_two_remotes(t: &Test, repo: &Repo, env: &[(&str, &str)]) {
    let git_dir = repo.path().join(".git");
    let mut expected = Expected::new(repo.path(), Layout::Repo(Some(repo.path()), &git_dir))
        .endpoint(endpoint("origin", &t.endpoint("env-origin-remote")))
        .endpoint(endpoint("other", &t.endpoint("env-other-remote")));
    for (key, value) in env {
        expected = expected.env(key, *value);
    }
    expected.check(t);
}

#[test]
fn env_with_multiple_remotes_and_ref() {
    let t = Test::new();
    let repo = two_remotes_and_commit(&t, "env-multiple-remotes-ref");
    check_two_remotes(&t, &repo, &[]);
}

/// A repository whose name has characters outside ASCII, and outside
/// ISO-8859-1, with `LC_ALL` unset.
#[test]
fn env_with_unicode() {
    let t = Test::new();
    let repo = two_remotes_and_commit(&t, "env-d’autre-nom-très-bizarr€");
    let git_dir = repo.path().join(".git");
    let expected = Expected::new(repo.path(), Layout::Repo(Some(repo.path()), &git_dir))
        .endpoint(endpoint("origin", &t.endpoint("env-origin-remote")))
        .endpoint(endpoint("other", &t.endpoint("env-other-remote")));

    let actual = sorted(
        &expected
            .command(&t, &crate::harness::git_lfs().to_string_lossy())
            .env_remove("LC_ALL")
            .args(["env"])
            .run()
            .ok()
            .stdout(),
    );

    assert_eq!(actual, expected.lines(&t));
}

/// With Git's messages possibly in French, and nothing on stderr.
#[test]
fn env_outside_a_repository() {
    let t = Test::new();
    let expected = Expected::new(t.dir(), Layout::Outside).env("LC_ALL", "fr_FR.UTF-8");

    let run = expected
        .command(&t, &crate::harness::git_lfs().to_string_lossy())
        .args(["env"])
        .merged()
        .run()
        .ok();

    assert_eq!(sorted(&run.stdout()), expected.lines(&t));
}

#[test]
fn env_with_duplicate_endpoints() {
    let t = Test::new();
    let repo = two_remotes_and_commit(&t, "env-duplicate-endpoints");
    let env = |repo: &Repo| repo.lfs_command().args(["env"]).merged().run().ok();
    let warned = |run: &crate::harness::Run| {
        run.output()
            .lines()
            .any(|l| l.contains("warning") && l.contains("same alias"))
    };

    // The same alias twice for the same URL is fine.
    repo.append(
        ".git/config",
        "[url \"https://host.example/domain/\"]\n\
         \tinsteadOf = git@host.example:domain/\n\
         [url \"https://host.example/domain/\"]\n\
         \tinsteadOf = git@host.example:domain/\n",
    );
    let run = env(&repo);
    assert!(!warned(&run), "{run}");

    // For another URL, it isn't.
    repo.append(
        ".git/config",
        "[url \"https://somewhere-else.example/domain/\"]\n\
         \tinsteadOf = git@host.example:domain/\n",
    );
    let run = env(&repo);
    assert!(warned(&run), "{run}");
}

/// The fetch and prune settings show their configured values.
#[test]
fn env_shows_fetch_and_prune_settings() {
    let t = Test::new();
    let repo = t.init("env-fetch-prune-settings");
    for (key, value) in [
        ("lfs.fetchrecentalways", "true"),
        ("lfs.fetchrecentrefsdays", "3"),
        ("lfs.fetchrecentcommitsdays", "2"),
        ("lfs.fetchrecentremoterefs", "false"),
        ("lfs.pruneoffsetdays", "9"),
        ("lfs.pruneverifyremotealways", "true"),
        ("lfs.pruneverifyunreachablealways", "true"),
        ("lfs.pruneremotetocheck", "upstream"),
    ] {
        repo.git(["config", key, value]).ok();
    }
    let git_dir = repo.path().join(".git");

    Expected::new(repo.path(), Layout::Repo(Some(repo.path()), &git_dir))
        .setting("FetchRecentAlways", "true")
        .setting("FetchRecentRefsDays", "3")
        .setting("FetchRecentCommitsDays", "2")
        .setting("FetchRecentRefsIncludeRemotes", "false")
        .setting("PruneOffsetDays", "9")
        .setting("PruneVerifyRemoteAlways", "true")
        .setting("PruneVerifyUnreachableAlways", "true")
        .setting("PruneRemoteName", "upstream")
        .check(&t);
}

/// With `lfs.basictransfersonly`, only `basic` is listed.
#[test]
fn env_with_basic_transfers_only() {
    let t = Test::new();
    let repo = t.init("env-basic-transfers-only");
    repo.git(["config", "lfs.basictransfersonly", "true"]).ok();
    let git_dir = repo.path().join(".git");

    Expected::new(repo.path(), Layout::Repo(Some(repo.path()), &git_dir))
        .setting("BasicTransfersOnly", "true")
        .setting("DownloadTransfers", "basic")
        .setting("UploadTransfers", "basic")
        .check(&t);
}

/// SSH remotes with an IPv6 address, in the forms Git accepts. The HTTPS
/// endpoint keeps the address's brackets, and drops the user and the port.
#[test]
fn env_with_ipv6_ssh_remotes() {
    let t = Test::new();
    let repo = t.init("env-with-ipv6-ssh");
    for (remote, url) in [
        ("origin", "ssh://git@[::1]:2222/user/repo.git"),
        ("scp", "git@[::1]:user/repo.git"),
        ("inside", "[git@::1]:user/repo.git"),
        ("port", "[git@git-server.com:2222]:user/repo.git"),
        ("colon", "ssh://git-server.com:/user/repo.git"),
    ] {
        repo.git(["remote", "add", remote, url]).ok();
    }

    let run = repo.lfs(["env"]).ok();
    let stdout = run.stdout();
    let mut actual: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains("Endpoint") || l.contains("  SSH="))
        .collect();
    actual.sort();
    let mut expected = vec![
        "Endpoint=https://[::1]/user/repo.git/info/lfs (auth=none)",
        "  SSH=git@[::1]:/user/repo.git",
        "Endpoint (scp)=https://[::1]/user/repo.git/info/lfs (auth=none)",
        "  SSH=git@[::1]:user/repo.git",
        "Endpoint (inside)=https://[::1]/user/repo.git/info/lfs (auth=none)",
        "  SSH=git@[::1]:user/repo.git",
        "Endpoint (port)=https://git-server.com/user/repo.git/info/lfs (auth=none)",
        "  SSH=git@git-server.com:user/repo.git",
        "Endpoint (colon)=https://git-server.com/user/repo.git/info/lfs (auth=none)",
        "  SSH=git-server.com:/user/repo.git",
    ];
    expected.sort();
    assert_eq!(actual, expected, "{run}");
}

/// The lines come in upstream's order, without blank lines after the versions,
/// and the fetch filters and extensions follow the transfer lines.
#[test]
fn env_shows_fetch_filters_and_extensions_in_order() {
    let t = Test::new();
    let repo = t.init("env-filters-extensions");
    for (key, value) in [
        ("lfs.fetchinclude", " a/, b ,c "),
        ("lfs.fetchexclude", "x,,y/"),
        ("lfs.extension.foo.clean", "foo-clean %f"),
        ("lfs.extension.foo.smudge", "foo-smudge %f"),
        ("lfs.extension.foo.priority", "2"),
        ("lfs.extension.bar.clean", "bar-clean %f"),
        ("lfs.extension.bar.smudge", "bar-smudge %f"),
        ("lfs.extension.bar.priority", "1"),
    ] {
        repo.git(["config", key, value]).ok();
    }
    let stdout = repo.lfs(["env"]).ok().stdout();
    let mut lines: Vec<&str> = stdout.lines().collect();
    // Ours shows a backend other than Git after the versions.
    if crate::harness::gitoxide() {
        assert_eq!(lines.remove(2), "GitBackend=gitoxide", "{stdout}");
    }
    assert_eq!(lines[2], "", "{stdout}");
    assert!(lines[3..].iter().all(|l| !l.is_empty()), "{stdout}");

    let follows = |first: &str, rest: &[&str]| {
        let at = lines.iter().position(|l| l.starts_with(first));
        let at = at.unwrap_or_else(|| panic!("no {first} in\n{stdout}"));
        for (i, line) in rest.iter().enumerate() {
            let actual = lines[at + 1 + i];
            assert!(actual.starts_with(line), "{line} after {first}\n{stdout}");
        }
    };
    follows("PruneRemoteName=", &["LfsStorageDir=", "AccessDownload="]);
    follows(
        "UploadTransfers=",
        &[
            "FetchExclude=x, , y",
            "FetchInclude=a, b, c",
            "Extension[",
            "Extension[",
            "GIT_",
        ],
    );
    // Upstream prints the extensions in any order. We sort them.
    for line in ["Extension[1]=bar", "Extension[2]=foo"] {
        assert!(lines.contains(&line), "{stdout}");
    }
}

/// The access lines show `lfs.<url>.access` for the download and upload
/// endpoints, looked up without the URL's username and password, and `private`
/// means `basic`.
#[test]
fn env_shows_access_modes() {
    let t = Test::new();
    let repo = t.init("env-access");
    for (key, value) in [
        ("lfs.url", "https://user:pass@example.com/down"),
        ("lfs.pushurl", "https://example.com/up"),
        ("lfs.https://example.com/down.access", "NEGOTIATE"),
        ("lfs.https://example.com/up.access", "private"),
    ] {
        repo.git(["config", key, value]).ok();
    }
    let run = repo.lfs(["env"]).ok();
    assert_eq!(run.lines_with(&["Endpoint=", "(auth=negotiate)"]).len(), 1);
    assert_eq!(run.count("AccessDownload=negotiate"), 1, "{run}");
    assert_eq!(run.count("AccessUpload=basic"), 1, "{run}");
    // Without `lfs.pushurl`, uploads go to the push remote.
    repo.git(["config", "--unset", "lfs.pushurl"]).ok();
    repo.git(["config", "--unset", "lfs.url"]).ok();
    for (key, value) in [
        ("remote.origin.url", "https://example.com/origin"),
        ("remote.fork.url", "https://example.com/fork"),
        ("remote.pushDefault", "fork"),
        ("lfs.https://example.com/fork/info/lfs.access", "basic"),
    ] {
        repo.git(["config", key, value]).ok();
    }
    let run = repo.lfs(["env"]).ok();
    assert_eq!(run.count("AccessDownload=none"), 1, "{run}");
    assert_eq!(run.count("AccessUpload=basic"), 1, "{run}");
}

/// The LFS objects of a repository in Git's alternates file are listed as a
/// reference directory.
#[test]
fn env_shows_reference_dirs() {
    let t = Test::new();
    let other = t.init("env-reference-source");
    let objects = canonical(other.path()).join(".git/lfs/objects");
    std::fs::create_dir_all(&objects).unwrap();
    let repo = t.init("env-reference");
    repo.write(
        ".git/objects/info/alternates",
        format!(
            "{}\n",
            objects
                .parent()
                .unwrap()
                .with_file_name("objects")
                .display()
        ),
    );
    let run = repo.lfs(["env"]).ok();
    let line = format!("LocalReferenceDirs={}", objects.display());
    assert_eq!(run.count(&line), 1, "{run}");
}

/// An environment variable or an argument that isn't UTF-8 doesn't crash the
/// program.
#[cfg(target_os = "linux")]
#[test]
fn env_with_values_that_are_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let t = Test::new();
    let repo = t.init("env-latin1");
    let latin1 = OsStr::from_bytes(b"caf\xe9");

    repo.lfs_command()
        .args(["env"])
        .env("GIT_LATIN1", latin1)
        .run()
        .ok()
        .has("GIT_LATIN1=caf");

    // The file doesn't exist, which is an ordinary error.
    let run = repo
        .lfs_command()
        .args([OsStr::new("pointer"), OsStr::new("--file"), latin1])
        .run();
    assert_ne!(run.code(), Some(101), "{run}");
    run.lacks("panicked");
}

/// A setting for a URL that is set twice gives its last value, as in Git.
#[test]
fn env_with_a_url_setting_set_twice() {
    let t = Test::new();
    let repo = t.init("env-url-twice");
    let url = "https://lfs.test/repo.git/info/lfs";
    repo.git(["config", "lfs.url", url]).ok();
    let key = format!("lfs.{url}.access");
    repo.git(["config", "--add", &key, "none"]).ok();
    repo.git(["config", "--add", &key, "basic"]).ok();
    repo.lfs(["env"])
        .ok()
        .has(&format!("Endpoint={url} (auth=basic)"));
}

/// A URL setting applies to the hosts its `*` matches, and with the default
/// port written out or left off, as in Git and upstream.
#[test]
fn env_with_a_wildcard_host_and_a_default_port() {
    let t = Test::new();
    let repo = t.init("env-wildcard-host");
    let url = "https://git.lfs.test/repo.git/info/lfs";
    repo.git(["config", "lfs.url", url]).ok();
    repo.git(["config", "lfs.https://*.lfs.test.access", "basic"])
        .ok();
    repo.lfs(["env"])
        .ok()
        .has(&format!("Endpoint={url} (auth=basic)"));

    // An exact host wins over a wildcard one.
    repo.git(["config", "lfs.https://git.lfs.test:443.access", "negotiate"])
        .ok();
    repo.lfs(["env"])
        .ok()
        .has(&format!("Endpoint={url} (auth=negotiate)"));
}

/// `.lfsconfig` can set the access mode for every URL under a prefix.
#[test]
fn env_with_access_for_a_url_prefix_in_lfsconfig() {
    let t = Test::new();
    let repo = t.init("env-lfsconfig-prefix");
    let url = "https://lfs.test/repo.git/info/lfs";
    repo.git(["config", "lfs.url", url]).ok();
    repo.git([
        "config",
        "-f",
        ".lfsconfig",
        "lfs.https://lfs.test.access",
        "basic",
    ])
    .ok();
    repo.lfs(["env"])
        .ok()
        .has(&format!("Endpoint={url} (auth=basic)"));

    // For the same URL, git's config wins.
    repo.git(["config", "lfs.https://lfs.test.access", "negotiate"])
        .ok();
    repo.lfs(["env"])
        .ok()
        .has(&format!("Endpoint={url} (auth=negotiate)"));
}

/// When stdout is closed early, as in `git lfs env | head -1`, SIGPIPE ends the
/// program quietly, as it ends upstream and Git.
#[test]
fn env_with_a_closed_stdout() {
    let t = Test::new();
    let repo = t.init("env-closed-stdout");
    let run = repo.lfs_command().args(["env"]).closed_stdout().run();
    assert_eq!(run.signal(), Some(13), "{run}");
    run.lacks("panicked");
}

/// The `Endpoint` lines of `git lfs env` in `repo`.
fn endpoints(repo: &Repo) -> Vec<String> {
    let run = repo.lfs(["env"]).ok();
    run.stdout()
        .lines()
        .filter(|l| l.starts_with("Endpoint"))
        .map(str::to_owned)
        .collect()
}

/// An `lfs.url` that's a path to a repository becomes a `file://` URL: an
/// absolute path, or a relative one from the current directory, and a
/// working tree's `.git`. A path that doesn't exist stays as it is.
#[test]
fn env_with_lfs_url_as_a_local_path() {
    let t = Test::new();
    let repo = t.init("repo");
    t.repo("").git(["init", "--bare", "other.git"]).ok();
    t.init("work");
    let url = |dir: &Path, name: &str| {
        format!("Endpoint=file://{} (auth=none)", dir.join(name).display())
    };
    // A relative URL is resolved from the repository's root as Git gives
    // it, with symlinks resolved, as macOS's temporary directory has one.
    let resolved = t.dir().canonicalize().unwrap();
    for (value, expected) in [
        (
            t.dir().join("other.git").display().to_string(),
            url(t.dir(), "other.git"),
        ),
        ("../other.git".to_owned(), url(&resolved, "other.git")),
        ("../work".to_owned(), url(&resolved, "work/.git")),
        (
            "../nope.git".to_owned(),
            "Endpoint=../nope.git (auth=none)".to_owned(),
        ),
    ] {
        repo.git(["config", "lfs.url", &value]).ok();
        assert_eq!(endpoints(&repo), [expected], "{value}");
    }
}

/// A remote whose endpoint can't be resolved, such as `ssh:///repo` with
/// no host, is shown as `<unknown>`.
#[test]
fn env_with_an_ssh_url_without_a_host() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.git(["remote", "add", "origin", "ssh:///repo"]).ok();
    assert_eq!(endpoints(&repo), ["Endpoint=<unknown> (auth=none)"]);
    repo.git(["remote", "add", "other", "ssh:///other"]).ok();
    assert_eq!(
        endpoints(&repo),
        [
            "Endpoint=<unknown> (auth=none)",
            "Endpoint (other)=<unknown> (auth=none)"
        ]
    );
}
