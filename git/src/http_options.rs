//! Read git's `http.<key>` and `http.<url>.<key>` settings.
//!
//! [`HttpOptions`] holds the TLS settings, `http.cookieFile` and
//! `http.proxy` for one URL, and [`HttpConfig`] looks them up for many
//! URLs. [`ExtraHeaders`] gives the `http.extraHeader` values for a URL,
//! and [`Config::url_get`] reads other URL-scoped settings, such as
//! `lfs.<url>.access`.
//!
//! A URL-scoped key applies to a request URL by upstream's rules, which
//! follow Git's `http.<url>.*`. The scheme, host and port must match,
//! where `*` in the key's host matches one part of a host name, and a
//! default port counts as no port. The key's path must match the first
//! whole segments of the request's, and the `.git` of a default LFS URL is
//! optional. A username in the key must be the request's. Of the keys that
//! apply, the one with the most exact host wins, then the longest path,
//! then one with a username, then the last one set.
//!
//! Other TLS settings, such as `http.sslCertPasswordProtected`, are not
//! read.

use std::path::PathBuf;

use crate::Config;

/// HTTP settings that apply to one URL.
///
/// Two URLs with equal options can share an HTTP client.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct HttpOptions {
    /// `http.sslCAInfo`: path to a PEM bundle of trusted CAs.
    pub ssl_ca_info: Option<PathBuf>,
    /// `http.sslVerify`: whether to verify the server's certificate.
    ///
    /// `None` when unset or not a boolean, which means verify. Only `false`,
    /// `no`, `off`, `0`, and `f` turn verification off, or a true
    /// `GIT_SSL_NO_VERIFY`, which takes precedence. Upstream also turns
    /// it off for a global value it doesn't recognize, such as a typo.
    pub ssl_verify: Option<bool>,
    /// The `http.sslVerify` value, when it's set but isn't a boolean.
    ///
    /// Verification stays on. The caller can warn about it.
    pub ssl_verify_invalid: Option<String>,
    /// `http.sslCert`: path to a PEM client certificate, used with
    /// [`Self::ssl_key`]. A leading `~` is expanded here, as for the other
    /// paths.
    pub ssl_cert: Option<PathBuf>,
    /// `http.sslKey`: path to the client certificate's PEM private key.
    pub ssl_key: Option<PathBuf>,
    /// `http.cookieFile`: path to a Netscape-format cookie file to send
    /// cookies from, such as a load balancer's session cookie.
    pub cookie_file: Option<PathBuf>,
    /// `http.proxy`: the proxy to send requests through, which wins over
    /// the proxy environment variables. `None` when unset or empty.
    pub proxy: Option<String>,
}

/// The `http.*` TLS, cookie and proxy settings, read once, to look up per
/// URL.
#[derive(Debug, Clone, Default)]
pub struct HttpConfig {
    /// Every `http.<url>.<key>` entry, as `(url, key, value)`.
    scoped: Vec<(String, String, String)>,
    /// The unscoped `http.<key>` values, by lowercase key.
    global: Vec<(&'static str, Option<String>)>,
    /// `GIT_SSL_NO_VERIFY`, which turns verification off for every URL.
    no_verify: bool,
}

/// The settings [`HttpOptions`] holds, as lowercase keys.
const KEYS: [&str; 6] = [
    "sslverify",
    "sslcainfo",
    "sslcert",
    "sslkey",
    "cookiefile",
    "proxy",
];

/// Split `<section>.<url>.<key>` into the URL and the key, for the
/// entries of `section`, which may itself have a dot.
fn split_scoped<'a>(section: &str, full_key: &'a str) -> Option<(&'a str, &'a str)> {
    let rest = full_key.strip_prefix(section)?.strip_prefix('.')?;
    rest.rsplit_once('.')
}

impl Config {
    /// The value of the `<section>.<url>.<key>` whose URL matches `url`
    /// best, or else of `<section>.<key>`.
    ///
    /// The module docs say which match is best. Of two entries for the
    /// same URL, the later one wins. `section` may have a dot, as
    /// `lfs.transfer` does. The entries `.lfsconfig` may set, such as
    /// `lfs.<url>.access`, count too, and git's config wins for the same
    /// URL.
    pub fn url_get(&self, section: &str, url: &str, key: &str) -> Option<&str> {
        self.entries()
            .enumerate()
            .filter_map(|(at, (full_key, value))| {
                let (prefix, subkey) = split_scoped(section, full_key)?;
                if !subkey.eq_ignore_ascii_case(key) {
                    return None;
                }
                Some((url_match(prefix, url)?, at, value))
            })
            .max_by_key(|(score, at, _)| (*score, *at))
            .map(|(_, _, value)| value.trim())
            .or_else(|| self.get(&format!("{section}.{key}")))
    }

    /// The boolean [`url_get`](Self::url_get) finds, read with
    /// [`parse_bool`](crate::config::parse_bool).
    pub fn url_bool(&self, section: &str, url: &str, key: &str, default: bool) -> bool {
        crate::config::parse_bool(self.url_get(section, url, key), default)
    }

    /// Every `http.<url>.<key>` entry, as `(url, key, value)`.
    fn http_scoped(&self) -> Vec<(String, String, String)> {
        self.entries()
            .filter_map(|(full_key, value)| {
                let (prefix, subkey) = split_scoped("http", full_key)?;
                Some((prefix.to_owned(), subkey.to_owned(), value.to_owned()))
            })
            .collect()
    }
}

impl HttpConfig {
    /// Take the settings from `config`, and `GIT_SSL_NO_VERIFY` from the
    /// environment.
    pub fn from_config(config: &Config) -> Self {
        Self {
            scoped: config.http_scoped(),
            global: KEYS
                .iter()
                .map(|key| (*key, config.get(&format!("http.{key}")).map(str::to_owned)))
                .collect(),
            no_verify: crate::config::env_bool("GIT_SSL_NO_VERIFY", false),
        }
    }

    /// The settings for a request to `url`.
    pub fn options_for(&self, url: &str) -> HttpOptions {
        let matching: Vec<(MatchScore, usize, &str, &str)> = self
            .scoped
            .iter()
            .enumerate()
            .filter_map(|(at, (prefix, key, value))| {
                Some((url_match(prefix, url)?, at, key.as_str(), value.as_str()))
            })
            .collect();
        // The best match, and of two for the same URL the later one, as
        // in Git.
        let get = |key: &str| {
            matching
                .iter()
                .filter(|(_, _, k, _)| k.eq_ignore_ascii_case(key))
                .max_by_key(|(score, at, _, _)| (*score, *at))
                .map(|(_, _, _, v)| (*v).to_owned())
                .or_else(|| {
                    self.global
                        .iter()
                        .find(|(k, _)| *k == key)
                        .and_then(|(_, v)| v.clone())
                })
        };
        let ssl_verify_raw = get("sslverify");
        let (ssl_verify, ssl_verify_invalid) = if self.no_verify {
            (Some(false), None)
        } else {
            let verify = ssl_verify_raw.as_deref().and_then(parse_ssl_verify);
            let invalid = ssl_verify_raw.filter(|v| !v.is_empty() && verify.is_none());
            (verify, invalid)
        };
        HttpOptions {
            ssl_ca_info: get("sslcainfo").map(PathBuf::from),
            ssl_verify,
            ssl_verify_invalid,
            ssl_cert: get("sslcert").map(expand),
            ssl_key: get("sslkey").map(expand),
            cookie_file: get("cookiefile").map(expand),
            proxy: get("proxy")
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty()),
        }
    }
}

/// A path setting with `~` expanded, as upstream does for these.
fn expand(path: String) -> PathBuf {
    crate::path::expand_tilde(&path)
}

/// `http.extraHeader` settings, looked up per request URL.
///
/// Upstream applies these to every request, including those to storage
/// hosts in action URLs, so look them up for each request's own URL.
#[derive(Debug, Clone, Default)]
pub struct ExtraHeaders {
    /// `(url, header line)` for each `http.<url>.extraHeader` value.
    scoped: Vec<(String, String)>,
    /// Each `http.extraHeader` value.
    global: Vec<String>,
}

impl ExtraHeaders {
    /// Take the `http.extraHeader` and `http.<url>.extraHeader` values
    /// from `config`.
    pub fn from_config(config: &Config) -> Self {
        Self {
            scoped: config
                .http_scoped()
                .into_iter()
                .filter(|(_, subkey, _)| subkey.eq_ignore_ascii_case("extraheader"))
                .map(|(prefix, _, value)| (prefix, value))
                .collect(),
            global: config
                .get_all("http.extraheader")
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    }

    /// The headers for a request to `url`, as `(name, value)` pairs.
    ///
    /// These are the values of the `http.<url>.extraHeader` key whose URL
    /// matches best, or those of `http.extraHeader` when no URL matches,
    /// as in upstream's `URLConfig.GetAll`. Git itself adds up every key
    /// that matches. Values without a `:` are skipped. Header names are
    /// returned as written.
    pub fn for_url(&self, url: &str) -> Vec<(String, String)> {
        let scored: Vec<(MatchScore, &String)> = self
            .scoped
            .iter()
            .filter_map(|(prefix, line)| Some((url_match(prefix, url)?, line)))
            .collect();
        let lines: Vec<&String> = match scored.iter().map(|(score, _)| *score).max() {
            Some(best) => scored
                .into_iter()
                .filter(|(score, _)| *score == best)
                .map(|(_, line)| line)
                .collect(),
            None => self.global.iter().collect(),
        };
        lines
            .into_iter()
            .filter_map(|line| parse_header_line(line))
            .collect()
    }
}

/// Split `Name: Value` at the first `:` and trim both halves.
///
/// Returns `None` if there is no `:` or the name is empty. The value may
/// be empty.
fn parse_header_line(s: &str) -> Option<(String, String)> {
    let (name, value) = s.split_once(':')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some((name.to_owned(), value.trim().to_owned()))
}

/// How well the URL of a scoped key matches a request URL.
///
/// Compared in field order, so the host counts most, as in upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MatchScore {
    /// One more than the number of parts in the host name, less one for
    /// each `*`.
    host: usize,
    /// 1, and 2 for each path segment matched, or 1 for one matched
    /// without its `.git`.
    path: usize,
    /// Whether the key has a username, which the request has too.
    user: bool,
}

/// The parts of a URL that a scoped key is matched on.
struct UrlParts<'a> {
    scheme: &'a str,
    user: Option<&'a str>,
    host: &'a str,
    /// The port, or the scheme's default port.
    port: &'a str,
    path: &'a str,
}

impl<'a> UrlParts<'a> {
    /// Split `url`, or `None` if it isn't `<scheme>://<host>...`.
    fn parse(url: &'a str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let (user, host_port) = match authority.rsplit_once('@') {
            Some((userinfo, host_port)) => (
                userinfo.split(':').next().filter(|u| !u.is_empty()),
                host_port,
            ),
            None => (None, authority),
        };
        // An IPv6 address is in brackets, and has colons of its own.
        let port_at = match host_port.rfind(']') {
            Some(end) => host_port[end..].find(':').map(|i| end + i),
            None => host_port.rfind(':'),
        };
        let (host, port) = match port_at {
            Some(i) => (&host_port[..i], &host_port[i + 1..]),
            None => (host_port, ""),
        };
        let port = match (port, scheme.to_ascii_lowercase().as_str()) {
            ("", "http") => "80",
            ("", "https") => "443",
            ("", "ssh") => "22",
            (port, _) => port,
        };
        Some(Self {
            scheme,
            user,
            host,
            port,
            path,
        })
    }
}

/// How well the URL from a scoped key matches the request `url`, or
/// `None` if the key doesn't apply to it.
///
/// The rules are in the module docs. Scheme and host compare without
/// case, as in Git. A password in either URL never counts.
fn url_match(key_url: &str, url: &str) -> Option<MatchScore> {
    let key = UrlParts::parse(key_url)?;
    let request = UrlParts::parse(url)?;
    if !key.scheme.eq_ignore_ascii_case(request.scheme) || key.port != request.port {
        return None;
    }
    let host = host_match(key.host, request.host)?;
    let path = path_match(key.path, request.path)?;
    let user = match key.user {
        Some(user) if request.user == Some(user) => true,
        Some(_) => return None,
        None => false,
    };
    Some(MatchScore { host, path, user })
}

/// Match a key's host name, where `*` stands for one part, against a
/// request's.
fn host_match(key: &str, host: &str) -> Option<usize> {
    let key: Vec<&str> = key.split('.').collect();
    let host: Vec<&str> = host.split('.').collect();
    if key.len() != host.len() {
        return None;
    }
    let mut score = host.len() + 1;
    for (k, h) in key.iter().zip(&host) {
        if *k == "*" {
            score -= 1;
        } else if !k.eq_ignore_ascii_case(h) {
            return None;
        }
    }
    Some(score)
}

/// Match a key's path against the first segments of a request's.
///
/// Like upstream, a segment `<repo>.git` followed by `info/lfs` also
/// matches `<repo>`, for the default LFS URL of a repository.
fn path_match(key: &str, path: &str) -> Option<usize> {
    let key: Vec<&str> = key.split('/').filter(|s| !s.is_empty()).collect();
    let path: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if key.len() > path.len() {
        return None;
    }
    let mut score = 1;
    for (i, k) in key.iter().enumerate() {
        if *k == path[i] {
            score += 2;
        } else if path[i].strip_suffix(".git") == Some(k)
            && path.get(i + 1..i + 3) == Some(&["info", "lfs"][..])
        {
            score += 1;
        } else {
            return None;
        }
    }
    Some(score)
}

/// Where the `user:password@` of `url` starts and ends, the `@` included.
fn userinfo_span(url: &str) -> Option<(usize, usize)> {
    let start = url.find("://")? + 3;
    let authority_end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| start + i);
    let at = url[start..authority_end].rfind('@')?;
    Some((start, start + at + 1))
}

/// `url` without its username and password.
///
/// The rest is kept as written. This is the URL to name a server by, in
/// a config key or a message.
pub fn url_without_userinfo(url: &str) -> String {
    match userinfo_span(url) {
        Some((start, end)) => format!("{}{}", &url[..start], &url[end..]),
        None => url.to_owned(),
    }
}

/// Parse an `http.sslVerify` value.
///
/// Returns `None` for anything that isn't one of Git's boolean spellings, so
/// a typo can't turn verification off.
fn parse_ssl_verify(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" | "t" => Some(true),
        "false" | "no" | "off" | "0" | "f" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A config with these entries, as git lists them.
    fn config(entries: &[(&str, &str)]) -> Config {
        Config::from_entries(pairs(entries), [])
    }

    #[test]
    fn url_settings_come_from_the_longest_matching_url() {
        let config = Config::from_entries(
            pairs(&[
                ("lfs.contenttype", "false"),
                ("lfs.locksverify", "true"),
                ("lfs.https://host.access", "basic"),
                ("lfs.https://host.locksverify", "false"),
                ("lfs.https://host/repo.access", "none"),
                ("lfs.https://host/repo.access", "ntlm"),
                ("lfs.https://host/repo.git/info/lfs.contentType", "true"),
                ("lfs.transfer.httpDownloadEncoding", "gzip"),
                (
                    "lfs.transfer.https://host/repo.httpDownloadEncoding",
                    "identity",
                ),
                ("http.sslVerify", "false"),
                ("http.extraHeader", "X-All: one"),
                ("http.extraHeader", "X-All: two"),
                ("http.https://host.sslVerify", "true"),
                ("http.https://host.sslCAInfo", "/ca"),
                ("http.https://host.extraHeader", "X-Host: a"),
                ("http.https://host/repo.sslCert", "/cert"),
                ("http.https://host/repo.extraHeader", "X-Repo: b"),
                ("http.https://host/repo.extraHeader", "X-Repo: c"),
            ]),
            // `.lfsconfig` may set the access of a URL. Git's config wins
            // for the same one.
            pairs(&[
                ("lfs.https://other.access", "basic"),
                ("lfs.https://host/repo.access", "basic"),
            ]),
        );
        let http = HttpConfig::from_config(&config);
        let headers = ExtraHeaders::from_config(&config);
        let encoding = |url| config.url_get("lfs.transfer", url, "httpdownloadencoding");

        let repo = "https://host/repo.git/info/lfs";
        assert_eq!(config.url_get("lfs", repo, "access"), Some("ntlm"));
        assert!(!config.url_bool("lfs", repo, "locksverify", true));
        assert!(config.url_bool("lfs", repo, "contenttype", false));
        assert_eq!(encoding(repo), Some("identity"));
        assert_eq!(http.options_for(repo).ssl_verify, Some(true));
        assert_eq!(
            http.options_for(repo).ssl_ca_info.as_deref(),
            Some(Path::new("/ca"))
        );
        assert_eq!(
            http.options_for(repo).ssl_cert.as_deref(),
            Some(Path::new("/cert"))
        );
        assert_eq!(
            headers.for_url(repo),
            pairs(&[("X-Repo", "b"), ("X-Repo", "c")])
        );

        let host = "https://host/elsewhere";
        assert_eq!(config.url_get("lfs", host, "access"), Some("basic"));
        assert!(!config.url_bool("lfs", host, "contenttype", true));
        assert_eq!(encoding(host), Some("gzip"));
        assert_eq!(http.options_for(host).ssl_cert, None);
        assert_eq!(headers.for_url(host), pairs(&[("X-Host", "a")]));

        let other = "https://other/x";
        assert_eq!(config.url_get("lfs", other, "access"), Some("basic"));
        assert!(config.url_bool("lfs", other, "locksverify", false));
        assert_eq!(http.options_for(other).ssl_verify, Some(false));
        assert_eq!(
            headers.for_url(other),
            pairs(&[("X-All", "one"), ("X-All", "two")])
        );

        let with_user = "https://user:pass@host/repo/x";
        assert_eq!(config.url_get("lfs", with_user, "access"), Some("ntlm"));
        assert_eq!(config.url_get("lfs", "https://unknown/x", "access"), None);
    }

    /// Whether a key for `key_url` applies to `url`.
    fn matches(key_url: &str, url: &str) -> bool {
        url_match(key_url, url).is_some()
    }

    #[test]
    fn url_matches_wildcard_hosts() {
        let url = "https://git.example.com/repo";
        assert!(matches("https://*.example.com", url));
        assert!(matches("https://*.*.com", url));
        assert!(matches("https://GIT.Example.com", url));
        // `*` is one part of the name, not several or none.
        assert!(!matches("https://*.com", url));
        assert!(!matches("https://*.git.example.com", url));
        assert!(!matches("https://*.example.org", url));
    }

    #[test]
    fn url_matches_a_default_port_as_no_port() {
        assert!(matches("https://host:443", "https://host/repo"));
        assert!(matches("https://host", "https://host:443/repo"));
        assert!(matches("http://host:80/repo", "http://host/repo"));
        assert!(!matches("https://host:8443", "https://host/repo"));
        assert!(!matches("https://host", "https://host:8443/repo"));
        assert!(!matches("http://host", "https://host/repo"));
        assert!(matches("https://[::1]:443", "https://[::1]/repo"));
        assert!(!matches("https://[::1]:8443", "https://[::1]/repo"));
    }

    #[test]
    fn url_matches_whole_path_segments() {
        let url = "https://host/org/repo/info/lfs";
        assert!(matches("https://host//org//repo/", url));
        assert!(!matches("https://host/org/rep", url));
        assert!(!matches("https://host/Org", url));
    }

    #[test]
    fn exact_hosts_win_then_longer_paths_then_usernames() {
        let config = config(&[
            ("lfs.https://*.example.com/org/repo.access", "wildcard"),
            ("lfs.https://git.example.com.access", "host"),
            ("lfs.https://git.example.com/org.access", "path"),
            ("lfs.https://alice@git.example.com/org.access", "user"),
            ("lfs.https://git.example.com/org.access", "later"),
        ]);
        let access = |url| config.url_get("lfs", url, "access");
        assert_eq!(
            access("https://alice@git.example.com/org/repo"),
            Some("user")
        );
        assert_eq!(
            access("https://bob@git.example.com/org/repo"),
            Some("later")
        );
        assert_eq!(access("https://git.example.com/other"), Some("host"));
        assert_eq!(access("https://lfs.example.com/org/repo"), Some("wildcard"));
    }

    #[test]
    fn url_matches_default_lfs_url_without_git_suffix() {
        let url = "https://host/org/repo.git/info/lfs";
        assert!(matches("https://host/org/repo.git/info/lfs", url));
        assert!(matches("https://host/org/repo/info/lfs", url));
        assert!(matches("https://host/org/repo", url));
        assert!(matches("https://host/org/", url));
        assert!(!matches("https://host/org/rep", url));
        assert!(!matches("https://host/org/repo/other", url));
        // Only before `info/lfs`.
        assert!(!matches(
            "https://host/org/repo",
            "https://host/org/repo.git/x"
        ));
    }

    #[test]
    fn url_matches_whatever_the_username_unless_the_key_has_one() {
        let url = "https://alice:secret@host/repo.git/info/lfs";
        assert!(matches("https://host", url));
        assert!(matches("https://host/repo", url));
        assert!(matches("https://alice@host/repo", url));
        assert!(matches("https://alice:secret@host", url));
        assert!(!matches("https://bob@host", url));
        assert!(!matches("https://other", url));
    }

    #[test]
    fn url_without_userinfo_keeps_the_rest() {
        for (url, want) in [
            ("https://alice:secret@host/a@b", "https://host/a@b"),
            ("https://alice@host:8080", "https://host:8080"),
            ("https://host/a@b", "https://host/a@b"),
            ("ssh://git@host/repo", "ssh://host/repo"),
            ("git@host:repo", "git@host:repo"),
        ] {
            assert_eq!(url_without_userinfo(url), want);
        }
    }

    #[test]
    fn options_follow_the_request_url() {
        let config = HttpConfig {
            scoped: vec![
                (
                    "https://lfs.test".into(),
                    "sslVerify".into(),
                    "false".into(),
                ),
                (
                    "https://lfs.test/repo".into(),
                    "sslCAInfo".into(),
                    "/ca.pem".into(),
                ),
            ],
            global: vec![("sslcainfo", Some("/global.pem".into()))],
            no_verify: false,
        };
        let lfs = config.options_for("https://lfs.test/repo/info/lfs");
        assert_eq!(lfs.ssl_verify, Some(false));
        assert_eq!(lfs.ssl_ca_info.as_deref(), Some(Path::new("/ca.pem")));

        let storage = config.options_for("https://storage.test/abc");
        assert_eq!(storage.ssl_verify, None);
        assert_eq!(
            storage.ssl_ca_info.as_deref(),
            Some(Path::new("/global.pem"))
        );
    }

    #[test]
    fn a_scoped_key_set_twice_gives_its_last_value() {
        let config = config(&[
            ("http.https://lfs.test.sslCAInfo", "/first.pem"),
            ("http.https://lfs.test.sslCAInfo", "/last.pem"),
        ]);
        let opts = HttpConfig::from_config(&config).options_for("https://lfs.test/x");
        assert_eq!(opts.ssl_ca_info.as_deref(), Some(Path::new("/last.pem")));
    }

    #[test]
    fn invalid_ssl_verify_keeps_verification_on() {
        for key in ["http.sslVerify", "http.https://lfs.test.sslVerify"] {
            let config = config(&[(key, "ture")]);
            let opts = HttpConfig::from_config(&config).options_for("https://lfs.test/x");
            assert_ne!(opts.ssl_verify, Some(false), "{key}");
            assert_eq!(opts.ssl_verify_invalid.as_deref(), Some("ture"), "{key}");
        }
    }

    #[test]
    fn ssl_verify_false_values_turn_verification_off() {
        for value in ["false", "no", "off", "0", "f", "FALSE"] {
            let config = config(&[("http.sslVerify", value)]);
            let opts = HttpConfig::from_config(&config).options_for("https://lfs.test/x");
            assert_eq!(opts.ssl_verify, Some(false), "{value}");
        }
    }

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// A header line needs a colon and a name. The value may be empty, and
    /// only the first colon splits.
    #[test]
    fn header_lines() {
        assert_eq!(parse_header_line(": v"), None);
        assert_eq!(parse_header_line("no colon"), None);
        assert_eq!(
            parse_header_line(" X-A :"),
            Some(("X-A".to_owned(), String::new()))
        );
        assert_eq!(
            parse_header_line("X-B: a: b "),
            Some(("X-B".to_owned(), "a: b".to_owned()))
        );
    }

    #[test]
    fn extra_headers_follow_the_request_url() {
        let headers = ExtraHeaders {
            scoped: vec![
                ("https://lfs.test".into(), "X-Host: lfs".into()),
                ("https://lfs.test/repo".into(), "X-Repo: repo".into()),
                ("https://other.test".into(), "X-Other: other".into()),
            ],
            global: vec!["X-All: all".into(), "not a header".into()],
        };
        assert_eq!(
            headers.for_url("https://lfs.test/repo/info/lfs/objects/batch"),
            pairs(&[("X-Repo", "repo")])
        );
        assert_eq!(
            headers.for_url("https://lfs.test/elsewhere"),
            pairs(&[("X-Host", "lfs")])
        );
        assert_eq!(
            headers.for_url("https://storage.test/object"),
            pairs(&[("X-All", "all")])
        );
    }

    #[test]
    fn ssl_verify_and_proxy_are_read_as_upstream_reads_them() {
        let options = |entries: &[(&str, &str)]| {
            HttpConfig::from_config(&config(entries)).options_for("https://host/repo")
        };
        let checked = options(&[
            ("http.sslVerify", "true"),
            ("http.proxy", " http://p:3128 "),
        ]);
        assert_eq!(checked.ssl_verify, Some(true));
        assert_eq!(checked.ssl_verify_invalid, None);
        assert_eq!(checked.proxy.as_deref(), Some("http://p:3128"));
        let invalid = options(&[("http.sslVerify", "maybe"), ("http.proxy", " ")]);
        assert_eq!(invalid.ssl_verify_invalid.as_deref(), Some("maybe"));
        assert_eq!(invalid.proxy, None);
    }

    #[test]
    fn a_host_of_only_wildcards_matches() {
        assert!(matches("https://*.*", "https://example.com/repo"));
    }

    /// The `<repo>.git` of the default LFS URL matches a key with it better
    /// than one with `<repo>`.
    #[test]
    fn a_key_with_dot_git_beats_one_without() {
        let config = config(&[
            ("lfs.https://host/repo.git.access", "with"),
            ("lfs.https://host/repo.access", "without"),
        ]);
        assert_eq!(
            config.url_get("lfs", "https://host/repo.git/info/lfs", "access"),
            Some("with")
        );
    }
}
