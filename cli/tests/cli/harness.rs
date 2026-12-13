//! What the shell suites' `testlib.sh` and `testhelpers.sh` set up, for
//! tests in Rust.
//!
//! A [`Test`] is one test's world: a home directory with the global Git
//! config the shell suites use, and a [`Server`] for its remote
//! repositories. [`Test::clone`] gives a [`Repo`] to run `git` and
//! `git lfs` in. Each command runs with only the environment set here, so
//! the developer's config doesn't leak in.
//!
//! As in the shell suites, `lfs-ssh-echo` stands in for `ssh`, so SSH URLs
//! work without a server. [`Test::pure_ssh`] gives it a `git-lfs-transfer`
//! to run.
//!
//! Tests only reach `git-lfs` through its command line, as the shell suites
//! do. They can also look at the server's state, which the shell suites
//! can't.

use std::ffi::OsStr;
use std::fmt;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use lfstest_server::Server;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// The name of the branch [`Repo::branch_not_utf8`] makes.
#[cfg(target_os = "linux")]
const NOT_UTF8_BRANCH: &[u8] = b"\xffb";

/// The `git-lfs` binary the tests run: the one Cargo built, or the one in
/// `LFSTEST_GIT_LFS`, such as upstream's, to check a test against it.
pub fn git_lfs() -> PathBuf {
    std::env::var_os("LFSTEST_GIT_LFS")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_git-lfs").into())
}

/// Whether the tests run with the gitoxide backend, selected with
/// `GIT_LFS_BACKEND=gitoxide` in a build with the `gitoxide` feature.
pub fn gitoxide() -> bool {
    std::env::var_os("GIT_LFS_BACKEND").is_some_and(|backend| backend == "gitoxide")
}

/// Run `git lfs` with `args` in `repo` and return the arguments of every
/// `git` it started, one run per line.
#[cfg(unix)]
pub fn git_runs(t: &Test, repo: &Repo, args: &[&str]) -> String {
    use std::os::unix::fs::PermissionsExt;

    // A `git` that logs its arguments and then runs the real one.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let real_git = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git on PATH");
    let shim_dir = t.dir().join("shim");
    let log = t.dir().join("git.log");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let shim = shim_dir.join("git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\necho \"$*\" >> \"$GIT_SHIM_LOG\"\nexec '{}' \"$@\"\n",
            real_git.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let git_lfs = git_lfs();
    let shimmed = std::env::join_paths(
        [shim_dir.as_path(), git_lfs.parent().unwrap(), helper_dir()]
            .into_iter()
            .map(std::path::Path::to_owned)
            .chain(std::env::split_paths(&path)),
    )
    .unwrap();

    // Empty, as when no `git` runs.
    std::fs::write(&log, "").unwrap();
    repo.lfs_command()
        .args(args.iter().copied())
        .env("PATH", shimmed)
        .env("GIT_SHIM_LOG", &log)
        .run()
        .ok();
    std::fs::read_to_string(&log).unwrap()
}

/// The runs in a [`git_runs`] log of the Git command `command`, such as
/// `diff-index`.
#[cfg(unix)]
pub fn runs_of<'a>(log: &'a str, command: &str) -> Vec<&'a str> {
    log.lines()
        .filter(|line| line.split(' ').any(|word| word == command))
        .collect()
}

/// The directory with the helper programs from `tests/cmd`, such as
/// `lfs-askpass`, after building them once per test run.
///
/// Cargo only gives a test the paths of its own package's binaries, so this
/// builds the helpers next to our `git-lfs`, in `<target>/<profile>`.
///
/// Under nextest, each test is its own process, so a test process builds
/// them only if no other process of the same run did. The file
/// `lfstest-helpers.run` there holds the ID of the run that last built them,
/// and its lock makes the other processes wait for that build.
pub fn helper_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let profile_dir = Path::new(env!("CARGO_BIN_EXE_git-lfs")).parent().unwrap();
        let Some(run_id) = std::env::var_os("NEXTEST_RUN_ID") else {
            build_helpers(profile_dir);
            return profile_dir.to_owned();
        };
        let run_id = run_id.to_string_lossy();
        // Read and written through the handle holding the lock, since on
        // Windows the lock keeps other handles out.
        let mut stamp = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(profile_dir.join("lfstest-helpers.run"))
            .unwrap();
        stamp.lock().unwrap();
        let mut built_for = String::new();
        stamp.read_to_string(&mut built_for).unwrap();
        if built_for != run_id {
            build_helpers(profile_dir);
            stamp.set_len(0).unwrap();
            stamp.seek(SeekFrom::Start(0)).unwrap();
            stamp.write_all(run_id.as_bytes()).unwrap();
        }
        profile_dir.to_owned()
    })
}

/// Build the helpers from `tests/cmd` into `profile_dir`, with the profile
/// that built our `git-lfs`.
fn build_helpers(profile_dir: &Path) {
    let profile = match profile_dir.file_name().unwrap().to_str().unwrap() {
        "debug" => "dev",
        name => name,
    };
    let mut cargo = Command::new(option_env!("CARGO").unwrap_or("cargo"));
    // Drop what Cargo sets for this test, like CARGO_MANIFEST_DIR. Build
    // scripts such as ring's rerun when these change, so passing them on
    // would make the next build outside the tests rebuild them again.
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if key.starts_with("CARGO_PKG_")
            || key.starts_with("CARGO_MANIFEST_")
            || key.starts_with("CARGO_BIN_")
            || [
                "CARGO_CRATE_NAME",
                "CARGO_PRIMARY_PACKAGE",
                "CARGO_TARGET_TMPDIR",
                "OUT_DIR",
            ]
            .contains(&&*key)
        {
            cargo.env_remove(&*key);
        }
    }
    let output = cargo
        .args(["build", "--quiet", "-p", "lfstest", "--bins"])
        .args(["--profile", profile])
        .env("CARGO_TARGET_DIR", profile_dir.parent().unwrap())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "building the test helpers failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// One test's home directory, server, and working directories.
pub struct Test {
    // Declared first, so the server stops before its directories go.
    server: Server,
    root: TempDir,
}

impl Test {
    /// Set up a home directory with the shell suites' global Git config,
    /// and start a server.
    ///
    /// As in the shell suites, the credential helper is `lfstest`, which
    /// gives `user:pass` for 127.0.0.1, and `credential.useHttpPath` is set.
    pub fn new() -> Self {
        let root = TempDir::new().unwrap();
        for dir in ["home", "remote", "tmp", "credsdir"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        let server = Server::start(root.path().join("remote")).unwrap();
        let test = Self { server, root };

        let cert = test.root.path().join("cert.pem");
        std::fs::write(&cert, test.server.cert_pem()).unwrap();
        test.write_creds("127.0.0.1", ":user:pass");

        let home = test.home();
        test.command(&home, git_lfs())
            .args(["install", "--skip-repo"])
            .run()
            .ok();
        for (key, value) in [
            ("credential.useHttpPath", "true".into()),
            ("credential.helper", "lfstest".into()),
            ("user.name", "Git LFS Tests".into()),
            ("user.email", "git-lfs@example.com".into()),
            ("http.sslcainfo", cert.display().to_string()),
            ("init.defaultBranch", "main".into()),
        ] {
            test.git_config_global(key, &value);
        }
        test
    }

    /// The `CREDSDIR` the `lfstest` credential helper reads. See
    /// `tests/cmd/src/bin/git-credential-lfstest.rs` for its files.
    pub fn creds_dir(&self) -> PathBuf {
        self.root.path().join("credsdir")
    }

    /// Write the `lfstest` credential helper's file `name`.
    pub fn write_creds(&self, name: &str, contents: &str) {
        std::fs::write(self.creds_dir().join(name), contents).unwrap();
    }

    /// The server the remote repositories live on.
    pub fn server(&self) -> &Server {
        &self.server
    }

    /// The server's plain URL, with `localhost` for its IP address.
    pub fn localhost_url(&self) -> String {
        self.server.url().replace("127.0.0.1", "localhost")
    }

    /// Set `key` to `value` in the global Git config.
    pub fn git_config_global(&self, key: &str, value: &str) {
        self.command(&self.home(), "git")
            .args(["config", "--global", key, value])
            .run()
            .ok();
    }

    /// Check which objects the remote repository `name` has.
    #[track_caller]
    pub fn assert_server_objects(&self, name: &str, present: &[&str], absent: &[&str]) {
        for oid in present {
            assert!(
                self.server.object(name, oid).is_some(),
                "{name} lacks {oid}"
            );
        }
        for oid in absent {
            assert!(self.server.object(name, oid).is_none(), "{name} has {oid}");
        }
    }

    /// Check that `run`, a `git lfs lock --json`, locked `path`, and that
    /// the server has the lock in the remote repository `name`. Returns the
    /// lock's ID.
    #[track_caller]
    pub fn assert_lock(&self, name: &str, run: &Run, path: &str) -> String {
        let id = lock_id(&run.stdout(), path).unwrap_or_else(|| panic!("no lock on {path}\n{run}"));
        self.assert_server_lock(name, &id, path);
        id
    }

    /// Check that the remote repository `name` has the lock `id` on `path`.
    #[track_caller]
    pub fn assert_server_lock(&self, name: &str, id: &str, path: &str) {
        assert_eq!(
            self.server.lock_path(name, id).as_deref(),
            Some(path),
            "lock {id} in {name}"
        );
    }

    /// Check that the remote repository `name` doesn't have the lock `id`.
    #[track_caller]
    pub fn refute_server_lock(&self, name: &str, id: &str) {
        let path = self.server.lock_path(name, id);
        assert_eq!(path, None, "lock {id} in {name}");
    }

    /// The home directory, with the global Git config.
    pub fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    /// The directory the test's clones are in.
    pub fn dir(&self) -> &Path {
        self.root.path()
    }

    /// The URL to clone the remote repository `name` from.
    pub fn remote_url(&self, name: &str) -> String {
        format!("{}/{name}", self.server.url())
    }

    /// The LFS endpoint of the remote repository `name`, as the shell
    /// suites' `repo_endpoint` gives it.
    pub fn endpoint(&self, name: &str) -> String {
        format!("{}.git/info/lfs", self.remote_url(name))
    }

    /// The directory of the remote repository `name`.
    pub fn remote_dir(&self, name: &str) -> PathBuf {
        let remote = self.root.path().join("remote").canonicalize().unwrap();
        remote.join(format!("{name}.git"))
    }

    /// The SSH URL of the remote repository `name`, like the shell suites'
    /// `ssh_remote`. `lfs-ssh-echo` stands in for `ssh`, and runs the
    /// remote command on the repository's directory.
    pub fn ssh_remote(&self, name: &str) -> String {
        format!("ssh://git@127.0.0.1{}", self.remote_dir(name).display())
    }

    fn pure_ssh_dir(&self) -> PathBuf {
        self.root.path().join("pure-ssh")
    }

    /// Put a `git-lfs-transfer` on `PATH`, for the pure SSH protocol, like
    /// the shell suites' `setup_pure_ssh`. Without this there is none, so
    /// SSH remotes fall back to `git-lfs-authenticate`.
    ///
    /// It's our `lfstest-git-lfs-transfer`, or the one in
    /// `LFSTEST_GIT_LFS_TRANSFER`, such as scutiger's, to check the tests
    /// and our helper against it.
    pub fn pure_ssh(&self) {
        let program = std::env::var_os("LFSTEST_GIT_LFS_TRANSFER")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| helper_dir().join("lfstest-git-lfs-transfer"));
        let dir = self.pure_ssh_dir();
        std::fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(program, dir.join("git-lfs-transfer")).unwrap();
    }

    /// Check that the remote repository `name` has the object `oid` with
    /// `size` bytes in its own storage, where `git-lfs-transfer` puts it,
    /// like the shell suites' `assert_remote_object`.
    #[track_caller]
    pub fn assert_remote_object(&self, name: &str, oid: &str, size: u64) {
        let path = self.remote_object_path(name, oid);
        let stored = std::fs::metadata(&path).map(|m| m.len()).ok();
        assert_eq!(stored, Some(size), "{}", path.display());
    }

    /// Check that the remote repository `name` lacks the object `oid` in
    /// its own storage.
    #[track_caller]
    pub fn refute_remote_object(&self, name: &str, oid: &str) {
        let path = self.remote_object_path(name, oid);
        assert!(!path.exists(), "{}", path.display());
    }

    /// Where `git-lfs-transfer` keeps the object `oid` of the remote
    /// repository `name`.
    pub fn remote_object_path(&self, name: &str, oid: &str) -> PathBuf {
        self.remote_dir(name)
            .join("lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(oid)
    }

    /// The reply of `git-lfs-transfer` to `list-lock` for the remote
    /// repository `name`, like the shell suites' `check_server_lock_ssh`.
    #[track_caller]
    fn list_locks_ssh(&self, name: &str) -> String {
        let pkt = |text: &str| format!("{:04x}{text}\n", text.len() + 5);
        let input = [
            pkt("version 1").as_str(),
            "0000",
            pkt("list-lock").as_str(),
            "0000",
            pkt("quit").as_str(),
            "0000",
        ]
        .concat();
        let command = format!(
            "git-lfs-transfer '{}' download",
            self.remote_dir(name).display()
        );
        let run = self
            .command(self.dir(), "lfs-ssh-echo")
            .args(["git@127.0.0.1", &command])
            .stdin(input)
            .merged()
            .run()
            .ok();
        // One for each of the three commands.
        assert_eq!(run.count("status 200"), 3, "{run}");
        run.output()
    }

    /// Check that `run`, a `git lfs lock --json`, locked `path`, and that
    /// `git-lfs-transfer` reports the lock for the remote repository
    /// `name`. Returns the lock's ID.
    #[track_caller]
    pub fn assert_lock_ssh(&self, name: &str, run: &Run, path: &str) -> String {
        let id = lock_id(&run.stdout(), path).unwrap_or_else(|| panic!("no lock on {path}\n{run}"));
        self.assert_server_lock_ssh(name, &id);
        id
    }

    /// Check that the remote repository `name` has the lock `id`, as
    /// `git-lfs-transfer` reports it.
    #[track_caller]
    pub fn assert_server_lock_ssh(&self, name: &str, id: &str) {
        let locks = self.list_locks_ssh(name);
        assert!(locks.contains(id), "no lock {id} in\n{locks}");
    }

    /// Check that the remote repository `name` doesn't have the lock `id`,
    /// as `git-lfs-transfer` reports it.
    #[track_caller]
    pub fn refute_server_lock_ssh(&self, name: &str, id: &str) {
        let locks = self.list_locks_ssh(name);
        assert!(!locks.contains(id), "lock {id} in\n{locks}");
    }

    /// Create an empty bare repository `name` on the server, like the shell
    /// suites' `setup_remote_repo`.
    pub fn remote(&self, name: &str) {
        let dir = self.root.path().join("remote").join(format!("{name}.git"));
        std::fs::create_dir_all(&dir).unwrap();
        for args in [
            &["init", "--bare"][..],
            &["config", "http.receivepack", "true"],
            &["config", "receive.denyCurrentBranch", "ignore"],
        ] {
            self.command(&dir, "git").args(args).run().ok();
        }
    }

    /// Clone the remote repository `name` into `dir`, like the shell
    /// suites' `clone_repo`.
    pub fn clone(&self, name: &str, dir: &str) -> Repo<'_> {
        self.command(self.root.path(), "git")
            .args(["clone", &self.remote_url(name), dir])
            .run()
            .ok();
        self.repo(dir)
    }

    /// Create the remote repository `name` with `file` tracked, containing
    /// its own name and a newline, and pushed, like the shell suites'
    /// `setup_remote_repo_with_file`. The clone is in `clone_<name>`.
    pub fn remote_with_file(&self, name: &str, file: &str) -> Repo<'_> {
        self.remote(name);
        let repo = self.clone(name, &format!("clone_{name}"));
        repo.lfs(["track", file]).ok();
        repo.write(file, format!("{file}\n"));
        repo.git(["add", ".gitattributes", file]).ok();
        repo.git(["commit", "-m", &format!("add {file}")])
            .ok()
            .has("main (root-commit)")
            .has("2 files changed")
            .has(&format!("create mode 100644 {file}"))
            .has("create mode 100644 .gitattributes");
        repo.git(["push", "origin", "main"])
            .ok()
            .has("main -> main");
        repo
    }

    /// Clone the remote repository `name` into `dir` without downloading
    /// LFS objects, so the working tree has pointers.
    pub fn clone_skip_smudge(&self, name: &str, dir: &str) -> Repo<'_> {
        self.command(self.root.path(), "git")
            .args(["clone", &self.remote_url(name), dir])
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .run()
            .ok();
        self.repo(dir)
    }

    /// Create the remote repository `name` and clone it into a directory
    /// of the same name.
    pub fn remote_and_clone(&self, name: &str) -> Repo<'_> {
        self.remote(name);
        self.clone(name, name)
    }

    /// A new repository in `dir`, without a remote.
    pub fn init(&self, dir: &str) -> Repo<'_> {
        self.command(self.root.path(), "git")
            .args(["init", dir])
            .run()
            .ok();
        self.repo(dir)
    }

    /// A repository already in `dir`.
    pub fn repo(&self, dir: &str) -> Repo<'_> {
        Repo {
            test: self,
            dir: self.root.path().join(dir),
        }
    }

    /// Whether the tests run as root, which permissions don't apply to.
    pub fn is_root(&self) -> bool {
        let uid = self.command(self.root.path(), "id").args(["-u"]).run();
        uid.ok().stdout().trim() == "0"
    }

    /// Git's major and minor version.
    pub fn git_version(&self) -> (u32, u32) {
        let version = self
            .command(self.root.path(), "git")
            .args(["version"])
            .run()
            .ok()
            .stdout();
        let mut parts = version
            .trim()
            .trim_start_matches("git version ")
            .split('.')
            .map(|p| p.parse().unwrap_or(0));
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
    }

    /// A command that runs `program` in `cwd`, with the test's environment.
    pub fn command(&self, cwd: &Path, program: impl AsRef<OsStr>) -> Cmd {
        let git_lfs = git_lfs();
        let bin_dir = git_lfs.parent().unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        // The pure SSH directory only exists after `pure_ssh`.
        let path = std::env::join_paths(
            [&self.pure_ssh_dir(), bin_dir, helper_dir()]
                .into_iter()
                .map(Path::to_owned)
                .chain(std::env::split_paths(&path)),
        )
        .unwrap();
        let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/templates");

        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.home())
            .env("CREDSDIR", self.creds_dir())
            .env("TMPDIR", self.root.path().join("tmp"))
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LFS_FORCE_PROGRESS", "1")
            .env("GIT_SSH", "lfs-ssh-echo")
            .env("GIT_TEMPLATE_DIR", templates)
            // Git doesn't look for a repository above the test's directory.
            .env(
                "GIT_CEILING_DIRECTORIES",
                self.root.path().parent().unwrap(),
            );
        // Under coverage tools like cargo-llvm-cov, instrumented binaries
        // otherwise write their profiles into the test's working directory.
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        // The Git backend to test, in a build with the `gitoxide` feature.
        if let Some(backend) = std::env::var_os("GIT_LFS_BACKEND") {
            command.env("GIT_LFS_BACKEND", backend);
        }
        Cmd {
            command,
            stdin: Some(Vec::new()),
            output: OutputMode::Separate,
            interrupt_when: None,
        }
    }
}

/// A local port that refuses connections while this lives.
///
/// Unlike a port that was free a moment ago, no other test's server can
/// take it in the meantime.
pub struct RefusedPort {
    _held: Box<dyn std::any::Any>,
    port: u16,
}

impl RefusedPort {
    /// On Linux, a socket bound to the port that doesn't listen. Linux
    /// refuses connections to it.
    #[cfg(target_os = "linux")]
    pub fn new() -> Self {
        use std::os::fd::FromRawFd;
        // SAFETY: `socket` takes no pointers. Its result is checked before
        // it's owned.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        // SAFETY: `fd` is a new socket that nothing else owns.
        let socket = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        // SAFETY: `sockaddr_in` is plain data.
        let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        addr.sin_family = libc::AF_INET as libc::sa_family_t;
        addr.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
        let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        // SAFETY: `addr` and `len` describe a valid `sockaddr_in`, for both
        // calls.
        unsafe {
            let addr = (&raw mut addr).cast::<libc::sockaddr>();
            assert_eq!(libc::bind(fd, addr, len), 0, "bind");
            assert_eq!(libc::getsockname(fd, addr, &mut len), 0, "getsockname");
        }
        Self {
            _held: Box::new(socket),
            port: u16::from_be(addr.sin_port),
        }
    }

    /// Elsewhere, the local port of a connection to ourselves. macOS drops
    /// a connection to a socket that is bound but not listening, so the
    /// client waits until it times out. A connected socket's port refuses
    /// other clients, and isn't given out while the connection lives.
    #[cfg(not(target_os = "linux"))]
    pub fn new() -> Self {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let port = client.local_addr().unwrap().port();
        Self {
            _held: Box::new((client, server)),
            port,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

/// A forward proxy that sends every connection on to one address, and
/// records what clients sent it.
///
/// It doesn't read the requests, so any host name in them reaches the
/// target. It runs until the test process ends.
pub struct RecordingProxy {
    port: u16,
    sent: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl RecordingProxy {
    /// A proxy in front of `target`, such as `127.0.0.1:1234`.
    pub fn new(target: &str) -> Self {
        use std::io::{Read, Write};
        use std::net::{Shutdown, TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = std::sync::Arc::<std::sync::Mutex<Vec<u8>>>::default();
        let log = sent.clone();
        let target = target.to_owned();
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let log = log.clone();
                let target = target.clone();
                std::thread::spawn(move || {
                    let Ok(mut server) = TcpStream::connect(&target) else {
                        return;
                    };
                    let (Ok(mut from_server), Ok(mut to_client)) =
                        (server.try_clone(), client.try_clone())
                    else {
                        return;
                    };
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from_server, &mut to_client);
                        let _ = to_client.shutdown(Shutdown::Write);
                    });
                    let mut client = client;
                    let mut buf = [0; 8192];
                    while let Ok(n @ 1..) = client.read(&mut buf) {
                        log.lock().unwrap().extend_from_slice(&buf[..n]);
                        if server.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = server.shutdown(Shutdown::Write);
                });
            }
        });
        Self { port, sent }
    }

    /// The proxy's URL.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Everything clients sent so far, such as the request lines.
    pub fn sent(&self) -> String {
        String::from_utf8_lossy(&self.sent.lock().unwrap()).into_owned()
    }
}

/// A working directory, usually a clone.
pub struct Repo<'a> {
    test: &'a Test,
    dir: PathBuf,
}

impl Repo<'_> {
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// The same repository, with commands run from the subdirectory `dir`.
    pub fn at(&self, dir: &str) -> Repo<'_> {
        Repo {
            test: self.test,
            dir: self.dir.join(dir),
        }
    }

    /// Run `git` with `args`.
    pub fn git<I, S>(&self, args: I) -> Run
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command("git").args(args).run()
    }

    /// Run `git lfs` with `args`, through the built binary.
    pub fn lfs<I, S>(&self, args: I) -> Run
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command(git_lfs()).args(args).run()
    }

    /// A command to run here, for when it needs stdin or more environment.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Cmd {
        self.test.command(&self.dir, program)
    }

    /// `git lfs`, to run with stdin or more environment.
    pub fn lfs_command(&self) -> Cmd {
        self.command(git_lfs())
    }

    /// Set the modification time of the file `path`. Unlike `touch -d`,
    /// this works with BusyBox too.
    pub fn set_mtime(&self, path: &str, time: SystemTime) {
        let file = std::fs::File::options()
            .write(true)
            .open(self.dir.join(path))
            .unwrap();
        file.set_modified(time).unwrap();
    }

    /// Set the modification time of each of `paths` to ten seconds ago, so
    /// Git trusts its cached stat for a file written in the same second as
    /// the index.
    pub fn age(&self, paths: &[&str]) {
        let time = SystemTime::now() - std::time::Duration::from_secs(10);
        for path in paths {
            self.set_mtime(path, time);
        }
    }

    /// Write `contents` to `path`, creating its directory.
    pub fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let path = self.dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.dir.join(path)).unwrap()
    }

    /// Append `contents` to `path`.
    pub fn append(&self, path: &str, contents: &str) {
        let mut data = std::fs::read(self.dir.join(path)).unwrap();
        data.extend_from_slice(contents.as_bytes());
        self.write(path, data);
    }

    /// Whether the owner can write to `path`.
    pub fn is_writeable(&self, path: impl AsRef<Path>) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(self.dir.join(path)).unwrap();
        meta.permissions().mode() & 0o200 != 0
    }

    #[track_caller]
    pub fn assert_writeable(&self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        assert!(self.is_writeable(path), "{path:?} is read-only");
    }

    #[track_caller]
    pub fn refute_writeable(&self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        assert!(!self.is_writeable(path), "{path:?} is writeable");
    }

    /// Stage everything and commit it.
    pub fn commit_all(&self, message: &str) {
        self.git(["add", "--all"]).ok();
        self.git(["commit", "-m", message]).ok();
    }

    /// Make the commits in `commits`, in order, like the shell suites'
    /// `lfstest-testutils addcommits`. The files go through Git's filters,
    /// so tracked ones are stored as LFS objects.
    pub fn add_commits(&self, commits: &[Commit]) {
        for (i, commit) in commits.iter().enumerate() {
            if let Some(parent) = &commit.parent {
                self.git(["checkout", parent]).ok();
            }
            if let Some(branch) = &commit.new_branch {
                self.git(["checkout", "-b", branch]).ok();
            }
            for (path, contents) in &commit.files {
                self.write(path, contents);
                self.git(["add", path]).ok();
            }
            let mut commit_cmd = self.command("git").args([
                "commit",
                "--allow-empty",
                "-m",
                &format!("Test commit {i}"),
            ]);
            if let Some(days) = commit.days_ago {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                let date = format!("@{} +0000", now.as_secs() - u64::from(days) * 86400);
                commit_cmd = commit_cmd
                    .env("GIT_AUTHOR_DATE", &date)
                    .env("GIT_COMMITTER_DATE", &date);
            }
            commit_cmd.run().ok();
            for tag in &commit.tags {
                self.git(["tag", "-a", "-m", "Added tag", tag]).ok();
            }
        }
    }

    /// Check that the index matches HEAD, like the shell suites'
    /// `assert_clean_index`.
    #[track_caller]
    pub fn assert_clean_index(&self) {
        let run = self.git(["diff-index", "--cached", "HEAD"]).ok();
        assert!(run.stdout().is_empty(), "index differs from HEAD\n{run}");
    }

    /// Check that the working tree matches HEAD, except for the paths in
    /// `exceptions`.
    #[track_caller]
    pub fn assert_clean_worktree_except(&self, exceptions: &[&str]) {
        let run = self
            .git(["-c", "core.quotePath=false", "diff-index", "HEAD"])
            .ok();
        let changed: Vec<String> = run
            .stdout()
            .lines()
            .filter_map(|l| l.split_once('\t').map(|(_, path)| path.to_owned()))
            .filter(|path| !exceptions.contains(&path.as_str()))
            .collect();
        assert!(changed.is_empty(), "changed: {changed:?}\n{run}");
    }

    /// Check that the working tree and index match HEAD, like the shell
    /// suites' `assert_clean_status`.
    #[track_caller]
    pub fn assert_clean_status(&self) {
        self.assert_clean_worktree_except(&[]);
        let run = self.git(["status"]).ok();
        assert!(run.stdout().contains("working tree clean"), "{run}");
    }

    /// Check that `path` at `rev` is a pointer to the object `oid` of
    /// `size` bytes.
    #[track_caller]
    pub fn assert_pointer(&self, rev: &str, path: &str, oid: &str, size: usize) {
        let blob = self.git(["cat-file", "-p", &format!("{rev}:{path}")]).ok();
        assert_eq!(blob.stdout(), pointer(oid, size), "{rev}:{path}");
    }

    /// Check that `path` at `rev` isn't a pointer.
    #[track_caller]
    pub fn refute_pointer(&self, rev: &str, path: &str) {
        let blob = self.blob(rev, path).expect("no such blob");
        assert!(
            !blob.starts_with("version https://git-lfs"),
            "{rev}:{path} is a pointer"
        );
    }

    /// The contents of `path` at `rev`, if it exists.
    pub fn blob(&self, rev: &str, path: &str) -> Option<String> {
        let run = self.git(["cat-file", "-p", &format!("{rev}:{path}")]);
        (run.code() == Some(0)).then(|| run.stdout())
    }

    /// Make the branch `\xffb`, whose name isn't UTF-8, with a commit on
    /// HEAD that adds `path` with `contents`, and return to HEAD. Returns
    /// the branch's commit.
    #[cfg(target_os = "linux")]
    pub fn branch_not_utf8(&self, path: &str, contents: &str) -> String {
        use std::os::unix::ffi::OsStrExt;
        let branch = OsStr::from_bytes(NOT_UTF8_BRANCH);
        self.git([OsStr::new("checkout"), OsStr::new("-b"), branch])
            .ok();
        self.write(path, contents);
        self.git(["add", path]).ok();
        self.git(["commit", "-m", "not UTF-8"]).ok();
        self.git(["checkout", "-"]).ok();
        self.not_utf8_branch()
    }

    /// The commit of the branch [`branch_not_utf8`](Self::branch_not_utf8)
    /// made, after checking that no ref was made with the bytes replaced
    /// by U+FFFD in its place.
    #[cfg(target_os = "linux")]
    pub fn not_utf8_branch(&self) -> String {
        use std::os::unix::ffi::OsStrExt;
        let refs = self.git(["for-each-ref", "--format=%(refname)"]).ok();
        let replaced = "\u{fffd}".as_bytes();
        assert!(
            !refs.stdout_bytes().windows(3).any(|w| w == replaced),
            "{refs}"
        );
        let mut name = b"refs/heads/".to_vec();
        name.extend_from_slice(NOT_UTF8_BRANCH);
        let run = self
            .git([
                OsStr::new("rev-parse"),
                OsStr::new("--verify"),
                OsStr::from_bytes(&name),
            ])
            .ok();
        run.stdout().trim().to_owned()
    }

    /// Add a new repository with one commit as the submodule `path`, and
    /// stage it.
    pub fn add_submodule(&self, path: &str) {
        let name = format!("{}-{path}", self.dir.file_name().unwrap().to_string_lossy());
        let sub = self.test.init(&name);
        sub.write("s.txt", "in the submodule\n");
        sub.commit_all("submodule");
        let url = format!("../{name}");
        self.git([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &url,
            path,
        ])
        .ok();
    }

    /// The object ID `rev` names.
    pub fn rev_parse(&self, rev: &str) -> String {
        let run = self.git(["rev-parse", "--verify", rev]).ok();
        run.stdout().trim().to_owned()
    }

    /// Configure the case-inverting pointer extension, like the shell
    /// suites' `setup_case_inverter_extension`. It logs each run to the
    /// returned file.
    pub fn case_inverter_extension(&self) -> PathBuf {
        let root = self.test.root.path();
        let script = root.join("caseinverterextension");
        let log = root.join("caseinverterextension.log");
        // Like upstream's lfstest-caseinverterextension: it runs at the
        // repository's root, and logs which file it filters.
        let body = format!(
            "#!/bin/sh\n\
             log={}\n\
             if [ ! -d .git ]; then echo '\".git\" directory not found' >>\"$log\"; exit 1; fi\n\
             echo \"$1: $3\" >>\"$log\"\n\
             exec tr '[:lower:][:upper:]' '[:upper:][:lower:]'\n",
            log.display()
        );
        std::fs::write(&script, body).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        for (key, value) in [
            ("clean", format!("{} clean -- %f", script.display())),
            ("smudge", format!("{} smudge -- %f", script.display())),
            ("priority", "0".into()),
        ] {
            let key = format!("lfs.extension.caseinverter.{key}");
            self.git(["config", &key, &value]).ok();
        }
        log
    }

    /// Point the remote `origin` at a new remote repository `name`, like
    /// the shell suites' `setup_alternate_remote`.
    pub fn alternate_remote(&self, name: &str) {
        self.test.remote(name);
        self.git(["remote", "rm", "origin"]).ok();
        self.git(["remote", "add", "origin", &self.test.remote_url(name)])
            .ok();
    }

    /// The Git directory, `.git` in a working tree.
    pub fn git_dir(&self) -> PathBuf {
        let dir = self.git(["rev-parse", "--absolute-git-dir"]).ok().stdout();
        PathBuf::from(dir.trim())
    }

    /// Where the local LFS store keeps the object `oid`.
    pub fn local_object_path(&self, oid: &str) -> PathBuf {
        self.git_dir()
            .join("lfs/objects")
            .join(&oid[0..2])
            .join(&oid[2..4])
            .join(oid)
    }

    /// The contents of the object `oid` in the local LFS store.
    pub fn local_object(&self, oid: &str) -> Option<Vec<u8>> {
        std::fs::read(self.local_object_path(oid)).ok()
    }

    /// Check that the local LFS store has the object `oid`, `size` bytes
    /// long.
    #[track_caller]
    pub fn assert_local_object(&self, oid: &str, size: usize) {
        match self.local_object(oid) {
            Some(data) => assert_eq!(data.len(), size, "local object {oid}"),
            None => panic!("no local object {oid}"),
        }
    }

    /// Check that the local LFS store doesn't have the object `oid`.
    #[track_caller]
    pub fn refute_local_object(&self, oid: &str) {
        assert!(self.local_object(oid).is_none(), "local object {oid}");
    }

    /// Delete an object from the local LFS store.
    pub fn delete_local_object(&self, oid: &str) {
        std::fs::remove_file(self.local_object_path(oid)).unwrap();
    }

    /// Empty an object in the local LFS store.
    pub fn corrupt_local_object(&self, oid: &str) {
        std::fs::write(self.local_object_path(oid), "").unwrap();
    }

    /// Delete the local LFS store's objects.
    pub fn remove_local_objects(&self) {
        let dir = self.git_dir().join("lfs/objects");
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

/// A commit for [`Repo::add_commits`].
#[derive(Default)]
pub struct Commit {
    days_ago: Option<u32>,
    parent: Option<String>,
    new_branch: Option<String>,
    files: Vec<(String, String)>,
    tags: Vec<String>,
}

impl Commit {
    pub fn new() -> Self {
        Self::default()
    }

    /// Date the commit `days` days ago.
    pub fn days_ago(mut self, days: u32) -> Self {
        self.days_ago = Some(days);
        self
    }

    /// Commit on top of the branch `name`, checking it out first.
    pub fn on(mut self, name: &str) -> Self {
        self.parent = Some(name.into());
        self
    }

    /// Create the branch `name` and commit on it.
    pub fn new_branch(mut self, name: &str) -> Self {
        self.new_branch = Some(name.into());
        self
    }

    pub fn file(mut self, path: &str, contents: impl Into<String>) -> Self {
        self.files.push((path.into(), contents.into()));
        self
    }

    /// Tag the commit with an annotated tag.
    pub fn tag(mut self, name: &str) -> Self {
        self.tags.push(name.into());
        self
    }
}

/// A command with its stdin, ready to run.
pub struct Cmd {
    command: Command,
    /// `None` for `/dev/null`.
    stdin: Option<Vec<u8>>,
    output: OutputMode,
    /// When to send the command SIGINT, as Ctrl-C does.
    interrupt_when: Option<Box<dyn Fn() -> bool + Send>>,
}

/// Where a [`Cmd`] writes its output.
enum OutputMode {
    /// Stdout and stderr each to their own pipe.
    Separate,
    /// Both to one pipe, like the shell's `2>&1`.
    Merged,
    /// Stdout to a pipe that nobody reads, as in `| head -0`.
    ClosedStdout,
}

impl Cmd {
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command.args(args);
        self
    }

    pub fn env(mut self, key: &str, value: impl AsRef<OsStr>) -> Self {
        self.command.env(key, value);
        self
    }

    /// Leave `key` out of the test's environment, such as `LC_ALL`.
    pub fn env_remove(mut self, key: &str) -> Self {
        self.command.env_remove(key);
        self
    }

    pub fn stdin(mut self, input: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(input.into());
        self
    }

    /// Give the command `/dev/null` as stdin, a character device rather
    /// than a pipe.
    pub fn null_stdin(mut self) -> Self {
        self.stdin = None;
        self
    }

    /// Send stderr to stdout, in the order they're written, like the
    /// shell's `2>&1`. The run's stderr is then empty.
    pub fn merged(mut self) -> Self {
        self.output = OutputMode::Merged;
        self
    }

    /// Give the command a stdout pipe whose reading end is already closed,
    /// so its first write fails. The run's stdout is then empty.
    pub fn closed_stdout(mut self) -> Self {
        self.output = OutputMode::ClosedStdout;
        self
    }

    /// Send the command SIGINT, as Ctrl-C does, once `ready` is true.
    #[cfg(unix)]
    pub fn interrupt_when(mut self, ready: impl Fn() -> bool + Send + 'static) -> Self {
        self.interrupt_when = Some(Box::new(ready));
        self
    }

    pub fn run(self) -> Run {
        let Cmd {
            mut command,
            stdin: input,
            output,
            interrupt_when,
        } = self;
        let description = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let merged = match output {
            OutputMode::Separate => {
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
                None
            }
            OutputMode::Merged => {
                let (reader, writer) = std::io::pipe().unwrap();
                command.stdout(writer.try_clone().unwrap()).stderr(writer);
                Some(reader)
            }
            OutputMode::ClosedStdout => {
                let (_, writer) = std::io::pipe().unwrap();
                command.stdout(writer).stderr(Stdio::piped());
                None
            }
        };
        let stdin = if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let mut child = command
            .stdin(stdin)
            .spawn()
            .unwrap_or_else(|e| panic!("{description}: {e}"));
        // Close our copies of the pipe's write end, so reading it ends when
        // the command exits.
        drop(command);
        let reader = merged.map(|mut reader| {
            std::thread::spawn(move || {
                let mut out = Vec::new();
                reader.read_to_end(&mut out).unwrap();
                out
            })
        });
        // Write from another thread, so a command that doesn't read its
        // stdin can't block on a full pipe.
        let writer = child.stdin.take().zip(input).map(|(mut stdin, input)| {
            std::thread::spawn(move || {
                let _ = stdin.write_all(&input);
            })
        });
        #[cfg(unix)]
        if let Some(ready) = interrupt_when {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !ready() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{description}: not ready to interrupt"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let pid = child.id().try_into().unwrap();
            // SAFETY: `kill` only sends a signal to the child.
            unsafe { libc::kill(pid, libc::SIGINT) };
        }
        #[cfg(not(unix))]
        let _ = interrupt_when;
        let mut output = child.wait_with_output().unwrap();
        if let Some(writer) = writer {
            writer.join().unwrap();
        }
        if let Some(reader) = reader {
            output.stdout = reader.join().unwrap();
        }
        Run {
            description,
            output,
        }
    }
}

/// A finished command. Its checks panic with the command and its output.
pub struct Run {
    description: String,
    output: Output,
}

impl Run {
    /// Check that the command succeeded.
    #[track_caller]
    pub fn ok(self) -> Self {
        assert!(self.output.status.success(), "command failed\n{self}");
        self
    }

    /// Check that the command failed.
    #[track_caller]
    pub fn fails(self) -> Self {
        assert!(!self.output.status.success(), "command succeeded\n{self}");
        self
    }

    /// The exit code, or `None` if a signal ended the command.
    pub fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    /// The signal that ended the command, if one did.
    pub fn signal(&self) -> Option<i32> {
        std::os::unix::process::ExitStatusExt::signal(&self.output.status)
    }

    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
    }

    /// Stdout as it was written, for output that needn't be UTF-8.
    pub fn stdout_bytes(&self) -> &[u8] {
        &self.output.stdout
    }

    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    /// Stdout then stderr, for the shell suites' `2>&1 | tee` checks.
    pub fn output(&self) -> String {
        self.stdout() + &self.stderr()
    }

    /// Check that stdout or stderr has a line containing `text`.
    #[track_caller]
    pub fn has(self, text: &str) -> Self {
        assert!(
            self.output().contains(text),
            "no {text:?} in output\n{self}"
        );
        self
    }

    /// Check that no line in stdout or stderr contains `text`.
    #[track_caller]
    pub fn lacks(self, text: &str) -> Self {
        assert!(!self.output().contains(text), "{text:?} in output\n{self}");
        self
    }

    /// The number of lines in stdout and stderr that contain `text`.
    pub fn count(&self, text: &str) -> usize {
        self.output().lines().filter(|l| l.contains(text)).count()
    }

    /// The lines in stdout and stderr that contain each of `parts`, in
    /// order and without overlap, in place of a shell test's `a.*b` regex.
    pub fn lines_with(&self, parts: &[&str]) -> Vec<String> {
        let has_parts = |line: &&str| {
            let mut rest = *line;
            parts.iter().all(|part| match rest.find(part) {
                Some(at) => {
                    rest = &rest[at + part.len()..];
                    true
                }
                None => false,
            })
        };
        let output = self.output();
        output
            .lines()
            .filter(has_parts)
            .map(str::to_owned)
            .collect()
    }

    /// The number of lines in stdout and stderr that start with `prefix`.
    pub fn count_lines(&self, prefix: &str) -> usize {
        self.output()
            .lines()
            .filter(|l| l.starts_with(prefix))
            .count()
    }
}

impl fmt::Display for Run {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}\n{}\n--- stdout ---\n{}--- stderr ---\n{}",
            self.description,
            self.output.status,
            self.stdout(),
            self.stderr()
        )
    }
}

/// A pointer file's contents, like the shell suites' `pointer`.
pub fn pointer(oid: &str, size: usize) -> String {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
}

/// The ID of the lock on `path` in `json`, the output of `git lfs lock
/// --json` for one lock or several.
pub fn lock_id(json: &str, path: &str) -> Option<String> {
    let path_field = format!(r#""path":"{path}""#);
    json.split(r#"{"id":""#)
        .skip(1)
        .find(|lock| lock.contains(&path_field))
        .and_then(|lock| lock.split('"').next())
        .map(str::to_owned)
}

/// `size` bytes of text that differs for each `name` and `size`, in place
/// of the shell suites' random data from `lfstest-genrandom`.
pub fn sized(name: &str, size: usize) -> String {
    let mut s = format!("{name} {size} ");
    while s.len() < size {
        s.push('.');
    }
    s.truncate(size);
    s
}

/// The SHA-256 of `data` in hex, like the shell suites' `calc_oid`.
pub fn oid(data: impl AsRef<[u8]>) -> String {
    Sha256::digest(data.as_ref())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
