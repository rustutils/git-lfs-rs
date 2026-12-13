//! Config files written as `git config --replace-all` and `--unset-all`
//! write them, byte for byte.
//!
//! Git edits a config file in place. It reads the file as a run of events,
//! such as a section header, an entry, a comment and whitespace, then
//! copies it with the matching entries left out and the new one written
//! where the last of them was. This follows Git's
//! `git_config_set_multivar_in_file_gently` in `config.c`.
//!
//! The parser is strict: where Git might read a file differently, or
//! fail on it, Git does the work. That's so for a carriage return, a NUL,
//! a byte order mark, a `[section.subsection]` header, an entry before
//! any section, and anything Git can't parse.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use super::{io_error, unsupported};
use crate::{GixError, Unsupported};

/// Set `key` to `value` in the config file at `path`, replacing every
/// value it had, or with `None`, remove every value it had.
///
/// Nothing to remove leaves the file as it was. Unsupported where Git's
/// result may differ, as the module says, and for a key Git would
/// refuse, so that Git says why.
pub(super) fn set(path: &Path, key: &str, value: Option<&str>) -> Result<(), GixError> {
    let target = Key::parse(key)?;
    if value.is_some_and(|value| value.contains('\0')) {
        return unsupported(Unsupported::Config);
    }
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return unsupported(Unsupported::Config);
    }
    let lock = Lock::take(path)?;
    let contents = match fs::read(path) {
        Ok(contents) => Some(contents),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(e)),
    };
    let new = match (&contents, value) {
        // Nothing to remove.
        (None, None) => return Ok(()),
        (None, Some(value)) => [target.section_header(key), target.pair(key, value)].concat(),
        (Some(contents), value) => match edit(contents, key, &target, value)? {
            Some(new) => new,
            None => return Ok(()),
        },
    };
    lock.commit(path, &new, contents.is_some())
}

/// A key as Git compares it: the section and name in lower case, the
/// subsection as written.
struct Key {
    section: String,
    subsection: Option<String>,
    name: String,
    /// How long the section and subsection are in the key as given.
    base_len: usize,
}

impl Key {
    /// `key`, if Git takes it: a section of letters, digits and `-`, an
    /// optional subsection without a newline, and a name that starts
    /// with a letter.
    fn parse(key: &str) -> Result<Self, GixError> {
        let (Some(first), Some(last)) = (key.find('.'), key.rfind('.')) else {
            return unsupported(Unsupported::Config);
        };
        let (section, name) = (&key[..first], &key[last + 1..]);
        let subsection = (first != last).then(|| &key[first + 1..last]);
        let is_key_char = |c: char| c.is_ascii_alphanumeric() || c == '-';
        let valid = !section.is_empty()
            && section.chars().all(is_key_char)
            && name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name.chars().all(is_key_char)
            && !subsection.is_some_and(|sub| sub.contains(['\n', '\0']));
        if !valid {
            return unsupported(Unsupported::Config);
        }
        Ok(Key {
            section: section.to_ascii_lowercase(),
            subsection: subsection.map(str::to_owned),
            name: name.to_ascii_lowercase(),
            base_len: last,
        })
    }

    /// The header Git writes for a new section, from `key` as given.
    fn section_header(&self, key: &str) -> Vec<u8> {
        let base = &key[..self.base_len];
        match base.split_once('.') {
            Some((section, subsection)) => {
                let mut header = format!("[{section} \"");
                for c in subsection.chars() {
                    if c == '"' || c == '\\' {
                        header.push('\\');
                    }
                    header.push(c);
                }
                header.push_str("\"]\n");
                header.into_bytes()
            }
            None => format!("[{base}]\n").into_bytes(),
        }
    }

    /// The line Git writes for `key`, as given, set to `value`: in quotes
    /// where a space at either end or a comment character would be lost,
    /// with escapes.
    fn pair(&self, key: &str, value: &str) -> Vec<u8> {
        let quote = value.starts_with(' ') || value.ends_with(' ') || value.contains(['#', ';']);
        let quote = if quote { "\"" } else { "" };
        let mut line = format!("\t{} = {quote}", &key[self.base_len + 1..]);
        for c in value.chars() {
            match c {
                '\n' => line.push_str("\\n"),
                '\t' => line.push_str("\\t"),
                '"' | '\\' => {
                    line.push('\\');
                    line.push(c);
                }
                c => line.push(c),
            }
        }
        line.push_str(quote);
        line.push('\n');
        line.into_bytes()
    }
}

/// What a stretch of a config file is, as Git's parser tells it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Whitespace,
    Comment,
    Section,
    Entry,
}

/// A stretch of a config file.
#[derive(Debug)]
struct Event {
    kind: Kind,
    begin: usize,
    end: usize,
    /// For a section, whether it's the key's. For an entry, whether it's
    /// the key.
    matches: bool,
}

/// `contents` with `key` set to `value`, or removed, as Git edits it.
/// `None` if there's nothing to remove.
fn edit(
    contents: &[u8],
    key: &str,
    target: &Key,
    value: Option<&str>,
) -> Result<Option<Vec<u8>>, GixError> {
    let events = Parser::new(contents, target).parse()?;

    // Git's `store_aux`: the entries to replace, or where to add one.
    let mut seen = Vec::new();
    let mut key_seen = false;
    let mut section_seen = false;
    // The last header or entry of the key's section, until the key is
    // seen.
    let mut last_in_section = None;
    let mut in_section = false;
    for (at, event) in events.iter().enumerate() {
        match event.kind {
            Kind::Section => {
                in_section = event.matches;
                if in_section {
                    section_seen = true;
                    last_in_section = Some(at);
                }
            }
            Kind::Entry if key_seen => {
                if event.matches {
                    seen.push(at);
                }
            }
            Kind::Entry if in_section => {
                last_in_section = Some(at);
                if event.matches {
                    seen.push(at);
                    key_seen = true;
                }
            }
            _ => {}
        }
    }
    if seen.is_empty() {
        if value.is_none() {
            return Ok(None);
        }
        match (last_in_section, events.len()) {
            (Some(at), _) => seen.push(at),
            // An empty file gets the section and the entry.
            (None, 0) => {
                let value = value.unwrap_or_default();
                return Ok(Some(
                    [target.section_header(key), target.pair(key, value)].concat(),
                ));
            }
            (None, n) => seen.push(n - 1),
        }
    }

    let mut out = Vec::with_capacity(contents.len() + 64);
    let mut copy_begin = 0;
    let mut i = 0;
    while i < seen.len() {
        let event = &events[seen[i]];
        let (mut copy_end, replace_end);
        if !key_seen {
            copy_end = event.end;
            // A section header is copied with its newline.
            if copy_end > 0
                && copy_end < contents.len()
                && contents[copy_end - 1] != b'\n'
                && contents[copy_end] == b'\n'
            {
                copy_end += 1;
            }
            replace_end = copy_end;
        } else {
            let mut end = event.end;
            copy_end = event.begin;
            if value.is_none() {
                maybe_remove_section(&events, &seen, &mut i, &mut copy_end, &mut end);
            }
            replace_end = end;
            // Swallow the whitespace before it on its line.
            while copy_end > 0 && matches!(contents[copy_end - 1], b' ' | b'\t') {
                copy_end -= 1;
            }
        }
        let new_line = copy_end > 0 && contents[copy_end - 1] != b'\n';
        if copy_end > copy_begin {
            out.extend_from_slice(&contents[copy_begin..copy_end]);
            if new_line {
                out.push(b'\n');
            }
        }
        copy_begin = replace_end;
        i += 1;
    }
    if let Some(value) = value {
        if !section_seen {
            out.extend(target.section_header(key));
        }
        out.extend(target.pair(key, value));
    }
    if copy_begin < contents.len() {
        out.extend_from_slice(&contents[copy_begin..]);
    }
    Ok(Some(out))
}

/// Widen the stretch removed for the entry `seen[*at]` to its whole
/// section, where that removes every entry in it and no comment is in or
/// before it, as Git's `maybe_remove_section` does.
fn maybe_remove_section(
    events: &[Event],
    seen: &[usize],
    at: &mut usize,
    begin: &mut usize,
    end: &mut usize,
) {
    // The entry must be its section's first, with no comment before it
    // or the header.
    let mut section_seen = false;
    let mut i = seen[*at];
    while i > 0 {
        let event = &events[i - 1];
        match event.kind {
            Kind::Comment => return,
            Kind::Entry => {
                if !section_seen {
                    return;
                }
                break;
            }
            Kind::Section => {
                if !event.matches {
                    break;
                }
                section_seen = true;
            }
            Kind::Whitespace => {}
        }
        i -= 1;
    }
    let section_begin = events[i].begin;

    // And every entry after it to the next section, and in any of the
    // key's sections right after, must go too, with no comment.
    let mut last = *at;
    let mut i = seen[*at] + 1;
    while i < events.len() {
        let event = &events[i];
        match event.kind {
            Kind::Comment => return,
            Kind::Section => {
                if !event.matches {
                    break;
                }
            }
            Kind::Entry => {
                last += 1;
                if last < seen.len() && i == seen[last] {
                    i += 1;
                    continue;
                }
                return;
            }
            Kind::Whitespace => {}
        }
        i += 1;
    }
    *at = last;
    *begin = section_begin;
    *end = match events.get(i) {
        Some(event) => event.begin,
        None => events.last().map_or(0, |event| event.end),
    };
}

/// Git's config parser, `git_parse_source`, for where its events begin
/// and end.
struct Parser<'a> {
    contents: &'a [u8],
    target: &'a Key,
    /// The next byte to read.
    pos: usize,
    events: Vec<Event>,
    /// The section being read, and whether it's the key's.
    section: Option<(String, Option<String>)>,
    in_target: bool,
}

/// The parse can't be done here: Git either fails or might read it
/// differently.
fn refuse<T>() -> Result<T, GixError> {
    unsupported(Unsupported::Config)
}

impl<'a> Parser<'a> {
    fn new(contents: &'a [u8], target: &'a Key) -> Self {
        Parser {
            contents,
            target,
            pos: 0,
            events: Vec::new(),
            section: None,
            in_target: false,
        }
    }

    /// The next byte, or `None` at the end, which Git reads as a newline.
    fn next(&mut self) -> Option<u8> {
        let byte = self.contents.get(self.pos).copied();
        if byte.is_some() {
            self.pos += 1;
        }
        byte
    }

    /// An event of `kind` starts at the byte just read, and the one
    /// before ends there. Whitespace after whitespace is one event.
    fn event(&mut self, kind: Kind) {
        let at = self.pos - 1;
        if let Some(last) = self.events.last_mut() {
            if kind == Kind::Whitespace && last.kind == Kind::Whitespace {
                return;
            }
            last.end = at;
        }
        self.events.push(Event {
            kind,
            begin: at,
            end: at,
            matches: false,
        });
    }

    fn parse(mut self) -> Result<Vec<Event>, GixError> {
        if self.contents.iter().any(|b| matches!(b, b'\r' | b'\0'))
            || self.contents.starts_with(b"\xef\xbb\xbf")
        {
            return refuse();
        }
        let mut comment = false;
        while let Some(c) = self.next() {
            if c == b'\n' {
                self.event(Kind::Whitespace);
                comment = false;
                continue;
            }
            if comment {
                continue;
            }
            match c {
                b' ' | b'\t' => self.event(Kind::Whitespace),
                b'#' | b';' => {
                    self.event(Kind::Comment);
                    comment = true;
                }
                b'[' => {
                    self.event(Kind::Section);
                    self.header()?;
                }
                c if c.is_ascii_alphabetic() => {
                    self.event(Kind::Entry);
                    self.entry(c)?;
                }
                _ => return refuse(),
            }
        }
        if let Some(last) = self.events.last_mut() {
            last.end = self.contents.len();
        }
        Ok(self.events)
    }

    /// A section header, after its `[`.
    fn header(&mut self) -> Result<(), GixError> {
        let mut name = String::new();
        let subsection = loop {
            match self.next() {
                None => return refuse(),
                Some(b']') => break None,
                Some(b' ' | b'\t') => break Some(self.subsection()?),
                Some(c) if c.is_ascii_alphanumeric() || c == b'-' => {
                    name.push(char::from(c.to_ascii_lowercase()));
                }
                // `[section.subsection]` and anything else.
                Some(_) => return refuse(),
            }
        };
        if name.is_empty() {
            return refuse();
        }
        self.in_target = name == self.target.section && subsection == self.target.subsection;
        self.events.last_mut().expect("a section event").matches = self.in_target;
        self.section = Some((name, subsection));
        Ok(())
    }

    /// The quoted subsection of a header and its `]`, after the space
    /// before it.
    fn subsection(&mut self) -> Result<String, GixError> {
        let mut c = self.next();
        while matches!(c, Some(b' ' | b'\t')) {
            c = self.next();
        }
        if c != Some(b'"') {
            return refuse();
        }
        let mut subsection = Vec::new();
        loop {
            match self.next() {
                None | Some(b'\n') => return refuse(),
                Some(b'"') => break,
                Some(b'\\') => match self.next() {
                    None | Some(b'\n') => return refuse(),
                    Some(c) => subsection.push(c),
                },
                Some(c) => subsection.push(c),
            }
        }
        if self.next() != Some(b']') {
            return refuse();
        }
        match String::from_utf8(subsection) {
            Ok(subsection) => Ok(subsection),
            Err(_) => refuse(),
        }
    }

    /// An entry, after its first letter `first`: the name, then `=` and
    /// a value, or the end of the line.
    fn entry(&mut self, first: u8) -> Result<(), GixError> {
        if self.section.is_none() {
            return refuse();
        }
        let mut name = String::from(char::from(first.to_ascii_lowercase()));
        let mut c = loop {
            match self.next() {
                Some(c) if c.is_ascii_alphanumeric() || c == b'-' => {
                    name.push(char::from(c.to_ascii_lowercase()));
                }
                other => break other,
            }
        };
        while matches!(c, Some(b' ' | b'\t')) {
            c = self.next();
        }
        match c {
            None | Some(b'\n') => {}
            Some(b'=') => self.value()?,
            Some(_) => return refuse(),
        }
        let matches = self.in_target && name == self.target.name;
        self.events.last_mut().expect("an entry event").matches = matches;
        Ok(())
    }

    /// A value, after its `=`, to the end of its line, as Git's
    /// `parse_value` reads it.
    fn value(&mut self) -> Result<(), GixError> {
        let mut quote = false;
        let mut comment = false;
        loop {
            let c = self.next();
            let Some(c) = c.filter(|c| *c != b'\n') else {
                return if quote { refuse() } else { Ok(()) };
            };
            if comment {
                continue;
            }
            match c {
                b'#' | b';' if !quote => comment = true,
                b'\\' => match self.next() {
                    // A line continued, or the end of the file.
                    None | Some(b'\n') => {}
                    Some(b't' | b'b' | b'n' | b'\\' | b'"') => {}
                    Some(_) => return refuse(),
                },
                b'"' => quote = !quote,
                _ => {}
            }
        }
    }
}

/// Git's lock on a config file: `<file>.lock`, made new, written and
/// renamed over the file.
struct Lock {
    path: PathBuf,
    file: Option<fs::File>,
}

impl Lock {
    /// Take the lock on `path`. Unsupported where it's taken, so that Git
    /// says so.
    fn take(path: &Path) -> Result<Self, GixError> {
        let mut lock = path.as_os_str().to_owned();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        match OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(file) => Ok(Lock {
                path: lock,
                file: Some(file),
            }),
            Err(_) => unsupported(Unsupported::Config),
        }
    }

    /// Write `contents` to `path`, with the mode the file had if it
    /// `existed`.
    fn commit(mut self, path: &Path, contents: &[u8], existed: bool) -> Result<(), GixError> {
        let mut file = self.file.take().expect("an open lock");
        file.write_all(contents).map_err(io_error)?;
        if existed {
            let permissions = fs::metadata(path).map_err(io_error)?.permissions();
            file.set_permissions(permissions).map_err(io_error)?;
        }
        drop(file);
        fs::rename(&self.path, path).map_err(io_error)?;
        // Nothing left to remove.
        self.path = PathBuf::new();
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use crate::GixError;

    /// Git's result of `git config --file=<path> <args>`: whether it
    /// succeeded, and the file after.
    fn git(path: &Path, args: &[&str]) -> (bool, Option<Vec<u8>>) {
        let out = Command::new("git")
            .arg("config")
            .arg(format!("--file={}", path.display()))
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        // 5 is nothing to remove.
        let ok = out.status.success() || (args[0] == "--unset-all" && out.status.code() == Some(5));
        (ok, std::fs::read(path).ok())
    }

    /// Set or remove `key` in `contents` here and with Git, and check the
    /// files are the same. Returns whether this did it, not Git.
    fn check(dir: &Path, contents: Option<&[u8]>, key: &str, value: Option<&str>) -> bool {
        let [ours, theirs] = ["ours", "theirs"].map(|name| dir.join(name));
        for path in [&ours, &theirs] {
            let _ = std::fs::remove_file(path);
            if let Some(contents) = contents {
                std::fs::write(path, contents).unwrap();
            }
        }
        let result = super::set(&ours, key, value);
        let args: Vec<&str> = match value {
            Some(value) => vec!["--replace-all", key, value],
            None => vec!["--unset-all", key],
        };
        let (ok, expected) = git(&theirs, &args);
        let shown = || String::from_utf8_lossy(contents.unwrap_or(b"<none>")).into_owned();
        match result {
            Ok(()) => {
                assert!(ok, "Git failed where this didn't: {args:?} on\n{}", shown());
                let ours = std::fs::read(&ours).ok();
                assert_eq!(
                    ours.as_deref().map(String::from_utf8_lossy),
                    expected.as_deref().map(String::from_utf8_lossy),
                    "{args:?} on\n{}",
                    shown()
                );
                true
            }
            Err(GixError::Unsupported { .. }) => {
                // Left as it was.
                assert_eq!(std::fs::read(&ours).ok().as_deref(), contents);
                false
            }
            Err(e) => panic!("{e}"),
        }
    }

    /// A deterministic xorshift generator.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    #[test]
    fn writes_config_as_git_does() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let lines = [
            "[a]",
            "[A]",
            "[b]",
            "[a \"s\"]",
            "[a \"S\"]",
            "[a  \"q\\\"t\"]",
            "[a] x = 1",
            "[b] # header",
            "\tx = 1",
            "x=2",
            "  X = 3 # comment",
            "\ty",
            "\tx = \"q;\" ",
            "\tx = a\\",
            " b",
            "\ty = 1",
            "\tz=",
            "# comment",
            "; comment",
            "",
            "  ",
        ];
        let keys = [
            "a.x",
            "A.X",
            "a.y",
            "b.x",
            "a.s.x",
            "a.S.x",
            "a.q\"t.x",
            "c.new",
            "c.s p.Key",
        ];
        let values = [
            "1",
            " lead",
            "trail ",
            "a#b",
            "tab\there",
            "",
            "q\"b\\s",
            "two\nlines",
        ];
        let (mut ours, mut total) = (0, 0);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..3000 {
            let contents = match rng.below(20) {
                0 => None,
                _ => {
                    // Mostly from a header, as a file Git wrote is.
                    let mut text = match rng.below(8) {
                        0 => String::new(),
                        _ => format!("{}\n", lines[rng.below(6)]),
                    };
                    for _ in 0..rng.below(9) {
                        text.push_str(lines[rng.below(lines.len())]);
                        text.push('\n');
                    }
                    if rng.below(5) == 0 {
                        text.pop();
                    }
                    Some(text)
                }
            };
            let key = keys[rng.below(keys.len())];
            let value = (rng.below(3) != 0).then(|| values[rng.below(values.len())]);
            total += 1;
            if check(dir, contents.as_deref().map(str::as_bytes), key, value) {
                ours += 1;
            }
        }
        // Most files are this one's to write.
        assert!(ours * 10 > total * 8, "{ours} of {total}");
    }

    #[test]
    fn hands_git_what_it_writes_differently() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config");
        let refused = |contents: &str, key: &str| {
            std::fs::write(&path, contents).unwrap();
            matches!(
                super::set(&path, key, Some("v")),
                Err(GixError::Unsupported { .. })
            )
        };
        assert!(refused("[a]\r\n\tx = 1\r\n", "a.x"));
        assert!(refused("\u{feff}[a]\n", "a.x"));
        assert!(refused("[a.b]\n\tx = 1\n", "a.b.x"));
        assert!(refused("x = 1\n[a]\n", "a.x"));
        assert!(refused("[a]\n\tx = \"open\n", "a.x"));
        assert!(refused("[a]\n\tx = \\q\n", "a.x"));
        assert!(refused("[a]\n", "nosection"));
        assert!(refused("[a]\n", "a.1x"));
        // Where the lock is taken, Git says so.
        std::fs::write(tmp.path().join("config.lock"), "").unwrap();
        assert!(refused("[a]\n", "a.x"));
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_mode_of_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config");
        std::fs::write(&path, "[a]\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        super::set(&path, "a.x", Some("1")).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!tmp.path().join("config.lock").exists());
    }
}
