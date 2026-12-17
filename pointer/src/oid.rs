use std::fmt;
use std::io::{self, Read, Write};
use std::str::FromStr;

use sha2::{Digest, Sha256};

/// A SHA-256 object identifier.
///
/// Displayed as 64 lowercase hex characters, the only form [`Oid::from_hex`]
/// accepts. With the `serde` feature, it serializes as that string.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Oid([u8; 32]);

impl Oid {
    /// The SHA-256 of empty input, and the OID of the [empty pointer].
    ///
    /// [empty pointer]: crate::Pointer::empty
    pub const EMPTY: Oid = Oid([
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ]);

    /// Build an OID from a SHA-256 hash.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The OID of `content`: its SHA-256.
    ///
    /// For content that isn't in memory, [`copy_and_hash`] reads it in
    /// pieces.
    pub fn digest(content: &[u8]) -> Self {
        Self(Sha256::digest(content).into())
    }

    /// Parse an OID from 64 lowercase hex characters.
    pub fn from_hex(s: &str) -> Result<Self, OidParseError> {
        // Past this check, each byte is one character.
        if let Some(c) = s.chars().find(|c| !c.is_ascii()) {
            return Err(OidParseError::InvalidCharacter(c));
        }
        if s.len() != 64 {
            return Err(OidParseError::InvalidLength(s.len()));
        }
        let mut out = [0u8; 32];
        let (pairs, _) = s.as_bytes().as_chunks::<2>();
        for (byte, &[hi, lo]) in out.iter_mut().zip(pairs) {
            *byte = (hex_digit(hi)? << 4) | hex_digit(lo)?;
        }
        Ok(Oid(out))
    }

    /// The hash as bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

fn hex_digit(b: u8) -> Result<u8, OidParseError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        // The spec requires lowercase.
        _ => Err(OidParseError::InvalidCharacter(b as char)),
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({self})")
    }
}

impl FromStr for Oid {
    type Err = OidParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Oid::from_hex(s)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for Oid {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for Oid {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(deserializer)?;
        Oid::from_hex(&hex).map_err(serde::de::Error::custom)
    }
}

/// Why [`Oid::from_hex`] failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum OidParseError {
    /// The input isn't 64 characters long.
    #[error("oid must be 64 hex characters, got {0}")]
    InvalidLength(usize),
    /// The input has a character other than `0-9` and `a-f`.
    #[error("oid contains invalid character {0:?} (must be lowercase 0-9a-f)")]
    InvalidCharacter(char),
}

/// Copy `reader` to `writer`, and return the [`Oid`] and size of what was
/// copied.
///
/// The content is read in pieces, so it needn't fit in memory. To only
/// hash it, pass [`io::sink`] as `writer`. `writer` isn't flushed.
///
/// ```
/// use git_lfs_pointer::{Oid, copy_and_hash};
///
/// let mut copy = Vec::new();
/// let (oid, size) = copy_and_hash(&mut &b"hello"[..], &mut copy).unwrap();
/// assert_eq!(oid, Oid::digest(b"hello"));
/// assert_eq!((size, copy.as_slice()), (5, &b"hello"[..]));
/// ```
pub fn copy_and_hash<R, W>(reader: &mut R, writer: &mut W) -> Result<(Oid, u64), CopyError>
where
    R: Read + ?Sized,
    W: Write + ?Sized,
{
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size: u64 = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CopyError::Read(e)),
        };
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n]).map_err(CopyError::Write)?;
        size += n as u64;
    }
    Ok((Oid(hasher.finalize().into()), size))
}

/// Why [`copy_and_hash`] failed: reading the input or writing the copy.
#[derive(Debug, thiserror::Error)]
pub enum CopyError {
    /// Reading the input failed.
    #[error("reading the input")]
    Read(#[source] io::Error),
    /// Writing the copy failed.
    #[error("writing the copy")]
    Write(#[source] io::Error),
}

impl CopyError {
    /// The operating system's error.
    pub fn io_error(&self) -> &io::Error {
        match self {
            Self::Read(e) | Self::Write(e) => e,
        }
    }

    /// The operating system's error, taken out.
    pub fn into_io_error(self) -> io::Error {
        match self {
            Self::Read(e) | Self::Write(e) => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_and_hash_matches_digest_across_buffers() {
        assert_eq!(Oid::digest(b""), Oid::EMPTY);
        let content: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let mut copy = Vec::new();
        let (oid, size) = copy_and_hash(&mut content.as_slice(), &mut copy).unwrap();
        assert_eq!(oid, Oid::digest(&content));
        assert_eq!(size, content.len() as u64);
        assert_eq!(copy, content);
    }

    /// A failing reader or writer is told apart, so the caller can say
    /// which side failed.
    #[test]
    fn copy_and_hash_says_which_side_failed() {
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read"))
            }
        }
        impl Write for Failing {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("write"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let read = copy_and_hash(&mut Failing, &mut Vec::new()).unwrap_err();
        assert!(matches!(read, CopyError::Read(_)), "{read:?}");
        let write = copy_and_hash(&mut &b"x"[..], &mut Failing).unwrap_err();
        assert!(matches!(write, CopyError::Write(_)), "{write:?}");
    }

    #[test]
    fn copy_and_hash_retries_interrupted_reads() {
        struct InterruptedOnce<'a>(bool, &'a [u8]);
        impl Read for InterruptedOnce<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !std::mem::replace(&mut self.0, true) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.1.read(buf)
            }
        }
        let (oid, size) =
            copy_and_hash(&mut InterruptedOnce(false, b"hello"), &mut io::sink()).unwrap();
        assert_eq!((oid, size), (Oid::digest(b"hello"), 5));
    }

    #[test]
    fn bytes_are_the_sha256() {
        let expected: [u8; 32] = Sha256::digest(b"hello").into();
        assert_eq!(Oid::digest(b"hello").as_bytes(), &expected);
    }

    #[test]
    fn debug_shows_the_hex() {
        assert_eq!(
            format!("{:?}", Oid::EMPTY),
            "Oid(e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855)"
        );
    }

    #[test]
    fn empty_is_the_hash_of_empty_input() {
        assert_eq!(
            Oid::EMPTY.to_string(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn round_trip_hex() {
        let hex = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
        let oid = Oid::from_hex(hex).unwrap();
        assert_eq!(oid.to_string(), hex);
    }

    #[test]
    fn rejects_wrong_length() {
        assert_eq!(Oid::from_hex(""), Err(OidParseError::InvalidLength(0)));
        assert_eq!(Oid::from_hex("abc"), Err(OidParseError::InvalidLength(3)));
        assert_eq!(
            Oid::from_hex(&"a".repeat(63)),
            Err(OidParseError::InvalidLength(63))
        );
        assert_eq!(
            Oid::from_hex(&"a".repeat(65)),
            Err(OidParseError::InvalidLength(65))
        );
    }

    #[test]
    fn rejects_uppercase() {
        // The spec requires lowercase.
        let upper = "4D7A214614AB2935C943F9E0FF69D22EADBB8F32B1258DAAA5E2CA24D17E2393";
        assert_eq!(
            Oid::from_hex(upper),
            Err(OidParseError::InvalidCharacter('D'))
        );
    }

    #[test]
    fn rejects_non_hex() {
        let mut bad = "a".repeat(63);
        bad.push('z');
        assert_eq!(
            Oid::from_hex(&bad),
            Err(OidParseError::InvalidCharacter('z'))
        );

        let trailing_amp = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393&"; // 65 chars
        assert_eq!(
            Oid::from_hex(trailing_amp),
            Err(OidParseError::InvalidLength(65))
        );
    }

    /// A character outside ASCII is reported whole, not as one of its
    /// bytes, whatever the input's length.
    #[test]
    fn rejects_non_ascii() {
        let bad = format!("{}é", "a".repeat(62));
        assert_eq!(bad.len(), 64);
        assert_eq!(
            Oid::from_hex(&bad),
            Err(OidParseError::InvalidCharacter('é'))
        );
        assert_eq!(
            Oid::from_hex("é"),
            Err(OidParseError::InvalidCharacter('é'))
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serializes_as_its_hex_string() {
        let hex = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
        let json = format!("\"{hex}\"");
        let oid: Oid = serde_json::from_str(&json).unwrap();
        assert_eq!(oid.to_string(), hex);
        assert_eq!(serde_json::to_string(&oid).unwrap(), json);
        let err = serde_json::from_str::<Oid>("\"abc\"").unwrap_err();
        assert!(err.to_string().contains("64 hex characters"), "{err}");
    }

    #[test]
    fn from_str_works() {
        let hex = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
        let oid: Oid = hex.parse().unwrap();
        assert_eq!(oid.to_string(), hex);
    }
}
