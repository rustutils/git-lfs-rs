//! Long-running `git cat-file` processes for reading many objects.
//!
//! Each keeps one `git cat-file` process alive across lookups, since
//! starting one per object would dominate the cost of scanning thousands
//! of them. The process exits when the reader is dropped. What it writes
//! to stderr is read as it runs, and goes into the error if it exits
//! early.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::backend::{Consume, HeaderReader, ObjectReader};
use crate::cat_file::{BlobContent, CatFileHeader};
use crate::child_stderr::Drain;
use crate::{BackendError, CommandError, CommandFailure, GitCommand};

/// A `git cat-file --batch-check` process, for reading object headers.
pub(super) struct BatchCheck {
    process: Process,
}

impl BatchCheck {
    /// Start `git cat-file --batch-check` in `cwd`.
    pub(super) fn spawn(cwd: &Path) -> Result<Self, CommandError> {
        Process::spawn(cwd, "--batch-check").map(|process| Self { process })
    }
}

impl HeaderReader for BatchCheck {
    fn header(&mut self, name: &str) -> Result<CatFileHeader, BackendError> {
        Ok(self.process.request(name)?)
    }
}

/// A `git cat-file --batch` process, for reading whole objects.
pub(super) struct Batch {
    process: Process,
}

impl Batch {
    /// Start `git cat-file --batch` in `cwd`.
    pub(super) fn spawn(cwd: &Path) -> Result<Self, CommandError> {
        Process::spawn(cwd, "--batch").map(|process| Self { process })
    }

    /// Read the `size` bytes of an object after its header, and the
    /// newline that ends them.
    fn read_content(
        &mut self,
        oid: String,
        kind: String,
        size: u64,
    ) -> Result<BlobContent, CommandError> {
        let mut content = vec![0u8; size as usize];
        self.process.read_exact(&mut content)?;
        self.read_newline()?;
        Ok(BlobContent {
            oid,
            kind,
            size,
            content,
        })
    }
}

impl Batch {
    /// Read the newline that ends an object.
    fn read_newline(&mut self) -> Result<(), CommandError> {
        let mut nl = [0u8; 1];
        self.process.read_exact(&mut nl)?;
        if nl[0] != b'\n' {
            return Err(self.process.error(CommandFailure::UnexpectedOutput(format!(
                "expected a newline after the object, got byte 0x{:02x}",
                nl[0]
            ))));
        }
        Ok(())
    }
}

impl ObjectReader for Batch {
    fn read(
        &mut self,
        name: &str,
        limit: Option<u64>,
    ) -> Result<Option<BlobContent>, BackendError> {
        match self.process.request(name)? {
            CatFileHeader::Missing { .. } => Ok(None),
            CatFileHeader::Found { size, .. } if limit.is_some_and(|limit| size >= limit) => {
                // The content and its newline.
                let stdout = &mut self.process.stdout;
                let skipped =
                    std::io::copy(&mut stdout.by_ref().take(size + 1), &mut std::io::sink())
                        .map_err(|e| self.process.io(e))?;
                if skipped != size + 1 {
                    return Err(self
                        .process
                        .error(CommandFailure::UnexpectedOutput(
                            "output ended inside an object".into(),
                        ))
                        .into());
                }
                Ok(None)
            }
            CatFileHeader::Found { oid, kind, size } => {
                Ok(Some(self.read_content(oid, kind, size)?))
            }
        }
    }

    fn read_with(&mut self, name: &str, consume: Consume<'_>) -> Result<bool, BackendError> {
        let CatFileHeader::Found { kind, size, .. } = self.process.request(name)? else {
            return Ok(false);
        };
        let mut content = self.process.stdout.by_ref().take(size);
        consume(&kind, &mut content);
        // Skip what `consume` didn't read.
        let skipped = std::io::copy(&mut content, &mut std::io::sink());
        let short = content.limit() != 0;
        skipped.map_err(|e| self.process.io(e))?;
        if short {
            return Err(self
                .process
                .error(CommandFailure::UnexpectedOutput(
                    "output ended inside an object".into(),
                ))
                .into());
        }
        self.read_newline()?;
        Ok(true)
    }
}

/// A running `git cat-file` with its pipes.
struct Process {
    /// The command, for error messages.
    command: GitCommand,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: Drain,
    child: Child,
}

impl Process {
    /// Start `git cat-file <option>` in `cwd`.
    fn spawn(cwd: &Path, option: &'static str) -> Result<Self, CommandError> {
        let mut command = Command::new("git");
        command.arg("-C").arg(cwd).args(["cat-file", option]);
        Self::start(command)
    }

    fn start(mut command: Command) -> Result<Self, CommandError> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| CommandError::spawn(&command, e))?;
        Ok(Self {
            command: GitCommand::of(&command),
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().expect("piped")),
            stderr: Drain::start(&mut child),
            child,
        })
    }

    /// The error for this process failing with `source`.
    fn error(&self, source: CommandFailure) -> CommandError {
        CommandError::of(self.command.clone(), source)
    }

    /// The error for reading from or writing to it failing.
    fn io(&self, e: io::Error) -> CommandError {
        self.error(CommandFailure::Io(e))
    }

    /// Ask for the object named `oid`, and read the header line of the
    /// reply.
    fn request(&mut self, oid: &str) -> Result<CatFileHeader, CommandError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(self.io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "its input was closed",
            )));
        };
        // A failed write means it has exited, which the read shows too.
        let _ = writeln!(stdin, "{oid}").and_then(|()| stdin.flush());
        let mut line = String::new();
        if let Err(e) = self.stdout.read_line(&mut line) {
            return Err(self.io(e));
        }
        if line.is_empty() {
            return Err(self.exited());
        }
        parse_header(line.trim_end_matches('\n'))
            .map_err(|what| self.error(CommandFailure::UnexpectedOutput(what)))
    }

    /// Read exactly `buf.len()` bytes of the reply.
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), CommandError> {
        self.stdout.read_exact(buf).map_err(|e| self.io(e))
    }

    /// The error for a process that exited before it replied, with what it
    /// wrote to stderr.
    fn exited(&mut self) -> CommandError {
        drop(self.stdin.take());
        let code = self.child.wait().ok().and_then(|status| status.code());
        let stderr = self.stderr.finish();
        self.error(CommandFailure::Exited { code, stderr })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Closing stdin makes cat-file exit.
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

/// Parse a `git cat-file` header line, without its newline.
///
/// The line is `<oid> <type> <size>`, or `<oid> missing`.
fn parse_header(line: &str) -> Result<CatFileHeader, String> {
    let mut parts = line.splitn(3, ' ');
    let oid = parts
        .next()
        .ok_or_else(|| format!("empty header line {line:?}"))?
        .to_owned();
    let second = parts
        .next()
        .ok_or_else(|| format!("malformed header {line:?}"))?;
    if second == "missing" {
        return Ok(CatFileHeader::Missing { oid });
    }
    let size_str = parts
        .next()
        .ok_or_else(|| format!("missing size in {line:?}"))?;
    let size = size_str
        .parse::<u64>()
        .map_err(|e| format!("bad size {size_str:?}: {e}"))?;
    Ok(CatFileHeader::Found {
        oid,
        kind: second.to_owned(),
        size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::commit_helper::*;

    #[test]
    fn parse_header_found() {
        let h = parse_header("abc123 blob 42").unwrap();
        match h {
            CatFileHeader::Found { oid, kind, size } => {
                assert_eq!(oid, "abc123");
                assert_eq!(kind, "blob");
                assert_eq!(size, 42);
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn parse_header_missing() {
        let h = parse_header("abc123 missing").unwrap();
        assert!(matches!(h, CatFileHeader::Missing { oid } if oid == "abc123"));
    }

    #[test]
    fn parse_header_malformed() {
        assert!(parse_header("").is_err());
        assert!(parse_header("only-one-token").is_err());
        assert!(parse_header("oid blob not-a-size").is_err());
    }

    /// Stderr that nobody read would block `cat-file` once the pipe is
    /// full, before it answers.
    #[test]
    fn a_lot_of_stderr_does_not_block() {
        use crate::child_stderr::tests::{noisy, within_ten_seconds};
        let repo = init_repo();
        commit_file(&repo, "a.txt", b"hello");
        let cat_file = format!(
            "exec git -C '{}' cat-file --batch-check",
            repo.path().display()
        );
        let header = within_ten_seconds(move || {
            let mut process = Process::start(noisy(&cat_file)).unwrap();
            process.request("HEAD:a.txt")
        });
        assert!(
            matches!(header, Ok(CatFileHeader::Found { size: 5, .. })),
            "{header:?}"
        );
    }

    #[test]
    fn an_early_exit_says_what_git_said() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Not a repository, and nothing above it is taken for one.
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(tmp.path())
            .args(["cat-file", "--batch"])
            .env("GIT_CEILING_DIRECTORIES", tmp.path().parent().unwrap());
        let mut process = Process::start(command).unwrap();
        let error = process.request("HEAD").unwrap_err();
        assert_eq!(error.to_string(), "running git cat-file --batch");
        let failure = error.failure().to_string();
        assert!(
            failure.starts_with("exited with code 128: fatal: not a git repository"),
            "{failure}"
        );
    }
}
