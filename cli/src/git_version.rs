//! The installed Git's version, and the oldest we support.

use std::fmt;

/// The oldest Git we support: the one in Ubuntu 22.04.
pub const MINIMUM: Version = Version(2, 34, 0);

/// A Git version: major, minor and patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The output of `git version`, such as `git version 2.39.5`, or `None` if
/// Git can't be run.
pub fn output(repo: &git_lfs_git::Repo) -> Option<String> {
    git_lfs_git::repo::git_version(repo)
}

/// The version in `git version`'s output.
///
/// Suffixes after the numbers are ignored, as in
/// `git version 2.39.5 (Apple Git-154)` and `git version 2.45.1.windows.1`.
/// A missing minor or patch number counts as 0.
pub fn parse(output: &str) -> Option<Version> {
    let rest = output.trim().strip_prefix("git version")?.trim_start();
    let mut numbers = rest
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse::<u32>().ok());
    let major = numbers.next()??;
    let minor = numbers.next().flatten().unwrap_or(0);
    let patch = numbers.next().flatten().unwrap_or(0);
    Some(Version(major, minor, patch))
}

/// Check that the installed Git is at least [`MINIMUM`].
///
/// A version that can't be parsed passes, so an unusual build of Git isn't
/// refused. With the `gitoxide-only` backend, which never runs Git, any
/// passes.
pub fn require(repo: &git_lfs_git::Repo) -> Result<(), VersionError> {
    if git_lfs_git::GitBackend::of(repo.config()) == git_lfs_git::GitBackend::GitoxideOnly {
        return Ok(());
    }
    let Some(output) = output(repo) else {
        return Err(VersionError::Unknown);
    };
    match parse(&output) {
        Some(version) if version < MINIMUM => Err(VersionError::TooOld(output)),
        _ => Ok(()),
    }
}

/// Why [`require`] refused Git. The messages are upstream's.
#[derive(Debug, thiserror::Error)]
pub enum VersionError {
    /// `git version` failed.
    #[error("Error getting Git version: git version failed")]
    Unknown,
    /// Git is older than [`MINIMUM`]. Holds what `git version` printed.
    #[error("Git version {MINIMUM} or higher is required for Git LFS; your version: {0}")]
    TooOld(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_versions() {
        assert_eq!(parse("git version 2.34.1\n"), Some(Version(2, 34, 1)));
        assert_eq!(parse("git version 2.56.0"), Some(Version(2, 56, 0)));
    }

    #[test]
    fn ignores_suffixes() {
        assert_eq!(
            parse("git version 2.39.5 (Apple Git-154)"),
            Some(Version(2, 39, 5))
        );
        assert_eq!(
            parse("git version 2.45.1.windows.1"),
            Some(Version(2, 45, 1))
        );
        assert_eq!(parse("git version 2.47.0.rc1"), Some(Version(2, 47, 0)));
    }

    #[test]
    fn missing_numbers_count_as_zero() {
        assert_eq!(parse("git version 3"), Some(Version(3, 0, 0)));
    }

    #[test]
    fn rejects_other_output() {
        assert_eq!(parse("hub version 2.14.2"), None);
        assert_eq!(parse("git version"), None);
    }

    #[test]
    fn compares_by_number() {
        assert!(Version(2, 33, 9) < MINIMUM);
        assert!(Version(2, 34, 0) >= MINIMUM);
        assert!(Version(2, 100, 0) > Version(2, 34, 0));
        assert!(Version(3, 0, 0) > MINIMUM);
    }
}
