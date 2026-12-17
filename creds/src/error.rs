//! Errors from the programs this crate runs.

use std::io;

use crate::ssh::shell_quote;

/// A program that failed, such as `git credential fill` or `ssh`.
///
/// It holds the command, with the reason as its source.
#[derive(Debug, thiserror::Error)]
#[error("running {command}")]
pub struct CommandError {
    command: String,
    #[source]
    failure: CommandFailure,
}

/// Why a program failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CommandFailure {
    /// It couldn't be started, such as when it isn't installed.
    #[error("can't start it")]
    Spawn(#[source] io::Error),
    /// Reading from or writing to it failed.
    #[error("can't talk to it")]
    Io(#[source] io::Error),
    /// It exited with an error.
    #[error("{}", exited(*code, stderr))]
    Exited {
        /// Its exit code, or `None` if a signal ended it.
        code: Option<i32>,
        /// What it wrote to stderr, trimmed.
        stderr: String,
    },
    /// It succeeded but wrote to stderr, which an askpass program mustn't.
    #[error("it wrote to stderr: {0}")]
    Stderr(String),
}

fn exited(code: Option<i32>, stderr: &str) -> String {
    let status = match code {
        Some(code) => format!("exited with code {code}"),
        None => "killed by a signal".to_owned(),
    };
    if stderr.is_empty() {
        status
    } else {
        format!("{status}: {stderr}")
    }
}

impl CommandError {
    /// The error for `program` with `args` failing with `failure`.
    pub fn new<S: AsRef<str>>(program: &str, args: &[S], failure: CommandFailure) -> Self {
        let mut command = shell_quote(program).into_owned();
        for arg in args {
            command.push(' ');
            command.push_str(&shell_quote(arg.as_ref()));
        }
        Self { command, failure }
    }

    /// The error for the command line `command` failing with `failure`.
    pub(crate) fn of_line(command: String, failure: CommandFailure) -> Self {
        Self { command, failure }
    }

    /// The command, as typed in a shell.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Why it failed.
    pub fn failure(&self) -> &CommandFailure {
        &self.failure
    }
}

/// `err` and its sources on one line, for trace output.
pub(crate) fn one_line(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(e) = source {
        text.push_str(": ");
        text.push_str(&e.to_string());
        source = e.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_text_is_quoted() {
        let failure = CommandFailure::Exited {
            code: Some(255),
            stderr: "denied".into(),
        };
        let err = CommandError::new(
            "ssh",
            &["-p", "22", "git-lfs-authenticate /r upload"],
            failure,
        );
        assert_eq!(
            err.to_string(),
            "running ssh -p 22 'git-lfs-authenticate /r upload'"
        );
        assert_eq!(err.failure().to_string(), "exited with code 255: denied");
    }

    #[test]
    fn command_is_the_shell_line() {
        let err = CommandError::new(
            "git",
            &["credential", "fill"],
            CommandFailure::Spawn(std::io::ErrorKind::NotFound.into()),
        );
        assert_eq!(err.command(), "git credential fill");
    }

    #[test]
    fn one_line_joins_the_sources() {
        let err = CommandError::new(
            "git",
            &["credential", "fill"],
            CommandFailure::Exited {
                code: Some(1),
                stderr: "no".into(),
            },
        );
        assert_eq!(
            one_line(&err),
            "running git credential fill: exited with code 1: no"
        );
    }
}
