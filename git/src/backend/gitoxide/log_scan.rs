//! The pointers in the diffs of commits, read with gix as the git backend
//! reads them from `git log -p`.
//!
//! The git backend runs `git log -G "oid sha256:" -p -U12` and reads the
//! pointer lines of each file it shows, as upstream does. This finds the
//! same files and the same lines from the blobs, without a text diff:
//!
//! - `-G` shows a file whose diff adds or removes a line with `oid
//!   sha256:`. That's so where the lines with it differ between the two
//!   sides. Where they're the same, only Git's diff can tell, so Git does
//!   the work then.
//! - With 12 lines of context, a side of at most 12 lines is shown whole.
//!   A longer one, which a pointer never is, is left to Git.
//!
//! Files are paired as Git pairs them, renames included, by
//! [`TreeDiff`]. The lines are then read by the git backend's own parser,
//! with the `diff --git` line Git would print, so a path reads the same.

use gix::bstr::ByteSlice;

use super::rev_list::{Walk, tips};
use super::tree_diff::{BIG_FILE, Pair, Side, TreeDiff};
use super::{OrGix, unsupported};
use crate::backend::DiffSide;
use crate::backend::shell::log::pointer_in_diff;
use crate::rev_list::Limits;
use crate::scanner::PointerEntry;
use crate::{GixError, Unsupported};

/// What the git backend's `git log -G` looks for.
const PICKAXE: &[u8] = b"oid sha256:";
/// The lines of context the git backend asks for.
const CONTEXT: usize = 12;

/// The pointers on `side` of the diffs of the commits `revs` selects,
/// committed since `since`, in seconds since the Unix epoch, as the git
/// backend reads them from `git log -p`.
///
/// With `first_parent`, only first parents are followed, and a merge is
/// diffed against its first parent. Otherwise a merge isn't diffed.
///
/// Unsupported where the git backend's reading would differ from this
/// one's, as the module says, as for
/// [`objects`](super::rev_list::objects) and [`TreeDiff::new`], for
/// config that changes the `diff --git` line, and for a path or a file
/// that isn't UTF-8.
pub(super) fn pointers(
    repo: &gix::Repository,
    revs: &[String],
    since: Option<i64>,
    first_parent: bool,
    side: DiffSide,
) -> Result<Vec<PointerEntry>, GixError> {
    let config = repo.config_snapshot();
    for key in [
        "diff.noprefix",
        "diff.mnemonicPrefix",
        "diff.srcPrefix",
        "diff.dstPrefix",
    ] {
        if config.string(key).is_some() {
            return unsupported(Unsupported::Config);
        }
    }
    let quote_path = config.boolean("core.quotePath").unwrap_or(true);
    let show_root = config.boolean("log.showRoot").unwrap_or(true);
    let index = repo.index_or_empty().or_gix()?;
    let mut reader = Reader {
        repo,
        diff: TreeDiff::new(repo, &index)?,
        quote_path,
    };

    let revs: Vec<&str> = revs.iter().map(String::as_str).collect();
    let tips = tips(repo, &revs, &[], &Limits::default(), true)?;
    let mut walk = Walk::new(repo);
    walk.first_parent = first_parent;
    walk.since = since;
    let mut entries = Vec::new();
    for id in walk.list_commits(&tips, false, false)? {
        let commit = &walk.commits[&id];
        let new = commit.tree;
        let old = match commit.parents.as_slice() {
            [] if show_root => repo.empty_tree().id,
            [parent] => {
                let parent = *parent;
                walk.parse(parent)?.tree
            }
            [parent, ..] if first_parent => {
                let parent = *parent;
                walk.parse(parent)?.tree
            }
            _ => continue,
        };
        let pairs = reader.diff.diff(old, new)?;
        for pair in pairs {
            entries.extend(reader.pointers(&pair, side)?);
        }
    }
    Ok(entries)
}

/// A side of a file in a diff, and its content.
type Shown<'a> = Option<(&'a Side, &'a [u8])>;

/// Reads the pointers in files.
struct Reader<'r> {
    repo: &'r gix::Repository,
    diff: TreeDiff<'r>,
    quote_path: bool,
}

impl Reader<'_> {
    /// The pointers on `side` of `pair`, as the git backend reads them
    /// from `git log -p`.
    fn pointers(&mut self, pair: &Pair, side: DiffSide) -> Result<Vec<PointerEntry>, GixError> {
        let modes = [&pair.old, &pair.new].map(|s| s.as_ref().map(|s| s.mode));
        match modes {
            [Some(old), Some(new)] if old.is_commit() != new.is_commit() => {
                // Git compares the submodule's line with the file.
                return unsupported(Unsupported::Submodules);
            }
            // A submodule's diff has no pointer.
            _ if modes.iter().flatten().any(|mode| mode.is_commit()) => return Ok(Vec::new()),
            _ => {}
        }
        if let (Some(old), Some(new)) = (&pair.old, &pair.new)
            && old.id == new.id
        {
            // Git knows the lines are the same.
            return Ok(Vec::new());
        }
        let mut data = [None, None];
        for (at, file) in [&pair.old, &pair.new].into_iter().enumerate() {
            if let Some(file) = file {
                match self.text(file)? {
                    Some(text) => data[at] = Some(text),
                    // `-G` passes over a binary file.
                    None => return Ok(Vec::new()),
                }
            }
        }
        let [old, new] = data;
        let (old_matching, new_matching) = (matching(&old), matching(&new));
        if old_matching == new_matching {
            if old_matching.is_empty() {
                return Ok(Vec::new());
            }
            return unsupported(Unsupported::Operation(
                "files whose lines with `oid sha256:` stay",
            ));
        }

        let old_side = pair.old.as_ref().zip(old.as_deref());
        let new_side = pair.new.as_ref().zip(new.as_deref());
        // Git splits a change between a file and a symlink into a
        // deletion and an addition, each shown whole.
        let split = match (&pair.old, &pair.new) {
            (Some(old), Some(new)) => old.mode.is_link() != new.mode.is_link(),
            _ => false,
        };
        let halves: Vec<[Shown; 2]> = if split {
            vec![[old_side, None], [None, new_side]]
        } else {
            vec![[old_side, new_side]]
        };
        let mut entries = Vec::new();
        for [old, new] in halves {
            let shown = match side {
                DiffSide::Added => new,
                DiffSide::Removed => old,
            };
            let Some((_, text)) = shown else {
                continue;
            };
            let lines = lines(text)?;
            if old.is_some() && new.is_some() && lines.len() > CONTEXT {
                return unsupported(Unsupported::Operation(
                    "pointers in files longer than the diff's context",
                ));
            }
            let (from, to) = match (old, new) {
                (Some((old, _)), Some((new, _))) => (&old.path, &new.path),
                (Some((file, _)), None) | (None, Some((file, _))) => (&file.path, &file.path),
                (None, None) => continue,
            };
            let header = format!(
                "{} {}",
                quote(&[b"a/", from.as_bytes()].concat(), self.quote_path)?,
                quote(&[b"b/", to.as_bytes()].concat(), self.quote_path)?
            );
            entries.extend(pointer_in_diff(&header, side, &lines));
        }
        Ok(entries)
    }

    /// The content of `file`, or `None` if Git takes it for binary.
    fn text(&mut self, file: &Side) -> Result<Option<Vec<u8>>, GixError> {
        if self.repo.find_header(file.id).or_gix()?.size() > BIG_FILE {
            return Ok(None);
        }
        let data = self.repo.find_object(file.id).or_gix()?.detach().data;
        if self.diff.is_binary(file, &data)? {
            return Ok(None);
        }
        // The git backend reads `git log` line by line, and fails on a
        // line that isn't UTF-8.
        if std::str::from_utf8(&data).is_err() {
            return unsupported(Unsupported::Operation("files that aren't UTF-8"));
        }
        Ok(Some(data))
    }
}

/// The lines of `text` that `-G` looks for, sorted.
fn matching(text: &Option<Vec<u8>>) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = text
        .iter()
        .flat_map(|t| t.split(|b| *b == b'\n'))
        .filter(|line| line.find(PICKAXE).is_some())
        .collect();
    lines.sort();
    lines
}

/// The lines of `text`, as the git backend reads them from `git log`:
/// without the newline, or a carriage return before it.
fn lines(text: &[u8]) -> Result<Vec<&str>, GixError> {
    let Ok(text) = std::str::from_utf8(text) else {
        return unsupported(Unsupported::Operation("files that aren't UTF-8"));
    };
    Ok(text.lines().collect())
}

/// `path` as Git writes it in a `diff --git` line: in quotes, with
/// escapes, where it has a character that needs one, or with
/// `quote_path`, a byte that isn't ASCII.
fn quote(path: &[u8], quote_path: bool) -> Result<String, GixError> {
    let Ok(path) = std::str::from_utf8(path) else {
        return unsupported(Unsupported::Operation("paths that aren't UTF-8"));
    };
    let needs =
        |c: char| c < ' ' || c == '\x7f' || c == '"' || c == '\\' || (quote_path && !c.is_ascii());
    if !path.chars().any(needs) {
        return Ok(path.to_owned());
    }
    let mut quoted = String::from("\"");
    for c in path.chars() {
        match c {
            '\x07' => quoted.push_str("\\a"),
            '\x08' => quoted.push_str("\\b"),
            '\t' => quoted.push_str("\\t"),
            '\n' => quoted.push_str("\\n"),
            '\x0b' => quoted.push_str("\\v"),
            '\x0c' => quoted.push_str("\\f"),
            '\r' => quoted.push_str("\\r"),
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            // Each byte of a character that isn't ASCII, in octal.
            c if needs(c) => {
                for b in c.encode_utf8(&mut [0; 4]).bytes() {
                    quoted.push_str(&format!("\\{b:03o}"));
                }
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

#[cfg(test)]
mod tests {
    use crate::backend::gitoxide::Gitoxide;
    use crate::backend::{Backend, DiffSide, Shell};
    use crate::tests::commit_helper::{commit_file, init_repo};

    /// Paths are quoted as Git's `quote_c_style` quotes them.
    #[test]
    fn quotes_paths_as_git_does() {
        for (path, quote_path, quoted) in [
            ("plain name", true, "plain name"),
            ("a\tb", true, "\"a\\tb\""),
            ("\x07\x08\n\x0b\x0c\r", true, "\"\\a\\b\\n\\v\\f\\r\""),
            ("say \"hi\"", true, "\"say \\\"hi\\\"\""),
            ("back\\slash", true, "\"back\\\\slash\""),
            ("\x01\x1f\x7f", true, "\"\\001\\037\\177\""),
            ("\u{fc}", true, "\"\\303\\274\""),
            ("\u{fc}", false, "\u{fc}"),
            ("\u{fc}\t", false, "\"\u{fc}\\t\""),
        ] {
            assert_eq!(
                super::quote(path.as_bytes(), quote_path).unwrap(),
                quoted,
                "{path:?}"
            );
        }
    }

    #[test]
    fn reads_pointers_as_git_log_does() {
        let tmp = init_repo();
        let pointer = |n: u32, extra: &str| {
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{n:064x}\n{extra}size {n}\n"
            )
        };
        let oid = format!("oid sha256:{:064x}\n", 1);
        let long: String = (0..20).map(|n| format!("line {n}\n")).collect();
        commit_file(&tmp, "a", pointer(1, "").as_bytes());
        // A line with `oid sha256:` twice, which `-G` sees as a change.
        commit_file(&tmp, "a", pointer(1, &oid).as_bytes());
        commit_file(&tmp, "a", pointer(1, "").as_bytes());
        // A pointer in a file longer than the diff's context, whole.
        commit_file(&tmp, "b", format!("{}{long}", pointer(2, "")).as_bytes());

        let (gitoxide, _) = Gitoxide::open(tmp.path()).unwrap();
        let repo = gitoxide.repo.to_thread_local();
        let shell = Shell::open(tmp.path()).0;
        for revs in [["HEAD~3..HEAD~2"], ["HEAD~2..HEAD~1"], ["HEAD~1..HEAD"]] {
            let revs = revs.map(str::to_owned);
            for side in [DiffSide::Added, DiffSide::Removed] {
                let ours = super::pointers(&repo, &revs, None, false, side).unwrap();
                let git = shell.log_pointers(&revs, None, false, side).unwrap();
                assert!(git.failure.is_none());
                assert_eq!(
                    format!("{ours:?}"),
                    format!("{:?}", git.entries),
                    "{revs:?} {side:?}"
                );
            }
        }

        // Where only Git's diff can tell, Git reads it.
        // A file whose lines with `oid sha256:` stay, and one longer than
        // the context where they change.
        commit_file(&tmp, "a", format!("x\n{}", pointer(1, "")).as_bytes());
        commit_file(&tmp, "b", format!("{}{long}", pointer(3, "")).as_bytes());
        for revs in ["HEAD~2..HEAD~1", "HEAD~1..HEAD"] {
            let revs = [revs.to_owned()];
            assert!(super::pointers(&repo, &revs, None, false, DiffSide::Added).is_err());
        }
    }
}
