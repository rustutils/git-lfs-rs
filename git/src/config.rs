//! Read and write git config, including the repository's `.lfsconfig`.
//!
//! [`Config`] is what most callers want: git's merged config and
//! `.lfsconfig`, read once and then looked up without running `git`.
//! Only a fixed set of keys is read from `.lfsconfig`, because it comes
//! from the repository and can't be trusted with settings that run
//! commands.
//!
//! [`get`], [`set`] and [`unset`] act on one [`ConfigScope`] of a
//! repository's config, and always read the file, for callers that change
//! the config and read it back.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::backend::Backend;
use crate::{BackendError, Error, Repo};

/// Which config file `git config` operates on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigScope {
    /// `~/.gitconfig` (or `~/.config/git/config`). The default for upstream
    /// `git lfs install`.
    Global,
    /// The current repository's `.git/config`.
    Local,
    /// `/etc/gitconfig`. Usually requires root.
    System,
    /// The current worktree's `config.worktree`, where
    /// `extensions.worktreeConfig` is set.
    Worktree,
    /// Another file.
    File(PathBuf),
}

impl ConfigScope {
    /// The option of `git config` that picks this file.
    pub(crate) fn arg(&self) -> OsString {
        match self {
            Self::Global => "--global".into(),
            Self::Local => "--local".into(),
            Self::System => "--system".into(),
            Self::Worktree => "--worktree".into(),
            Self::File(path) => {
                let mut arg = OsString::from("--file=");
                arg.push(path);
                arg
            }
        }
    }
}

/// Read a single config value from the given scope.
///
/// Returns `Ok(None)` if the key isn't set, and also if the scope can't be
/// read: `git config --local` exits 128 outside a repository, any scope
/// exits 128 when a variable like `GIT_WORK_TREE` points at a missing path,
/// and git exits 129 when `GIT_CONFIG` is set alongside a scope flag. This
/// matches upstream, which doesn't tell an unset key from an unreadable
/// scope either.
pub fn get(repo: &Repo, scope: ConfigScope, key: &str) -> Result<Option<String>, Error> {
    repo.backend()
        .config_get(&scope, key)
        .map_err(|source| Error::GetConfig {
            key: key.to_owned(),
            source,
        })
}

/// Read a boolean setting or environment variable, like upstream's
/// `config.Bool`.
///
/// Unset or empty gives `default`. `true`, `1`, `on`, `yes`, and `t` are
/// true, and `false`, `0`, `off`, `no`, and `f` are false, in any case.
/// Anything else is false, even when `default` is true.
pub fn parse_bool(value: Option<&str>, default: bool) -> bool {
    match value.map(str::to_ascii_lowercase).as_deref() {
        None | Some("") => default,
        Some("true" | "1" | "on" | "yes" | "t") => true,
        _ => false,
    }
}

/// The boolean environment variable `name`, read with [`parse_bool`].
pub fn env_bool(name: &str, default: bool) -> bool {
    let value = std::env::var_os(name);
    parse_bool(
        value.as_ref().map(|v| v.to_string_lossy()).as_deref(),
        default,
    )
}

/// Set `key = value` in the given scope, in place of every value the key
/// has there.
pub fn set(repo: &Repo, scope: ConfigScope, key: &str, value: &str) -> Result<(), Error> {
    repo.backend()
        .config_set(&scope, key, value)
        .map_err(|source| Error::SetConfig {
            key: key.to_owned(),
            source,
        })
}

/// Unset every value of `key` in the given scope.
///
/// Returns `Ok(())` if the key wasn't set.
pub fn unset(repo: &Repo, scope: ConfigScope, key: &str) -> Result<(), Error> {
    repo.backend()
        .config_unset(&scope, key)
        .map_err(|source| Error::UnsetConfig {
            key: key.to_owned(),
            source,
        })
}

/// Keys allowed in `.lfsconfig` besides those [`is_safe_key`] matches by
/// pattern, as in `safeKeys` in upstream's `config/git_fetcher.go`.
const SAFE_KEYS: &[&str] = &[
    "lfs.allowincompletepush",
    "lfs.fetchexclude",
    "lfs.fetchinclude",
    "lfs.gitprotocol",
    "lfs.locksverify",
    "lfs.pushurl",
    "lfs.skipdownloaderrors",
    "lfs.url",
];

/// Whether `key` may be read from `.lfsconfig`.
///
/// `key` must be in the canonical form `git config --list` prints, with
/// the section and last component lowercased.
fn is_safe_key(key: &str) -> bool {
    let parts: Vec<&str> = key.split('.').collect();

    // An extension's `clean` and `smudge` run commands, so only its
    // `priority` is allowed.
    if parts.len() == 4 && parts[0] == "lfs" && parts[1] == "extension" && parts[3] == "priority" {
        return true;
    }

    // `remote.<name>.lfsurl` is the only safe key under `remote.*`.
    if parts.len() >= 3 && parts[0] == "remote" && *parts.last().unwrap() == "lfsurl" {
        return true;
    }

    // `lfs.<url>.access`, which sets the auth scheme for a URL. As in
    // upstream, only under `lfs.`.
    if parts.len() >= 3 && parts[0] == "lfs" && *parts.last().unwrap() == "access" {
        return true;
    }

    SAFE_KEYS.contains(&key)
}

/// Canonicalize a config key the way git does.
///
/// The first and last components are lowercased. The middle, such as a URL
/// or remote name, is case-sensitive and kept as is.
pub(crate) fn fold_key(key: &str) -> String {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.len() < 3 {
        return key.to_lowercase();
    }
    let last = parts.len() - 1;
    let middle = parts[1..last].join(".");
    format!(
        "{}.{}.{}",
        parts[0].to_lowercase(),
        middle,
        parts[last].to_lowercase(),
    )
}

/// Config entries as `(key, value)`, in the order git lists them.
pub(crate) type ConfigList = Vec<(String, String)>;

/// Git's merged config and the repository's `.lfsconfig`, as they were
/// when it was loaded.
///
/// Lookups don't run `git`, so a command loads this once and passes it
/// to whatever needs a setting. Anything set in git's config wins over
/// `.lfsconfig`, as in upstream, and only the keys that are safe to take
/// from a repository are read from `.lfsconfig`.
///
/// A change made later, also by [`set`], isn't seen: load again for that.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Git's entries, in the order git lists them. The last of a key is
    /// its value.
    git: ConfigList,
    /// The safe entries of `.lfsconfig`, in the file's order.
    lfsconfig: ConfigList,
    /// The keys of `.lfsconfig` that were left out, sorted.
    ignored: Vec<String>,
    /// Why `.lfsconfig` couldn't be read, if it couldn't.
    lfsconfig_error: Option<Error>,
    /// The `insteadOf` and `pushInsteadOf` aliases, built when first
    /// asked for.
    pub(crate) aliases: OnceLock<[crate::aliases::Aliases; 2]>,
}

impl Config {
    /// Read the config that applies in `cwd`.
    ///
    /// Outside a repository that's the global and system config. Errors
    /// when git can't read it, as with a syntax error in a config file.
    ///
    /// `.lfsconfig` is read from the working tree, then the index, then
    /// `HEAD`, and the first one found is used. A bare repository reads
    /// only `HEAD`. One that can't be parsed is left out, with
    /// [`lfsconfig_error`](Self::lfsconfig_error) set.
    pub fn load(cwd: &Path) -> Result<Self, Error> {
        Ok(crate::Repo::open(cwd)?.config().clone())
    }

    /// [`load`](Self::load) through `backend`, for a caller that already
    /// knows the root of the working tree, if there is one, and whether
    /// the repository is bare.
    pub(crate) fn load_in(
        backend: &dyn Backend,
        cwd: &Path,
        work_tree: Option<&Path>,
        bare: bool,
    ) -> Result<Self, Error> {
        let git = backend
            .config()
            .map_err(|source| Error::ReadConfig { source })?;
        let root = work_tree.unwrap_or(cwd);
        let (from_file, lfsconfig_error) = match read_lfsconfig(backend, root, bare) {
            Ok(entries) => (entries.unwrap_or_default(), None),
            Err(source) => (ConfigList::new(), Some(Error::ReadLfsConfig { source })),
        };
        Ok(Self {
            lfsconfig_error,
            ..Self::from_entries(git, from_file)
        })
    }

    /// A config with these entries, for tests and for callers that have
    /// no repository.
    ///
    /// `git` is in the order git lists entries, so the last of a key
    /// wins. `lfsconfig` is every entry of the file: the unsafe ones are
    /// left out here.
    pub fn from_entries(
        git: impl IntoIterator<Item = (String, String)>,
        lfsconfig: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let fold = |(key, value): (String, String)| (fold_key(&key), value);
        let mut ignored = Vec::new();
        let lfsconfig = lfsconfig
            .into_iter()
            .map(fold)
            .filter(|(key, _)| {
                let safe = is_safe_key(key);
                if !safe {
                    ignored.push(key.clone());
                }
                safe
            })
            .collect();
        ignored.sort();
        ignored.dedup();
        Self {
            git: git.into_iter().map(fold).collect(),
            lfsconfig,
            ignored,
            lfsconfig_error: None,
            aliases: OnceLock::new(),
        }
    }

    /// The value of `key`, without surrounding whitespace.
    ///
    /// A key that's set without a value, which git reads as true, gives
    /// an empty string.
    pub fn get(&self, key: &str) -> Option<&str> {
        let key = fold_key(key);
        last_value(&self.git, &key).or_else(|| last_value(&self.lfsconfig, &key))
    }

    /// Every value of `key`, in order.
    ///
    /// Those from git's config if it sets the key at all, else those
    /// from `.lfsconfig`.
    pub fn get_all(&self, key: &str) -> Vec<&str> {
        let key = fold_key(key);
        let from_git = all_values(&self.git, &key);
        if from_git.is_empty() {
            all_values(&self.lfsconfig, &key)
        } else {
            from_git
        }
    }

    /// The boolean setting `key`, read with [`parse_bool`].
    pub fn bool(&self, key: &str, default: bool) -> bool {
        parse_bool(self.get(key), default)
    }

    /// Every entry as `(key, value)`, with the key as `git config
    /// --list` prints it.
    ///
    /// `.lfsconfig` comes first and then git's config, so that of two
    /// entries for one key, the later is the one that applies.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.lfsconfig
            .iter()
            .chain(&self.git)
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Git's own entries as `(key, value)`, without `.lfsconfig`, in the
    /// order `git config --list` prints them.
    pub fn git_entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.git.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Why `.lfsconfig` couldn't be read, such as a syntax error in it.
    ///
    /// Git's own config still applies then. Upstream reads no config at
    /// all in that case.
    pub fn lfsconfig_error(&self) -> Option<&Error> {
        self.lfsconfig_error.as_ref()
    }

    /// The keys of `.lfsconfig` that were left out as unsafe, sorted.
    pub fn ignored_lfsconfig_keys(&self) -> &[String] {
        &self.ignored
    }

    /// The `lfs.*` values that clash, as upstream's `git lfs env` warns.
    ///
    /// `.lfsconfig` and git's config are read in that order. Within
    /// each, a repeated key clashes when its value differs from the
    /// last value read for it.
    pub fn clashes(&self) -> Vec<Clash> {
        find_clashes([&self.lfsconfig, &self.git])
    }
}

/// The last value of `key` in `entries`, trimmed.
fn last_value<'a>(entries: &'a ConfigList, key: &str) -> Option<&'a str> {
    entries
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.trim())
}

/// Every value of `key` in `entries`, trimmed.
fn all_values<'a>(entries: &'a ConfigList, key: &str) -> Vec<&'a str> {
    entries
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.trim())
        .collect()
}

/// An `lfs.*` key set more than once in one config source, with a value
/// that differs from the one before it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Clash {
    /// The key, as `git config --list` prints it.
    pub key: String,
    /// The values read for `key` before this one, from `.lfsconfig` and
    /// then git's config.
    pub earlier: Vec<String>,
    /// The value that differs from the last of them.
    pub value: String,
}

fn find_clashes<'a>(sources: impl IntoIterator<Item = &'a ConfigList>) -> Vec<Clash> {
    let mut values: HashMap<&str, Vec<String>> = HashMap::new();
    let mut clashes = Vec::new();
    for source in sources {
        let mut seen = HashSet::new();
        for (key, value) in source {
            let earlier = values.entry(key).or_default();
            if !seen.insert(key)
                && key.starts_with("lfs.")
                && earlier.last().is_some_and(|last| last != value)
            {
                clashes.push(Clash {
                    key: key.clone(),
                    earlier: earlier.clone(),
                    value: value.clone(),
                });
            }
            earlier.push(value.clone());
        }
    }
    clashes
}

/// Read every entry of `.lfsconfig`, in order, with unsafe keys included.
///
/// Same order as upstream's `git/config.go::Sources`: working tree,
/// index, then `HEAD`, or only `HEAD` in a bare repository. The first one
/// found wins. The index has it without the working tree after a
/// `git read-tree`, for one.
fn read_lfsconfig(
    backend: &dyn Backend,
    root: &Path,
    bare: bool,
) -> Result<Option<ConfigList>, BackendError> {
    let file = root.join(".lfsconfig");
    if !bare && file.is_file() {
        return backend.config_file(&file).map(Some);
    }
    if !bare && let Some(entries) = backend.config_blob(":.lfsconfig")? {
        return Ok(Some(entries));
    }
    backend.config_blob("HEAD:.lfsconfig")
}

/// Parse the output of `git config --list --null` into its entries, in
/// order.
///
/// Each entry ends with a NUL, and its key and value are separated by the
/// first newline, so a value containing a newline can't start another
/// entry, as in upstream's `ParseConfigEntries`. A key without a value,
/// which git reads as true, gets an empty one. Git already prints keys in
/// canonical case.
pub(crate) fn parse_list_entries(bytes: &[u8]) -> ConfigList {
    String::from_utf8_lossy(bytes)
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry.split_once('\n') {
            Some((k, v)) => (k.to_owned(), v.to_owned()),
            None => (entry.to_owned(), String::new()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Shell;
    use std::process::Command;
    use tempfile::TempDir;

    #[test]
    fn booleans_parse_like_upstream() {
        for (value, default, want) in [
            (None, true, true),
            (None, false, false),
            (Some(""), true, true),
            (Some(""), false, false),
            (Some("true"), false, true),
            (Some("TRUE"), false, true),
            (Some("1"), false, true),
            (Some("on"), false, true),
            (Some("yes"), false, true),
            (Some("t"), false, true),
            (Some("false"), true, false),
            (Some("False"), true, false),
            (Some("0"), true, false),
            (Some("off"), true, false),
            (Some("no"), true, false),
            (Some("f"), true, false),
            // Unrecognized is false, whatever the default.
            (Some("maybe"), true, false),
            (Some("2"), false, false),
        ] {
            assert_eq!(parse_bool(value, default), want, "{value:?}, {default}");
        }
    }

    fn init_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let status = Command::new("git")
            .args(["init", "--quiet"])
            .arg(tmp.path())
            .status()
            .unwrap();
        assert!(status.success());
        tmp
    }

    fn git(repo: &TempDir, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn snapshot_reads_git_config_then_lfsconfig() {
        let tmp = init_repo();
        let included = tmp.path().join("included");
        std::fs::write(&included, "[lfs]\n\tfromInclude = yes\n").unwrap();
        std::fs::write(
            tmp.path().join(".git/config"),
            format!(
                "[core]\n\trepositoryformatversion = 0\n\
                 [lfs]\n\turl = https://one\n\turl = https://two\n\
                 \tbare\n\tpadded = \"  spaced  \"\n\tempty =\n\
                 [lfs \"https://Host/Repo\"]\n\tAccess = basic\n\
                 [remote \"Origin\"]\n\turl = https://host/repo\n\
                 [include]\n\tpath = {}\n",
                included.display()
            ),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join(".lfsconfig"),
            "[lfs]\n\turl = https://from-lfsconfig\n\tfetchexclude = a\n\
             \tfetchexclude = b\n\tstandalonetransferagent = evil\n\
             [remote \"origin\"]\n\tlfsurl = https://lfs\n",
        )
        .unwrap();

        let config = Config::load(tmp.path()).unwrap();
        for (key, want) in [
            // The last value in git's config wins, and over `.lfsconfig`.
            ("lfs.url", Some("https://two")),
            ("LFS.URL", Some("https://two")),
            ("lfs.bare", Some("")),
            ("lfs.padded", Some("spaced")),
            ("lfs.empty", Some("")),
            ("lfs.fromInclude", Some("yes")),
            // The middle of a key keeps its case.
            ("lfs.https://Host/Repo.access", Some("basic")),
            ("lfs.https://host/repo.access", None),
            ("remote.Origin.url", Some("https://host/repo")),
            ("remote.origin.url", None),
            ("remote.origin.lfsurl", Some("https://lfs")),
            ("lfs.fetchexclude", Some("b")),
            ("lfs.standalonetransferagent", None),
            ("lfs.unset", None),
            ("core.repositoryformatversion", Some("0")),
        ] {
            assert_eq!(config.get(key), want, "{key}");
        }
        assert_eq!(config.get_all("lfs.url"), ["https://one", "https://two"]);
        assert_eq!(config.get_all("lfs.fetchexclude"), ["a", "b"]);
        assert_eq!(
            config.ignored_lfsconfig_keys(),
            ["lfs.standalonetransferagent"]
        );
        assert!(config.bool("lfs.fromInclude", false));
        assert!(config.bool("lfs.unset", true));
        assert_eq!(
            config.clashes(),
            [
                Clash {
                    key: "lfs.fetchexclude".into(),
                    earlier: vec!["a".into()],
                    value: "b".into(),
                },
                Clash {
                    key: "lfs.url".into(),
                    earlier: vec!["https://from-lfsconfig".into(), "https://one".into()],
                    value: "https://two".into(),
                },
            ]
        );
    }

    #[test]
    fn snapshot_reads_lfsconfig_from_the_index_and_from_head() {
        let tmp = init_repo();
        git(&tmp, &["config", "user.name", "t"]);
        git(&tmp, &["config", "user.email", "t@example.com"]);
        git(&tmp, &["config", "commit.gpgsign", "false"]);
        let file = tmp.path().join(".lfsconfig");
        std::fs::write(&file, "[lfs]\n\turl = https://head\n").unwrap();
        git(&tmp, &["add", ".lfsconfig"]);
        git(&tmp, &["commit", "--quiet", "-m", "one"]);
        std::fs::write(&file, "[lfs]\n\turl = https://index\n").unwrap();
        git(&tmp, &["add", ".lfsconfig"]);
        std::fs::write(&file, "[lfs]\n\turl = https://worktree\n").unwrap();

        let url = || {
            Config::load(tmp.path())
                .unwrap()
                .get("lfs.url")
                .map(str::to_owned)
        };
        assert_eq!(url().as_deref(), Some("https://worktree"));
        std::fs::remove_file(&file).unwrap();
        assert_eq!(url().as_deref(), Some("https://index"));
        git(&tmp, &["rm", "--quiet", "--cached", ".lfsconfig"]);
        assert_eq!(url().as_deref(), Some("https://head"));
    }

    #[test]
    fn snapshot_outside_a_repository_is_the_global_config() {
        let tmp = TempDir::new().unwrap();
        let config = Config::load(tmp.path()).unwrap();
        assert_eq!(config.get("lfs.surely.not.set"), None);
        assert!(config.ignored_lfsconfig_keys().is_empty());
    }

    #[test]
    fn snapshot_from_entries_folds_keys_and_drops_unsafe_ones() {
        let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        let config = Config::from_entries(
            [pair("LFS.Url", "https://git"), pair("lfs.x.Access", "none")],
            [
                pair("lfs.url", "https://file"),
                pair("lfs.pushurl", "https://push"),
                pair("core.askpass", "evil"),
            ],
        );
        assert_eq!(config.get("lfs.url"), Some("https://git"));
        assert_eq!(config.get("lfs.pushurl"), Some("https://push"));
        assert_eq!(config.get("lfs.x.access"), Some("none"));
        assert_eq!(config.get("lfs.X.access"), None);
        assert_eq!(config.get("core.askpass"), None);
        assert_eq!(config.ignored_lfsconfig_keys(), ["core.askpass"]);
        let keys: Vec<&str> = config.entries().map(|(k, _)| k).collect();
        assert_eq!(keys, ["lfs.url", "lfs.pushurl", "lfs.url", "lfs.x.access"]);
    }

    #[test]
    fn get_unset_key_returns_none() {
        let tmp = init_repo();
        let repo = Repo::open(tmp.path()).unwrap();
        let v = get(&repo, ConfigScope::Local, "filter.lfs.clean").unwrap();
        assert_eq!(v, None);
    }

    #[test]
    fn set_then_get_round_trips() {
        let tmp = init_repo();
        let repo = Repo::open(tmp.path()).unwrap();
        set(
            &repo,
            ConfigScope::Local,
            "filter.lfs.clean",
            "git-lfs clean -- %f",
        )
        .unwrap();
        let v = get(&repo, ConfigScope::Local, "filter.lfs.clean").unwrap();
        assert_eq!(v.as_deref(), Some("git-lfs clean -- %f"));
    }

    #[test]
    fn unset_removes_key() {
        let tmp = init_repo();
        let repo = Repo::open(tmp.path()).unwrap();
        set(&repo, ConfigScope::Local, "filter.lfs.required", "true").unwrap();
        unset(&repo, ConfigScope::Local, "filter.lfs.required").unwrap();
        let v = get(&repo, ConfigScope::Local, "filter.lfs.required").unwrap();
        assert_eq!(v, None);
    }

    #[test]
    fn unset_missing_key_is_ok() {
        let tmp = init_repo();
        let repo = Repo::open(tmp.path()).unwrap();
        unset(&repo, ConfigScope::Local, "never.was.set").unwrap();
    }

    #[test]
    fn safe_key_classification() {
        // From the hardcoded list.
        assert!(is_safe_key("lfs.url"));
        assert!(is_safe_key("lfs.fetchinclude"));
        assert!(is_safe_key("lfs.locksverify"));

        // Per-URL access setting, where the middle component is a URL.
        assert!(is_safe_key("lfs.http://example.com/repo.git.access"));
        assert!(is_safe_key("lfs.https://host.access"));
        // `access` keys are only safe under `lfs.`.
        assert!(!is_safe_key("other.example.access"));
        assert!(!is_safe_key("http.https://host.access"));

        // Only `lfsurl` is safe under `remote.*`.
        assert!(is_safe_key("remote.origin.lfsurl"));
        assert!(!is_safe_key("remote.origin.url"));
        assert!(!is_safe_key("remote.origin.pushurl"));

        // Extension priority is safe, but clean and smudge run commands.
        assert!(is_safe_key("lfs.extension.foo.priority"));
        assert!(!is_safe_key("lfs.extension.foo.clean"));
        assert!(!is_safe_key("lfs.extension.foo.smudge"));

        // Credential and core settings are never safe.
        assert!(!is_safe_key("core.askpass"));
        assert!(!is_safe_key("credential.helper"));
        assert!(!is_safe_key("lfs.concurrenttransfers"));
    }

    #[test]
    fn fold_key_lowercases_first_and_last_only() {
        assert_eq!(fold_key("LFS.URL"), "lfs.url");
        assert_eq!(
            fold_key("LFS.http://Example.com.ACCESS"),
            "lfs.http://Example.com.access"
        );
        assert_eq!(fold_key("Section.Key"), "section.key");
    }

    #[test]
    fn parse_list_handles_values_with_equals() {
        let raw = b"lfs.url\nhttp://example.com/path?x=1\0remote.origin.lfsurl\nhttp://a\0";
        let config = Config::from_entries([], parse_list_entries(raw));
        assert_eq!(config.get("lfs.url"), Some("http://example.com/path?x=1"));
        assert_eq!(config.get("remote.origin.lfsurl"), Some("http://a"));
    }

    #[test]
    fn clashes_are_repeated_lfs_keys_with_new_values() {
        let list = |entries: &[(&str, &str)]| -> ConfigList {
            entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let lfsconfig = list(&[("lfs.url", "a")]);
        let gitconfig = list(&[
            // The first value in a source never clashes.
            ("lfs.url", "b"),
            ("lfs.url", "b"),
            ("lfs.url", "c"),
            ("remote.origin.url", "x"),
            ("remote.origin.url", "y"),
        ]);
        assert_eq!(
            find_clashes([&lfsconfig, &gitconfig]),
            vec![Clash {
                key: "lfs.url".into(),
                earlier: vec!["a".into(), "b".into(), "b".into()],
                value: "c".into(),
            }]
        );
    }

    #[test]
    fn parse_list_collects_repeated_keys_in_order() {
        let raw = b"lfs.fetchinclude\na\0lfs.fetchinclude\nb\0";
        let config = Config::from_entries([], parse_list_entries(raw));
        assert_eq!(config.get_all("lfs.fetchinclude"), ["a", "b"]);
    }

    #[test]
    fn lfsconfig_falls_back_to_head_blob_when_no_working_tree_file() {
        // No working-tree `.lfsconfig`, but HEAD has one committed.
        let tmp = init_repo();
        let path = tmp.path();
        // Configure a local identity so commits work without HOME.
        let _ = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["config", "user.name", "test"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["config", "user.email", "test@example.com"])
            .status();
        std::fs::write(
            path.join(".lfsconfig"),
            "[lfs]\n\turl = http://from-head/\n",
        )
        .unwrap();
        let _ = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["add", ".lfsconfig"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["-c", "commit.gpgsign=false", "commit", "-m", "init"])
            .status();
        // Remove the working-tree copy so only HEAD has it.
        std::fs::remove_file(path.join(".lfsconfig")).unwrap();

        let entries = Shell::open(path)
            .0
            .config_blob("HEAD:.lfsconfig")
            .unwrap()
            .unwrap();
        assert_eq!(
            entries,
            vec![("lfs.url".to_owned(), "http://from-head/".to_owned())]
        );
    }

    #[test]
    fn a_missing_lfsconfig_blob_is_none() {
        let tmp = init_repo();
        // Empty repo: no `:.lfsconfig`, no `HEAD:.lfsconfig`.
        assert!(
            Shell::open(tmp.path())
                .0
                .config_blob(":.lfsconfig")
                .unwrap()
                .is_none()
        );
        assert!(
            Shell::open(tmp.path())
                .0
                .config_blob("HEAD:.lfsconfig")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn lfsconfig_value_with_newline_does_not_inject_a_key() {
        let repo = init_repo();
        let set = |key: &str, value: &str| {
            let status = Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(["config", "--file=.lfsconfig", key, value])
                .status()
                .unwrap();
            assert!(status.success());
        };
        set("lfs.url", "http://real-endpoint");
        set("lfs.fetchinclude", "x\nlfs.url=http://injected-endpoint");

        let config = Config::load(repo.path()).unwrap();
        assert_eq!(config.get("lfs.url"), Some("http://real-endpoint"));
    }

    /// A broken `.lfsconfig` is reported, and Git's own config still
    /// applies without it.
    #[test]
    fn a_broken_lfsconfig_is_reported() {
        let tmp = crate::tests::commit_helper::init_repo();
        std::fs::write(tmp.path().join(".lfsconfig"), "[lfs\n\turl = x\n").unwrap();
        let repo = crate::Repo::open(tmp.path()).unwrap();
        let config = repo.config();
        assert!(config.lfsconfig_error().is_some());
        assert!(
            config
                .git_entries()
                .any(|(k, v)| (k, v) == ("user.name", "test"))
        );

        std::fs::write(tmp.path().join(".lfsconfig"), "[lfs]\n\turl = https://x\n").unwrap();
        let repo = crate::Repo::open(tmp.path()).unwrap();
        let config = repo.config();
        assert!(config.lfsconfig_error().is_none());
        assert_eq!(config.get("lfs.url"), Some("https://x"));
        assert!(!config.git_entries().any(|(k, _)| k == "lfs.url"));
    }
}
