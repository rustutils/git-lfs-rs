//! Pointers read from the diffs of `git log -p`.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use git_lfs_pointer::Pointer;

use crate::backend::DiffSide;
use crate::child_stderr::Drain;
use crate::scanner::PointerEntry;
use crate::{BackendError, CommandError};

/// The `git log` arguments that print what [`LogScanner`] reads: the
/// diffs that touch a pointer's `oid` line, with enough context to hold
/// the rest of the pointer.
pub(super) const LOG_ARGS: [&str; 8] = [
    "--no-ext-diff",
    "--no-textconv",
    "--color=never",
    "-G",
    "oid sha256:",
    "-p",
    "-U12",
    "--format=lfs-commit-sha: %H %P",
];

/// The pointers in a `git log -p` run.
pub(super) struct ScannedLog {
    pub(super) entries: Vec<PointerEntry>,
    pub(super) status: std::process::ExitStatus,
    /// What `git log` wrote to stderr.
    pub(super) stderr: String,
}

/// Run `command`, a `git log -p` with [`LogScanner`]'s format, and collect
/// the pointers on the `direction` side of its diffs.
pub(super) fn scan_log(
    command: &mut Command,
    direction: DiffSide,
) -> Result<ScannedLog, BackendError> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CommandError::spawn(command, e))?;
    let mut stderr = Drain::start(&mut child);
    let stdout = child.stdout.take().expect("piped");
    let mut parser = LogScanner::new(direction);
    let mut entries = Vec::new();
    for line in BufReader::new(stdout).lines() {
        let line = line.map_err(|e| CommandError::io(command, e))?;
        if let Some(entry) = parser.feed(&line) {
            entries.push(entry);
        }
    }
    if let Some(entry) = parser.flush() {
        entries.push(entry);
    }
    let status = child.wait().map_err(|e| CommandError::io(command, e))?;
    Ok(ScannedLog {
        entries,
        status,
        stderr: stderr.finish(),
    })
}

/// The pointer that [`LogScanner`] reads from a file in a diff whose
/// `diff --git ` line is followed by `header`, with `lines` the lines on
/// `side` of it, as `git log -p` prints them without their markers.
#[cfg(feature = "gitoxide")]
pub(in crate::backend) fn pointer_in_diff(
    header: &str,
    side: DiffSide,
    lines: &[&str],
) -> Option<PointerEntry> {
    let marker = match side {
        DiffSide::Added => '+',
        DiffSide::Removed => '-',
    };
    let mut parser = LogScanner::new(side);
    parser.feed(&format!("diff --git {header}"));
    for line in lines {
        parser.feed(&format!("{marker}{line}"));
    }
    parser.flush()
}

/// Parser for `git log -p --format=lfs-commit-sha: %H %P` output, fed one
/// line at a time.
///
/// Mirrors upstream's `logScanner` in `lfs/gitscanner_log.go`.
struct LogScanner {
    direction: DiffSide,
    /// Path of the file being diffed, or `None` before the first file
    /// header or when the header couldn't be parsed.
    current_filename: Option<String>,
    /// Pointer lines seen so far for the current file, without their diff
    /// marker.
    pointer_data: Vec<u8>,
}

impl LogScanner {
    fn new(direction: DiffSide) -> Self {
        Self {
            direction,
            current_filename: None,
            pointer_data: Vec::new(),
        }
    }

    /// Feed one line of output.
    ///
    /// At a commit or file header, returns the previous file's pointer if
    /// it parsed.
    fn feed(&mut self, line: &str) -> Option<PointerEntry> {
        if line.starts_with("lfs-commit-sha: ") {
            return self.flush();
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let entry = self.flush();
            self.current_filename = parse_diff_git_header(rest, self.direction);
            return entry;
        }
        if let Some(rest) = line.strip_prefix("diff --cc ") {
            let entry = self.flush();
            self.current_filename = Some(rest.to_owned());
            return entry;
        }
        if self.current_filename.is_some() && is_pointer_data_line(line, self.direction) {
            self.pointer_data.extend_from_slice(&line.as_bytes()[1..]);
            self.pointer_data.push(b'\n');
        }
        None
    }

    /// Parse the buffered lines as a pointer and clear the buffer.
    ///
    /// Call once more after the last line.
    fn flush(&mut self) -> Option<PointerEntry> {
        if self.pointer_data.is_empty() {
            return None;
        }
        let parsed = Pointer::parse(&self.pointer_data);
        let path = self.current_filename.as_ref().map(PathBuf::from);
        self.pointer_data.clear();
        let pointer = parsed.ok()?;
        Some(PointerEntry {
            oid: pointer.oid,
            size: pointer.size,
            paths: path.iter().cloned().collect(),
            path,
            canonical: pointer.canonical,
            extensions: pointer.extensions,
        })
    }
}

/// Whether a diff line is a pointer line on the side `dir` reads.
///
/// Context lines count for both sides, since an edit usually changes only
/// the `oid` and `size` lines. The callers ask for `-U12` so the rest of
/// the pointer, extensions included, is in the context.
fn is_pointer_data_line(line: &str, dir: DiffSide) -> bool {
    let mut chars = line.chars();
    let Some(marker) = chars.next() else {
        return false;
    };
    let dir_match = matches!(
        (marker, dir),
        ('+', DiffSide::Added) | ('-', DiffSide::Removed) | (' ', _)
    );
    if !dir_match {
        return false;
    }
    let body = chars.as_str();
    body.starts_with("version https://git-lfs")
        || body.starts_with("oid sha256")
        || body.starts_with("size")
        || body.starts_with("ext-")
}

/// Get the path from the rest of a `diff --git a/<old> b/<new>` header.
///
/// Returns the new path for additions and the old path for deletions.
/// Like upstream's `a\/(.+?)\s+"?b\/(.+)`, an unquoted old path ends at the
/// first whitespace followed by `b/`, so paths may contain spaces. A path
/// that Git quotes, for a control character or, unless `core.quotePath`
/// is off, a non-ASCII one, is decoded, as upstream decodes it.
fn parse_diff_git_header(rest: &str, dir: DiffSide) -> Option<String> {
    let rest = rest.trim();
    let (old, new) = match rest.strip_prefix('"') {
        Some(_) => match crate::attr::unquote(rest) {
            Some((old, len)) => (old, side(rest[len..].trim_start())),
            // Not one Git writes, or not UTF-8: keep it as it is.
            None => split_unquoted(rest.strip_prefix('"')?)?,
        },
        None => split_unquoted(rest)?,
    };
    let path = match dir {
        DiffSide::Added => new.strip_prefix("b/")?,
        DiffSide::Removed => old.strip_prefix("a/")?,
    };
    Some(path.to_owned())
}

/// Split `a/<old> b/<new>`, with the old path unquoted, at the first
/// whitespace followed by `b/` or `"b/`.
fn split_unquoted(rest: &str) -> Option<(String, String)> {
    let after_a = rest.strip_prefix("a/")?;
    // Skip the first character: the old path can't be empty.
    for (i, c) in after_a.char_indices().skip(1) {
        if !c.is_whitespace() {
            continue;
        }
        let tail = after_a[i..].trim_start();
        if tail.starts_with("b/") || tail.starts_with("\"b/") {
            return Some((format!("a/{}", &after_a[..i]), side(tail)));
        }
    }
    None
}

/// The path `s` holds, decoded if Git quoted it.
fn side(s: &str) -> String {
    match crate::attr::unquote(s) {
        Some((path, _)) if s.starts_with('"') => path,
        _ => s.trim_end_matches('"').to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn feed_log<'a, I: IntoIterator<Item = &'a str>>(dir: DiffSide, lines: I) -> Vec<PointerEntry> {
        let mut s = LogScanner::new(dir);
        let mut out = Vec::new();
        for line in lines {
            if let Some(e) = s.feed(line) {
                out.push(e);
            }
        }
        if let Some(e) = s.flush() {
            out.push(e);
        }
        out
    }

    #[test]
    fn log_scanner_extracts_deleted_pointer_body() {
        // Two commits: first adds the pointer (its old state at HEAD~1
        // is empty), second replaces it with a different OID. The
        // Deletions side captures the second diff's `-` lines = the
        // pointer at HEAD~1.
        let lines = [
            "lfs-commit-sha: cccccccccccccccccccccccccccccccccccccccc bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "diff --git a/foo.bin b/foo.bin",
            "@@ -1,3 +1,3 @@",
            " version https://git-lfs.github.com/spec/v1",
            "-oid sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "-size 100",
            "+oid sha256:2222222222222222222222222222222222222222222222222222222222222222",
            "+size 200",
        ];
        let out = feed_log(DiffSide::Removed, lines);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].size, 100);
        assert_eq!(
            out[0]
                .path
                .as_deref()
                .map(|p| p.to_string_lossy().into_owned()),
            Some("foo.bin".to_owned())
        );
    }

    #[test]
    fn log_scanner_handles_multi_file_commit() {
        let lines = [
            "lfs-commit-sha: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "diff --git a/a.bin b/a.bin",
            " version https://git-lfs.github.com/spec/v1",
            "-oid sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "-size 1",
            "+oid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "+size 2",
            "diff --git a/b.bin b/b.bin",
            " version https://git-lfs.github.com/spec/v1",
            "-oid sha256:3333333333333333333333333333333333333333333333333333333333333333",
            "-size 3",
            "+oid sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "+size 4",
        ];
        let out = feed_log(DiffSide::Removed, lines);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].size, 1);
        assert_eq!(out[1].size, 3);
    }

    #[test]
    fn log_scanner_skips_non_pointer_diffs() {
        // The pointer-data regex only matches lines starting with one
        // of the four LFS keywords, so random source-file edits don't
        // accumulate.
        let lines = [
            "lfs-commit-sha: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "diff --git a/main.c b/main.c",
            "-int old() { return 1; }",
            "+int new() { return 2; }",
        ];
        let out = feed_log(DiffSide::Removed, lines);
        assert!(out.is_empty(), "got {out:?}");
    }

    #[test]
    fn parse_diff_git_header_picks_correct_side() {
        let h = "a/foo.bin b/foo.bin";
        assert_eq!(
            parse_diff_git_header(h, DiffSide::Added).as_deref(),
            Some("foo.bin")
        );
        assert_eq!(
            parse_diff_git_header(h, DiffSide::Removed).as_deref(),
            Some("foo.bin")
        );
        // Rename: paths differ, and deletions sees the old name.
        let renamed = "a/old.bin b/new.bin";
        assert_eq!(
            parse_diff_git_header(renamed, DiffSide::Added).as_deref(),
            Some("new.bin")
        );
        assert_eq!(
            parse_diff_git_header(renamed, DiffSide::Removed).as_deref(),
            Some("old.bin")
        );
    }

    #[test]
    fn parse_diff_git_header_decodes_quoted_paths() {
        let h = r#""a/r\303\251publique.dat" "b/r\303\251publique.dat""#;
        for dir in [DiffSide::Added, DiffSide::Removed] {
            assert_eq!(
                parse_diff_git_header(h, dir).as_deref(),
                Some("république.dat")
            );
        }
        // A rename from a plain name to one Git quotes.
        let renamed = r#"a/old name.dat "b/tab\there.dat""#;
        assert_eq!(
            parse_diff_git_header(renamed, DiffSide::Added).as_deref(),
            Some("tab\there.dat")
        );
        assert_eq!(
            parse_diff_git_header(renamed, DiffSide::Removed).as_deref(),
            Some("old name.dat")
        );
    }

    #[test]
    fn parse_diff_git_header_allows_spaces_in_paths() {
        let h = "a/my file.bin b/my file.bin";
        assert_eq!(
            parse_diff_git_header(h, DiffSide::Added).as_deref(),
            Some("my file.bin")
        );
        assert_eq!(
            parse_diff_git_header(h, DiffSide::Removed).as_deref(),
            Some("my file.bin")
        );
    }

    #[test]
    fn log_scanner_finds_pointer_in_path_with_spaces() {
        let lines = [
            "lfs-commit-sha: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "diff --git a/my file.bin b/my file.bin",
            " version https://git-lfs.github.com/spec/v1",
            "-oid sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "-size 1",
            "+oid sha256:2222222222222222222222222222222222222222222222222222222222222222",
            "+size 2",
        ];
        let out = feed_log(DiffSide::Removed, lines);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].path.as_deref(), Some(Path::new("my file.bin")));
    }

    #[test]
    fn scan_log_reads_a_lot_of_stderr() {
        use crate::child_stderr::tests::{noisy, within_ten_seconds};
        let log = within_ten_seconds(|| scan_log(&mut noisy("exit 3"), DiffSide::Added).unwrap());
        assert_eq!(log.status.code(), Some(3));
        assert!(log.entries.is_empty());
        assert!(!log.stderr.is_empty());
    }
}
