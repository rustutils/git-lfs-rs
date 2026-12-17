//! Parse and encode Git LFS pointer files.
//!
//! A [`Pointer`] records a file's [`Oid`] (its SHA-256 hash), its size, and
//! any [`Extension`]s that transformed it. The [spec] has the full format.
//! [`Oid::digest`] and [`copy_and_hash`] compute the OID of some content.
//!
//! [`Pointer::parse`] reads a pointer from a Git blob, and [`Pointer::encode`]
//! writes one. Parsing accepts some variations that encoding never produces:
//! CRLF line endings, whitespace at the start or end of the input, extensions
//! out of order, and older version URLs. [`Pointer::canonical`] says whether
//! the input was already in canonical form. If it wasn't, re-encoding changes
//! the bytes and so the blob's Git hash. `git lfs fsck` reports such
//! pointers.
//!
//! A parse can fail in two ways. [`DecodeError::NotAPointer`] means the input
//! is ordinary content, and [`DecodeError::Malformed`] means it looks like a
//! pointer but is invalid.
//!
//! ```
//! use git_lfs_pointer::{Oid, Pointer};
//!
//! let oid: Oid = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393"
//!     .parse()
//!     .unwrap();
//! let pointer = Pointer::new(oid, 12345);
//!
//! let encoded = pointer.encode();
//! let parsed = Pointer::parse(encoded.as_bytes()).unwrap();
//! assert_eq!(parsed.oid, oid);
//! assert_eq!(parsed.size, 12345);
//! assert!(parsed.canonical);
//! ```
//!
//! [spec]: https://gitlab.com/rustutils/git-lfs-rs/-/blob/main/docs/spec.md

mod oid;

pub use oid::{CopyError, Oid, OidParseError, copy_and_hash};

/// The version URL that encoding writes.
///
/// Parsing also accepts older URLs, which re-encode to this one.
pub const VERSION_LATEST: &str = "https://git-lfs.github.com/spec/v1";

/// The size limit for pointer files.
///
/// A pointer must be smaller than this, so input this size or larger is never a
/// pointer.
pub const MAX_POINTER_SIZE: usize = 1024;

/// Version URLs accepted when parsing.
const VERSION_ALIASES: &[&str] = &[
    "http://git-media.io/v/2",           // alpha
    "https://hawser.github.com/spec/v1", // pre-release
    VERSION_LATEST,                      // current
];

/// A Git LFS pointer.
///
/// A pointer with size 0 is the *empty pointer*. It represents an empty file
/// and encodes to an empty string. Its OID is normally [`Oid::EMPTY`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pointer {
    /// SHA-256 of the file's content.
    pub oid: Oid,
    /// Size of the file in bytes.
    pub size: u64,
    /// Extensions, sorted by priority.
    pub extensions: Vec<Extension>,
    /// Whether the parsed input was exactly the canonical encoding.
    ///
    /// Always `true` for pointers built with [`Pointer::new`] or
    /// [`Pointer::empty`].
    pub canonical: bool,
}

/// A pointer extension.
///
/// An extension is a program that transformed the file's content before it
/// was stored. The [extensions spec] explains how they're chained.
///
/// [extensions spec]: https://gitlab.com/rustutils/git-lfs-rs/-/blob/main/docs/extensions.md
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Extension {
    /// Extension name.
    ///
    /// It starts with an ASCII letter, a digit, or `_`, and has no
    /// whitespace.
    pub name: String,
    /// Priority from 0 to 9. Lower priorities run first when cleaning.
    pub priority: u8,
    /// SHA-256 of this extension's input when cleaning.
    pub oid: Oid,
}

impl Extension {
    /// Build an extension.
    ///
    /// `oid` is the SHA-256 of the extension's input when cleaning. A
    /// priority above 9 is an error, and so is a name that a pointer can't
    /// record: one that doesn't start with an ASCII letter, a digit, or
    /// `_`, or that has whitespace.
    pub fn new(name: impl Into<String>, priority: u8, oid: Oid) -> Result<Self, ExtensionError> {
        let name = name.into();
        if priority > 9 {
            return Err(ExtensionError::InvalidPriority(priority));
        }
        if !starts_with_word_character(&name) || name.contains(char::is_whitespace) {
            return Err(ExtensionError::InvalidName(name));
        }
        Ok(Self {
            name,
            priority,
            oid,
        })
    }
}

impl Pointer {
    /// Build a pointer with no extensions.
    ///
    /// With a size of 0, this is the empty pointer.
    pub fn new(oid: Oid, size: u64) -> Self {
        Self {
            oid,
            size,
            extensions: Vec::new(),
            canonical: true,
        }
    }

    /// Build a pointer with `extensions`, sorted by priority.
    pub fn with_extensions(oid: Oid, size: u64, mut extensions: Vec<Extension>) -> Self {
        extensions.sort_by_key(|e| e.priority);
        Self {
            extensions,
            ..Self::new(oid, size)
        }
    }

    /// The empty pointer, which represents an empty file.
    ///
    /// Parsing empty input returns this.
    pub fn empty() -> Self {
        Self::new(Oid::EMPTY, 0)
    }

    /// Whether this is the empty pointer (size 0).
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Encode in canonical form.
    ///
    /// The empty pointer encodes to an empty string. The version line is
    /// always [`VERSION_LATEST`].
    pub fn encode(&self) -> String {
        use std::fmt::Write as _;
        if self.size == 0 {
            return String::new();
        }
        let mut exts: Vec<&Extension> = self.extensions.iter().collect();
        exts.sort_by_key(|e| e.priority);

        let mut out = String::with_capacity(160 + 80 * exts.len());
        writeln!(out, "version {VERSION_LATEST}").unwrap();
        for ext in exts {
            writeln!(out, "ext-{}-{} sha256:{}", ext.priority, ext.name, ext.oid).unwrap();
        }
        writeln!(out, "oid sha256:{}", self.oid).unwrap();
        writeln!(out, "size {}", self.size).unwrap();
        out
    }

    /// Parse a pointer from the contents of a blob.
    ///
    /// Empty input parses as [`Pointer::empty`].
    pub fn parse(input: &[u8]) -> Result<Self, DecodeError> {
        if input.is_empty() {
            return Ok(Self::empty());
        }
        if input.len() >= MAX_POINTER_SIZE {
            return Err(NotAPointerReason::TooLarge { size: input.len() }.into());
        }
        let text = std::str::from_utf8(input).map_err(|_| NotAPointerReason::NotUtf8)?;
        if !contains_spec_marker(text) {
            return Err(NotAPointerReason::MissingHeader.into());
        }

        let mut pointer = parse_lines(text.trim())?;
        pointer.canonical = pointer.encode().as_bytes() == input;
        Ok(pointer)
    }
}

fn contains_spec_marker(text: &str) -> bool {
    text.contains("git-lfs") || text.contains("git-media") || text.contains("hawser")
}

/// Parse the lines of a pointer, with the whitespace around them trimmed.
fn parse_lines(text: &str) -> Result<Pointer, DecodeError> {
    const REQUIRED: [&str; 3] = ["version", "oid", "size"];
    let mut filled: [Option<&str>; 3] = [None; 3];
    let mut consumed = 0;
    let mut extensions = Vec::new();

    // Like upstream's bufio.Scanner, `lines` accepts CRLF.
    for (index, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let line_no = index + 1;

        let (key, value) = line
            .split_once(' ')
            .ok_or(NotAPointerReason::MalformedLine { line: line_no })?;

        let Some(&expected) = REQUIRED.get(consumed) else {
            return Err(NotAPointerReason::ExtraLine {
                line: line_no,
                content: line.into(),
            }
            .into());
        };

        if key == expected {
            filled[consumed] = Some(value);
            consumed += 1;
        } else if let Some((priority, name)) = parse_extension_key(key) {
            extensions.push(Extension {
                name: name.to_owned(),
                priority,
                oid: parse_oid_value(value)?,
            });
        } else if expected == "version" {
            // An unknown key before the version line means this isn't a
            // pointer, as in upstream's StandardizeBadPointerError. After
            // it, the pointer is malformed.
            return Err(NotAPointerReason::NotVersionFirst { got: key.into() }.into());
        } else {
            return Err(MalformedReason::UnexpectedKey {
                expected,
                got: key.into(),
            }
            .into());
        }
    }

    let [version, oid, size] = filled;
    let version = version.ok_or(NotAPointerReason::MissingVersion)?;
    if !VERSION_ALIASES.contains(&version) {
        return Err(MalformedReason::InvalidVersion(version.into()).into());
    }
    let oid = parse_oid_value(oid.ok_or(MalformedReason::MissingField("oid"))?)?;
    let size = parse_size(size.ok_or(MalformedReason::MissingField("size"))?)?;

    extensions.sort_by_key(|e| e.priority);
    if let Some(pair) = extensions
        .windows(2)
        .find(|pair| pair[0].priority == pair[1].priority)
    {
        return Err(MalformedReason::DuplicateExtensionPriority(pair[0].priority).into());
    }

    Ok(Pointer {
        oid,
        size,
        extensions,
        canonical: true, // overwritten by Pointer::parse
    })
}

fn parse_oid_value(value: &str) -> Result<Oid, MalformedReason> {
    let (oid_type, hash) = value
        .split_once(':')
        .ok_or_else(|| MalformedReason::MalformedOidValue(value.into()))?;
    if oid_type != "sha256" {
        return Err(MalformedReason::UnsupportedOidType(oid_type.into()));
    }
    Oid::from_hex(hash).map_err(MalformedReason::InvalidOidHash)
}

fn parse_size(value: &str) -> Result<u64, MalformedReason> {
    // Parsing as u64 rejects `-`, whitespace, and non-digits. It accepts a
    // leading `+`, as upstream does.
    value
        .parse::<u64>()
        .map_err(|_| MalformedReason::InvalidSize(value.into()))
}

/// Split an `ext-<priority>-<name>` key into its priority and name.
///
/// As in upstream, the priority is one digit, and the name only has to
/// start with a word character.
fn parse_extension_key(key: &str) -> Option<(u8, &str)> {
    let (priority, name) = key.strip_prefix("ext-")?.split_once('-')?;
    let &[digit @ b'0'..=b'9'] = priority.as_bytes() else {
        return None;
    };
    starts_with_word_character(name).then_some((digit - b'0', name))
}

/// Whether `name` starts with an ASCII letter, a digit, or `_`.
fn starts_with_word_character(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
}

/// Why [`Extension::new`] rejected an extension.
///
/// A pointer couldn't record it in a form that parses again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ExtensionError {
    /// The priority is above 9.
    #[error("extension priority {0} is above 9")]
    InvalidPriority(u8),
    /// The name doesn't start with an ASCII letter, a digit, or `_`, or it
    /// has whitespace.
    #[error(
        "extension name {0:?} must start with a letter, a digit, or an underscore, \
         and have no whitespace"
    )]
    InvalidName(String),
}

/// Why [`Pointer::parse`] failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DecodeError {
    /// The input isn't a pointer. Treat it as ordinary content.
    #[error("not a git-lfs pointer")]
    NotAPointer(#[from] NotAPointerReason),
    /// The input looks like a pointer but is invalid. Report it as an error.
    #[error("malformed git-lfs pointer")]
    Malformed(#[from] MalformedReason),
}

impl DecodeError {
    /// Whether this is [`DecodeError::NotAPointer`].
    pub fn is_not_a_pointer(&self) -> bool {
        matches!(self, DecodeError::NotAPointer(_))
    }
}

/// Why input isn't a pointer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NotAPointerReason {
    /// The input is [`MAX_POINTER_SIZE`] bytes or larger.
    #[error("size {size} bytes is not below the {MAX_POINTER_SIZE}-byte cutoff")]
    TooLarge {
        /// The input's size in bytes.
        size: usize,
    },
    /// The input isn't valid UTF-8.
    #[error("input is not valid UTF-8")]
    NotUtf8,
    /// The input doesn't mention git-lfs or its older names.
    #[error("missing git-lfs spec marker")]
    MissingHeader,
    /// A line has no space between key and value.
    #[error("line {line} has no key/value separator")]
    MalformedLine {
        /// The line's number, counting from 1.
        line: usize,
    },
    /// There's no version line.
    #[error("missing version line")]
    MissingVersion,
    /// A key that isn't an extension comes before the version line.
    #[error("first key is {got:?}, expected version")]
    NotVersionFirst {
        /// The key found instead.
        got: String,
    },
    /// A line follows the size line.
    #[error("extra content on line {line}: {content:?}")]
    ExtraLine {
        /// The line's number, counting from 1.
        line: usize,
        /// The line's text.
        content: String,
    },
}

/// Why a pointer is malformed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MalformedReason {
    /// The version URL isn't one we recognize.
    #[error("unrecognized version: {0:?}")]
    InvalidVersion(String),
    /// A line's key is out of place.
    #[error("expected key {expected:?}, got {got:?}")]
    UnexpectedKey {
        /// The key that should have come next.
        expected: &'static str,
        /// The key found instead.
        got: String,
    },
    /// The `oid` or `size` line is missing.
    #[error("missing required {0:?} line")]
    MissingField(&'static str),
    /// An OID isn't in `<type>:<hash>` form.
    #[error("oid value {0:?} is not in the form <type>:<hash>")]
    MalformedOidValue(String),
    /// An OID's type isn't `sha256`, the only supported type.
    #[error("unsupported oid type {0:?}, expected sha256")]
    UnsupportedOidType(String),
    /// An OID's hash is invalid.
    #[error("invalid oid hash")]
    InvalidOidHash(#[source] OidParseError),
    /// The size isn't a non-negative integer.
    #[error("size value {0:?} is not a non-negative integer")]
    InvalidSize(String),
    /// Two extensions have the same priority.
    #[error("duplicate extension priority {0}")]
    DuplicateExtensionPriority(u8),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(hex: &str) -> Oid {
        Oid::from_hex(hex).unwrap()
    }

    const SAMPLE_OID_HEX: &str = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";

    // ---------- encode ----------

    #[test]
    fn encode_simple() {
        let p = Pointer::new(sha(SAMPLE_OID_HEX), 12345);
        let expected =
            format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}\nsize 12345\n");
        assert_eq!(p.encode(), expected);
    }

    #[test]
    fn encode_empty() {
        // Per spec, the empty pointer encodes to the empty string.
        assert_eq!(Pointer::empty().encode(), "");
        // Any pointer with size 0 also encodes to "" (matches upstream).
        let p = Pointer::new(sha(SAMPLE_OID_HEX), 0);
        assert_eq!(p.encode(), "");
    }

    #[test]
    fn encode_extensions_sorted_on_output() {
        let exts = vec![
            Extension {
                name: "baz".into(),
                priority: 2,
                oid: sha("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            },
            Extension {
                name: "foo".into(),
                priority: 0,
                oid: sha("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"),
            },
            Extension {
                name: "bar".into(),
                priority: 1,
                oid: sha("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            },
        ];
        let p = Pointer {
            oid: sha(SAMPLE_OID_HEX),
            size: 12345,
            extensions: exts,
            canonical: true,
        };
        let expected = format!(
            "version {VERSION_LATEST}\n\
             ext-0-foo sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             ext-1-bar sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\
             ext-2-baz sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        assert_eq!(p.encode(), expected);
    }

    // ---------- parse: happy paths ----------

    #[test]
    fn parse_standard() {
        let input = format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}\nsize 12345\n");
        let p = Pointer::parse(input.as_bytes()).unwrap();
        assert_eq!(p.oid, sha(SAMPLE_OID_HEX));
        assert_eq!(p.size, 12345);
        assert!(p.extensions.is_empty());
        assert!(p.canonical);
    }

    #[test]
    fn parse_empty_input_is_empty_pointer() {
        let p = Pointer::parse(b"").unwrap();
        assert_eq!(p, Pointer::empty());
        assert!(p.canonical);
    }

    #[test]
    fn only_size_zero_is_empty() {
        assert!(Pointer::empty().is_empty());
        assert!(!Pointer::new(sha(SAMPLE_OID_HEX), 1).is_empty());
    }

    #[test]
    fn parse_extensions_sorted() {
        let input = format!(
            "version {VERSION_LATEST}\n\
             ext-0-foo sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             ext-1-bar sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\
             ext-2-baz sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let p = Pointer::parse(input.as_bytes()).unwrap();
        assert_eq!(p.extensions.len(), 3);
        assert_eq!(p.extensions[0].name, "foo");
        assert_eq!(p.extensions[0].priority, 0);
        assert_eq!(p.extensions[1].name, "bar");
        assert_eq!(p.extensions[2].name, "baz");
        assert!(p.canonical);
    }

    #[test]
    fn parse_unsorted_extensions_sorts_and_marks_noncanonical() {
        // Same content, but ext-2 listed first.
        let input = format!(
            "version {VERSION_LATEST}\n\
             ext-2-baz sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
             ext-0-foo sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             ext-1-bar sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let p = Pointer::parse(input.as_bytes()).unwrap();
        assert_eq!(p.extensions[0].priority, 0);
        assert_eq!(p.extensions[1].priority, 1);
        assert_eq!(p.extensions[2].priority, 2);
        assert!(!p.canonical);
    }

    #[test]
    fn parse_pre_release_version_alias() {
        let input = format!(
            "version https://hawser.github.com/spec/v1\noid sha256:{SAMPLE_OID_HEX}\nsize 12345\n"
        );
        let p = Pointer::parse(input.as_bytes()).unwrap();
        assert_eq!(p.size, 12345);
        // Re-encoding rewrites version to latest, so input is NOT canonical.
        assert!(!p.canonical);
        assert!(
            p.encode()
                .starts_with(&format!("version {VERSION_LATEST}\n"))
        );
    }

    #[test]
    fn parse_round_trip() {
        let p = Pointer::new(sha(SAMPLE_OID_HEX), 12345);
        let encoded = p.encode();
        let parsed = Pointer::parse(encoded.as_bytes()).unwrap();
        assert_eq!(parsed.oid, p.oid);
        assert_eq!(parsed.size, p.size);
        assert!(parsed.canonical);
    }

    // ---------- canonical bytes ----------

    #[test]
    fn canonical_examples() {
        // Standard form, with trailing \n.
        let s = format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}\nsize 12345\n");
        assert!(Pointer::parse(s.as_bytes()).unwrap().canonical);

        // Empty input.
        assert!(Pointer::parse(b"").unwrap().canonical);
    }

    #[test]
    fn non_canonical_examples() {
        let cases: &[&str] = &[
            // missing trailing newline
            "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345",
            // CRLF line endings
            "version https://git-lfs.github.com/spec/v1\r\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\r\nsize 12345\r\n",
            // whitespace at the end of the input
            "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345   \n",
        ];
        for case in cases {
            let p = Pointer::parse(case.as_bytes())
                .unwrap_or_else(|e| panic!("failed to parse {case:?}: {e}"));
            assert!(!p.canonical, "expected non-canonical for {case:?}");
        }
    }

    /// A leading `+` on the size is accepted, as in upstream. The pointer
    /// isn't canonical.
    #[test]
    fn parse_size_with_a_plus_sign() {
        let s = format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}\nsize +5\n");
        let p = Pointer::parse(s.as_bytes()).unwrap();
        assert_eq!(p.size, 5);
        assert!(!p.canonical);
    }

    // ---------- parse: NotAPointer ----------

    #[test]
    fn non_utf8_is_not_a_pointer() {
        let mut input = format!("version {VERSION_LATEST}\n").into_bytes();
        input.push(0xff);
        let err = Pointer::parse(&input).unwrap_err();
        assert_eq!(err, DecodeError::NotAPointer(NotAPointerReason::NotUtf8));
    }

    #[test]
    fn tiny_non_pointer_is_not_a_pointer() {
        let err = Pointer::parse(b"this is not a git-lfs file!").unwrap_err();
        assert!(err.is_not_a_pointer(), "expected NotAPointer, got {err:?}");
    }

    #[test]
    fn header_only_is_not_a_pointer() {
        // Mentions git-media so passes the marker check, but no key/value.
        let err = Pointer::parse(b"# git-media").unwrap_err();
        assert!(err.is_not_a_pointer(), "expected NotAPointer, got {err:?}");
    }

    #[test]
    fn oversized_input_is_not_a_pointer() {
        let big = vec![b'x'; MAX_POINTER_SIZE + 1];
        let err = Pointer::parse(&big).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::NotAPointer(NotAPointerReason::TooLarge { .. })
        ));
    }

    #[test]
    fn exactly_max_size_is_not_a_pointer() {
        // Spec: pointer files must be *less than* 1024 bytes. At-cutoff is too large.
        let exact = vec![b'x'; MAX_POINTER_SIZE];
        let err = Pointer::parse(&exact).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::NotAPointer(NotAPointerReason::TooLarge { .. })
        ));
    }

    #[test]
    fn equals_separator_is_not_a_pointer() {
        // From upstream's TestDecodeInvalid: bad `key value` format using '='.
        let s = "version=https://git-lfs.github.com/spec/v1\n\
                 oid=sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
                 size=fif";
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(err.is_not_a_pointer());
    }

    #[test]
    fn no_marker_is_not_a_pointer() {
        let err = Pointer::parse(b"version=http://wat.io/v/2\noid=foo\nsize=fif").unwrap_err();
        assert!(matches!(
            err,
            DecodeError::NotAPointer(NotAPointerReason::MissingHeader)
        ));
    }

    #[test]
    fn missing_version_first_is_not_a_pointer() {
        // OID line first, no version. From upstream's "no version" case.
        let s = format!("oid sha256:{SAMPLE_OID_HEX}\nsize 12345\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(err.is_not_a_pointer(), "got {err:?}");
    }

    #[test]
    fn extra_line_after_size_is_not_a_pointer() {
        let s =
            format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}\nsize 12345\nwat wat\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::NotAPointer(NotAPointerReason::ExtraLine { line: 4, .. })
        ));
    }

    // ---------- parse: Malformed ----------

    #[test]
    fn invalid_version_is_malformed() {
        // Non-empty version that isn't an alias.
        let s = format!(
            "version http://git-media.io/v/whatever\noid sha256:{SAMPLE_OID_HEX}\nsize 12345\n"
        );
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::InvalidVersion(_))
        ));
        assert!(!err.is_not_a_pointer());
    }

    #[test]
    fn missing_oid_is_malformed() {
        let s = format!("version {VERSION_LATEST}\nsize 12345\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(err, DecodeError::Malformed(_)));
    }

    #[test]
    fn missing_size_is_malformed() {
        let s = format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::MissingField("size"))
        ));
    }

    #[test]
    fn keys_out_of_order_is_malformed() {
        let s = format!("version {VERSION_LATEST}\nsize 12345\noid sha256:{SAMPLE_OID_HEX}\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::UnexpectedKey { .. })
        ));
    }

    #[test]
    fn bad_oid_hex_is_malformed() {
        let s = format!("version {VERSION_LATEST}\noid sha256:boom\nsize 12345\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::InvalidOidHash(_))
        ));
    }

    #[test]
    fn bad_oid_type_is_malformed() {
        let s = format!("version {VERSION_LATEST}\noid shazam:{SAMPLE_OID_HEX}\nsize 12345\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::UnsupportedOidType(_))
        ));
    }

    #[test]
    fn bad_size_is_malformed() {
        let s = format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}\nsize fif\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::InvalidSize(_))
        ));
    }

    #[test]
    fn negative_size_is_malformed() {
        let s = format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}\nsize -1\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::InvalidSize(_))
        ));
    }

    #[test]
    fn oid_with_trailing_garbage_is_malformed() {
        let s = format!("version {VERSION_LATEST}\noid sha256:{SAMPLE_OID_HEX}&\nsize 177735\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::InvalidOidHash(_))
        ));
    }

    #[test]
    fn oid_without_a_type_is_malformed() {
        let s = format!("version {VERSION_LATEST}\noid {SAMPLE_OID_HEX}\nsize 12345\n");
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::MalformedOidValue(_))
        ));
    }

    // ---------- extensions ----------

    #[test]
    fn with_extensions_sorts_by_priority() {
        let ext = |name, priority| Extension::new(name, priority, Oid::EMPTY).unwrap();
        let p = Pointer::with_extensions(
            sha(SAMPLE_OID_HEX),
            5,
            vec![ext("c", 2), ext("a", 0), ext("b", 1)],
        );
        let names: Vec<&str> = p.extensions.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    /// Upstream only checks how an extension's name starts, so a name with
    /// `-`, `.` or `$` parses. Its extensions can have such names.
    #[test]
    fn ext_name_only_has_to_start_with_a_word_character() {
        for name in ["my-ext", "foo.bar", "a$b", "_x"] {
            let p = Pointer::with_extensions(
                sha(SAMPLE_OID_HEX),
                5,
                vec![Extension::new(name, 0, Oid::EMPTY).unwrap()],
            );
            let parsed = Pointer::parse(p.encode().as_bytes())
                .unwrap_or_else(|e| panic!("failed to parse {name:?}: {e:?}"));
            assert_eq!(parsed, p);
        }
    }

    /// `Extension::new` rejects what a pointer can't record.
    #[test]
    fn new_extension_rejects_what_does_not_parse_again() {
        assert_eq!(
            Extension::new("foo", 10, Oid::EMPTY),
            Err(ExtensionError::InvalidPriority(10))
        );
        for name in ["", "-x", "$x", "a b", "a\tb", "a\n"] {
            assert_eq!(
                Extension::new(name, 0, Oid::EMPTY),
                Err(ExtensionError::InvalidName(name.into())),
                "{name:?}"
            );
        }
    }

    // ---------- parse: extensions ----------

    #[test]
    fn ext_with_an_empty_name_is_malformed() {
        let s = format!(
            "version {VERSION_LATEST}\n\
             ext-0- sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(err, DecodeError::Malformed(_)), "got {err:?}");
    }

    #[test]
    fn ext_priority_over_9_is_malformed() {
        // ext-10-foo: priority must be a single digit (matches upstream regex).
        let s = format!(
            "version {VERSION_LATEST}\n\
             ext-10-foo sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(err, DecodeError::Malformed(_)), "got {err:?}");
    }

    #[test]
    fn ext_with_non_digit_priority_is_malformed() {
        let s = format!(
            "version {VERSION_LATEST}\n\
             ext-#-foo sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(err, DecodeError::Malformed(_)), "got {err:?}");
    }

    #[test]
    fn ext_with_non_word_name_is_malformed() {
        let s = format!(
            "version {VERSION_LATEST}\n\
             ext-0-$$$$ sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(err, DecodeError::Malformed(_)), "got {err:?}");
    }

    #[test]
    fn ext_bad_oid_is_malformed() {
        let s = format!(
            "version {VERSION_LATEST}\n\
             ext-0-foo sha256:boom\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::InvalidOidHash(_))
        ));
    }

    #[test]
    fn ext_bad_oid_type_is_malformed() {
        let s = format!(
            "version {VERSION_LATEST}\n\
             ext-0-foo boom:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::UnsupportedOidType(_))
        ));
    }

    #[test]
    fn duplicate_ext_priority_is_malformed() {
        let s = format!(
            "version {VERSION_LATEST}\n\
             ext-0-foo sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n\
             ext-0-bar sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\
             oid sha256:{SAMPLE_OID_HEX}\n\
             size 12345\n",
        );
        let err = Pointer::parse(s.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Malformed(MalformedReason::DuplicateExtensionPriority(0))
        ));
    }
}
