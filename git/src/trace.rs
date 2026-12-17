//! Git's trace switches in the environment.
//!
//! The crates of Git LFS print their trace lines through the `log` crate
//! and don't look at these themselves. A program decides with them what
//! its logger prints.

use std::path::{Path, PathBuf};

/// Whether `GIT_TRACE` asks for trace lines.
pub fn enabled() -> bool {
    flag("GIT_TRACE")
}

/// Whether the environment variable `name` turns something on, as
/// `GIT_TRACE`, `GIT_CURL_VERBOSE` and `GIT_TRANSFER_TRACE` do.
///
/// Any value does except empty, `0`, `false`, `no`, or `off`, ignoring
/// case and surrounding whitespace.
pub fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| is_on(&value.to_string_lossy()))
}

/// Where the trace goes, from the value of `GIT_TRACE`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Destination {
    /// Standard error, for `1`, `2`, `true` or any other value.
    Stderr,
    /// The file at this absolute path, appended to.
    File(PathBuf),
    /// An open file descriptor, for a number of 3 or more.
    Descriptor(i32),
}

/// Where `GIT_TRACE` asks for the trace to go, as upstream reads it.
pub fn destination() -> Destination {
    match std::env::var_os("GIT_TRACE") {
        Some(value) => parse_destination(&value.to_string_lossy()),
        None => Destination::Stderr,
    }
}

fn parse_destination(value: &str) -> Destination {
    match value.parse::<i32>() {
        Ok(fd) if fd >= 3 => Destination::Descriptor(fd),
        Ok(_) => Destination::Stderr,
        Err(_) if Path::new(value).is_absolute() => Destination::File(value.into()),
        Err(_) => Destination::Stderr,
    }
}

fn is_on(value: &str) -> bool {
    let value = value.trim().to_lowercase();
    !matches!(value.as_str(), "" | "0" | "false" | "no" | "off")
}

#[cfg(test)]
mod tests {
    use super::{Destination, is_on, parse_destination};

    #[test]
    fn destination_is_a_path_a_descriptor_or_stderr() {
        let cases = [
            ("/tmp/trace.log", Destination::File("/tmp/trace.log".into())),
            ("3", Destination::Descriptor(3)),
            ("12", Destination::Descriptor(12)),
            ("1", Destination::Stderr),
            ("2", Destination::Stderr),
            ("true", Destination::Stderr),
            ("trace.log", Destination::Stderr),
        ];
        for (value, want) in cases {
            assert_eq!(parse_destination(value), want, "{value:?}");
        }
    }

    #[test]
    fn off_values_are_off_in_any_case() {
        for value in ["", " ", "0", "false", "FALSE", "no", "Off", " off "] {
            assert!(!is_on(value), "{value:?}");
        }
    }

    #[test]
    fn anything_else_is_on() {
        for value in ["1", "2", "true", "yes", "/tmp/trace.log"] {
            assert!(is_on(value), "{value:?}");
        }
    }

    #[test]
    fn reads_switches_from_the_environment() {
        if !crate::tests::in_child(module_path!(), "reads_switches_from_the_environment", |c| {
            c.env("GIT_TRACE", "1")
                .env("LFS_TEST_OFF", " Off ")
                .env("LFS_TEST_YES", "yes");
        }) {
            return;
        }
        assert!(super::enabled());
        assert!(super::flag("LFS_TEST_YES"));
        assert!(!super::flag("LFS_TEST_OFF"));
        assert!(!super::flag("LFS_TEST_UNSET"));
        assert!(crate::config::env_bool("LFS_TEST_YES", false));
        assert!(!crate::config::env_bool("LFS_TEST_OFF", true));
        assert!(crate::config::env_bool("LFS_TEST_UNSET", true));
    }
}
