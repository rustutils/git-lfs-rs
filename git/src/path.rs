//! Find the directories of a repository.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::Error;

/// Expand a leading `~` or `~/` in a path setting to `$HOME`, as Git does.
///
/// Unlike Git, `~user` isn't expanded, so such a path stays as it is.
pub fn expand_tilde(path: &str) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    if path == "~"
        && let Some(home) = home()
    {
        return home;
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = home()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// Remove `.` components from `p`, and `..` components with the component
/// before them.
///
/// This only looks at the path, not the file system, like Go's
/// `filepath.Clean`.
pub fn clean(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out: Vec<Component> = Vec::new();
    for c in p.components() {
        match (c, out.last()) {
            (Component::CurDir, _) => {}
            (Component::ParentDir, Some(Component::Normal(_))) => {
                out.pop();
            }
            // The root has no parent.
            (Component::ParentDir, Some(Component::RootDir)) => {}
            // `..` stays at the start of a relative path.
            _ => out.push(c),
        }
    }
    out.iter().collect()
}

/// The ID of the empty tree in the repository's hash algorithm.
///
/// It stands in for `HEAD` before the first commit. Git knows it without
/// it being in the object database.
pub fn empty_tree(repo: &crate::Repo) -> Result<String, Error> {
    repo.backend()
        .empty_tree()
        .map_err(|source| Error::EmptyTree { source })
}

/// The LFS object directories of the repository's alternate object stores.
///
/// A repository made with `git clone --shared` or `--reference` can read
/// LFS objects from its source this way instead of downloading them.
///
/// Alternates come from `GIT_ALTERNATE_OBJECT_DIRECTORIES`, then from
/// `objects/info/alternates` in the common Git directory. Each names a Git
/// objects directory, such as `/src/.git/objects`, and its LFS objects are
/// in `lfs/objects` next to it. Only directories that exist are returned,
/// without duplicates.
///
/// Like upstream, relative paths in the alternates file are not resolved
/// against the objects directory.
pub fn lfs_alternate_dirs(repo: &crate::Repo) -> Result<Vec<PathBuf>, Error> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |objs_dir: &Path| {
        if let Some(parent) = objs_dir.parent() {
            let candidate = parent.join("lfs").join("objects");
            if candidate.is_dir() && !dirs.iter().any(|d| d == &candidate) {
                dirs.push(candidate);
            }
        }
    };

    if let Some(env) = std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
        for raw in std::env::split_paths(&env) {
            if !raw.as_os_str().is_empty() {
                push(&raw);
            }
        }
    }

    let alternates_file = repo
        .common_dir()?
        .join("objects")
        .join("info")
        .join("alternates");
    if let Ok(contents) = std::fs::read_to_string(&alternates_file) {
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some(raw) = unquote_alternate(trimmed) {
                push(&crate::path_from_bytes(&raw));
            }
        }
    }

    Ok(dirs)
}

/// Unquote a line of `objects/info/alternates`, as upstream does with Go's
/// `strconv.Unquote`.
///
/// A line that starts with a quote is unquoted up to its last quote, with
/// Go's escapes: `\a`, `\b`, `\f`, `\n`, `\r`, `\t`, `\v`, `\\`, `\"`,
/// three octal digits or `\x` and two hex digits for a byte, and `\u` or
/// `\U` for a character. Git writes octal escapes for bytes that aren't
/// ASCII. `None` if it can't be unquoted, and upstream skips the line. A
/// line without a leading quote is returned as it is.
fn unquote_alternate(line: &str) -> Option<Cow<'_, [u8]>> {
    if !line.starts_with('"') {
        return Some(Cow::Borrowed(line.as_bytes()));
    }
    let end = line.rfind('"').filter(|&end| end > 0)?;
    let mut inner = line[1..end].bytes();
    let mut out = Vec::with_capacity(end);
    let digits = |inner: &mut std::str::Bytes<'_>, n: usize, radix: u32| -> Option<u32> {
        (0..n).try_fold(0u32, |acc, _| {
            let d = char::from(inner.next()?).to_digit(radix)?;
            Some(acc * radix + d)
        })
    };
    while let Some(b) = inner.next() {
        match b {
            b'"' | b'\n' => return None,
            b'\\' => {}
            _ => {
                out.push(b);
                continue;
            }
        }
        match inner.next()? {
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            b'\\' => out.push(b'\\'),
            b'"' => out.push(b'"'),
            b'x' => out.push(u8::try_from(digits(&mut inner, 2, 16)?).ok()?),
            d @ b'0'..=b'7' => {
                let rest = digits(&mut inner, 2, 8)?;
                let value = u32::from(d - b'0') * 64 + rest;
                out.push(u8::try_from(value).ok()?);
            }
            u @ (b'u' | b'U') => {
                let n = if u == b'u' { 4 } else { 8 };
                let c = char::from_u32(digits(&mut inner, n, 16)?)?;
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
            _ => return None,
        }
    }
    Some(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::commit_helper::init_repo;
    use std::process::Command;
    use tempfile::TempDir;

    #[test]
    fn clean_resolves_dots_like_go() {
        for (path, want) in [
            ("/a/./b/../c", "/a/c"),
            ("/a/b/../../..", "/"),
            ("/../a", "/a"),
            ("../a/./b", "../a/b"),
            ("a/../../b", "../b"),
            (".git/.", ".git"),
            ("./a", "a"),
        ] {
            assert_eq!(clean(Path::new(path)), Path::new(want), "{path}");
        }
    }

    #[test]
    fn lfs_alternate_dirs_empty_without_alternates_file() {
        let tmp = init_repo();
        let dirs = lfs_alternate_dirs(&crate::Repo::open(tmp.path()).unwrap()).unwrap();
        assert!(dirs.is_empty());
    }

    #[test]
    fn lfs_alternate_dirs_resolves_via_alternates_file() {
        let source = init_repo();
        let lfs_objs = source.path().join(".git/lfs/objects");
        std::fs::create_dir_all(&lfs_objs).unwrap();

        let target = init_repo();
        let alt_path = target.path().join(".git/objects/info/alternates");
        std::fs::create_dir_all(alt_path.parent().unwrap()).unwrap();
        std::fs::write(
            &alt_path,
            format!("{}\n", source.path().join(".git/objects").display()),
        )
        .unwrap();

        let dirs = lfs_alternate_dirs(&crate::Repo::open(target.path()).unwrap()).unwrap();
        assert_eq!(dirs, vec![lfs_objs]);
    }

    #[test]
    fn lfs_alternate_dirs_skips_blank_and_comment_lines() {
        let source = init_repo();
        std::fs::create_dir_all(source.path().join(".git/lfs/objects")).unwrap();

        let target = init_repo();
        let alt_path = target.path().join(".git/objects/info/alternates");
        std::fs::create_dir_all(alt_path.parent().unwrap()).unwrap();
        std::fs::write(
            &alt_path,
            format!(
                "# preamble comment\n\n{}\n",
                source.path().join(".git/objects").display()
            ),
        )
        .unwrap();

        let dirs = lfs_alternate_dirs(&crate::Repo::open(target.path()).unwrap()).unwrap();
        assert_eq!(dirs.len(), 1);
    }

    #[test]
    fn lfs_alternate_dirs_handles_quoted_path() {
        let source = init_repo();
        let lfs_objs = source.path().join(".git/lfs/objects");
        std::fs::create_dir_all(&lfs_objs).unwrap();

        let target = init_repo();
        let alt_path = target.path().join(".git/objects/info/alternates");
        std::fs::create_dir_all(alt_path.parent().unwrap()).unwrap();
        std::fs::write(
            &alt_path,
            format!("\"{}\"\n", source.path().join(".git/objects").display()),
        )
        .unwrap();

        let dirs = lfs_alternate_dirs(&crate::Repo::open(target.path()).unwrap()).unwrap();
        assert_eq!(dirs, vec![lfs_objs]);
    }

    #[test]
    fn unquote_alternate_handles_escapes() {
        let unquote = |line| unquote_alternate(line).map(Cow::into_owned);
        assert_eq!(unquote("/plain/path").unwrap(), b"/plain/path");
        assert_eq!(unquote(r#""/quoted/path""#).unwrap(), b"/quoted/path");
        assert_eq!(unquote(r#""a\\b""#).unwrap(), b"a\\b");
        assert_eq!(unquote(r#""a\"b""#).unwrap(), b"a\"b");
        assert_eq!(unquote(r#""l1\nl2\tx\r""#).unwrap(), b"l1\nl2\tx\r");
        assert_eq!(unquote(r#""\a\b\f\v""#).unwrap(), b"\x07\x08\x0c\x0b");
        assert_eq!(unquote(r#""caf\303\251""#).unwrap(), "café".as_bytes());
        assert_eq!(unquote(r#""\xffb""#).unwrap(), b"\xffb");
        assert_eq!(unquote(r#""é\U0001F600""#).unwrap(), "é😀".as_bytes());
        // Anything after the last quote is ignored, as in upstream.
        assert_eq!(unquote(r#""a" b"#).unwrap(), b"a");
    }

    #[test]
    fn unquote_alternate_refuses_what_go_refuses() {
        for line in [
            r#""a\q""#,
            r#""a\'""#,
            r#""\400""#,
            r#""\12""#,
            r#""\xg0""#,
            r#""\ud800""#,
            r#""a"b""#,
            r#"""#,
            r#""a\""#,
        ] {
            assert_eq!(unquote_alternate(line), None, "{line}");
        }
    }

    #[test]
    fn lfs_alternate_dirs_skips_alternates_without_lfs_storage() {
        // A .git that has objects/ but no lfs/objects/, as in repos that
        // don't use LFS, should be silently skipped.
        let source = init_repo();
        // Note: deliberately *not* creating .git/lfs/objects.
        let target = init_repo();
        let alt_path = target.path().join(".git/objects/info/alternates");
        std::fs::create_dir_all(alt_path.parent().unwrap()).unwrap();
        std::fs::write(
            &alt_path,
            format!("{}\n", source.path().join(".git/objects").display()),
        )
        .unwrap();

        let dirs = lfs_alternate_dirs(&crate::Repo::open(target.path()).unwrap()).unwrap();
        assert!(dirs.is_empty());
    }

    #[test]
    fn lfs_dir_resolves_to_main_repo_from_linked_worktree() {
        let main = init_repo();
        let run = |args: &[&str]| {
            let st = Command::new("git")
                .arg("-C")
                .arg(main.path())
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["config", "user.email", "t@e"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        run(&["commit", "--allow-empty", "-q", "-m", "init"]);
        run(&["branch", "feature"]);

        let wt_holder = TempDir::new().unwrap();
        let wt_dir = wt_holder.path().join("wt");
        let status = Command::new("git")
            .arg("-C")
            .arg(main.path())
            .args(["worktree", "add"])
            .arg(&wt_dir)
            .arg("feature")
            .status()
            .unwrap();
        assert!(status.success(), "git worktree add failed");

        let main_lfs = crate::Repo::open(main.path()).unwrap().lfs_dir().unwrap();
        let wt_lfs = crate::Repo::open(&wt_dir).unwrap().lfs_dir().unwrap();
        std::fs::create_dir_all(&main_lfs).unwrap();
        let canon = |p: PathBuf| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::new());
        assert_eq!(canon(main_lfs), canon(wt_lfs));
    }

    #[test]
    fn empty_tree_is_the_hash_of_nothing() {
        let tmp = init_repo();
        assert_eq!(
            empty_tree(&crate::Repo::open(tmp.path()).unwrap()).unwrap(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
    }

    /// Alternates come from the environment, then the file, and one named
    /// twice is listed once.
    #[test]
    fn lfs_alternate_dirs_come_from_the_environment_and_the_file() {
        if !crate::tests::in_child(
            module_path!(),
            "lfs_alternate_dirs_come_from_the_environment_and_the_file",
            |c| {
                let from_env = init_repo();
                let from_file = init_repo();
                for source in [&from_env, &from_file] {
                    std::fs::create_dir_all(source.path().join(".git/lfs/objects")).unwrap();
                }
                let target = init_repo();
                let objects = from_file.path().join(".git/objects");
                std::fs::write(
                    target.path().join(".git/objects/info/alternates"),
                    format!("{0}\n{0}\n", objects.display()),
                )
                .unwrap();
                let env_objects = from_env.path().join(".git/objects");
                let env = std::env::join_paths([Path::new(""), &env_objects]).unwrap();
                c.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", env)
                    .env("FROM_ENV", from_env.path())
                    .env("FROM_FILE", from_file.path())
                    .env("TARGET", target.path());
                (from_env, from_file, target)
            },
        ) {
            return;
        }
        let var = |name| PathBuf::from(std::env::var_os(name).unwrap());
        let dirs = lfs_alternate_dirs(&crate::Repo::open(&var("TARGET")).unwrap()).unwrap();
        assert_eq!(
            dirs,
            [
                var("FROM_ENV").join(".git/lfs/objects"),
                var("FROM_FILE").join(".git/lfs/objects")
            ]
        );
    }
}
