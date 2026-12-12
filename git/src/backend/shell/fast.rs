//! `git fast-export` and `git fast-import`.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use crate::{BackendError, CommandError, GitCommand};

/// Whether `git fast-export` has `--signed-commits`, going by its usage
/// text.
fn export_has_signed_commits() -> bool {
    Command::new("git")
        .args(["fast-export", "-h"])
        .output()
        .is_ok_and(|out| {
            [out.stdout, out.stderr]
                .iter()
                .any(|text| String::from_utf8_lossy(text).contains("signed-commits"))
        })
}

/// Start `git fast-export` for the commits that `include` reaches and
/// `exclude` doesn't, with its stdout and stderr piped.
///
/// Returns the command too, for the error if it fails later.
pub(super) fn export(
    cwd: &Path,
    include: &[OsString],
    exclude: &[OsString],
) -> Result<(Child, GitCommand), BackendError> {
    // `--full-tree` lists every file in every commit, so the reader
    // never has to look at a parent. `--reference-excluded-parents`
    // refers to excluded parents by SHA so their commits aren't
    // rewritten.
    let mut command = Command::new("git");
    command.arg("-C").arg(cwd).args([
        "fast-export",
        "--full-tree",
        // The stream ends with `done`, and fast-import updates no ref
        // without it. A stream that's cut short would otherwise leave
        // the branches at the last commit that made it through.
        "--use-done-feature",
        // A signed tag is kept as it is. The default is to stop.
        "--signed-tags=verbatim",
        // Messages keep their bytes and their `encoding` header, so a
        // commit with nothing to change comes out the same.
        "--reencode=no",
        "--reference-excluded-parents",
        // The reader pairs these with fast-import's marks to map old
        // commits to new ones.
        "--show-original-ids",
        // Without a mark, a tag of a tag can't refer to the tag it
        // points at, and fast-export refuses it.
        "--mark-tags",
    ]);
    // A signed commit keeps its signature, as in upstream, so a commit
    // with nothing to change comes out the same. The signature of a
    // commit that does change no longer verifies. The default is to
    // drop them all. Older versions of Git don't have the option.
    if export_has_signed_commits() {
        command.arg("--signed-commits=verbatim");
    }
    command.args(include);
    for r in exclude {
        let mut not = OsString::from("^");
        not.push(r);
        command.arg(not);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = command
        .spawn()
        .map_err(|e| CommandError::spawn(&command, e))?;
    Ok((child, GitCommand::of(&command)))
}

/// Start `git fast-import --force`, with its stdin and stderr piped, to
/// write its marks to `marks` if that's given.
///
/// Returns the command too, for the error if it fails later.
pub(super) fn import(
    cwd: &Path,
    marks: Option<&Path>,
) -> Result<(Child, GitCommand), BackendError> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(["fast-import", "--force", "--quiet"]);
    if let Some(path) = marks {
        let mut option = OsString::from("--export-marks=");
        option.push(path);
        command.arg(option);
    }
    // Nothing reads its stdout, so a pipe there could fill up and
    // block it.
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = command
        .spawn()
        .map_err(|e| CommandError::spawn(&command, e))?;
    Ok((child, GitCommand::of(&command)))
}
