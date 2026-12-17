//! `.gitattributes` parsing and matching.
//!
//! Matching uses `gix-attributes` and `gix-glob`, which implement Git's
//! wildmatch patterns and macros. This parses files only. Git operations
//! still shell out to `git`.
//!
//! An [`AttrSet`] is built in one of three ways:
//!
//! - [`AttrSet::from_workdir`] loads every `.gitattributes` in the working
//!   tree, plus the repository's `info/attributes`. As in Git, deeper
//!   directories win over shallower ones, and `info/attributes` wins over
//!   them all.
//! - [`AttrSet::from_buffer`] loads a single in-memory buffer.
//! - [`AttrSet::empty`] followed by [`AttrSet::add_buffer_at`] for each
//!   directory, for reading attributes out of a commit rather than the
//!   working tree.
//!
//! Query it with [`AttrSet::value`] and [`AttrSet::is_set`], or the LFS
//! helpers [`AttrSet::is_lfs_tracked`] and [`AttrSet::is_lockable`].
//!
//! [`list_lfs_patterns`] is separate. It lists the raw LFS pattern lines
//! for `git lfs track`, without matching any paths.
//!
//! [`PathPatterns`] matches paths against patterns given on their own,
//! such as `git lfs migrate --include`, by the same rules.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bstr::ByteSlice;
use gix_attributes::{
    Search, StateRef,
    search::{MetadataCollection, Outcome},
};
use gix_glob::pattern::Case;

use crate::{Config, FileAction, FileError, Repo};

/// A queryable set of `.gitattributes` patterns.
pub struct AttrSet {
    search: Search,
    collection: MetadataCollection,
}

impl AttrSet {
    /// Create a set with no patterns, only Git's built-in `binary` macro.
    pub fn empty() -> Self {
        let mut collection = MetadataCollection::default();
        let mut search = Search::default();
        search
            .add_patterns_buffer(
                b"[attr]binary -diff -merge -text",
                "[builtin]".into(),
                None,
                &mut collection,
                true,
            )
            .expect("patterns without a root always load");
        Self { search, collection }
    }

    /// Build a set from one buffer in `.gitattributes` format.
    pub fn from_buffer(bytes: &[u8]) -> Self {
        let mut me = Self::empty();
        me.search
            .add_patterns_buffer(bytes, "<memory>".into(), None, &mut me.collection, true)
            .expect("patterns without a root always load");
        me
    }

    /// Add a `.gitattributes` buffer that applies to paths under `dir`.
    ///
    /// `dir` uses `/` separators with no trailing slash, and is `""` for
    /// the repository root. Use this to evaluate attributes from a commit
    /// rather than the working tree.
    ///
    /// Buffers added later win, so add shallower directories before deeper
    /// ones to get Git's precedence.
    pub fn add_buffer_at(&mut self, bytes: &[u8], dir: &str) {
        let virtual_root = PathBuf::from("/__lfs_virt");
        let source = if dir.is_empty() {
            virtual_root.join(".gitattributes")
        } else {
            virtual_root.join(dir).join(".gitattributes")
        };
        self.search
            .add_patterns_buffer(
                bytes,
                source,
                Some(&virtual_root),
                &mut self.collection,
                true,
            )
            .expect("a directory given as a string is a valid Git path");
    }

    /// Load every `.gitattributes` under `repo_root`, plus `repo`'s
    /// `info/attributes` if it exists.
    ///
    /// Directories named `.git` are skipped at any depth. See the
    /// [module docs](self) for precedence.
    pub fn from_workdir(repo: &Repo, repo_root: &Path) -> Result<Self, FileError> {
        let mut me = Self::empty();
        let mut found = Vec::new();
        walk_for_gitattributes(repo_root, &mut found)?;
        // gix-attributes searches pattern lists last to first, so adding
        // shallow before deep makes deeper files win.
        found.sort_by_key(|p| p.components().count());
        for path in found {
            let bytes = read(&path)?;
            if !patterns_parse(&bytes, path.display()) {
                continue;
            }
            // gix-glob strips `repo_root` from the file's parent to get the
            // directory its patterns are relative to, such as `sub/` for
            // `sub/.gitattributes`.
            me.search
                .add_patterns_buffer(
                    &bytes,
                    path.clone(),
                    Some(repo_root),
                    &mut me.collection,
                    true,
                )
                .map_err(|e| FileError::new(FileAction::Read, path, e))?;
        }

        // Added last, so it wins over every `.gitattributes`, as in Git.
        // Macros resolve when a path is looked up, so the ones it declares
        // still apply to every `.gitattributes`.
        let info = info_attributes_path(repo, repo_root);
        match fs::read(&info) {
            Ok(bytes) if patterns_parse(&bytes, info.display()) => {
                me.search
                    .add_patterns_buffer(&bytes, info, None, &mut me.collection, true)
                    .expect("patterns without a root always load");
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(FileError::new(FileAction::Read, info, e)),
        }
        Ok(me)
    }

    /// Return the value of `attr` for `path`.
    ///
    /// `path` is relative to the repository root, with `/` separators. A
    /// bare `attr` gives `"true"`, `attr=v` gives `v`, and an unset or
    /// unspecified attribute gives `None`.
    pub fn value(&self, path: &str, attr: &str) -> Option<String> {
        let mut out = Outcome::default();
        out.initialize_with_selection(&self.collection, [attr]);
        self.search
            .pattern_matching_relative_path(path.into(), Case::Sensitive, None, &mut out);
        for m in out.iter_selected() {
            if m.assignment.name.as_str() != attr {
                continue;
            }
            return match m.assignment.state {
                StateRef::Set => Some("true".into()),
                StateRef::Value(v) => Some(v.as_bstr().to_str_lossy().into_owned()),
                StateRef::Unset | StateRef::Unspecified => None,
            };
        }
        None
    }

    /// Whether `attr` is set for `path` to anything other than `false`.
    pub fn is_set(&self, path: &str, attr: &str) -> bool {
        matches!(self.value(path, attr).as_deref(), Some(v) if v != "false")
    }

    /// Whether `path` resolves to `filter=lfs`.
    pub fn is_lfs_tracked(&self, path: &str) -> bool {
        self.value(path, "filter").as_deref() == Some("lfs")
    }

    /// Whether `lockable` is set for `path`, as with [`Self::is_set`].
    pub fn is_lockable(&self, path: &str) -> bool {
        self.is_set(path, "lockable")
    }
}

/// One LFS pattern line found by [`list_lfs_patterns`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PatternEntry {
    /// The pattern, exactly as written in the file, with any bytes that
    /// aren't UTF-8 replaced.
    pub pattern: String,
    /// The pattern's bytes, exactly as written in the file.
    pub pattern_bytes: Vec<u8>,
    /// The file the line came from.
    ///
    /// Working tree files are relative to the repository root with `/`
    /// separators. `.git/info/attributes` is given as that string. The
    /// user's global attributes file is given by its configured or default
    /// path.
    pub source: String,
    /// Whether the line sets `filter=lfs`.
    ///
    /// False means it sets another filter, clears it with `-filter` or
    /// `!filter` or by negating a macro that sets `filter=lfs`, or leaves
    /// it alone and is listed for being lockable.
    pub tracked: bool,
    /// Whether the line has a bare `lockable` token.
    pub lockable: bool,
}

/// The pattern lines found by [`list_lfs_patterns`], in load order: those
/// that set the filter, to anything, or are lockable, as upstream lists
/// them.
///
/// The user's global attributes file comes first, then
/// `.git/info/attributes`, then each `.gitattributes` from shallow to deep.
#[derive(Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PatternListing {
    /// The lines, in load order.
    pub patterns: Vec<PatternEntry>,
}

impl PatternListing {
    /// Lines that set `filter=lfs`.
    pub fn tracked(&self) -> impl Iterator<Item = &PatternEntry> {
        self.patterns.iter().filter(|p| p.tracked)
    }

    /// Lines that don't set `filter=lfs`.
    pub fn excluded(&self) -> impl Iterator<Item = &PatternEntry> {
        self.patterns.iter().filter(|p| !p.tracked)
    }
}

/// One line of an attributes file that says something.
enum AttrLine<'a> {
    /// `[attr]<name> <attributes>`.
    Macro { name: &'a str, attrs: &'a str },
    /// `<pattern> <attributes>`.
    Pattern {
        /// The pattern as written, with its quotes if it has them.
        raw: &'a str,
        /// The pattern itself, unquoted.
        pattern: std::borrow::Cow<'a, str>,
        attrs: &'a str,
    },
}

impl<'a> AttrLine<'a> {
    /// Split a line into its pattern or macro name and its attributes.
    ///
    /// `None` for a blank line or a comment. `#` starts a comment only as
    /// the first non-blank character, so a pattern like `\#` is kept. A
    /// pattern that starts with `"` is quoted as in C and can hold
    /// whitespace, as in Git.
    fn parse(line: &'a str) -> Option<Self> {
        let body = line.trim();
        if body.is_empty() || body.starts_with('#') {
            return None;
        }
        if let Some(rest) = body.strip_prefix("[attr]") {
            let (name, attrs) = split_word(rest);
            return Some(Self::Macro { name, attrs });
        }
        if body.starts_with('"')
            && let Some((pattern, len)) = unquote(body)
        {
            let (raw, attrs) = body.split_at(len);
            return Some(Self::Pattern {
                raw,
                pattern: pattern.into(),
                attrs,
            });
        }
        let (raw, attrs) = split_word(body);
        Some(Self::Pattern {
            raw,
            pattern: raw.into(),
            attrs,
        })
    }
}

/// Split `s` at its first whitespace.
fn split_word(s: &str) -> (&str, &str) {
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    s.split_at(end)
}

/// Decode the C-style quoted string that `s` starts with.
///
/// Returns it with the length of the quoted form, or `None` if the quote
/// isn't closed or an escape isn't one Git writes.
pub(crate) fn unquote(s: &str) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 1;
    loop {
        match *bytes.get(i)? {
            b'"' => {
                let text = String::from_utf8(out).ok()?;
                return Some((text, i + 1));
            }
            b'\\' => {
                i += 1;
                let c = *bytes.get(i)?;
                match c {
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(0x0b),
                    b'"' | b'\\' => out.push(c),
                    b'0'..=b'3' => {
                        let digits = bytes.get(i..i + 3)?;
                        let value = std::str::from_utf8(digits).ok()?;
                        out.push(u8::from_str_radix(value, 8).ok()?);
                        i += 2;
                    }
                    _ => return None,
                }
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
}

/// Macros seen so far while listing patterns, across files.
#[derive(Default)]
struct MacroState {
    /// Macros whose expansion sets the filter, directly or through another
    /// macro, and whether to `lfs`.
    filters: HashMap<String, bool>,
}

impl MacroState {
    /// Record whether the macro `name`, declared with `attrs`, sets
    /// `filter=lfs`.
    fn ingest(&mut self, name: &str, attrs: &str) {
        if name.is_empty() {
            return;
        }
        // The last token that affects the filter wins.
        let mut filter = None;
        for tok in attrs.split_whitespace() {
            match self.classify(tok) {
                FilterEffect::SetLfs => filter = Some(true),
                FilterEffect::Clear => filter = Some(false),
                FilterEffect::None => {}
            }
        }
        match filter {
            Some(lfs) => self.filters.insert(name.to_owned(), lfs),
            None => self.filters.remove(name),
        };
    }

    /// Classify one attribute token by its effect on the filter.
    ///
    /// Macro references are resolved against the macros seen so far.
    fn classify(&self, tok: &str) -> FilterEffect {
        if tok == "filter=lfs" {
            return FilterEffect::SetLfs;
        }
        // Any other filter, or none, is not LFS.
        if tok == "-filter" || tok == "!filter" || tok.starts_with("filter=") {
            return FilterEffect::Clear;
        }
        // `-<macro>` and `!<macro>` clear whatever the macro sets.
        if let Some(name) = tok.strip_prefix('-').or_else(|| tok.strip_prefix('!')) {
            if self.filters.contains_key(name) {
                return FilterEffect::Clear;
            }
            return FilterEffect::None;
        }
        match self.filters.get(tok) {
            Some(true) => FilterEffect::SetLfs,
            Some(false) => FilterEffect::Clear,
            None => FilterEffect::None,
        }
    }
}

enum FilterEffect {
    SetLfs,
    Clear,
    None,
}

/// List the pattern lines that set the filter or are lockable, for
/// `git lfs track` with no arguments.
///
/// Reads the system and global attributes files, `repo`'s
/// `info/attributes`, and every `.gitattributes` under `repo_root`, in
/// that order. Other lines are skipped. Macros are followed, and a macro
/// declared in one file applies to the files read after it.
///
/// This only tokenizes lines. It does not match patterns against paths.
pub fn list_lfs_patterns(repo: &Repo, repo_root: &Path) -> Result<PatternListing, FileError> {
    let mut listing = PatternListing::default();
    let mut macros = MacroState::default();

    // The system file comes first, then the global one, so that each can use
    // the macros the ones before it define, as in upstream.
    if let Some((path, bytes)) = read_system_attributes(repo)
        && patterns_parse(&bytes, &path)
    {
        scan_attr_lines(&bytes, &path, &mut listing, &mut macros, true);
    }
    if let Some((path, bytes)) = read_global_attributes(repo.config())
        && patterns_parse(&bytes, &path)
    {
        scan_attr_lines(&bytes, &path, &mut listing, &mut macros, true);
    }

    let info = info_attributes_path(repo, repo_root);
    if info.exists() {
        let bytes = read(&info)?;
        if patterns_parse(&bytes, info.display()) {
            scan_attr_lines(
                &bytes,
                ".git/info/attributes",
                &mut listing,
                &mut macros,
                true,
            );
        }
    }

    let mut found = Vec::new();
    walk_for_gitattributes(repo_root, &mut found)?;
    found.sort_by_key(|p| p.components().count());
    for path in found {
        let bytes = read(&path)?;
        if !patterns_parse(&bytes, path.display()) {
            continue;
        }
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        // Git ignores macros declared below the root `.gitattributes`.
        let is_root = !rel.contains('/');
        scan_attr_lines(&bytes, &rel, &mut listing, &mut macros, is_root);
    }
    Ok(listing)
}

/// Read the system attributes file, returning its path and contents.
///
/// Git 2.42 and later report the path with `git var GIT_ATTR_SYSTEM`. Older
/// Git has no such variable, and then the path is `$PREFIX/etc/gitattributes`,
/// with `/` for an unset `PREFIX`, as in upstream.
fn read_system_attributes(repo: &Repo) -> Option<(String, Vec<u8>)> {
    let path = match repo.backend().system_attributes_var() {
        Some(var) => PathBuf::from(var.lines().next()?),
        None => std::env::var_os("PREFIX")
            .filter(|p| !p.is_empty())
            .map_or_else(|| PathBuf::from("/"), PathBuf::from)
            .join("etc")
            .join("gitattributes"),
    };
    let bytes = fs::read(&path).ok()?;
    Some((path.to_string_lossy().into_owned(), bytes))
}

/// Read the user's global attributes file, returning its display path and
/// contents.
///
/// That's `core.attributesfile` if it's set, as in Git and upstream, and
/// else `$XDG_CONFIG_HOME/git/attributes`, or
/// `$HOME/.config/git/attributes` when `XDG_CONFIG_HOME` is unset or
/// empty. `None` if the file is missing or can't be read.
pub fn read_global_attributes(config: &Config) -> Option<(String, Vec<u8>)> {
    if let Some(path) = config.get("core.attributesfile").filter(|p| !p.is_empty()) {
        let bytes = fs::read(crate::path::expand_tilde(path)).ok()?;
        return Some((path.to_owned(), bytes));
    }
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    let path = xdg.join("git").join("attributes");
    let bytes = fs::read(&path).ok()?;
    Some((path.to_string_lossy().into_owned(), bytes))
}

fn scan_attr_lines(
    bytes: &[u8],
    source: &str,
    listing: &mut PatternListing,
    macros: &mut MacroState,
    allow_macros: bool,
) {
    for raw in bytes.split(|&b| b == b'\n') {
        let line = String::from_utf8_lossy(raw);
        let (written, pattern, attrs) = match AttrLine::parse(&line) {
            None => continue,
            Some(AttrLine::Macro { name, attrs }) => {
                if allow_macros {
                    macros.ingest(name, attrs);
                }
                continue;
            }
            Some(AttrLine::Pattern {
                raw: written,
                pattern,
                attrs,
            }) => (written, pattern, attrs),
        };
        let mut filter: Option<bool> = None;
        let mut lockable = false;
        for tok in attrs.split_whitespace() {
            match macros.classify(tok) {
                FilterEffect::SetLfs => filter = Some(true),
                FilterEffect::Clear => filter = Some(false),
                FilterEffect::None => {}
            }
            if tok == "lockable" {
                lockable = true;
            }
        }
        // As upstream, a line that sets the filter, to anything, or that
        // makes files lockable is listed.
        if filter.is_some() || lockable {
            // A line that isn't UTF-8 was parsed with its bytes replaced.
            // An unquoted pattern's bytes are its first word.
            let pattern_bytes = match &line {
                std::borrow::Cow::Owned(_) if !written.starts_with('"') => {
                    let body = raw.trim_ascii_start();
                    let end = body
                        .iter()
                        .position(u8::is_ascii_whitespace)
                        .unwrap_or(body.len());
                    body[..end].to_vec()
                }
                _ => pattern.as_bytes().to_vec(),
            };
            listing.patterns.push(PatternEntry {
                pattern: pattern.into_owned(),
                pattern_bytes,
                source: source.to_owned(),
                tracked: filter == Some(true),
                lockable,
            });
        }
    }
}

/// The repository's `info/attributes`.
///
/// It's in the common Git directory, so a linked worktree, whose `.git` is
/// a file, shares the main worktree's.
fn info_attributes_path(repo: &Repo, repo_root: &Path) -> PathBuf {
    let dot_git = repo_root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        repo.common_dir().map_or(dot_git, Path::to_path_buf)
    };
    git_dir.join("info").join("attributes")
}

/// Whether the patterns in the attributes file `path` all parse.
///
/// Like upstream, a file with a pattern its matcher rejects is ignored as
/// a whole, with a trace line saying why.
fn patterns_parse(bytes: &[u8], path: impl std::fmt::Display) -> bool {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        let Some(AttrLine::Pattern { pattern, .. }) = AttrLine::parse(line) else {
            continue;
        };
        let pattern = pattern.as_ref();
        if let Some(err) = crate::wildmatch::pattern_error(pattern) {
            log::trace!(
                "Error parsing attributes from {path}: invalid attribute pattern {pattern:?}: {err}"
            );
            return false;
        }
    }
    true
}

/// Read the attributes file at `path`.
fn read(path: &Path) -> Result<Vec<u8>, FileError> {
    fs::read(path).map_err(|e| FileError::new(FileAction::Read, path, e))
}

/// Collect the `.gitattributes` files under `dir`.
///
/// A directory below `dir` that can't be read is skipped, as Git does.
fn walk_for_gitattributes(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), FileError> {
    let err = |e| FileError::new(FileAction::ReadDir, dir, e);
    for entry in fs::read_dir(dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let ft = entry.file_type().map_err(err)?;
        let name = entry.file_name();
        if name == OsStr::new(".git") {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            match walk_for_gitattributes(&path, out) {
                Err(e) if e.io_error().kind() == io::ErrorKind::PermissionDenied => {}
                other => other?,
            }
        } else if ft.is_file() && name == OsStr::new(".gitattributes") {
            out.push(path);
        }
    }
    Ok(())
}

/// Patterns matched against paths the way `.gitattributes` patterns are.
///
/// A pattern without a slash matches the file name at any depth, and
/// one with a slash matches the whole path from the repository root. A
/// leading slash only anchors the pattern. A `*` doesn't match a slash,
/// but `**` does. A pattern ending in a slash matches only directories,
/// so never a file.
#[derive(Debug, Clone)]
pub struct PathPatterns {
    patterns: Vec<gix_glob::Pattern>,
    case: Case,
}

impl PathPatterns {
    /// Parse `patterns`, skipping empty ones and comments, which match
    /// nothing. With `ignore_case`, as for `core.ignorecase`, they match
    /// regardless of case.
    pub fn new<S: AsRef<str>>(patterns: impl IntoIterator<Item = S>, ignore_case: bool) -> Self {
        let patterns = patterns
            .into_iter()
            .filter_map(|p| gix_glob::Pattern::from_bytes_without_negation(p.as_ref().as_bytes()))
            .collect();
        let case = if ignore_case {
            Case::Fold
        } else {
            Case::Sensitive
        };
        Self { patterns, case }
    }

    /// Whether any pattern matches the file at `path`, relative to the
    /// repository root and separated by slashes.
    pub fn is_match(&self, path: &str) -> bool {
        self.matches(path, false)
    }

    /// Whether any pattern matches the file at `path` or a directory it's
    /// in, as `.gitignore` patterns do.
    ///
    /// So `sub` matches `top/sub/a.bin`, and `a/*.bin` matches `a/x.bin`
    /// but not `a/b/c.bin`.
    pub fn is_match_or_in_dir(&self, path: &str) -> bool {
        if self.matches(path, false) {
            return true;
        }
        let mut dir = path;
        while let Some(i) = dir.rfind('/') {
            dir = &dir[..i];
            if self.matches(dir, true) {
                return true;
            }
        }
        false
    }

    fn matches(&self, path: &str, is_dir: bool) -> bool {
        let basename = path.rfind('/').map(|i| i + 1);
        self.patterns.iter().any(|p| {
            p.matches_repo_relative_path(
                path.into(),
                basename,
                Some(is_dir),
                self.case,
                gix_glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn pattern_of(line: &str) -> Option<(String, String, String)> {
        match AttrLine::parse(line)? {
            AttrLine::Pattern {
                raw,
                pattern,
                attrs,
            } => Some((
                raw.to_owned(),
                pattern.into_owned(),
                attrs.trim().to_owned(),
            )),
            AttrLine::Macro { .. } => None,
        }
    }

    #[test]
    fn a_line_splits_into_pattern_and_attributes() {
        let plain = pattern_of("  *.dat\tfilter=lfs -text ").unwrap();
        assert_eq!(
            plain,
            ("*.dat".into(), "*.dat".into(), "filter=lfs -text".into())
        );
        // `#` is a comment only at the start.
        assert!(AttrLine::parse("  # *.dat filter=lfs").is_none());
        assert!(AttrLine::parse("   ").is_none());
        assert_eq!(pattern_of("\\#x lfs").unwrap().1, "\\#x");
    }

    #[test]
    fn a_quoted_pattern_keeps_its_whitespace() {
        let (raw, pattern, attrs) = pattern_of(r#""a  b\t\"\303\251.dat" filter=lfs"#).unwrap();
        assert_eq!(raw, r#""a  b\t\"\303\251.dat""#);
        assert_eq!(pattern, "a  b\t\"é.dat");
        assert_eq!(attrs, "filter=lfs");
        // An unclosed quote is an ordinary word, as in Git.
        assert_eq!(pattern_of(r#""a b.dat lfs"#).unwrap().1, r#""a"#);
    }

    /// Each escape Git writes decodes. A quoted pattern with an escape Git
    /// doesn't write, a short octal escape, or bytes that aren't UTF-8 is an
    /// ordinary word.
    #[test]
    fn quoted_pattern_escapes() {
        let decoded = pattern_of(r#""\a\b\f\n\r\t\v\\\"\101" lfs"#).unwrap().1;
        assert_eq!(decoded, "\u{7}\u{8}\u{c}\n\r\t\u{b}\\\"A");
        for word in [r#""a\qb""#, r#""a\10""#, r#""a\377""#] {
            assert_eq!(pattern_of(&format!("{word} lfs")).unwrap().1, word);
        }
    }

    #[test]
    fn a_macro_line_gives_its_name() {
        let Some(AttrLine::Macro { name, attrs }) = AttrLine::parse("[attr]big filter=lfs -text")
        else {
            panic!("not a macro");
        };
        assert_eq!((name, attrs.trim()), ("big", "filter=lfs -text"));
    }

    #[test]
    fn negating_a_macro_on_a_quoted_pattern_keeps_the_pattern() {
        let set = AttrSet::from_buffer(
            b"[attr]big filter=lfs\n\"a  b.dat\" big\n\"c  d.dat\" big\n\"c  d.dat\" !big\n",
        );
        assert!(set.is_lfs_tracked("a  b.dat"));
        assert!(!set.is_lfs_tracked("c  d.dat"));
    }

    #[test]
    fn path_patterns_match_like_gitattributes() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            ("a.txt", &["a.txt", "dir/a.txt"], &["b.txt", "a.txt/b"]),
            ("/a.txt", &["a.txt"], &["dir/a.txt"]),
            ("*.txt", &["a.txt", "x/y/a.txt"], &["bar.txt/b.md"]),
            ("dir/*.txt", &["dir/a.txt"], &["dir/x/a.txt", "x/dir/a.txt"]),
            ("foo/**", &["foo/a", "foo/b/c"], &["a/foo/b"]),
            ("**/*ar/**", &["foo/bar/baz/a.txt"], &["foo/baz/a.txt"]),
            ("a[[:space:]]b", &["a b"], &["ab"]),
            ("dir/", &[], &["dir", "dir/a"]),
        ];
        for (pattern, matching, other) in cases {
            let set = PathPatterns::new([pattern], false);
            for path in *matching {
                assert!(set.is_match(path), "{pattern} should match {path}");
            }
            for path in *other {
                assert!(!set.is_match(path), "{pattern} matched {path}");
            }
        }
        assert!(!PathPatterns::new(["", "# comment"], false).is_match(""));
    }

    #[test]
    fn path_patterns_ignore_case() {
        assert!(!PathPatterns::new(["*.TXT"], false).is_match("dir/a.txt"));
        assert!(PathPatterns::new(["*.TXT"], true).is_match("dir/a.txt"));
        assert!(PathPatterns::new(["/DIR/a.txt"], true).is_match("dir/A.txt"));
    }

    #[test]
    fn negated_macro_unsets_constituent_attrs() {
        // `[attr]lfs ...` declares a macro,
        // `*.dat lfs` applies it (so .dat files become filter=lfs),
        // `b.dat !lfs` unsets it. After our intake-time rewrite
        // expands `!lfs` into `!filter !diff !merge !text`, gix
        // reports filter=None for b.dat and is_lfs_tracked returns
        // false for it.
        let s = AttrSet::from_buffer(
            b"[attr]lfs filter=lfs diff=lfs merge=lfs -text\n\
              *.dat lfs\n\
              b.dat !lfs\n",
        );
        assert_eq!(s.value("a.dat", "filter").as_deref(), Some("lfs"));
        assert_eq!(s.value("b.dat", "filter"), None);
        assert!(s.is_lfs_tracked("a.dat"));
        assert!(!s.is_lfs_tracked("b.dat"));
    }

    #[test]
    fn empty_set_has_no_matches() {
        let s = AttrSet::empty();
        assert_eq!(s.value("foo.txt", "filter"), None);
        assert!(!s.is_lfs_tracked("foo.txt"));
        assert!(!s.is_lockable("foo.txt"));
    }

    #[test]
    fn buffer_basename_match() {
        let s = AttrSet::from_buffer(b"*.bin filter=lfs diff=lfs merge=lfs -text\n");
        assert!(s.is_lfs_tracked("foo.bin"));
        assert!(s.is_lfs_tracked("nested/dir/foo.bin"));
        assert!(!s.is_lfs_tracked("foo.txt"));
    }

    #[test]
    fn value_returns_raw_string() {
        let s = AttrSet::from_buffer(b"*.txt eol=lf\n");
        assert_eq!(s.value("a.txt", "eol").as_deref(), Some("lf"));
    }

    #[test]
    fn unset_attribute_via_dash_prefix() {
        let s = AttrSet::from_buffer(
            b"*.txt filter=lfs\n\
              special.txt -filter\n",
        );
        assert!(s.is_lfs_tracked("a.txt"));
        // `special.txt -filter` removes the filter attribute, so there's no value.
        assert_eq!(s.value("special.txt", "filter"), None);
        assert!(!s.is_lfs_tracked("special.txt"));
    }

    #[test]
    fn lockable_set_form() {
        let s = AttrSet::from_buffer(b"*.psd lockable\n");
        assert!(s.is_lockable("art/cover.psd"));
        assert!(!s.is_lockable("readme.txt"));
    }

    #[test]
    fn is_set_treats_false_value_as_unset() {
        let s = AttrSet::from_buffer(
            b"truthy lockable\n\
              falsy  lockable=false\n",
        );
        assert!(s.is_set("truthy", "lockable"));
        assert!(!s.is_set("falsy", "lockable"));
    }

    #[test]
    fn rooted_pattern_only_matches_top_level() {
        let s = AttrSet::from_buffer(b"/top.bin filter=lfs\n");
        assert!(s.is_lfs_tracked("top.bin"));
        assert!(!s.is_lfs_tracked("nested/top.bin"));
    }

    #[test]
    fn workdir_loads_root_gitattributes() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/info")).unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();

        let s = AttrSet::from_workdir(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert!(s.is_lfs_tracked("a.bin"));
        assert!(s.is_lfs_tracked("sub/a.bin"));
    }

    #[test]
    fn deeper_gitattributes_overrides_root() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("sub/.git_placeholder")).unwrap();
        std::fs::write(tmp.path().join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        std::fs::write(tmp.path().join("sub/.gitattributes"), "*.bin -filter\n").unwrap();

        let s = AttrSet::from_workdir(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert!(s.is_lfs_tracked("a.bin"));
        // Deeper -filter wins for paths within sub/.
        assert!(!s.is_lfs_tracked("sub/a.bin"));
    }

    #[test]
    fn info_attributes_loaded_from_dotgit() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/info")).unwrap();
        std::fs::write(
            tmp.path().join(".git/info/attributes"),
            "*.bin filter=lfs\n",
        )
        .unwrap();

        let s = AttrSet::from_workdir(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert!(s.is_lfs_tracked("a.bin"));
    }

    #[test]
    fn list_lfs_patterns_recursive() {
        // Mirror upstream t-track.sh's "track" test fixture: root
        // .gitattributes, .git/info/attributes, and nested per-directory
        // files, with one nested dir adding `-filter` exclusions.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/info")).unwrap();
        std::fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            "* text=auto\n\
             *.jpg filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join(".git/info/attributes"),
            "*.mov filter=lfs -text\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("a/.gitattributes"),
            "*.gif filter=lfs -text\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("a/b/.gitattributes"),
            "*.png filter=lfs -text\n\
             *.gif -filter -text\n\
             *.mov -filter=lfs -text\n",
        )
        .unwrap();

        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        let tracked: Vec<(&str, &str)> = listing
            .tracked()
            .map(|p| (p.pattern.as_str(), p.source.as_str()))
            .collect();
        let excluded: Vec<(&str, &str)> = listing
            .excluded()
            .map(|p| (p.pattern.as_str(), p.source.as_str()))
            .collect();

        // info/attributes is loaded first, then each .gitattributes from the root down.
        assert_eq!(
            tracked,
            vec![
                ("*.mov", ".git/info/attributes"),
                ("*.jpg", ".gitattributes"),
                ("*.gif", "a/.gitattributes"),
                ("*.png", "a/b/.gitattributes"),
            ]
        );
        // `-filter=lfs` unsets an attribute named `filter=lfs`, as upstream
        // reads it, so it isn't listed.
        assert_eq!(excluded, vec![("*.gif", "a/b/.gitattributes")]);
    }

    #[test]
    fn list_lfs_patterns_skips_macros_and_comments() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            "[attr]binary -diff -merge -text\n\
             # *.jpg filter=lfs\n\
             *.bin filter=lfs -text\n",
        )
        .unwrap();
        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        let tracked: Vec<&PatternEntry> = listing.tracked().collect();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].pattern, "*.bin");
    }

    #[test]
    fn list_lfs_patterns_keeps_the_bytes_of_a_pattern() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            b"  \xff*.bin filter=lfs -text\n*.dat filter=lfs\n",
        )
        .unwrap();
        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        let tracked: Vec<&PatternEntry> = listing.tracked().collect();
        assert_eq!(tracked[0].pattern, "\u{fffd}*.bin");
        assert_eq!(tracked[0].pattern_bytes, b"\xff*.bin");
        assert_eq!(tracked[1].pattern_bytes, b"*.dat");
    }

    #[test]
    fn list_picks_up_lockable_attribute() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            "*.psd filter=lfs diff=lfs merge=lfs lockable\n\
             *.bin filter=lfs diff=lfs merge=lfs\n",
        )
        .unwrap();
        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert_eq!(listing.patterns.len(), 2);
        assert_eq!(listing.patterns[0].pattern, "*.psd");
        assert!(listing.patterns[0].lockable);
        assert_eq!(listing.patterns[1].pattern, "*.bin");
        assert!(!listing.patterns[1].lockable);
    }

    #[test]
    fn list_expands_macro_to_lfs() {
        // `[attr]lfs filter=lfs ...` registers a macro, and `*.dat lfs`
        // applies it. Upstream's `git lfs track` lists `*.dat` as a
        // tracked pattern because the macro resolves to filter=lfs.
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            "[attr]lfs filter=lfs diff=lfs merge=lfs -text\n\
             *.dat lfs\n",
        )
        .unwrap();
        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        let tracked: Vec<&str> = listing.tracked().map(|p| p.pattern.as_str()).collect();
        assert_eq!(tracked, vec!["*.dat"]);
    }

    #[test]
    fn list_expands_macro_defined_in_earlier_file() {
        // Macro defined in `.git/info/attributes`, referenced by a
        // pattern in `.gitattributes`. The pattern still resolves
        // because we accumulate macros across files in load order.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/info")).unwrap();
        std::fs::write(
            tmp.path().join(".git/info/attributes"),
            "[attr]lfs filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join(".gitattributes"), "*.dat lfs\n").unwrap();
        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        let tracked: Vec<&str> = listing.tracked().map(|p| p.pattern.as_str()).collect();
        assert_eq!(tracked, vec!["*.dat"]);
    }

    #[test]
    fn list_negated_macro_marks_excluded() {
        // In `*.dat !lfs`, the `!` negation clears the macro's filter
        // attribute, so the pattern is recorded as excluded rather
        // than tracked.
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            "[attr]lfs filter=lfs diff=lfs merge=lfs -text\n\
             **/*.dat lfs\n\
             other.dat !lfs\n",
        )
        .unwrap();
        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        let tracked: Vec<&str> = listing.tracked().map(|p| p.pattern.as_str()).collect();
        let excluded: Vec<&str> = listing.excluded().map(|p| p.pattern.as_str()).collect();
        assert_eq!(tracked, vec!["**/*.dat"]);
        assert_eq!(excluded, vec!["other.dat"]);
    }

    #[test]
    fn bang_filter_treated_as_excluded() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            "*.dat filter=lfs\n\
             a.dat !filter\n",
        )
        .unwrap();
        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert_eq!(listing.patterns.len(), 2);
        assert!(listing.patterns[0].tracked);
        assert_eq!(listing.patterns[1].pattern, "a.dat");
        assert!(!listing.patterns[1].tracked);
    }

    #[test]
    fn info_attributes_win_over_gitattributes() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/info")).unwrap();
        std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            "*.bin filter=lfs lockable\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("sub/.gitattributes"), "*.bin filter=lfs\n").unwrap();
        std::fs::write(
            tmp.path().join(".git/info/attributes"),
            "*.bin -filter -lockable\n",
        )
        .unwrap();

        let s = AttrSet::from_workdir(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert!(!s.is_lfs_tracked("a.bin"));
        assert!(!s.is_lfs_tracked("sub/a.bin"));
        assert!(!s.is_lockable("a.bin"));
    }

    #[test]
    fn info_attributes_macros_apply_to_gitattributes() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/info")).unwrap();
        std::fs::write(
            tmp.path().join(".git/info/attributes"),
            "[attr]lfs filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join(".gitattributes"), "*.dat lfs\n*.tmp !lfs\n").unwrap();

        let s = AttrSet::from_workdir(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert!(s.is_lfs_tracked("a.dat"));
        assert!(!s.is_lfs_tracked("a.tmp"));
    }

    #[test]
    fn linked_worktree_reads_the_common_info_attributes() {
        let tmp = TempDir::new().unwrap();
        let main = tmp.path().join("main");
        let git = |cwd: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        std::fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q"]);
        git(
            &main,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        );
        std::fs::write(main.join(".git/info/attributes"), "*.bin filter=lfs\n").unwrap();
        git(&main, &["worktree", "add", "-q", "../wt"]);

        let s = AttrSet::from_workdir(
            &Repo::open(&tmp.path().join("wt")).unwrap(),
            &tmp.path().join("wt"),
        )
        .unwrap();
        assert!(s.is_lfs_tracked("a.bin"));
    }

    #[test]
    fn workdir_skips_dotgit_directory() {
        // A .gitattributes inside .git/ must not be picked up. Only
        // .git/info/attributes is, and that is loaded explicitly.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join(".git/.gitattributes"), "*.bin filter=lfs\n").unwrap();

        let s = AttrSet::from_workdir(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert!(!s.is_lfs_tracked("a.bin"));
    }

    /// The value `git check-attr` gives `attr` for `path`, in the form
    /// [`AttrSet::value`] gives it.
    fn check_attr(dir: &Path, path: &str, attr: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .args(["check-attr", attr, "--", path])
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = String::from_utf8(out.stdout).unwrap();
        match out.trim_end().rsplit(": ").next().unwrap() {
            "unspecified" | "unset" => None,
            "set" => Some("true".into()),
            v => Some(v.into()),
        }
    }

    /// Macros, negated macros, the built-in `binary` macro, and macros
    /// declared in `info/attributes` resolve as in Git, read from the
    /// working tree or added one buffer at a time.
    #[test]
    fn attributes_resolve_as_git_resolves_them() {
        let tmp = crate::tests::commit_helper::init_repo();
        let dir = tmp.path();
        let info: &[u8] = b"[attr]big filter=lfs diff=lfs\n*.info lockable\n";
        let root: &[u8] = b"[attr]lfs filter=lfs diff=lfs merge=lfs -text\n\
            [attr]huge lfs lockable\n\
            *.dat lfs\nb.dat !lfs\nc.dat !lfs\nc.dat filter=lfs\n\
            *.h huge\nx.h !huge\n*.big big\n\
            \"q q.dat\" lfs\n\"q q.dat\" !lfs\n\
            *.raw text diff\n*.raw binary\ny.raw !binary\n";
        let sub: &[u8] = b"*.big !big\n*.dat !lfs\nkeep.dat filter=x\n";
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join(".git/info/attributes"), info).unwrap();
        std::fs::write(dir.join(".gitattributes"), root).unwrap();
        std::fs::write(dir.join("sub/.gitattributes"), sub).unwrap();

        let from_workdir = AttrSet::from_workdir(&Repo::open(dir).unwrap(), dir).unwrap();
        let mut from_buffers = AttrSet::empty();
        from_buffers.add_buffer_at(root, "");
        from_buffers.add_buffer_at(sub, "sub");
        from_buffers.add_buffer_at(info, "");

        let paths = [
            "a.dat",
            "b.dat",
            "c.dat",
            "a.h",
            "x.h",
            "a.big",
            "sub/a.big",
            "sub/a.dat",
            "sub/keep.dat",
            "q q.dat",
            "a.raw",
            "y.raw",
            "a.info",
        ];
        let mut wrong = Vec::new();
        for path in paths {
            for attr in ["filter", "diff", "merge", "text", "lockable"] {
                let git = check_attr(dir, path, attr);
                for (how, set) in [("workdir", &from_workdir), ("buffers", &from_buffers)] {
                    let ours = set.value(path, attr);
                    if ours != git {
                        wrong.push(format!("{how}: {path} {attr}: {ours:?}, Git {git:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        // The comparison isn't vacuous.
        assert_eq!(
            check_attr(dir, "sub/keep.dat", "filter").as_deref(),
            Some("x")
        );
        assert_eq!(check_attr(dir, "a.h", "lockable").as_deref(), Some("true"));
    }

    /// As upstream, a file with a pattern that doesn't parse is ignored as a
    /// whole, whether it's a `.gitattributes` or `info/attributes`.
    #[test]
    fn a_file_with_a_bad_pattern_is_ignored() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join(".git/info")).unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        std::fs::write(
            dir.join("sub/.gitattributes"),
            "a[[:x lockable\n*.bin -filter\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".git/info/attributes"),
            "a[[:x lockable\n*.dat filter=lfs\n",
        )
        .unwrap();
        let repo = Repo::open(dir).unwrap();

        let set = AttrSet::from_workdir(&repo, dir).unwrap();
        assert!(set.is_lfs_tracked("sub/a.bin"));
        assert!(!set.is_lfs_tracked("a.dat"));
        let listing = list_lfs_patterns(&repo, dir).unwrap();
        let patterns: Vec<&str> = listing
            .patterns
            .iter()
            .map(|p| p.pattern.as_str())
            .collect();
        assert_eq!(patterns, ["*.bin"]);
    }

    #[test]
    fn an_unreadable_info_attributes_is_an_error() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/info/attributes")).unwrap();
        let repo = Repo::open(tmp.path()).unwrap();
        let err = AttrSet::from_workdir(&repo, tmp.path()).err().unwrap();
        assert_eq!(err.path(), tmp.path().join(".git/info/attributes"));
    }

    #[test]
    fn only_files_named_gitattributes_are_read() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join("notes.txt"), "*.bin filter=lfs\n").unwrap();
        let repo = Repo::open(tmp.path()).unwrap();
        let set = AttrSet::from_workdir(&repo, tmp.path()).unwrap();
        assert!(!set.is_lfs_tracked("a.bin"));
        assert!(
            list_lfs_patterns(&repo, tmp.path())
                .unwrap()
                .patterns
                .is_empty()
        );
    }

    /// A directory that can't be read is skipped, as Git does.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("locked")).unwrap();
        std::fs::write(dir.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        std::fs::write(dir.join("locked/.gitattributes"), "*.bin -filter\n").unwrap();
        let locked = dir.join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway.
        let readable = std::fs::read_dir(&locked).is_ok();
        let set = AttrSet::from_workdir(&Repo::open(dir).unwrap(), dir);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !readable {
            assert!(set.unwrap().is_lfs_tracked("locked/a.bin"));
        }
    }

    /// A quoted pattern on a line that isn't UTF-8 keeps its decoded bytes,
    /// rather than the first word of the line.
    #[test]
    fn a_quoted_pattern_on_a_line_that_is_not_utf8_keeps_its_bytes() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(".gitattributes"),
            b"\"a b.dat\" filter=lfs x=\xff\n",
        )
        .unwrap();
        let listing = list_lfs_patterns(&Repo::open(tmp.path()).unwrap(), tmp.path()).unwrap();
        assert_eq!(listing.patterns[0].pattern_bytes, b"a b.dat");
    }

    #[test]
    fn path_patterns_match_files_in_matching_directories() {
        let set = PathPatterns::new(["sub", "a/*.bin"], false);
        for path in ["sub", "top/sub/a.bin", "a/x.bin", "a/x.bin/y"] {
            assert!(set.is_match_or_in_dir(path), "{path}");
        }
        for path in ["subway/a.bin", "a/b/c.bin", "x"] {
            assert!(!set.is_match_or_in_dir(path), "{path}");
        }
    }

    /// The global attributes file is `core.attributesfile`, or else
    /// `$XDG_CONFIG_HOME/git/attributes`, with `$HOME/.config` for an unset
    /// or empty `XDG_CONFIG_HOME`.
    #[test]
    fn finds_the_global_attributes_as_git_does() {
        let test = "finds_the_global_attributes_as_git_does";
        if !crate::tests::in_child(module_path!(), test, |c| {
            let tmp = crate::tests::commit_helper::init_repo();
            let home = TempDir::new().unwrap();
            c.env("ROOT", tmp.path())
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", "");
            (tmp, home)
        }) {
            return;
        }
        let root = PathBuf::from(std::env::var_os("ROOT").unwrap());
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let global = || read_global_attributes(Repo::open(&root).unwrap().config());
        let config = |args: &[&str]| crate::tests::commit_helper::run(&root, args);

        let dot_config = home.join(".config/git/attributes");
        std::fs::create_dir_all(dot_config.parent().unwrap()).unwrap();
        std::fs::write(&dot_config, "*.home filter=lfs\n").unwrap();
        let expected = Some((
            dot_config.display().to_string(),
            b"*.home filter=lfs\n".to_vec(),
        ));
        assert_eq!(global(), expected);
        config(&["config", "core.attributesfile", ""]);
        assert_eq!(global(), expected);

        std::fs::write(home.join("mine"), "*.mine filter=lfs\n").unwrap();
        config(&["config", "core.attributesfile", "~/mine"]);
        assert_eq!(
            global(),
            Some(("~/mine".into(), b"*.mine filter=lfs\n".to_vec()))
        );

        config(&["config", "--unset", "core.attributesfile"]);
        let xdg = home.join("xdg");
        std::fs::create_dir_all(xdg.join("git")).unwrap();
        std::fs::write(xdg.join("git/attributes"), "*.xdg filter=lfs\n").unwrap();
        // SAFETY: the test runs alone in its own process.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &xdg) };
        assert_eq!(global().unwrap().1, b"*.xdg filter=lfs\n");
    }

    /// Without Git to ask, the system attributes file is
    /// `$PREFIX/etc/gitattributes`. It's read before the global file, so its
    /// macros apply there.
    #[cfg(feature = "gitoxide")]
    #[test]
    fn lists_the_system_and_global_attributes() {
        let test = "lists_the_system_and_global_attributes";
        if !crate::tests::in_child(module_path!(), test, |c| {
            let tmp = crate::tests::commit_helper::init_repo();
            let home = TempDir::new().unwrap();
            let etc = home.path().join("prefix/etc");
            std::fs::create_dir_all(&etc).unwrap();
            std::fs::write(
                etc.join("gitattributes"),
                "[attr]sys filter=lfs\n*.sys sys\n",
            )
            .unwrap();
            std::fs::write(home.path().join(".gitattributes"), "*.glob sys\n").unwrap();
            crate::tests::commit_helper::run(
                tmp.path(),
                &["config", "core.attributesfile", "~/.gitattributes"],
            );
            c.env("ROOT", tmp.path())
                .env("HOME", home.path())
                .env("PREFIX", home.path().join("prefix"))
                .env("GIT_LFS_BACKEND", "gitoxide-only");
            (tmp, home)
        }) {
            return;
        }
        let root = PathBuf::from(std::env::var_os("ROOT").unwrap());
        let prefix = PathBuf::from(std::env::var_os("PREFIX").unwrap());
        let listing = list_lfs_patterns(&Repo::open(&root).unwrap(), &root).unwrap();
        let listed: Vec<(&str, &str)> = listing
            .patterns
            .iter()
            .map(|p| (p.pattern.as_str(), p.source.as_str()))
            .collect();
        let system = prefix.join("etc/gitattributes").display().to_string();
        assert_eq!(
            listed,
            [("*.sys", system.as_str()), ("*.glob", "~/.gitattributes")]
        );
    }
}
