//! The backend that runs `git`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use super::{Backend, DiffSide, HeaderReader, LogPointers, ObjectReader};
use crate::config::{ConfigList, ConfigScope, parse_list_entries};
use crate::diff_index::DiffEntry;
use crate::error::{checked_output, output};
use crate::object::TreeEntry;
use crate::refs::{Ref, WorktreeEntry};
use crate::repo::Layout;
use crate::rev_list::{Limits, RevListEntry};
use crate::scanner::TreeBlob;
use crate::{BackendError, CommandError, Error, GitCommand};

mod cat_file;
mod diff_index;
mod fast;
mod index;
pub(super) mod log;
mod remote;

/// Runs `git -C <dir>` for each operation.
#[derive(Debug, Clone)]
pub(crate) struct Shell {
    cwd: PathBuf,
    /// Where operations on the whole index run, and what their paths are
    /// relative to: the root of the working tree, or the Git directory
    /// where there's none. `git ls-files` run from a subdirectory lists
    /// only that subdirectory.
    top: PathBuf,
}

impl Shell {
    /// A backend that runs `git` in `cwd`, with `top` as the root of the
    /// working tree, or the Git directory where there's none.
    #[cfg_attr(not(feature = "gitoxide"), allow(dead_code))]
    pub(crate) fn new(cwd: &Path, top: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            top: top.to_path_buf(),
        }
    }

    /// A backend that runs `git` in `cwd`, and the layout of the
    /// repository there.
    pub(crate) fn open(cwd: &Path) -> (Self, Result<Layout, Error>) {
        let mut shell = Self {
            cwd: cwd.to_path_buf(),
            top: cwd.to_path_buf(),
        };
        let layout = shell.layout();
        if let Ok(layout) = &layout {
            shell.top = layout.work_tree.as_ref().unwrap_or(&layout.git_dir).clone();
        }
        (shell, layout)
    }

    /// `git -C <cwd>`, ready for arguments.
    fn git(&self) -> Command {
        let mut command = Command::new("git");
        command.arg("-C").arg(&self.cwd);
        command
    }

    /// `git -C <top>`, ready for arguments.
    fn git_at_top(&self) -> Command {
        let mut command = Command::new("git");
        command.arg("-C").arg(&self.top);
        command
    }
}

/// The arguments for `limits`, for `git rev-list` and `git log`.
fn limit_args(limits: &Limits) -> Vec<String> {
    let mut args = Vec::new();
    if limits.all {
        args.push("--all".to_owned());
    }
    if limits.no_walk {
        args.push("--no-walk".to_owned());
    }
    if let Some(remote) = &limits.not_remote {
        args.push("--not".to_owned());
        args.push(format!("--remotes={remote}"));
    }
    args
}

/// The paths in NUL-separated output, with their bytes kept on Unix.
fn split_paths(output: &[u8]) -> Vec<PathBuf> {
    output
        .split(|&b| b == 0)
        .filter(|path| !path.is_empty())
        .map(crate::path_from_bytes)
        .collect()
}

impl Backend for Shell {
    fn layout(&self) -> Result<Layout, Error> {
        // `--show-toplevel` is last because it fails where there's no
        // working tree, after the others have been printed.
        let mut command = self.git();
        command.args([
            "rev-parse",
            "--absolute-git-dir",
            "--git-common-dir",
            "--is-bare-repository",
            "--show-toplevel",
        ]);
        let out = output(&mut command).map_err(|source| Error::FindRepository {
            source: source.into(),
        })?;
        let stderr = || String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let mut lines = out
            .stdout
            .split(|&b| b == b'\n')
            .filter(|line| !line.is_empty());
        let (Some(git_dir), Some(common), Some(bare)) = (lines.next(), lines.next(), lines.next())
        else {
            return Err(Error::NotARepository(stderr()));
        };
        // The common directory can be relative to `cwd`, such as `.git`,
        // `.`, or `../.git`.
        let common = crate::path_from_bytes(common);
        let common = if common.is_absolute() {
            common
        } else {
            self.cwd.join(common)
        };
        let work_tree = match lines.next() {
            Some(root) if out.status.success() => Ok(crate::path_from_bytes(root)),
            _ => Err(Error::NoWorkTree(stderr())),
        };
        Ok(Layout {
            git_dir: crate::path_from_bytes(git_dir),
            common_dir: crate::path::clean(&common),
            bare: bare == b"true",
            work_tree,
        })
    }

    fn inside_work_tree(&self) -> Option<bool> {
        rev_parse_bool(&self.cwd, "--is-inside-work-tree")
    }

    fn inside_git_dir(&self) -> Option<bool> {
        rev_parse_bool(&self.cwd, "--is-inside-git-dir")
    }

    fn prefix(&self) -> Option<String> {
        let mut command = self.git();
        command.args(["rev-parse", "--show-prefix"]);
        let out = checked_output(&mut command).ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn empty_tree(&self) -> Result<String, BackendError> {
        let mut command = self.git();
        command
            .args(["hash-object", "-t", "tree", "--stdin"])
            .stdin(Stdio::null());
        let out = checked_output(&mut command)?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn config(&self) -> Result<ConfigList, BackendError> {
        let mut command = self.git();
        command.args(["config", "--includes", "--list", "--null"]);
        let out = checked_output(&mut command)?;
        Ok(parse_list_entries(&out.stdout))
    }

    fn config_file(&self, path: &Path) -> Result<ConfigList, BackendError> {
        let dir = path.parent().unwrap_or(Path::new("."));
        let mut file = std::ffi::OsString::from("--file=");
        file.push(path.file_name().unwrap_or(path.as_os_str()));
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args(["config", "--includes"])
            .arg(file)
            .args(["--list", "--null"]);
        let out = checked_output(&mut command)?;
        Ok(parse_list_entries(&out.stdout))
    }

    fn config_blob(&self, revision: &str) -> Result<Option<ConfigList>, BackendError> {
        let blob = format!("--blob={revision}");
        let mut command = self.git();
        command.args(["config", "--includes", &blob, "--list", "--null"]);
        let out = output(&mut command)?;
        match out.status.code() {
            Some(0) => Ok(Some(parse_list_entries(&out.stdout))),
            _ => Ok(None),
        }
    }

    fn current_branch(&self) -> Result<Option<String>, BackendError> {
        let mut command = self.git();
        command.args(["symbolic-ref", "--quiet", "--short", "HEAD"]);
        let out = output(&mut command)?;
        match out.status.code() {
            Some(0) => {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                Ok((!s.is_empty()).then_some(s))
            }
            // 1 is a detached `HEAD`.
            Some(1) => Ok(None),
            _ => Err(CommandError::from_output(&command, &out).into()),
        }
    }

    fn remotes(&self) -> Result<Vec<String>, BackendError> {
        Ok(run_git(&self.cwd, &["remote"])?
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn config_get(&self, scope: &ConfigScope, key: &str) -> Result<Option<String>, BackendError> {
        config_get_in(&self.cwd, &scope.arg(), key).map_err(Into::into)
    }

    fn config_set(&self, scope: &ConfigScope, key: &str, value: &str) -> Result<(), BackendError> {
        let mut command = self.git();
        command
            .arg("config")
            .arg(scope.arg())
            .args(["--replace-all", key, value]);
        checked_output(&mut command)?;
        Ok(())
    }

    fn config_unset(&self, scope: &ConfigScope, key: &str) -> Result<(), BackendError> {
        let mut command = self.git();
        command
            .arg("config")
            .arg(scope.arg())
            .args(["--unset-all", key]);
        let out = output(&mut command)?;
        match out.status.code() {
            // 5 is a key that isn't set.
            Some(0 | 5) => Ok(()),
            _ => Err(CommandError::from_output(&command, &out).into()),
        }
    }

    fn config_matching(&self, pattern: &str) -> Result<Vec<(String, String)>, BackendError> {
        // Git exits 1 when nothing matches.
        let out = config_command(&self.cwd, &["-z", "--get-regexp", pattern])?;
        Ok(out
            .stdout
            .split(|&b| b == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let entry = String::from_utf8_lossy(entry);
                let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
                (key.to_owned(), value.to_owned())
            })
            .collect())
    }

    fn resolve(&self, rev: &OsStr) -> Result<Option<String>, BackendError> {
        let mut command = self.git();
        command
            .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
            .arg(rev);
        let out = output(&mut command)?;
        match out.status.code() {
            Some(0) => {
                let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                Ok((!id.is_empty()).then_some(id))
            }
            Some(1) => Ok(None),
            _ => Err(CommandError::from_output(&command, &out).into()),
        }
    }

    fn ref_name(&self, rev: &str, short: bool) -> Result<Option<String>, BackendError> {
        let option = if short {
            "--abbrev-ref"
        } else {
            "--symbolic-full-name"
        };
        let mut command = self.git();
        command
            .args(["rev-parse", option, rev])
            .stderr(Stdio::null());
        let out = output(&mut command)?;
        Ok(out
            .status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned()))
    }

    fn full_ref_name(&self, name: &OsStr) -> Result<Vec<u8>, BackendError> {
        let mut command = self.git();
        command
            .args(["rev-parse", "--symbolic-full-name"])
            .arg(name)
            .arg("--");
        let out = output(&mut command)?;
        let line = out.stdout.split(|&b| b == b'\n').next().unwrap_or_default();
        // Git echoes the `--` when it prints no name.
        Ok(if line == b"--" {
            Vec::new()
        } else {
            line.to_vec()
        })
    }

    fn ref_exists(&self, name: &OsStr) -> Result<bool, BackendError> {
        let mut command = self.git();
        command.args(["show-ref", "--verify", "--quiet"]).arg(name);
        Ok(output(&mut command)?.status.success())
    }

    fn update_ref(&self, name: &OsStr, new: &str, old: &str) -> Result<(), BackendError> {
        let mut command = self.git();
        command.arg("update-ref").arg(name).args([new, old]);
        checked_output(&mut command)?;
        Ok(())
    }

    fn refs(&self, prefixes: &[&str]) -> Result<Vec<Ref>, BackendError> {
        let mut command = self.git();
        command
            .args([
                "for-each-ref",
                "--format=%(objectname) %(objecttype) %(refname)",
            ])
            .args(prefixes);
        let out = checked_output(&mut command)?;
        Ok(out
            .stdout
            .split(|&b| b == b'\n')
            .filter_map(|line| {
                let mut fields = line.splitn(3, |&b| b == b' ');
                let id = std::str::from_utf8(fields.next()?).ok()?;
                let kind = std::str::from_utf8(fields.next()?).ok()?;
                let name = fields.next().filter(|name| !name.is_empty())?;
                Some(Ref {
                    name: name.to_vec(),
                    id: id.to_owned(),
                    kind: kind.to_owned(),
                })
            })
            .collect())
    }

    fn refs_by_date(&self) -> Result<Vec<(String, String, Option<i64>)>, BackendError> {
        let mut command = self.git();
        command.args([
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname) %(objectname) %(committerdate:unix)",
            "refs",
        ]);
        let out = checked_output(&mut command)?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, ' ');
                let (name, id) = (parts.next()?, parts.next()?);
                let time = parts.next().and_then(|t| t.trim().parse().ok());
                Some((name.to_owned(), id.to_owned(), time))
            })
            .collect())
    }

    fn committer_time(&self, rev: &str) -> Result<Option<i64>, BackendError> {
        let mut command = self.git();
        command.args(["log", "-1", "--format=%ct", rev]);
        let out = output(&mut command)?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().parse().ok())
    }

    fn remote_branches_containing(&self, commit: &str) -> Result<Vec<String>, BackendError> {
        let mut command = self.git();
        command.args(["branch", "-r", "--contains", commit]);
        let out = checked_output(&mut command)?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn worktrees(&self) -> Result<Vec<WorktreeEntry>, BackendError> {
        // Git before 2.36 has no `-z`, so there it runs without, as
        // upstream does, and a path with a newline in it can't be read.
        let list = |nul: bool| {
            let mut command = self.git();
            command.args(["worktree", "list", "--porcelain"]);
            if nul {
                command.arg("-z");
            }
            output(&mut command).map(|out| (command, out))
        };
        let (command, out) = list(true)?;
        if out.status.success() {
            return Ok(parse_worktree_list(&out.stdout, 0));
        }
        // A usage error, as for an unknown option.
        if out.status.code() == Some(129) {
            let (command, out) = list(false)?;
            if out.status.success() {
                return Ok(parse_worktree_list(&out.stdout, b'\n'));
            }
            return Err(CommandError::from_output(&command, &out).into());
        }
        Err(CommandError::from_output(&command, &out).into())
    }

    fn header_reader(&self) -> Result<Box<dyn HeaderReader>, BackendError> {
        Ok(Box::new(cat_file::BatchCheck::spawn(&self.cwd)?))
    }

    fn object_reader(&self) -> Result<Box<dyn ObjectReader>, BackendError> {
        Ok(Box::new(cat_file::Batch::spawn(&self.cwd)?))
    }

    fn object_exists(&self, id: &str) -> Result<bool, BackendError> {
        let mut command = self.git();
        command.args(["cat-file", "-e", id]);
        Ok(output(&mut command)?.status.success())
    }

    fn read_object(
        &self,
        kind: &str,
        id: &str,
        consume: &mut dyn FnMut(&mut dyn Read) -> std::io::Result<()>,
    ) -> Result<(), BackendError> {
        let mut command = self.git();
        command
            .args(["cat-file", kind, id])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| CommandError::spawn(&command, e))?;
        let mut stdout = child.stdout.take().expect("piped");
        let consumed = consume(&mut stdout);
        drop(stdout);
        let out = child
            .wait_with_output()
            .map_err(|e| CommandError::io(&command, e))?;
        if !out.status.success() {
            return Err(CommandError::from_output(&command, &out).into());
        }
        consumed
            .map_err(|e| CommandError::io(&command, e))
            .map_err(Into::into)
    }

    fn write_object(&self, kind: &str, content: &[u8]) -> Result<String, BackendError> {
        let mut command = self.git();
        command
            .args(["hash-object", "-t", kind, "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| CommandError::spawn(&command, e))?;
        {
            let mut stdin = child.stdin.take().expect("piped");
            stdin
                .write_all(content)
                .map_err(|e| CommandError::io(&command, e))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| CommandError::io(&command, e))?;
        if !out.status.success() {
            return Err(CommandError::from_output(&command, &out).into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn uses_sha256(&self) -> Result<bool, BackendError> {
        let mut command = self.git();
        command
            .args(["rev-parse", "--show-object-format"])
            .stderr(Stdio::null());
        let out = output(&mut command)?;
        Ok(out.status.success() && out.stdout.trim_ascii() == b"sha256")
    }

    fn tree_entry(&self, treeish: &OsStr, path: &str) -> Result<Option<TreeEntry>, BackendError> {
        let mut command = self.git();
        command.arg("ls-tree").arg(treeish).args(["--", path]);
        let out = checked_output(&mut command)?;
        let line = String::from_utf8_lossy(&out.stdout);
        // `<mode> SP <type> SP <id> TAB <path>`.
        let Some((header, _)) = line.split_once('\t') else {
            return Ok(None);
        };
        let mut fields = header.split(' ');
        let (Some(mode), Some(kind), Some(id)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(
                CommandError::unexpected(&command, format!("malformed entry {line:?}")).into(),
            );
        };
        Ok(Some(TreeEntry {
            mode: mode.to_owned(),
            kind: kind.to_owned(),
            id: id.to_owned(),
        }))
    }

    fn tree_blobs(&self, treeish: &str) -> Result<Vec<TreeBlob>, BackendError> {
        let mut command = self.git();
        command.args(["ls-tree", "--full-tree", "-r", "-l", "-z", treeish]);
        let out = checked_output(&mut command)?;
        let mut blobs = Vec::new();
        for record in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            // `<mode> SP <type> SP <oid> SP <size>\t<path>`, with the size
            // padded, and the path needn't be UTF-8.
            let fields = record.iter().position(|b| *b == b'\t').and_then(|tab| {
                let mut header = std::str::from_utf8(&record[..tab]).ok()?.split_whitespace();
                let (mode, kind, oid) = (header.next()?, header.next()?, header.next()?);
                Some((mode, kind, oid, header.next()?, &record[tab + 1..]))
            });
            let Some((mode, kind, oid, size, path)) = fields else {
                let record = String::from_utf8_lossy(record);
                return Err(CommandError::unexpected(
                    &command,
                    format!("malformed record {record:?}"),
                )
                .into());
            };
            // The size of a blob that's missing is `BAD`.
            if kind == "blob"
                && let Ok(size) = size.parse()
            {
                blobs.push(TreeBlob {
                    path: crate::path_from_bytes(path),
                    blob_oid: oid.to_owned(),
                    size,
                    mode: mode.to_owned(),
                });
            }
        }
        Ok(blobs)
    }

    fn index_entries_with_attr(
        &self,
        attr: &str,
        value: &str,
    ) -> Result<Vec<(String, String, PathBuf)>, BackendError> {
        let mut command = self.git_at_top();
        command
            .args(["ls-files", "--stage", "-z", "--"])
            .arg(format!(":(attr:{attr}={value})"));
        let out = checked_output(&mut command)?;
        let mut entries = Vec::new();
        for record in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            // `<mode> SP <oid> SP <stage>\t<path>`
            let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let Ok(meta) = std::str::from_utf8(&record[..tab]) else {
                continue;
            };
            let parts: Vec<&str> = meta.split_whitespace().collect();
            if parts.len() < 3 {
                continue;
            }
            entries.push((
                parts[0].to_owned(),
                parts[1].to_owned(),
                crate::path_from_bytes(&record[tab + 1..]),
            ));
        }
        Ok(entries)
    }

    fn diff_index(
        &self,
        treeish: &str,
        cached: bool,
        renames: bool,
        lfs_filter: bool,
    ) -> Result<Vec<DiffEntry>, BackendError> {
        let mut command = self.git_at_top();
        if !lfs_filter {
            // As upstream runs it. Otherwise Git may clean a file whose
            // timestamps look racy, which stores its object again.
            command.args([
                "-c",
                "filter.lfs.clean=",
                "-c",
                "filter.lfs.smudge=",
                "-c",
                "filter.lfs.process=",
                "-c",
                "filter.lfs.required=false",
            ]);
        }
        command.arg("diff-index");
        if renames {
            command.arg("-M");
        }
        command.arg("-z");
        if cached {
            command.arg("--cached");
        }
        command.arg(treeish);
        let out = checked_output(&mut command)?;
        diff_index::parse(&out.stdout)
            .map_err(|what| CommandError::unexpected(&command, what))
            .map_err(Into::into)
    }

    fn refresh_index(&self, paths: Option<&[PathBuf]>) -> Result<(), BackendError> {
        let Some(paths) = paths else {
            let mut command = self.git();
            command.args(["update-index", "-q", "--refresh"]);
            checked_output(&mut command)?;
            return Ok(());
        };
        if paths.is_empty() {
            return Ok(());
        }
        let mut command = self.git_at_top();
        command
            // With `-q`, a path that is still modified isn't an error.
            .args(["update-index", "-q", "--refresh", "-z", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| CommandError::spawn(&command, e))?;
        if let Some(mut stdin) = child.stdin.take() {
            for path in paths {
                stdin
                    .write_all(path.as_os_str().as_encoded_bytes())
                    .and_then(|()| stdin.write_all(b"\0"))
                    .map_err(|e| CommandError::io(&command, e))?;
            }
        }
        let out = child
            .wait_with_output()
            .map_err(|e| CommandError::io(&command, e))?;
        if !out.status.success() {
            return Err(CommandError::from_output(&command, &out).into());
        }
        Ok(())
    }

    fn ls_files(&self, pathspec: Option<&OsStr>) -> Result<Vec<PathBuf>, BackendError> {
        let mut command = self.git();
        command.args(["ls-files", "-z"]);
        if let Some(pathspec) = pathspec {
            command.arg("--").arg(pathspec);
        }
        let out = checked_output(&mut command)?;
        Ok(split_paths(&out.stdout))
    }

    fn ls_files_excluded(&self, pattern: &OsStr) -> Result<Vec<PathBuf>, BackendError> {
        let mut command = self.git();
        command
            .args(["ls-files", "--ignored", "--cached", "-z", "-x"])
            .arg(pattern);
        let out = checked_output(&mut command)?;
        Ok(split_paths(&out.stdout))
    }

    fn changed_files(&self, from: &str, to: Option<&str>) -> Result<Vec<PathBuf>, BackendError> {
        let mut command = self.git();
        command.args([
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            "-z",
            "--root",
            from,
        ]);
        command.args(to);
        command.arg("--");
        let out = checked_output(&mut command)?;
        Ok(split_paths(&out.stdout))
    }

    fn has_changes(&self, paths: &[&Path]) -> Result<bool, BackendError> {
        // Few enough paths per run to stay under Windows' limit of 32767
        // characters for a command line.
        const CHUNK_BYTES: usize = 16 * 1024;
        let mut rest = paths;
        while !rest.is_empty() {
            let mut bytes = 0;
            let n = rest
                .iter()
                .take_while(|path| {
                    bytes += path.as_os_str().len() + 1;
                    bytes <= CHUNK_BYTES
                })
                .count()
                .max(1);
            let (chunk, after) = rest.split_at(n);
            let mut command = self.git_at_top();
            command.args(["status", "--porcelain", "--"]).args(chunk);
            if !checked_output(&mut command)?.stdout.is_empty() {
                return Ok(true);
            }
            rest = after;
        }
        Ok(false)
    }

    fn has_tracked_changes(&self) -> Result<bool, BackendError> {
        let mut command = self.git();
        command.args(["status", "--porcelain", "--untracked-files=no"]);
        let out = checked_output(&mut command)?;
        Ok(!out.stdout.trim_ascii().is_empty())
    }

    fn rev_list_objects(
        &self,
        include: &[&str],
        exclude: &[&str],
        limits: &Limits,
    ) -> Result<Vec<RevListEntry>, BackendError> {
        let mut command = self.git();
        command.args(["rev-list", "--objects", "--do-walk"]);
        // On the command line, unlike the refs, so they show up in the
        // `GIT_TRACE` output. t-pre-push.sh looks for
        // `--not --remotes=origin` there.
        command.args(limit_args(limits));
        command.args(["--stdin", "--"]);
        // Inherit stderr so `GIT_TRACE` output reaches the user. The cost
        // is that git's error message doesn't make it into our error.
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| CommandError::spawn(&command, e))?;
        let io = |e| CommandError::io(&command, e);

        {
            // Refs on stdin, so a long list can't overflow the command
            // line.
            let mut stdin = child.stdin.take().expect("piped");
            for r in include {
                writeln!(stdin, "{r}").map_err(io)?;
            }
            for r in exclude {
                writeln!(stdin, "^{r}").map_err(io)?;
            }
            // Close stdin so rev-list starts walking.
        }

        let stdout = child.stdout.take().expect("piped");
        let mut entries = Vec::new();
        for line in BufReader::new(stdout).split(b'\n') {
            let line = line.map_err(io)?;
            if line.is_empty() {
                continue;
            }
            entries.push(parse_rev_list_line(&line));
        }

        let status = child.wait().map_err(io)?;
        if !status.success() {
            // Its stderr went to the user's terminal.
            return Err(CommandError::exited(&command, status.code(), "").into());
        }
        Ok(entries)
    }

    fn commits(
        &self,
        include: &[OsString],
        exclude: &[OsString],
    ) -> Result<Vec<String>, BackendError> {
        let mut command = self.git();
        command.arg("rev-list");
        command.args(include);
        command.args(exclude.iter().map(|r| {
            let mut not = OsString::from("^");
            not.push(r);
            not
        }));
        command.arg("--");
        let out = checked_output(&mut command)?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn changed_paths(
        &self,
        include: &[&str],
        exclude: &[&str],
        limits: &Limits,
    ) -> Result<Vec<String>, BackendError> {
        let mut command = self.git();
        command
            .args(["log", "-z", "--pretty=format:", "--name-only"])
            .args(include);
        // `^` rather than `--not`, which would also flip the
        // `--not --remotes=<name>` of the limits back.
        command.args(exclude.iter().map(|r| format!("^{r}")));
        // `--` so a file named like a ref isn't taken as a path.
        command.args(limit_args(limits)).arg("--");
        let out = checked_output(&mut command)?;
        let paths: BTreeSet<String> = out
            .stdout
            .split(|&b| b == 0)
            .map(|raw| String::from_utf8_lossy(raw).trim().to_owned())
            .filter(|path| !path.is_empty())
            .collect();
        Ok(paths.into_iter().collect())
    }

    fn reflog(&self, name: &str) -> Result<Vec<String>, BackendError> {
        Ok(
            run_git(&self.cwd, &["log", "-g", "--format=%H", name, "--"])?
                .lines()
                .map(|l| l.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        )
    }

    fn log_pointers(
        &self,
        revs: &[String],
        since: Option<i64>,
        first_parent: bool,
        side: DiffSide,
    ) -> Result<LogPointers, BackendError> {
        let mut command = self.git();
        command.arg("log");
        if first_parent {
            command.args(["-m", "--first-parent"]);
        }
        command.args(log::LOG_ARGS);
        if let Some(since) = since {
            command.arg(format!("--since=@{since}"));
        }
        command.args(revs);
        let scanned = log::scan_log(&mut command, side)?;
        let failure = (!scanned.status.success())
            .then(|| CommandError::exited(&command, scanned.status.code(), &scanned.stderr));
        Ok(LogPointers {
            entries: scanned.entries,
            failure,
        })
    }

    fn git_version(&self) -> Option<String> {
        version()
    }

    fn git_dir_at(&self, path: &Path) -> Result<PathBuf, BackendError> {
        Ok(git_dir_at(path)?)
    }

    fn system_attributes_var(&self) -> Option<String> {
        system_attributes_var(&self.cwd)
    }

    fn remote_exists(&self, name: &str) -> bool {
        remote::exists(&self.cwd, name)
    }

    fn remote_tags(&self, remote: &str) -> Result<String, BackendError> {
        remote::ls_tags(&self.cwd, remote)
    }

    fn fetch(&self, remotes: &[String]) -> Result<(), BackendError> {
        remote::fetch(&self.cwd, remotes)
    }

    fn clone_repository(
        &self,
        config: &[&str],
        args: &[String],
    ) -> Result<ExitStatus, BackendError> {
        remote::clone(&self.cwd, config, args)
    }

    fn submodule_foreach(&self, command: &str) -> Result<ExitStatus, BackendError> {
        remote::submodule_foreach(&self.cwd, command)
    }

    fn fast_export(
        &self,
        include: &[OsString],
        exclude: &[OsString],
    ) -> Result<(Child, GitCommand), BackendError> {
        fast::export(&self.cwd, include, exclude)
    }

    fn fast_import(&self, marks: Option<&Path>) -> Result<(Child, GitCommand), BackendError> {
        fast::import(&self.cwd, marks)
    }

    fn checkout_head(&self) -> Result<(), BackendError> {
        index::checkout_head(&self.cwd)
    }

    fn add(&self, paths: &[OsString]) -> Result<(), BackendError> {
        index::add(&self.cwd, paths)
    }

    fn has_staged_changes(&self, paths: &[OsString]) -> Result<bool, BackendError> {
        index::has_staged_changes(&self.cwd, paths)
    }

    fn commit_only(&self, message: &OsStr, paths: &[OsString]) -> Result<(), BackendError> {
        index::commit_only(&self.cwd, message, paths)
    }
}

/// Parse a line of `git rev-list --objects`: an ID, and for a tree or a
/// blob, a space and its path.
fn parse_rev_list_line(line: &[u8]) -> RevListEntry {
    let (oid, name) = match line.iter().position(|b| *b == b' ') {
        Some(space) => (&line[..space], Some(&line[space + 1..])),
        None => (line, None),
    };
    RevListEntry {
        oid: String::from_utf8_lossy(oid).into_owned(),
        name: name.map(crate::path_from_bytes),
    }
}

/// Parse `git worktree list --porcelain`, whose lines end in `end`: NUL
/// with `-z`, newline without. An empty line ends an entry.
fn parse_worktree_list(bytes: &[u8], end: u8) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for record in bytes.split(|&b| b == end) {
        let Ok(line) = std::str::from_utf8(record) else {
            continue;
        };
        if line.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeEntry {
                dir: std::path::PathBuf::from(rest),
                head: None,
                prunable: false,
            });
        } else if let Some(rest) = line.strip_prefix("HEAD ")
            && let Some(c) = current.as_mut()
        {
            c.head = Some(rest.to_owned());
        } else if line.starts_with("prunable")
            && let Some(c) = current.as_mut()
        {
            c.prunable = true;
        } else if line == "bare" {
            // A bare repository has no index or HEAD tree to look at.
            current = None;
        }
    }
    if let Some(entry) = current.take() {
        entries.push(entry);
    }
    entries
}

/// Run `git -C <cwd> <args>` and return its trimmed stdout on success.
fn run_git(cwd: &Path, args: &[&str]) -> Result<String, CommandError> {
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd).args(args);
    let out = checked_output(&mut command)?;
    String::from_utf8(out.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|_| CommandError::unexpected(&command, "output that isn't UTF-8"))
}

fn rev_parse_bool(cwd: &Path, flag: &str) -> Option<bool> {
    match run_git(cwd, &["rev-parse", flag]).ok()?.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// What `git version` prints, or `None` if Git can't be run.
fn version() -> Option<String> {
    let out = Command::new("git").arg("version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The absolute Git directory of the repository that `path` is in, with
/// `GIT_*` variables cleared.
fn git_dir_at(path: &Path) -> Result<PathBuf, CommandError> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--absolute-git-dir"]);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let out = checked_output(&mut command)?;
    Ok(PathBuf::from(
        String::from_utf8_lossy(&out.stdout).trim_end_matches('\n'),
    ))
}

/// What `git var GIT_ATTR_SYSTEM` prints, the path of the system
/// attributes file. `None` where Git is older than 2.42 and has no such
/// variable.
fn system_attributes_var(cwd: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["var", "GIT_ATTR_SYSTEM"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The value of `key` in the config file that `file` names, an option
/// of `git config` such as `--global` or `--file=<path>`, read from
/// `cwd`.
///
/// `None` if the key isn't set or the file can't be read.
fn config_get_in(cwd: &Path, file: &OsStr, key: &str) -> Result<Option<String>, CommandError> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(["config", "--includes"])
        .arg(file)
        .args(["--get", key]);
    let out = output(&mut command)?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
        // 1 is an unset or invalid key, 2 a key without a section, and
        // 128 or 129 an unreadable file. Git exits 128 for `--local`
        // outside a repository, and 129 when `GIT_CONFIG` is set
        // alongside a scope flag.
        Some(1 | 2 | 128 | 129) => Ok(None),
        _ => Err(CommandError::from_output(&command, &out)),
    }
}

/// Run `git config <args>` in `cwd`, whatever its exit code.
fn config_command<S: AsRef<OsStr>>(
    cwd: &Path,
    args: &[S],
) -> Result<std::process::Output, CommandError> {
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd).arg("config").args(args);
    output(&mut command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_line_commit_only() {
        let e = parse_rev_list_line(b"1234567");
        assert_eq!(e.oid, "1234567");
        assert!(e.name.is_none());
    }
    #[test]
    fn parse_line_blob_with_path() {
        let e = parse_rev_list_line(b"1234567 path/to/file.bin");
        assert_eq!(e.oid, "1234567");
        assert_eq!(e.name.as_deref(), Some(Path::new("path/to/file.bin")));
    }

    #[test]
    fn worktree_list_parses_with_and_without_nul() {
        let lines = [
            "worktree /repo",
            "HEAD 1111111111111111111111111111111111111111",
            "branch refs/heads/main",
            "",
            "worktree /linked",
            "HEAD 2222222222222222222222222222222222222222",
            "detached",
            "prunable gitdir file points to non-existent location",
            "",
        ];
        let nul: Vec<u8> = lines
            .iter()
            .flat_map(|l| [l.as_bytes(), b"\0"].concat())
            .collect();
        let newline = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
        for entries in [
            parse_worktree_list(&nul, 0),
            parse_worktree_list(newline.as_bytes(), b'\n'),
        ] {
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].dir, std::path::Path::new("/repo"));
            assert_eq!(
                entries[0].head.as_deref(),
                Some("1111111111111111111111111111111111111111")
            );
            assert!(!entries[0].prunable);
            assert_eq!(entries[1].dir, std::path::Path::new("/linked"));
            assert!(entries[1].prunable);
        }
    }
}
