//! The `git fast-export` to `git fast-import` pipeline behind
//! `migrate import` and `migrate export`, plus the working tree checks
//! around it.
//!
//! The [`Transform`] runs on the calling thread between the two
//! processes. Their stderr is drained on separate threads so neither
//! blocks on a full pipe, and echoed with a `[fast-export]` or
//! `[fast-import]` prefix.

use std::ffi::OsString;
use std::io::{BufReader, Read};
use std::path::Path;
use std::thread;

use git_lfs_store::Store;

use git_lfs_git::{CommandError, CommandFailure, GitCommand};

use super::transform::{Mode, Options as TransformOptions, Stats, Transform};
use super::{MigrateError, Step};

/// Rewrite the history between `include_refs` and `exclude_refs`.
///
/// fast-import updates each ref fast-export names, with `--force`, and
/// writes its marks to `marks_path` if there is one. With
/// [`Stats::commit_marks`], the marks map each old commit to its
/// rewritten one.
pub fn run_pipeline(
    repo: &git_lfs_git::Repo,
    include_refs: &[OsString],
    exclude_refs: &[OsString],
    mut transform_opts: TransformOptions,
    mode: Mode,
    store: &Store,
    marks_path: Option<&Path>,
) -> Result<Stats, MigrateError> {
    transform_opts.repo = Some(repo.clone());
    let (mut export, export_cmd) = git_lfs_git::fast::export(repo, include_refs, exclude_refs)
        .map_err(MigrateError::step(Step::ReadHistory))?;
    let (mut import, import_cmd) = git_lfs_git::fast::import(repo, marks_path)
        .map_err(MigrateError::step(Step::WriteHistory))?;

    let export_stdout = export.stdout.take().expect("piped");
    let mut import_stdin = import.stdin.take().expect("piped");
    let export_stderr = export.stderr.take().expect("piped");
    let import_stderr = import.stderr.take().expect("piped");

    let export_err_thread = drain_stderr("fast-export", export_stderr);
    let import_err_thread = drain_stderr("fast-import", import_stderr);

    // fast-export sorts the commits before it streams them, where upstream
    // lists them first.
    super::step_done("Sorting commits");

    // fast-import's input stays open until we know the whole stream
    // went through. Closing it early would look like a normal end.
    let result = Transform::new(store, transform_opts, mode).run(export_stdout, &mut import_stdin);
    let complete = matches!(&result, Ok(stats) if stats.complete);
    if !complete {
        // fast-import has updated no ref yet, and killing it keeps it
        // that way.
        let _ = import.kill();
        let _ = export.kill();
    }
    drop(import_stdin);

    let export_status = export.wait().map_err(|e| MigrateError::Step {
        step: Step::ReadHistory,
        source: CommandError::of(export_cmd.clone(), CommandFailure::Io(e)).into(),
    })?;
    let import_status = import.wait().map_err(|e| MigrateError::Step {
        step: Step::WriteHistory,
        source: CommandError::of(import_cmd.clone(), CommandFailure::Io(e)).into(),
    })?;

    let export_err = export_err_thread.join().expect("stderr thread");
    let import_err = import_err_thread.join().expect("stderr thread");

    let stats = result.map_err(MigrateError::Rewrite)?;
    let failed = |step, command: &GitCommand, code, stderr: &str| MigrateError::Step {
        step,
        source: CommandError::of(
            command.clone(),
            CommandFailure::Exited {
                code,
                stderr: stderr.trim().to_owned(),
            },
        )
        .into(),
    };
    if !complete {
        // We killed it, so its own status says nothing.
        if export_err.trim().is_empty() {
            return Err(MigrateError::ExportStopped);
        }
        return Err(failed(Step::ReadHistory, &export_cmd, None, &export_err));
    }
    if !export_status.success() {
        let code = export_status.code();
        return Err(failed(Step::ReadHistory, &export_cmd, code, &export_err));
    }
    if !import_status.success() {
        let code = import_status.code();
        return Err(failed(Step::WriteHistory, &import_cmd, code, &import_err));
    }
    super::commits_done("Rewriting commits", stats.commits_seen as usize);
    Ok(stats)
}

fn drain_stderr<R: Read + Send + 'static>(label: &'static str, r: R) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = BufReader::new(r).read_to_end(&mut buf);
        let s = String::from_utf8_lossy(&buf).into_owned();
        if !s.is_empty() {
            eprint!("[{label}] {s}");
        }
        s
    })
}

/// Force-checkout HEAD so the working tree matches the rewritten history.
///
/// This overwrites uncommitted changes to tracked files. Does nothing in
/// a bare repository or with no HEAD.
pub fn refresh_working_tree(repo: &git_lfs_git::Repo) -> Result<(), MigrateError> {
    if repo.is_bare() || !git_lfs_git::refs::head_exists(repo)? {
        return Ok(());
    }
    git_lfs_git::index::checkout_head(repo).map_err(MigrateError::step(Step::CheckOut))?;
    super::step_done("Checkout");
    Ok(())
}

/// Ask before rewriting history over a dirty working tree.
///
/// Rewriting ends with `git checkout -f`, which discards uncommitted
/// changes. Like upstream, this asks on stderr and reads the answer from
/// stdin, and anything but yes refuses. `yes` (`--yes`) skips the
/// question.
pub fn ensure_working_copy_clean(repo: &git_lfs_git::Repo, yes: bool) -> Result<(), MigrateError> {
    if !working_tree_dirty(repo)? {
        return Ok(());
    }
    let proceed = yes || confirm_override(std::io::stdin().lock(), &mut std::io::stderr())?;
    if !proceed {
        return Err(MigrateError::DirtyWorkingCopy);
    }
    eprintln!("changes in your working copy will be overridden ...");
    Ok(())
}

/// Ask until the answer is yes or no, and return whether it was yes.
///
/// An empty answer, or the end of input, is no. Other answers ask again.
fn confirm_override(
    mut input: impl std::io::BufRead,
    out: &mut impl std::io::Write,
) -> Result<bool, MigrateError> {
    loop {
        write!(
            out,
            "override changes in your working copy?  \
             All uncommitted changes will be lost! [y/N] "
        )
        .and_then(|()| out.flush())
        .map_err(MigrateError::Prompt)?;
        let mut line = String::new();
        if input.read_line(&mut line).map_err(MigrateError::Prompt)? == 0 {
            return Ok(false);
        }
        match line.trim() {
            "n" | "N" | "" => return Ok(false),
            "y" | "Y" => return Ok(true),
            _ => {}
        }
        if !line.ends_with('\n') {
            writeln!(out).map_err(MigrateError::Prompt)?;
        }
    }
}

/// Whether tracked files have uncommitted changes.
///
/// Always false in a bare repository.
pub fn working_tree_dirty(repo: &git_lfs_git::Repo) -> Result<bool, MigrateError> {
    if repo.is_bare() {
        return Ok(false);
    }
    // Untracked files don't count, as upstream. The shell tests often
    // write a log file into the working tree first.
    git_lfs_git::index::has_tracked_changes(repo).map_err(MigrateError::step(Step::CheckWorkTree))
}

/// Read the repository's `info/attributes`, or `None` if it's missing
/// or unreadable.
pub(super) fn read_info_attrs(repo: &git_lfs_git::Repo) -> Option<Vec<u8>> {
    let path = repo.common_dir().ok()?.join("info").join("attributes");
    std::fs::read(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answer `confirm_override` gives for `input`, and how many times
    /// it asked.
    fn ask(input: &str) -> (bool, usize) {
        let mut out = Vec::new();
        let yes = confirm_override(input.as_bytes(), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        (yes, out.matches("override changes").count())
    }

    #[test]
    fn yes_proceeds() {
        assert_eq!(ask("y\n"), (true, 1));
        assert_eq!(ask("Y\n"), (true, 1));
    }

    #[test]
    fn no_empty_and_end_of_input_refuse() {
        assert_eq!(ask("n\n"), (false, 1));
        assert_eq!(ask("\n"), (false, 1));
        assert_eq!(ask(""), (false, 1));
    }

    #[test]
    fn another_answer_asks_again() {
        assert_eq!(ask("x\ny\n"), (true, 2));
        assert_eq!(ask("x\n"), (false, 2));
    }
}
