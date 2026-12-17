//! Credential lookup in `~/.netrc` (or `_netrc` on Windows).
//!
//! Mirrors upstream's `netrcCredentialHelper` in `creds/netrc.go`.
//!
//! # Behavior
//!
//! - `fill` looks up the request host, without its port. It returns the
//!   `login` and `password` of the matching `machine` entry, or of the
//!   `default` entry if no machine matches. Hosts that were rejected are
//!   skipped until they are approved again.
//! - `approve` and `reject` act only when the credentials equal the
//!   netrc entry for the host, so credentials from another helper are
//!   left to the rest of the chain. `reject` makes later fills skip the
//!   host, since the file would keep returning the same wrong password.
//!   `approve` undoes that. The file itself is never written.
//!
//! All three print upstream's `netrc: git credential <command> (...)` trace
//! lines, which `t-credentials.sh` checks for.
//!
//! # Parser
//!
//! Tokens are separated by whitespace, and quoting isn't supported. The
//! keywords are `machine`, `default`, `login`, `password`, `account` and
//! `macdef`, in any case. Other tokens are skipped one at a time, so an
//! unknown keyword and its value are ignored. A `macdef` skips only the
//! macro name. The words of the macro body are then skipped as unknown
//! tokens, unless one of them is a keyword.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::helper::{Credentials, FillContext, Helper, HelperError, HelperOutcome};
use crate::query::Query;

/// One `machine` or `default` block from a netrc file.
///
/// A `default` block has the machine name `*`.
#[derive(Clone)]
struct NetrcEntry {
    machine: String,
    login: String,
    password: String,
}

impl std::fmt::Debug for NetrcEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetrcEntry")
            .field("machine", &self.machine)
            .field("login", &self.login)
            .field("password", &crate::redact::Redacted(&self.password))
            .finish()
    }
}

/// Credential helper that reads a netrc file.
///
/// The file is read once, when the helper is built.
#[derive(Debug)]
pub struct NetrcCredentialHelper {
    entries: Vec<NetrcEntry>,
    skip: Mutex<HashSet<String>>,
}

impl NetrcCredentialHelper {
    /// Build from the text of a netrc file.
    pub fn from_contents(content: &str) -> Self {
        Self {
            entries: parse_netrc(content),
            skip: Mutex::new(HashSet::new()),
        }
    }

    /// Read the user's netrc file.
    ///
    /// Reads `$HOME/.netrc`, or on Windows `$HOME/_netrc` if `.netrc`
    /// doesn't exist. Returns `None` if `HOME` isn't set or the file is
    /// missing or can't be read as UTF-8.
    pub fn from_default_location() -> Option<Self> {
        let home = std::env::var_os("HOME")?;
        let primary = PathBuf::from(&home).join(".netrc");
        let alt = PathBuf::from(&home).join("_netrc");
        let path = if primary.is_file() {
            primary
        } else if cfg!(windows) && alt.is_file() {
            alt
        } else {
            return None;
        };
        Self::from_path(&path)
    }

    /// Read the netrc file at `path`.
    ///
    /// Returns `None` if the file is missing or can't be read as UTF-8.
    /// Parsing itself never fails.
    pub fn from_path(path: &Path) -> Option<Self> {
        let content = std::fs::read_to_string(path).ok()?;
        Some(Self::from_contents(&content))
    }

    /// Find the entry for `host`, and for `login` if there is one.
    ///
    /// Returns the first `machine` whose name equals `host` ignoring ASCII
    /// case and whose login is `login`, or else the first `default`
    /// block, like upstream. Without a login, or with an empty one, any
    /// login matches.
    fn find_machine(&self, host: &str, login: Option<&str>) -> Option<&NetrcEntry> {
        let login = login.filter(|l| !l.is_empty());
        self.entries
            .iter()
            .find(|e| e.machine.eq_ignore_ascii_case(host) && login.is_none_or(|l| e.login == l))
            .or_else(|| self.entries.iter().find(|e| e.machine == "*"))
    }
}

impl Helper for NetrcCredentialHelper {
    fn fill(&self, query: &Query) -> Result<Option<Credentials>, HelperError> {
        self.fill_with_context(query, &FillContext::default())
    }

    /// A username in `ctx`, from the URL, picks the entry with that
    /// login when a host has several.
    fn fill_with_context(
        &self,
        query: &Query,
        ctx: &FillContext,
    ) -> Result<Option<Credentials>, HelperError> {
        let host = strip_port(&query.host);
        if self.skip.lock().unwrap().contains(host) {
            return Ok(None);
        }
        let Some(entry) = self.find_machine(host, ctx.username.as_deref()) else {
            return Ok(None);
        };
        log::trace!(
            "netrc: git credential fill ({:?}, {:?}, {:?}, {:?})",
            query.protocol,
            query.host,
            entry.login,
            query.path_lossy()
        );
        Ok(Some(Credentials::new(&entry.login, &entry.password)))
    }

    fn approve(&self, query: &Query, creds: &Credentials) -> Result<HelperOutcome, HelperError> {
        let host = strip_port(&query.host);
        let Some(entry) = self.find_machine(host, Some(&creds.username)) else {
            return Ok(HelperOutcome::Continue);
        };
        if entry.login != creds.username || entry.password != creds.password {
            // These came from another helper.
            return Ok(HelperOutcome::Continue);
        }
        trace_outcome("approve", query);
        self.skip.lock().unwrap().remove(host);
        Ok(HelperOutcome::Handled)
    }

    fn reject(&self, query: &Query, creds: &Credentials) -> Result<HelperOutcome, HelperError> {
        let host = strip_port(&query.host);
        let Some(entry) = self.find_machine(host, Some(&creds.username)) else {
            return Ok(HelperOutcome::Continue);
        };
        if entry.login != creds.username || entry.password != creds.password {
            return Ok(HelperOutcome::Continue);
        }
        trace_outcome("reject", query);
        self.skip.lock().unwrap().insert(host.to_owned());
        Ok(HelperOutcome::Handled)
    }
}

/// Remove a `:port` suffix, so `machine localhost` matches `localhost:8080`.
///
/// An IPv6 address loses its square brackets too, with or without a port:
/// `[::1]:8080` and `[::1]` both give `::1`, as a `machine` line has it.
/// Upstream's `net.SplitHostPort` only does that when there is a port.
fn strip_port(host: &str) -> &str {
    if let Some((address, _)) = host.strip_prefix('[').and_then(|h| h.split_once(']')) {
        return address;
    }
    match host.rsplit_once(':') {
        // More colons mean an IPv6 address without brackets or a port.
        Some((h, _)) if !h.contains(':') => h,
        _ => host,
    }
}

fn trace_outcome(command: &str, query: &Query) {
    log::trace!(
        "netrc: git credential {command} ({:?}, {:?}, {:?})",
        query.protocol,
        query.host,
        query.path_lossy()
    );
}

/// Parse the text of a netrc file into entries.
///
/// See the module docs for the rules.
fn parse_netrc(content: &str) -> Vec<NetrcEntry> {
    let mut tokens = content.split_whitespace();
    let mut entries: Vec<NetrcEntry> = Vec::new();
    let mut current: Option<NetrcEntry> = None;

    while let Some(tok) = tokens.next() {
        match tok.to_ascii_lowercase().as_str() {
            "machine" => {
                if let Some(e) = current.take() {
                    entries.push(e);
                }
                let name = tokens.next().unwrap_or_default().to_owned();
                current = Some(NetrcEntry {
                    machine: name,
                    login: String::new(),
                    password: String::new(),
                });
            }
            "default" => {
                if let Some(e) = current.take() {
                    entries.push(e);
                }
                current = Some(NetrcEntry {
                    machine: "*".into(),
                    login: String::new(),
                    password: String::new(),
                });
            }
            "login" => {
                if let Some(e) = current.as_mut() {
                    e.login = tokens.next().unwrap_or_default().to_owned();
                }
            }
            "password" => {
                if let Some(e) = current.as_mut() {
                    e.password = tokens.next().unwrap_or_default().to_owned();
                }
            }
            "account" => {
                // Skip the value, so it isn't read as a keyword.
                tokens.next();
            }
            "macdef" => {
                // The body ends at a blank line, which the tokenizer
                // can't see. Skip the name and let the body's words fall
                // through as unknown tokens.
                tokens.next();
            }
            _ => {
                // Unknown token. Its value, if any, is skipped on the
                // next iteration. Upstream's "credentials from netrc
                // with unknown keyword" test relies on this.
            }
        }
    }
    if let Some(e) = current {
        entries.push(e);
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_entry() {
        let helper = NetrcCredentialHelper::from_contents(
            "machine localhost\nlogin netrcuser\npassword netrcpass\n",
        );
        let q = Query {
            protocol: "https".into(),
            host: "localhost".into(),
            path: Vec::new(),
        };
        let creds = helper.fill(&q).unwrap().unwrap();
        assert_eq!(creds.username, "netrcuser");
        assert_eq!(creds.password, "netrcpass");
    }

    #[test]
    fn strips_port_from_query_host() {
        let helper =
            NetrcCredentialHelper::from_contents("machine localhost login alice password s3cret\n");
        let q = Query {
            protocol: "https".into(),
            host: "localhost:12345".into(),
            path: Vec::new(),
        };
        let creds = helper.fill(&q).unwrap().unwrap();
        assert_eq!(creds.username, "alice");
    }

    #[test]
    fn skips_unknown_keyword_between_known_ones() {
        // Matches the `credentials from netrc with unknown keyword`
        // shell test: a bogus pair between login and password
        // must not break the entry.
        let helper = NetrcCredentialHelper::from_contents(
            "machine localhost\nlogin netrcuser\nnot-a-key something\npassword netrcpass\n",
        );
        let q = Query {
            protocol: "https".into(),
            host: "localhost".into(),
            path: Vec::new(),
        };
        let creds = helper.fill(&q).unwrap().unwrap();
        assert_eq!(creds.username, "netrcuser");
        assert_eq!(creds.password, "netrcpass");
    }

    /// An `account` value is skipped, even one that is a keyword, and so
    /// is a macro's name. A macro body of plain words leaves the entries
    /// around it alone.
    #[test]
    fn account_and_macdef_are_skipped() {
        let helper = NetrcCredentialHelper::from_contents(
            "machine a login alice account password password pa\n\
             macdef init\ncd /pub\nget file\n\n\
             machine b login bob password pb\n",
        );
        for (host, user, password) in [("a", "alice", "pa"), ("b", "bob", "pb")] {
            let q = Query {
                protocol: "https".into(),
                host: host.into(),
                path: Vec::new(),
            };
            let creds = helper.fill(&q).unwrap().unwrap();
            assert_eq!(
                (creds.username.as_str(), creds.password.as_str()),
                (user, password)
            );
        }
    }

    #[test]
    fn default_block_used_when_no_machine_match() {
        let helper =
            NetrcCredentialHelper::from_contents("default\nlogin defuser\npassword defpass\n");
        let q = Query {
            protocol: "https".into(),
            host: "anywhere".into(),
            path: Vec::new(),
        };
        let creds = helper.fill(&q).unwrap().unwrap();
        assert_eq!(creds.username, "defuser");
    }

    #[test]
    fn machine_match_beats_default() {
        let helper = NetrcCredentialHelper::from_contents(
            "machine localhost login a password 1\ndefault login b password 2\n",
        );
        let q = Query {
            protocol: "https".into(),
            host: "localhost".into(),
            path: Vec::new(),
        };
        let creds = helper.fill(&q).unwrap().unwrap();
        assert_eq!(creds.username, "a");
    }

    #[test]
    fn username_picks_among_logins_for_a_host() {
        let h = NetrcCredentialHelper::from_contents(
            "machine example.com login alice password one\n\
             machine example.com login bob password two\n",
        );
        let q = Query {
            protocol: "https".into(),
            host: "example.com".into(),
            path: Vec::new(),
        };
        let fill = |username: Option<&str>| {
            let ctx = FillContext {
                username: username.map(str::to_owned),
                ..FillContext::default()
            };
            h.fill_with_context(&q, &ctx).unwrap()
        };
        assert_eq!(fill(Some("bob")), Some(Credentials::new("bob", "two")));
        assert_eq!(fill(Some("alice")), Some(Credentials::new("alice", "one")));
        // Without a username, or with an empty one, the first entry.
        assert_eq!(fill(None), Some(Credentials::new("alice", "one")));
        assert_eq!(fill(Some("")), Some(Credentials::new("alice", "one")));
        // No entry for this login, and no `default` block.
        assert_eq!(fill(Some("carol")), None);
    }

    #[test]
    fn returns_none_when_no_match() {
        let helper = NetrcCredentialHelper::from_contents("machine other login a password 1\n");
        let q = Query {
            protocol: "https".into(),
            host: "localhost".into(),
            path: Vec::new(),
        };
        assert!(helper.fill(&q).unwrap().is_none());
    }

    #[test]
    fn reject_then_fill_returns_none() {
        let helper = NetrcCredentialHelper::from_contents("machine localhost login a password 1\n");
        let q = Query {
            protocol: "https".into(),
            host: "localhost".into(),
            path: Vec::new(),
        };
        let creds = helper.fill(&q).unwrap().unwrap();
        helper.reject(&q, &creds).unwrap();
        // Same host should now be in the skip set.
        assert!(helper.fill(&q).unwrap().is_none());
    }

    #[test]
    fn approve_clears_skip_flag() {
        let helper = NetrcCredentialHelper::from_contents("machine localhost login a password 1\n");
        let q = Query {
            protocol: "https".into(),
            host: "localhost".into(),
            path: Vec::new(),
        };
        let creds = helper.fill(&q).unwrap().unwrap();
        helper.reject(&q, &creds).unwrap();
        helper.approve(&q, &creds).unwrap();
        // After approve, fill should succeed again.
        assert!(helper.fill(&q).unwrap().is_some());
    }

    #[test]
    fn approve_with_mismatched_creds_is_noop() {
        let helper = NetrcCredentialHelper::from_contents("machine localhost login a password 1\n");
        let q = Query {
            protocol: "https".into(),
            host: "localhost".into(),
            path: Vec::new(),
        };
        helper.skip.lock().unwrap().insert("localhost".into());
        let mismatched = Credentials::new("b", "2");
        helper.approve(&q, &mismatched).unwrap();
        // Mismatch: skip flag should still be set.
        assert!(helper.fill(&q).unwrap().is_none());
    }

    #[test]
    fn strip_port_handles_ipv6() {
        for (host, stripped) in [
            ("localhost", "localhost"),
            ("localhost:8080", "localhost"),
            ("[::1]:8080", "::1"),
            ("[::1]", "::1"),
            ("::1", "::1"),
            ("[fe80::1:2]:443", "fe80::1:2"),
        ] {
            assert_eq!(strip_port(host), stripped, "{host}");
        }
    }

    #[test]
    fn from_path_reads_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("netrc");
        assert!(NetrcCredentialHelper::from_path(&path).is_none());
        std::fs::write(&path, "machine h login u password p\n").unwrap();
        let h = NetrcCredentialHelper::from_path(&path).unwrap();
        let q = Query::new("https", "h", "");
        assert_eq!(h.fill(&q).unwrap(), Some(Credentials::new("u", "p")));
    }

    #[test]
    fn approve_and_reject_ignore_another_password() {
        let h = NetrcCredentialHelper::from_contents("machine h login u password p\n");
        let q = Query::new("https", "h", "");
        let other = Credentials::new("u", "other");
        assert_eq!(h.approve(&q, &other).unwrap(), HelperOutcome::Continue);
        assert_eq!(h.reject(&q, &other).unwrap(), HelperOutcome::Continue);
        assert!(h.fill(&q).unwrap().is_some());
    }

    #[test]
    fn macdef_name_is_not_a_keyword() {
        let h =
            NetrcCredentialHelper::from_contents("machine h login u password p\nmacdef password\n");
        let q = Query::new("https", "h", "");
        assert_eq!(h.fill(&q).unwrap(), Some(Credentials::new("u", "p")));
    }
}
