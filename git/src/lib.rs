//! Ask the user's installed `git` about a repository.
//!
//! Git LFS needs to know things only Git can answer: where the repository
//! lives, what its config says, which objects each ref reaches, and which
//! attributes apply to a path. This crate answers them by running the `git`
//! binary, so behavior matches whatever Git the user has. Parsing stable file
//! formats like `.gitattributes` is done in-process.
//!
//! Start with [`Repo::open`]. A [`Repo`] holds the repository's directories
//! and its [`Config`], which is git's config and `.lfsconfig`, and looks up
//! the current branch and the remotes when first asked. All of it is read
//! once, so a command that opens one `Repo` and passes it along doesn't ask
//! `git` the same thing twice.
//!
//! Functions that need any of that take a `&Repo`. The others take a
//! directory inside the repository as their first argument and run `git`
//! there.
//!
//! Most functions that run `git` return an [`Error`] saying what failed,
//! such as reading a tree. Its source is a [`CommandError`] naming the
//! `git` command, and that one's source says why it failed. A function
//! whose caller knows better what it was for, such as
//! [`index::checkout_head`], returns the [`CommandError`] alone.

pub mod aliases;
pub mod attr;
mod backend;
pub mod cat_file;
pub mod child_stderr;
pub mod config;
pub mod diff_index;
pub mod endpoint;
mod error;
pub mod extension;
pub mod fast;
pub mod fetch_prune;
pub mod http_options;
pub mod index;
pub mod object;
pub mod path;
pub mod pktline;
pub mod refs;
pub mod remote;
pub mod repo;
pub mod rev_list;
pub mod scanner;
pub mod trace;
mod wildmatch;

pub use attr::AttrSet;
pub use backend::GitBackend;
pub use config::{Config, ConfigScope};
pub use error::{
    BackendError, CommandError, CommandFailure, Error, FileAction, FileError, GitCommand, GixError,
    Unsupported,
};
pub use http_options::{ExtraHeaders, HttpConfig, HttpOptions};
pub use path::{expand_tilde, lfs_alternate_dirs};
pub use repo::Repo;

/// A path as Git printed it, which needn't be UTF-8.
///
/// The bytes are kept on Unix. Elsewhere paths are Unicode, so bytes that
/// aren't UTF-8 are replaced.
pub(crate) fn path_from_bytes(bytes: &[u8]) -> std::path::PathBuf {
    use bstr::ByteSlice;
    bytes.to_path_lossy().into_owned()
}

#[cfg(test)]
pub(crate) mod tests {
    /// Shared test helpers for setting up real git repos.
    ///
    /// Each helper runs the `git` binary, so tests using them are
    /// integration-level despite living next to their module.
    pub mod commit_helper {
        use std::path::Path;
        use std::process::Command;

        use tempfile::TempDir;

        /// Initialize a fresh repo with a deterministic identity and branch
        /// so tests don't depend on the developer's git config.
        pub fn init_repo() -> TempDir {
            // With these set, `git init <tempdir>` would act on the
            // inherited repository instead, and so would every test.
            for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
                assert!(
                    std::env::var_os(var).is_none(),
                    "{var} is set, so git would ignore the test's directory. \
                     Run `just pre-commit`, which unsets it, or \
                     `env -u {var} cargo test`."
                );
            }
            let tmp = TempDir::new().unwrap();
            run(tmp.path(), &["init", "--quiet", "--initial-branch=main"]);
            run(tmp.path(), &["config", "user.email", "test@example.com"]);
            run(tmp.path(), &["config", "user.name", "test"]);
            // Disable signing so contributor environments with sign.commit
            // configured globally don't fail tests.
            run(tmp.path(), &["config", "commit.gpgsign", "false"]);
            tmp
        }

        /// Add and commit `content` at `path` (relative to the repo root).
        /// Call `head_oid` for the resulting commit's SHA.
        pub fn commit_file(repo: &TempDir, path: &str, content: &[u8]) {
            std::fs::write(repo.path().join(path), content).unwrap();
            run(repo.path(), &["add", path]);
            run(
                repo.path(),
                &["commit", "--quiet", "-m", &format!("add {path}")],
            );
        }

        /// Hex OID of the commit currently at HEAD.
        pub fn head_oid(repo: &TempDir) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }

        pub fn run(cwd: &Path, args: &[&str]) {
            let status = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }
    }

    /// Run a test again in a process of its own, with an environment
    /// `env` sets up, for a test that needs environment variables.
    ///
    /// Call it first, with `module_path!()` and the test's name. The test
    /// returns where it returns false, and goes on in the new process,
    /// where it returns true. The new process starts without the `GIT_*`
    /// variables that pick a repository or config, and without
    /// `XDG_CONFIG_HOME`.
    ///
    /// `env` only runs here, so it's also where files for the test are
    /// made. What it returns, such as a temporary directory, is kept
    /// until the new process is done.
    pub fn in_child<T>(
        module: &str,
        test: &str,
        env: impl FnOnce(&mut std::process::Command) -> T,
    ) -> bool {
        const CHILD: &str = "GIT_LFS_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        // Test names leave out the crate.
        let module = module.split_once("::").map_or("", |(_, rest)| rest);
        let name = format!("{module}::{test}");
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([&name, "--exact", "--test-threads=1", "--nocapture"])
            .env(CHILD, "1");
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_CONFIG",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_NOSYSTEM",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_LFS_BACKEND",
            "XDG_CONFIG_HOME",
        ] {
            command.env_remove(var);
        }
        let _kept = env(&mut command);
        let out = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{name} failed in its own process:\n{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        false
    }

    /// A small random number generator, so that random tests repeat.
    #[cfg(feature = "gitoxide")]
    pub struct Rng(pub u64);

    #[cfg(feature = "gitoxide")]
    impl Rng {
        /// A number below `n`.
        pub fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }
}
