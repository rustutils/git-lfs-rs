//! Find the LFS server URL for a remote.
//!
//! [`resolve_endpoint`] follows the [server discovery] rules. The first of
//! these that is set wins:
//!
//! 1. The `GIT_LFS_URL` environment variable.
//! 2. `lfs.url`.
//! 3. `remote.<name>.lfsurl`.
//! 4. `remote.<name>.url`, turned into an LFS URL by [`derive_lfs_url`].
//!
//! A local path in any of these, or as the remote, becomes a `file://` URL
//! with [`local_path_url`].
//!
//! `lfs.url` and `remote.<name>.lfsurl` can also come from `.lfsconfig`, at
//! the lowest priority. `url.<base>.insteadOf` aliases apply to every URL.
//!
//! Without a remote name, `<name>` is `origin`, or the only remote if there
//! is no `origin`. When nothing above is set, a remote name that looks like
//! a URL is used as the remote URL. Without a remote name, the URL of the
//! last `git fetch` in `FETCH_HEAD` is the last resort.
//!
//! Uploads first check `lfs.pushurl`, `remote.<name>.lfspushurl`, and
//! `remote.<name>.pushurl`, each ahead of its fetch counterpart, and rewrite
//! URLs with `url.<base>.pushInsteadOf` before `insteadOf`.
//!
//! An SSH remote such as `git@github.com:foo/bar.git` gets the HTTPS
//! endpoint `https://github.com/foo/bar.git/info/lfs`. [`parse_ssh_url`]
//! keeps the SSH details, which callers need to run `git-lfs-authenticate`
//! or `git-lfs-transfer` on the server.
//!
//! [server discovery]: https://gitlab.com/rustutils/git-lfs-rs/-/blob/main/docs/api/server-discovery.md

use std::path::Path;

use percent_encoding::percent_decode_str;

use crate::{Config, Error, FileAction, FileError, Repo};

const DEFAULT_REMOTE: &str = "origin";

/// An error from resolving an endpoint.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EndpointError {
    /// Reading config failed.
    #[error(transparent)]
    Git(#[from] Error),
    /// `FETCH_HEAD`, which says which remote was fetched from last,
    /// couldn't be read.
    #[error("can't read which remote was fetched from last")]
    FetchHead {
        #[source]
        source: FileError,
    },
    /// Nothing configured an endpoint for this remote.
    #[error("no LFS endpoint could be determined for remote {0:?}")]
    Unresolved(String),
    /// The remote URL has a form [`derive_lfs_url`] doesn't recognize.
    #[error("invalid remote URL {url:?}: {reason}")]
    InvalidUrl { url: String, reason: String },
}

/// The parts of an SSH remote URL needed to run commands on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SshInfo {
    /// `<user>@<host>`, or just `<host>` if the URL has no user. An IPv6
    /// address is without its square brackets, as `ssh` takes it.
    pub user_and_host: String,
    /// The repository path in upstream's form.
    ///
    /// `ssh://host/foo/bar.git` gives `/foo/bar.git`, with the leading
    /// slash. `git@host:foo/bar.git` gives `foo/bar.git`, without one.
    pub path: String,
    /// The port, as in `ssh://host:22/path` and `[git@host:22]:path`.
    ///
    /// `None` for a URL without one.
    pub port: Option<String>,
}

/// A resolved LFS endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EndpointInfo {
    /// The LFS server URL.
    ///
    /// URLs derived from `remote.<name>.url` are HTTP(S) or `file://`.
    /// Configured LFS URLs such as `lfs.url` are returned as they are.
    pub url: String,
    /// The SSH details, if the URL the endpoint came from was an SSH URL.
    pub ssh: Option<SshInfo>,
}

/// Whether an endpoint is for downloading or uploading.
///
/// Uploads can have their own URLs, such as `lfs.pushurl`.
pub use git_lfs_creds::Operation;

/// Resolve the LFS endpoint URL for `remote` in the repository at `cwd`.
///
/// Pass `None` for the default remote. The [module docs](crate::endpoint)
/// give the order of lookups.
pub fn endpoint_for_remote(repo: &Repo, remote: Option<&str>) -> Result<String, EndpointError> {
    Ok(resolve_endpoint(repo, remote)?.url)
}

/// Like [`endpoint_for_remote`], but also returns the SSH details.
pub fn resolve_endpoint(repo: &Repo, remote: Option<&str>) -> Result<EndpointInfo, EndpointError> {
    resolve_endpoint_for(repo, remote, Operation::Download)
}

/// Like [`resolve_endpoint`], for `operation`.
pub fn resolve_endpoint_for(
    repo: &Repo,
    remote: Option<&str>,
    operation: Operation,
) -> Result<EndpointInfo, EndpointError> {
    let upload = operation == Operation::Upload;
    let rewrite = |url: &str| -> String {
        if upload {
            repo.config().rewrite_push_url(url)
        } else {
            repo.config().rewrite_url(url)
        }
    };
    let direct = |url: &str| -> Result<EndpointInfo, EndpointError> {
        let rewritten = rewrite(url);
        if let Some(file_url) = local_path_url(repo.cwd(), &rewritten) {
            return Ok(EndpointInfo {
                url: file_url,
                ssh: None,
            });
        }
        let ssh = parse_ssh_url(&rewritten);
        Ok(EndpointInfo {
            url: rewritten,
            ssh,
        })
    };
    let from_clone_url = |url: &str| -> Result<EndpointInfo, EndpointError> {
        // Rewrite aliases first, so `derive_lfs_url` sees a real URL
        // instead of something like `gh:org/repo`.
        let rewritten = rewrite(url);
        if let Some(file_url) = local_path_url(repo.cwd(), &rewritten) {
            return Ok(EndpointInfo {
                url: file_url,
                ssh: None,
            });
        }
        Ok(EndpointInfo {
            url: derive_lfs_url(&rewritten)?,
            ssh: parse_ssh_url(&rewritten),
        })
    };

    let caller_specified_remote = remote.is_some();
    let named_remote = remote;

    if let Some(v) = std::env::var_os("GIT_LFS_URL") {
        let s = v.to_string_lossy().into_owned();
        if !s.is_empty() {
            return direct(&s);
        }
    }

    if upload && let Some(v) = repo.config().get("lfs.pushurl") {
        return direct(v);
    }
    if let Some(v) = repo.config().get("lfs.url") {
        return direct(v);
    }

    // Like upstream, a default remote that has no URL, such as the `.`
    // of a branch that tracks a local one, gives way to `origin`.
    let remote = match named_remote {
        Some(remote) => remote.to_owned(),
        None => {
            let remote = default_remote(repo)?;
            let has_url = |key: &str| {
                repo.config()
                    .get(&format!("remote.{remote}.{key}"))
                    .is_some()
            };
            if remote == DEFAULT_REMOTE || has_url("lfsurl") || has_url("url") {
                remote
            } else {
                DEFAULT_REMOTE.to_owned()
            }
        }
    };

    if upload && let Some(v) = repo.config().get(&format!("remote.{remote}.lfspushurl")) {
        return direct(v);
    }
    if let Some(v) = repo.config().get(&format!("remote.{remote}.lfsurl")) {
        return direct(v);
    }

    if upload && let Some(url) = repo.config().get(&format!("remote.{remote}.pushurl")) {
        return from_clone_url(url);
    }
    if let Some(url) = remote_url(repo.config(), &remote) {
        return from_clone_url(url);
    }

    // The caller may have passed a URL in place of a remote name, as in
    // `git lfs push https://host/repo`.
    if looks_like_url(&remote) {
        return from_clone_url(&remote);
    }
    // Or a local path, as in `git push ../other`.
    if let Some(file_url) = local_path_url(repo.cwd(), &remote) {
        return Ok(EndpointInfo {
            url: file_url,
            ssh: None,
        });
    }

    // Use the URL of the last `git fetch`. This lets the smudge filter
    // find objects in a repository filled by `git fetch <url> <ref>`
    // without a remote. A named remote means the
    // caller wants that remote, so this doesn't apply.
    if !caller_specified_remote && let Some(url) = read_fetch_head_url(repo)? {
        return from_clone_url(&url);
    }

    Err(EndpointError::Unresolved(remote))
}

/// Read the source URL of the last `git fetch` from `FETCH_HEAD`.
///
/// Like upstream, only the first line is read. See
/// [`fetch_head_line_url`] for the lines that have a URL. Returns `None`
/// if the file is missing or its first line has none.
fn read_fetch_head_url(repo: &Repo) -> Result<Option<String>, EndpointError> {
    let Ok(git_dir) = repo.git_dir() else {
        return Ok(None);
    };
    let path = git_dir.join("FETCH_HEAD");
    let content = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(EndpointError::FetchHead {
                source: FileError::new(FileAction::Read, path, source),
            });
        }
    };
    Ok(content
        .lines()
        .next()
        .and_then(fetch_head_line_url)
        .map(str::to_owned))
}

/// The URL in a line of `FETCH_HEAD`, such as
/// `<oid>\t\tbranch 'main' of <url>`.
///
/// This follows upstream's pattern: an object ID, a tab, an optional
/// `not-for-merge`, a tab, an optional `tag ` or `branch `, a quoted
/// name, ` of `, and a URL of letters, digits, and `/.-:_` only. So
/// there's no URL when only `HEAD` was fetched, since git then writes
/// `<oid>\t\t<url>`, and none for a URL with other characters, such as
/// the `@` of `git@host:repo`.
fn fetch_head_line_url(line: &str) -> Option<&str> {
    let (oid, rest) = line.split_once('\t')?;
    let is_oid = (40..=64).contains(&oid.len())
        && oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !is_oid {
        return None;
    }
    let rest = rest.strip_prefix("not-for-merge").unwrap_or(rest);
    let rest = rest.strip_prefix('\t')?;
    let rest = rest
        .strip_prefix("tag ")
        .or_else(|| rest.strip_prefix("branch "))
        .unwrap_or(rest);
    let rest = rest.strip_prefix('\'')?;
    // The name may itself hold `' of `, so take the last one.
    let (_, url) = rest.rsplit_once("' of ")?;
    let is_url = !url.is_empty()
        && url
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/.-:_".contains(&b));
    is_url.then_some(url)
}

/// The remote to use when none is named, like upstream's `Remote`.
///
/// This is the first of: the remote the current branch tracks
/// (`branch.<name>.remote`), `remote.lfsdefault`, the only remote if
/// there's just one, and `origin`.
pub fn default_remote(repo: &Repo) -> Result<String, Error> {
    if let Some(branch) = repo.current_branch()?
        && let Some(remote) = repo.config().get(&format!("branch.{branch}.remote"))
    {
        return Ok(remote.to_owned());
    }
    if let Some(remote) = repo.config().get("remote.lfsdefault") {
        return Ok(remote.to_owned());
    }
    if let [only] = repo.remotes()? {
        return Ok(only.clone());
    }
    Ok(DEFAULT_REMOTE.to_owned())
}

/// Whether a remote name argument should be treated as a URL.
///
/// True if `s` contains `://` or `@`. A bare `host:path` without a user
/// is not treated as a URL.
pub fn looks_like_url(s: &str) -> bool {
    s.contains("://") || s.contains('@')
}

/// The remote that pushes go to, if one is configured.
///
/// Like upstream's `PushRemote`, this is the first of
/// `branch.<current>.pushRemote`, `remote.lfspushdefault`, and
/// `remote.pushDefault` that is set. `None` means the default remote.
pub fn push_remote(repo: &Repo) -> Result<Option<String>, Error> {
    if let Some(branch) = repo.current_branch()?
        && let Some(remote) = repo.config().get(&format!("branch.{branch}.pushRemote"))
    {
        return Ok(Some(remote.to_owned()));
    }
    Ok(["remote.lfspushdefault", "remote.pushDefault"]
        .into_iter()
        .find_map(|key| repo.config().get(key))
        .map(str::to_owned))
}

/// The `file://` URL for `s` if it's a path to a local repository, like
/// upstream's `RewriteLocalPathAsURL`.
///
/// An absolute path, or a relative one that exists from `cwd`, counts.
/// The URL points at the `.git` directory when there is one, so a
/// working tree and its `.git` give the same URL. A path that doesn't
/// exist, or anything that could be a URL or `host:path`, gives `None`.
pub fn local_path_url(cwd: &Path, s: &str) -> Option<String> {
    if s.is_empty() || s.contains("://") {
        return None;
    }
    let absolute = Path::new(s).is_absolute();
    if !absolute && (bare_ssh_split(s).is_some() || !cwd.join(s).exists()) {
        return None;
    }
    let mut path = crate::path::clean(&cwd.join(s));
    let git_path = if path.file_name().is_some_and(|n| n == ".git") {
        let git_path = path.clone();
        path.pop();
        git_path
    } else {
        path.join(".git")
    };
    if git_path.exists() {
        path = git_path;
    } else if !path.exists() {
        return None;
    }
    let slashed = path.to_string_lossy().replace('\\', "/");
    // A Windows path like `C:/x` needs a slash before it.
    let lead = if slashed.starts_with('/') { "" } else { "/" };
    Some(format!("file://{lead}{slashed}"))
}

/// The remote's `remote.<name>.url`.
pub fn remote_url<'a>(config: &'a Config, remote: &str) -> Option<&'a str> {
    config.get(&format!("remote.{remote}.url"))
}

/// Convert a clone URL into the matching LFS endpoint URL.
///
/// Follows upstream's `NewEndpointFromCloneURL`:
///
/// - `https://host/path` and `https://host/path.git` become
///   `https://host/path.git/info/lfs`. `http://` stays `http://`.
/// - `ssh://[user@]host[:port]/path` becomes
///   `https://host/path.git/info/lfs`, dropping the user and port. The
///   `git+ssh://` and `ssh+git://` schemes work the same way.
/// - `[user@]host:path` becomes `https://host/path.git/info/lfs`.
/// - `git://host/path` becomes `https://host/path.git/info/lfs`.
/// - `file://` URLs are returned without a trailing slash.
///
/// Anything else is an error. [`local_path_url`] handles local paths.
pub fn derive_lfs_url(remote_url: &str) -> Result<String, EndpointError> {
    let trimmed = remote_url.trim();
    if trimmed.is_empty() {
        return Err(EndpointError::InvalidUrl {
            url: remote_url.to_owned(),
            reason: "empty URL".into(),
        });
    }

    if let Some(rest) = trimmed.strip_prefix("file://") {
        // Objects go through the `lfs-standalone-file` adapter.
        return Ok(format!("file://{}", rest.strip_suffix('/').unwrap_or(rest)));
    }

    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Ok(append_lfs_path(trimmed));
    }
    if let Some(rest) = strip_ssh_scheme(trimmed) {
        return ssh_to_https(rest, trimmed);
    }
    if let Some(rest) = trimmed.strip_prefix("git://") {
        return Ok(append_lfs_path(&format!("https://{rest}")));
    }

    // Bare SSH form: `[user@]host:path`.
    if let Some((host_part, path)) = bare_ssh_split(trimmed) {
        let host = SshHost::parse(host_part).url_host();
        return Ok(append_lfs_path(&format!(
            "https://{host}/{}",
            path.trim_start_matches('/'),
        )));
    }

    Err(EndpointError::InvalidUrl {
        url: remote_url.to_owned(),
        reason: "unrecognized URL form".into(),
    })
}

/// Extract the SSH details from a remote URL.
///
/// Recognizes `ssh://`, `git+ssh://`, `ssh+git://`, and bare
/// `[user@]host:path` URLs, like upstream's `EndpointFromSshUrl` and
/// `EndpointFromBareSshUrl`. Returns `None` for anything else, including
/// HTTP(S), `git://`, `file://`, and local paths.
pub fn parse_ssh_url(rawurl: &str) -> Option<SshInfo> {
    let trimmed = rawurl.trim();
    if let Some(rest) = strip_ssh_scheme(trimmed) {
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        if authority.is_empty() {
            return None;
        }
        let host = SshHost::parse(authority);
        // As a URL, the path is percent-decoded, as in upstream.
        return Some(SshInfo {
            user_and_host: host.user_and_host,
            path: format!(
                "/{}",
                percent_decode_str(path.trim_start_matches('/')).decode_utf8_lossy()
            ),
            port: host.port,
        });
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("git://")
        || trimmed.starts_with("file://")
    {
        return None;
    }
    let (host, path) = bare_ssh_split(trimmed)?;
    let host = SshHost::parse(host);
    Some(SshInfo {
        user_and_host: host.user_and_host,
        path: path.trim_start_matches('/').to_owned(),
        port: host.port,
    })
}

/// The host part of an SSH URL, read the way Git reads it (`connect.c`).
///
/// It's `[user@]host[:port]`. Square brackets go around an IPv6 address,
/// as in `[::1]:22` and `user@[::1]`, and may take in the user, as in
/// `[user@::1]`. In the scp-like form, whose colon starts the path, they
/// go around a host with a port: `[user@host:22]:path`.
#[derive(Debug, PartialEq, Eq)]
struct SshHost {
    /// `user@host` or `host`, without brackets, as `ssh` takes it.
    user_and_host: String,
    /// The port, if there is one. `host:` has none.
    port: Option<String>,
}

impl SshHost {
    fn parse(authority: &str) -> Self {
        // Brackets start the host, or follow the user's `@`.
        let open = match authority.find("@[") {
            Some(at) => Some(at + 1),
            None => authority.starts_with('[').then_some(0),
        };
        let bracketed = open.and_then(|open| {
            let close = open + authority[open..].find(']')?;
            Some((open, close))
        });
        let Some((open, close)) = bracketed else {
            return Self::split_port(authority);
        };
        let inside = format!("{}{}", &authority[..open], &authority[open + 1..close]);
        match authority[close + 1..].strip_prefix(':') {
            // A port after the brackets, as in `[::1]:22`.
            Some(port) if is_port(port) => Self {
                user_and_host: inside,
                port: Some(port.to_owned()),
            },
            // Or inside them, as in `[host:22]`.
            _ => Self::split_port(&inside),
        }
    }

    /// Split `[user@]host[:port]` at the host's first colon, if a port
    /// follows it. An IPv6 address has something else there, and is kept
    /// whole. A colon with nothing after it is dropped.
    fn split_port(user_and_host: &str) -> Self {
        let host_start = user_and_host.rfind('@').map_or(0, |at| at + 1);
        let colon = user_and_host[host_start..].find(':');
        let Some(colon) = colon.map(|colon| host_start + colon) else {
            return Self {
                user_and_host: user_and_host.to_owned(),
                port: None,
            };
        };
        let (before, after) = (&user_and_host[..colon], &user_and_host[colon + 1..]);
        if is_port(after) {
            Self {
                user_and_host: before.to_owned(),
                port: Some(after.to_owned()),
            }
        } else if after.is_empty() {
            Self {
                user_and_host: before.to_owned(),
                port: None,
            }
        } else {
            Self {
                user_and_host: user_and_host.to_owned(),
                port: None,
            }
        }
    }

    /// The host as it goes in a URL: without the user, and with brackets
    /// around an IPv6 address.
    fn url_host(&self) -> String {
        let host = self.user_and_host.rsplit('@').next().unwrap_or_default();
        if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        }
    }
}

fn is_port(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok()
}

/// Split a bare SSH URL `[user@]host:path` at the colon that starts the
/// path: the first one, or the first after square brackets, as in
/// `[::1]:path` and `user@[host:22]:path`.
///
/// Returns `None` for local paths such as `/foo/bar`, `./foo`, or
/// `C:\foo`.
fn bare_ssh_split(rawurl: &str) -> Option<(&str, &str)> {
    if rawurl.starts_with('/') || rawurl.starts_with('.') {
        return None;
    }
    if rawurl.contains('\\') {
        return None;
    }

    let open = match rawurl.find("@[") {
        Some(at) => Some(at + 1),
        None => rawurl.starts_with('[').then_some(0),
    };
    let host_end = open
        .and_then(|open| Some(open + rawurl[open..].find(']')?))
        .unwrap_or(0);
    let colon = host_end + rawurl[host_end..].find(':')?;
    let (host, path) = (&rawurl[..colon], &rawurl[colon + 1..]);
    if host.is_empty() || path.is_empty() {
        return None;
    }
    // A single letter before the colon is a Windows drive letter.
    if host.len() == 1 && host.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some((host, path))
}

/// `url` without its `ssh://`, `git+ssh://` or `ssh+git://`, if it starts
/// with one.
fn strip_ssh_scheme(url: &str) -> Option<&str> {
    ["ssh://", "git+ssh://", "ssh+git://"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme))
}

/// Convert `rest`, the part of the SSH URL `url` after its scheme, into
/// the matching HTTPS endpoint.
fn ssh_to_https(rest: &str, url: &str) -> Result<String, EndpointError> {
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        return Err(EndpointError::InvalidUrl {
            url: url.to_owned(),
            reason: "missing host".into(),
        });
    }
    let host = SshHost::parse(authority).url_host();
    Ok(append_lfs_path(&format!(
        "https://{host}/{}",
        path.trim_start_matches('/'),
    )))
}

/// The HTTPS URL of an SSH LFS URL such as `ssh://git@host:22/repo`.
///
/// This is the host and path, as in upstream's `EndpointFromSshUrl`, without
/// the `.git/info/lfs` that [`derive_lfs_url`] adds to a clone URL. A client
/// uses it when the server has no `git-lfs-authenticate`. `None` if `url`
/// isn't an SSH URL.
pub fn guessed_https_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (authority, path) = match strip_ssh_scheme(trimmed) {
        Some(rest) => rest.split_once('/').unwrap_or((rest, "")),
        None if trimmed.contains("://") => return None,
        None => bare_ssh_split(trimmed)?,
    };
    let host = SshHost::parse(authority).url_host();
    if host.is_empty() {
        return None;
    }
    Some(format!("https://{host}/{}", path.trim_start_matches('/')))
}

/// Append `/info/lfs` to a URL, adding `.git` first if it isn't there.
///
/// Trailing slashes are removed first.
fn append_lfs_path(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with(".git") {
        format!("{trimmed}/info/lfs")
    } else {
        format!("{trimmed}.git/info/lfs")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_url_path_decodes_only_hex_escapes() {
        let info = parse_ssh_url("ssh://host/a%20b%2Fc%+5d%").unwrap();
        // Not escapes: a sign isn't a hex digit, and `%` ends the input.
        assert_eq!(info.path, "/a b/c%+5d%");
    }

    #[test]
    fn fetch_head_line_url_follows_upstream_pattern() {
        let oid = "a".repeat(40);
        let url = "https://example.com/org/repo.git";
        for line in [
            format!("{oid}\t\tbranch 'main' of {url}"),
            format!("{oid}\tnot-for-merge\tbranch 'main' of {url}"),
            format!("{oid}\tnot-for-merge\ttag 'v1' of {url}"),
            format!("{oid}\t\t'refs/pull/1/head' of {url}"),
            format!("{}\t\tbranch 'main' of {url}", "b".repeat(64)),
        ] {
            assert_eq!(fetch_head_line_url(&line), Some(url), "{line}");
        }
        for line in [
            // Only `HEAD` was fetched.
            format!("{oid}\t\t{url}"),
            format!("{oid}\t\tbranch 'main' of git@example.com:org/repo"),
            format!("{oid}\t\tbranch 'main' of {url} extra"),
            format!("{oid} \tbranch 'main' of {url}"),
            format!("abc\t\tbranch 'main' of {url}"),
            format!("{oid}\t\tbranch main of {url}"),
            format!("{oid}\t\tbranch 'main' of "),
        ] {
            assert_eq!(fetch_head_line_url(&line), None, "{line}");
        }
    }

    #[test]
    fn ssh_url_path_is_percent_decoded() {
        let info = parse_ssh_url("ssh://git@host/my%20repo%0a%3bx%zz").unwrap();
        assert_eq!(info.path, "/my repo\n;x%zz");
        // A bare URL isn't a URL, so its path is kept.
        let info = parse_ssh_url("git@host:my%20repo").unwrap();
        assert_eq!(info.path, "my%20repo");
    }

    #[test]
    fn guessed_https_url_keeps_the_path() {
        let cases = [
            ("ssh://git@host:2222/repo", Some("https://host/repo")),
            ("ssh://host/a/b%0Ac", Some("https://host/a/b%0Ac")),
            ("git@host:org/repo.git", Some("https://host/org/repo.git")),
            ("https://host/repo", None),
        ];
        for (url, want) in cases {
            assert_eq!(guessed_https_url(url).as_deref(), want, "{url}");
        }
    }

    // ---- derive_lfs_url ---------------------------------------------------

    #[test]
    fn https_url_without_dotgit_gets_dotgit_info_lfs() {
        assert_eq!(
            derive_lfs_url("https://git-server.com/foo/bar").unwrap(),
            "https://git-server.com/foo/bar.git/info/lfs",
        );
    }

    #[test]
    fn https_url_with_dotgit_gets_just_info_lfs() {
        assert_eq!(
            derive_lfs_url("https://git-server.com/foo/bar.git").unwrap(),
            "https://git-server.com/foo/bar.git/info/lfs",
        );
    }

    #[test]
    fn http_url_is_preserved_as_http() {
        assert_eq!(
            derive_lfs_url("http://localhost:8080/foo/bar").unwrap(),
            "http://localhost:8080/foo/bar.git/info/lfs",
        );
    }

    #[test]
    fn trailing_slash_is_collapsed() {
        assert_eq!(
            derive_lfs_url("https://git-server.com/foo/bar/").unwrap(),
            "https://git-server.com/foo/bar.git/info/lfs",
        );
    }

    #[test]
    fn ssh_url_becomes_https() {
        assert_eq!(
            derive_lfs_url("ssh://git-server.com/foo/bar.git").unwrap(),
            "https://git-server.com/foo/bar.git/info/lfs",
        );
    }

    #[test]
    fn ssh_url_strips_user_and_port() {
        assert_eq!(
            derive_lfs_url("ssh://git@git-server.com:22/foo/bar.git").unwrap(),
            "https://git-server.com/foo/bar.git/info/lfs",
        );
    }

    #[test]
    fn bare_ssh_url_becomes_https() {
        assert_eq!(
            derive_lfs_url("git@github.com:user/repo.git").unwrap(),
            "https://github.com/user/repo.git/info/lfs",
        );
    }

    #[test]
    fn bare_ssh_without_user_becomes_https() {
        // `host:path/to/repo.git` is a valid bare SSH form.
        assert_eq!(
            derive_lfs_url("git-server.com:foo/bar.git").unwrap(),
            "https://git-server.com/foo/bar.git/info/lfs",
        );
    }

    #[test]
    fn git_protocol_url_becomes_https() {
        assert_eq!(
            derive_lfs_url("git://git-server.com/foo/bar.git").unwrap(),
            "https://git-server.com/foo/bar.git/info/lfs",
        );
    }

    #[test]
    fn ssh_git_variants_are_recognized() {
        for prefix in ["git+ssh", "ssh+git"] {
            let url = format!("{prefix}://git@git-server.com/foo/bar.git");
            assert_eq!(
                derive_lfs_url(&url).unwrap(),
                "https://git-server.com/foo/bar.git/info/lfs",
            );
        }
    }

    #[test]
    fn file_url_is_passed_through_unchanged() {
        assert_eq!(
            derive_lfs_url("file:///srv/repos/foo.git").unwrap(),
            "file:///srv/repos/foo.git",
        );
        assert_eq!(
            derive_lfs_url("file:///srv/repos/foo.git/").unwrap(),
            "file:///srv/repos/foo.git",
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_paths_become_file_urls() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir_all(work.join(".git")).unwrap();
        let bare = root.join("bare.git");
        std::fs::create_dir(&bare).unwrap();
        let url = |p: &Path| format!("file://{}", p.display());

        // A working tree, or its `.git`, gives the `.git` directory.
        let expected = url(&work.join(".git"));
        let work_str = work.to_str().unwrap();
        assert_eq!(local_path_url(&root, work_str), Some(expected.clone()));
        assert_eq!(
            local_path_url(&root, &format!("{work_str}/.git")),
            Some(expected.clone())
        );
        assert_eq!(local_path_url(&root, "work/"), Some(expected.clone()));
        assert_eq!(local_path_url(&work, "../work"), Some(expected));
        assert_eq!(local_path_url(&root, "bare.git"), Some(url(&bare)));

        // Missing paths, URLs, and `host:path` aren't local paths.
        assert_eq!(local_path_url(&root, "missing"), None);
        assert_eq!(local_path_url(&root, "/no/such/path"), None);
        assert_eq!(local_path_url(&root, "https://host/repo"), None);
        assert_eq!(local_path_url(&root, "host:repo"), None);
    }

    #[test]
    fn empty_url_errors() {
        assert!(matches!(
            derive_lfs_url(""),
            Err(EndpointError::InvalidUrl { .. }),
        ));
    }

    #[test]
    fn windows_path_is_not_misread_as_ssh() {
        // `C:\repos\foo` would otherwise look like `host:path`, but a
        // single drive letter is not a valid hostname.
        let err = derive_lfs_url("C:\\repos\\foo").unwrap_err();
        assert!(
            matches!(err, EndpointError::InvalidUrl { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn relative_path_is_rejected_not_treated_as_ssh() {
        for input in ["./relative/path", "/abs/path"] {
            let err = derive_lfs_url(input).unwrap_err();
            assert!(
                matches!(err, EndpointError::InvalidUrl { .. }),
                "input {input:?} got {err:?}"
            );
        }
    }

    // ---- parse_ssh_url ----------------------------------------------------

    #[test]
    fn ssh_metadata_for_bare_user_at_host() {
        let info = parse_ssh_url("git@github.com:user/repo.git").unwrap();
        assert_eq!(info.user_and_host, "git@github.com");
        assert_eq!(info.path, "user/repo.git");
    }

    #[test]
    fn ssh_metadata_for_bare_host_only() {
        let info = parse_ssh_url("badalias:rest").unwrap();
        assert_eq!(info.user_and_host, "badalias");
        assert_eq!(info.path, "rest");
    }

    #[test]
    fn ssh_metadata_for_ssh_scheme_keeps_leading_slash() {
        let info = parse_ssh_url("ssh://git@host.example/path/to/repo.git").unwrap();
        assert_eq!(info.user_and_host, "git@host.example");
        assert_eq!(info.path, "/path/to/repo.git");
    }

    #[test]
    fn ssh_metadata_for_ssh_scheme_drops_port_from_host() {
        let info = parse_ssh_url("ssh://git@host.example:2222/path").unwrap();
        assert_eq!(info.user_and_host, "git@host.example");
        assert_eq!(info.path, "/path");
    }

    /// The host forms Git's own tests accept (t5601-clone), with the host
    /// and port Git gives `ssh` for each.
    #[test]
    fn ssh_hosts_are_read_like_git_reads_them() {
        let cases = [
            // An IPv6 address, with brackets, without, and with the user
            // inside or outside them.
            ("ssh://[::1]/repo", "::1", None, "/repo"),
            ("ssh://::1/repo", "::1", None, "/repo"),
            ("ssh://[::1]:/repo", "::1", None, "/repo"),
            ("ssh://[::1]:22/repo", "::1", Some("22"), "/repo"),
            ("ssh://git@[::1]/repo", "git@::1", None, "/repo"),
            ("ssh://git@[::1]:22/repo", "git@::1", Some("22"), "/repo"),
            ("ssh://[git@::1]/repo", "git@::1", None, "/repo"),
            ("ssh://[git@::1]:22/repo", "git@::1", Some("22"), "/repo"),
            (
                "ssh://[fe80::1:2]:22/repo",
                "fe80::1:2",
                Some("22"),
                "/repo",
            ),
            // A colon without a port.
            ("ssh://host:/repo", "host", None, "/repo"),
            ("ssh://git@host:/repo", "git@host", None, "/repo"),
            (
                "ssh://git@host:2222/repo",
                "git@host",
                Some("2222"),
                "/repo",
            ),
            // The scp-like form, where brackets also hold a port.
            ("[::1]:repo", "::1", None, "repo"),
            ("git@[::1]:repo", "git@::1", None, "repo"),
            ("[git@::1]:repo", "git@::1", None, "repo"),
            ("[host:2222]:repo", "host", Some("2222"), "repo"),
            ("[git@host:2222]:repo", "git@host", Some("2222"), "repo"),
            ("git@[host:2222]:repo", "git@host", Some("2222"), "repo"),
            ("[host]:repo", "host", None, "repo"),
            ("git@host:repo", "git@host", None, "repo"),
            ("host:dir/with:colon", "host", None, "dir/with:colon"),
        ];
        for (url, user_and_host, port, path) in cases {
            let info = parse_ssh_url(url).unwrap_or_else(|| panic!("{url}: not SSH"));
            assert_eq!(info.user_and_host, user_and_host, "{url}");
            assert_eq!(info.port.as_deref(), port, "{url}");
            assert_eq!(info.path, path, "{url}");
        }
    }

    /// An IPv6 address keeps its brackets in an HTTPS URL, and loses the
    /// user and the port.
    #[test]
    fn ssh_urls_with_brackets_become_https() {
        let cases = [
            ("ssh://[::1]/repo", "https://[::1]/repo"),
            ("ssh://git@[::1]:22/repo", "https://[::1]/repo"),
            ("ssh://[git@::1]:22/repo", "https://[::1]/repo"),
            ("ssh://host:/repo", "https://host/repo"),
            ("[::1]:repo", "https://[::1]/repo"),
            ("git@[::1]:repo", "https://[::1]/repo"),
            ("[git@host:2222]:repo", "https://host/repo"),
        ];
        for (url, https) in cases {
            assert_eq!(guessed_https_url(url).as_deref(), Some(https), "{url}");
            let endpoint = format!("{https}.git/info/lfs");
            assert_eq!(derive_lfs_url(url).unwrap(), endpoint, "{url}");
        }
    }

    #[test]
    fn ssh_metadata_for_https_returns_none() {
        assert!(parse_ssh_url("https://host.example/path").is_none());
        assert!(parse_ssh_url("http://host.example/path").is_none());
    }

    /// An SSH URL without a host has no SSH details and no HTTPS URL.
    #[test]
    fn ssh_url_without_a_host() {
        assert!(parse_ssh_url("ssh:///repo").is_none());
        assert!(matches!(
            derive_lfs_url("ssh:///repo"),
            Err(EndpointError::InvalidUrl { .. })
        ));
    }

    #[test]
    fn ssh_metadata_for_git_protocol_returns_none() {
        assert!(parse_ssh_url("git://host.example/path").is_none());
    }

    #[test]
    fn ssh_metadata_for_file_url_returns_none() {
        assert!(parse_ssh_url("file:///srv/repos/foo.git").is_none());
    }

    #[test]
    fn ssh_metadata_for_local_path_returns_none() {
        assert!(parse_ssh_url("/abs/path").is_none());
        assert!(parse_ssh_url("./relative").is_none());
    }

    // ---- endpoint_for_remote ---------------------------------------------
    //
    // Every test in this section reads `GIT_LFS_URL` indirectly via
    // `endpoint_for_remote`. cargo runs tests in parallel by default, so we
    // serialize them through a single mutex to keep one test's env-var
    // mutation from leaking into another's expectations.

    use std::sync::{Mutex, MutexGuard};
    use tempfile::TempDir;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn lock_env() -> MutexGuard<'static, ()> {
        // PoisonError can happen if a previous test panicked while holding
        // the lock. That's a test bug, but recovering keeps the rest of
        // the suite useful instead of cascading-failing.
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let s = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(tmp.path())
            .status()
            .unwrap();
        assert!(s.success());
        tmp
    }

    fn git_in(repo: &Path, args: &[&str]) {
        let s = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .status()
            .unwrap();
        assert!(s.success(), "git {args:?} failed");
    }

    #[test]
    fn endpoint_prefers_explicit_lfs_url() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        git_in(
            repo.path(),
            &["config", "--local", "lfs.url", "https://example.com/lfs"],
        );
        git_in(
            repo.path(),
            &[
                "config",
                "--local",
                "remote.origin.url",
                "git@github.com:x/y.git",
            ],
        );
        let url = endpoint_for_remote(&crate::Repo::open(repo.path()).unwrap(), None).unwrap();
        assert_eq!(url, "https://example.com/lfs");
    }

    /// The download and upload endpoints of the default remote.
    fn both_endpoints(repo: &Path) -> (String, String) {
        let download =
            resolve_endpoint_for(&crate::Repo::open(repo).unwrap(), None, Operation::Download)
                .unwrap();
        let upload =
            resolve_endpoint_for(&crate::Repo::open(repo).unwrap(), None, Operation::Upload)
                .unwrap();
        (download.url, upload.url)
    }

    #[test]
    fn uploads_prefer_push_urls() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        let set = |k: &str, v: &str| git_in(repo.path(), &["config", "--local", k, v]);
        set("remote.origin.url", "https://fetch.test/r.git");
        set("remote.origin.pushurl", "https://push.test/r.git");
        assert_eq!(
            both_endpoints(repo.path()),
            (
                "https://fetch.test/r.git/info/lfs".into(),
                "https://push.test/r.git/info/lfs".into()
            )
        );

        set("remote.origin.lfsurl", "https://fetch.test/lfs");
        set("remote.origin.lfspushurl", "https://push.test/lfs");
        assert_eq!(
            both_endpoints(repo.path()),
            (
                "https://fetch.test/lfs".into(),
                "https://push.test/lfs".into()
            )
        );

        set("lfs.url", "https://lfs.test/fetch");
        set("lfs.pushurl", "https://lfs.test/push");
        assert_eq!(
            both_endpoints(repo.path()),
            (
                "https://lfs.test/fetch".into(),
                "https://lfs.test/push".into()
            )
        );
    }

    #[test]
    fn uploads_apply_push_insteadof_first() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        let set = |k: &str, v: &str| git_in(repo.path(), &["config", "--local", k, v]);
        set("remote.origin.url", "gh:r");
        set("url.https://fetch.test/.insteadOf", "gh:");
        set("url.https://push.test/.pushInsteadOf", "gh:");
        assert_eq!(
            both_endpoints(repo.path()),
            (
                "https://fetch.test/r.git/info/lfs".into(),
                "https://push.test/r.git/info/lfs".into()
            )
        );
    }

    #[test]
    fn push_remote_follows_upstream_order() {
        let _g = lock_env();
        let repo = fresh_repo();
        let set = |k: &str, v: &str| git_in(repo.path(), &["config", "--local", k, v]);
        assert_eq!(
            push_remote(&crate::Repo::open(repo.path()).unwrap()).unwrap(),
            None
        );
        set("remote.pushDefault", "a");
        assert_eq!(
            push_remote(&crate::Repo::open(repo.path()).unwrap())
                .unwrap()
                .as_deref(),
            Some("a")
        );
        set("remote.lfspushdefault", "b");
        assert_eq!(
            push_remote(&crate::Repo::open(repo.path()).unwrap())
                .unwrap()
                .as_deref(),
            Some("b")
        );
        let branch = crate::Repo::open(repo.path())
            .unwrap()
            .current_branch()
            .unwrap()
            .unwrap()
            .to_owned();
        set(&format!("branch.{branch}.pushRemote"), "c");
        assert_eq!(
            push_remote(&crate::Repo::open(repo.path()).unwrap())
                .unwrap()
                .as_deref(),
            Some("c")
        );
    }

    #[test]
    fn endpoint_uses_remote_lfsurl_when_no_lfs_url() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        git_in(
            repo.path(),
            &[
                "config",
                "--local",
                "remote.origin.lfsurl",
                "https://lfs.dev/repo",
            ],
        );
        git_in(
            repo.path(),
            &[
                "config",
                "--local",
                "remote.origin.url",
                "git@github.com:x/y.git",
            ],
        );
        let url = endpoint_for_remote(&crate::Repo::open(repo.path()).unwrap(), None).unwrap();
        assert_eq!(url, "https://lfs.dev/repo");
    }

    #[test]
    fn endpoint_derives_from_remote_url() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        git_in(
            repo.path(),
            &[
                "config",
                "--local",
                "remote.origin.url",
                "git@github.com:x/y.git",
            ],
        );
        let url = endpoint_for_remote(&crate::Repo::open(repo.path()).unwrap(), None).unwrap();
        assert_eq!(url, "https://github.com/x/y.git/info/lfs");
    }

    #[test]
    fn endpoint_uses_named_remote_over_origin() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        git_in(
            repo.path(),
            &[
                "config",
                "--local",
                "remote.upstream.url",
                "https://other.example.com/foo",
            ],
        );
        let url = endpoint_for_remote(&crate::Repo::open(repo.path()).unwrap(), Some("upstream"))
            .unwrap();
        assert_eq!(url, "https://other.example.com/foo.git/info/lfs");
    }

    #[test]
    fn endpoint_reads_lfsconfig_at_repo_root() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        // Write a .lfsconfig file (it's just a git config file).
        std::fs::write(
            repo.path().join(".lfsconfig"),
            "[lfs]\n\turl = https://from-lfsconfig.example/\n",
        )
        .unwrap();
        let url = endpoint_for_remote(&crate::Repo::open(repo.path()).unwrap(), None).unwrap();
        assert_eq!(url, "https://from-lfsconfig.example/");
    }

    #[test]
    fn endpoint_local_config_overrides_lfsconfig() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        std::fs::write(
            repo.path().join(".lfsconfig"),
            "[lfs]\n\turl = https://from-lfsconfig.example/\n",
        )
        .unwrap();
        git_in(
            repo.path(),
            &[
                "config",
                "--local",
                "lfs.url",
                "https://from-localconfig.example/",
            ],
        );
        let url = endpoint_for_remote(&crate::Repo::open(repo.path()).unwrap(), None).unwrap();
        assert_eq!(url, "https://from-localconfig.example/");
    }

    #[test]
    fn endpoint_unresolved_when_nothing_configured() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        let err = endpoint_for_remote(&crate::Repo::open(repo.path()).unwrap(), None).unwrap_err();
        assert!(matches!(err, EndpointError::Unresolved(_)));
    }

    #[test]
    fn endpoint_env_var_wins_over_everything() {
        let _g = lock_env();
        let repo = fresh_repo();
        git_in(
            repo.path(),
            &["config", "--local", "lfs.url", "https://lo.cal/lfs"],
        );

        let prev = std::env::var_os("GIT_LFS_URL");
        unsafe { std::env::set_var("GIT_LFS_URL", "https://from-env.example/") };
        let url = endpoint_for_remote(&crate::Repo::open(repo.path()).unwrap(), None).unwrap();
        assert_eq!(url, "https://from-env.example/");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("GIT_LFS_URL", v),
                None => std::env::remove_var("GIT_LFS_URL"),
            }
        }
    }

    fn resolved(repo: &Path, remote: Option<&str>) -> Result<String, EndpointError> {
        resolve_endpoint_for(
            &crate::Repo::open(repo).unwrap(),
            remote,
            Operation::Download,
        )
        .map(|info| info.url)
    }

    /// A default remote with no URL of its own, such as the `.` of a
    /// branch that tracks a local one, gives way to `origin`. One with
    /// either URL is kept.
    #[test]
    fn a_default_remote_without_a_url_gives_way_to_origin() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        let set = |k: &str, v: &str| git_in(repo.path(), &["config", "--local", k, v]);
        set("remote.origin.url", "https://origin.test/r.git");
        set("remote.up.url", "https://up.test/r.git");
        set("remote.lfsonly.lfsurl", "https://lfsonly.test/lfs");
        for (default, url) in [
            (".", "https://origin.test/r.git/info/lfs"),
            ("up", "https://up.test/r.git/info/lfs"),
            ("lfsonly", "https://lfsonly.test/lfs"),
        ] {
            set("remote.lfsdefault", default);
            assert_eq!(resolved(repo.path(), None).unwrap(), url, "{default}");
        }
    }

    /// With no remote, the URL of the last `git fetch` is used, but not
    /// for a remote the caller named.
    #[test]
    fn the_last_fetch_gives_the_url_when_no_remote_is_named() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        let fetch_head = repo.path().join(".git/FETCH_HEAD");
        let oid = "a".repeat(40);
        std::fs::write(
            &fetch_head,
            format!("{oid}\t\tbranch 'main' of https://fetched.test/r\n"),
        )
        .unwrap();
        assert_eq!(
            resolved(repo.path(), None).unwrap(),
            "https://fetched.test/r.git/info/lfs"
        );
        let err = resolved(repo.path(), Some("nothing")).unwrap_err();
        assert!(matches!(err, EndpointError::Unresolved(_)), "{err:?}");

        std::fs::remove_file(&fetch_head).unwrap();
        std::fs::create_dir(&fetch_head).unwrap();
        let err = resolved(repo.path(), None).unwrap_err();
        assert!(matches!(err, EndpointError::FetchHead { .. }), "{err:?}");
    }

    #[test]
    fn a_url_can_stand_for_the_remote() {
        let _g = lock_env();
        unsafe { std::env::remove_var("GIT_LFS_URL") };
        let repo = fresh_repo();
        assert_eq!(
            resolved(repo.path(), Some("https://direct.test/r")).unwrap(),
            "https://direct.test/r.git/info/lfs"
        );
        assert!(looks_like_url("https://host/repo"));
        assert!(looks_like_url("git@host:repo"));
        assert!(!looks_like_url("host:repo"));
    }

    /// The branch's remote, then `remote.lfsdefault`, then the only
    /// remote, then `origin`.
    #[test]
    fn default_remote_follows_upstream_order() {
        let repo = fresh_repo();
        let default = || default_remote(&crate::Repo::open(repo.path()).unwrap()).unwrap();
        assert_eq!(default(), "origin");
        git_in(
            repo.path(),
            &["remote", "add", "solo", "https://solo.test/r"],
        );
        assert_eq!(default(), "solo");
        git_in(repo.path(), &["remote", "add", "two", "https://two.test/r"]);
        assert_eq!(default(), "origin");
        git_in(repo.path(), &["config", "remote.lfsdefault", "two"]);
        assert_eq!(default(), "two");
        git_in(repo.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git_in(repo.path(), &["config", "branch.main.remote", "solo"]);
        assert_eq!(default(), "solo");
    }

    /// Nothing that could be a URL or `host:path` is a local path, even a
    /// directory of that name. A relative path must exist.
    #[test]
    fn local_path_url_refuses_what_is_not_a_path() {
        let tmp = TempDir::new().unwrap();
        let cwd = tmp.path();
        std::fs::create_dir(cwd.join("host:path")).unwrap();
        std::fs::create_dir(cwd.join("repo")).unwrap();
        for s in ["", "/x://y", "missing", "host:path"] {
            assert_eq!(local_path_url(cwd, s), None, "{s:?}");
        }
        assert!(local_path_url(cwd, "repo").is_some());
        assert!(local_path_url(cwd, cwd.join("repo").to_str().unwrap()).is_some());
    }

    #[test]
    fn a_port_is_only_digits() {
        for port in ["22", "65535"] {
            assert!(is_port(port), "{port}");
        }
        for port in ["", "+22", "65536", "2a"] {
            assert!(!is_port(port), "{port}");
        }
    }

    /// The port follows the host's colon, not a colon in the user.
    #[test]
    fn a_colon_in_the_user_is_not_the_port() {
        let host = SshHost::split_port("us:@host:22");
        assert_eq!(host.user_and_host, "us:@host");
        assert_eq!(host.port.as_deref(), Some("22"));
    }

    #[test]
    fn bare_ssh_split_needs_a_host_and_a_path() {
        for s in ["./a:b", "/a:b", ":path", "host:"] {
            assert_eq!(bare_ssh_split(s), None, "{s}");
        }
        assert_eq!(bare_ssh_split("@[::1]:p"), Some(("@[::1]", "p")));
    }
}
