//! The patterns upstream's wildmatch library rejects.
//!
//! Upstream drops a whole `.gitattributes` file when one of its patterns
//! fails to parse, such as `[[:space]]` with an unclosed character class.
//! Git itself accepts these patterns, and so does gix-glob, so this checks
//! them the way upstream's parser does.

/// The error upstream gives for `pattern`, or `None` if it parses.
pub(crate) fn pattern_error(pattern: &str) -> Option<String> {
    slash_escape(pattern).split('/').find_map(component_error)
}

/// Turn each backslash that doesn't escape one of `\[]*?#` into a slash,
/// as upstream does before parsing.
///
/// So every backslash left starts an escape with a character after it.
fn slash_escape(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next_if(|n| "\\[]*?#".contains(*n)) {
            Some(escaped) => {
                out.push(c);
                out.push(escaped);
            }
            None => out.push('/'),
        }
    }
    out
}

/// The POSIX classes upstream knows, as in `[[:alpha:]]`.
const CLASSES: [&str; 12] = [
    "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
    "upper", "xdigit",
];

/// Check one path component, between slashes.
fn component_error(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' => match group_len(&s[i..]) {
                Ok(len) => i += len,
                Err(e) => return Some(e),
            },
            _ => i += 1,
        }
    }
    None
}

/// The length of the bracket group at the start of `s`, through its `]`,
/// or the error upstream gives for it.
///
/// Like upstream, a `[:` inside the group looks for `:]` in the rest of
/// the component, and an unclosed group runs to the end.
fn group_len(s: &str) -> Result<usize, String> {
    let b = s.as_bytes();
    let mut i = 1;
    while i < b.len() {
        match b[i] {
            b'[' if b.get(i + 1) == Some(&b':') => {
                let Some(close) = s[i..].find(":]") else {
                    return Err("unclosed character class".into());
                };
                if close == 1 {
                    // `[:]` is a group with a literal `:`.
                    i += 2;
                    continue;
                }
                let name = s[i + 2..i + close].to_ascii_lowercase();
                if !CLASSES.contains(&name.as_str()) {
                    return Err(format!("wildmatch: unknown class: {name:?}"));
                }
                i += close + 2;
            }
            // A range needs an end. Upstream reads past the pattern here.
            b'-' if i + 1 >= b.len() => {
                let len = b.len();
                return Err(format!(
                    "runtime error: index out of range [{len}] with length {len}"
                ));
            }
            b'-' => i += 2,
            b'\\' => i += 2,
            b']' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    Ok(b.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_patterns_pass() {
        for p in [
            "*.dat",
            "file[[:space:]]name",
            "[!a-z]*.bin",
            "a[:]b",
            "dir/**/x[[:DIGIT:]]",
            "\\[literal",
            "unclosed[group",
        ] {
            assert_eq!(pattern_error(p), None, "{p}");
        }
    }

    #[test]
    fn upstream_errors_are_reported() {
        assert_eq!(
            pattern_error("file[[:space:]]with[[:space]]incomplete_class").as_deref(),
            Some("unclosed character class")
        );
        assert_eq!(
            pattern_error("file[[:space:]]with[[:invalid:]]class").as_deref(),
            Some("wildmatch: unknown class: \"invalid\"")
        );
    }

    /// Patterns checked against upstream's library, with the options it
    /// uses for attributes, and the panic each gives, if any.
    #[test]
    fn matches_upstream_on_edge_cases() {
        for (pattern, error) in [
            (
                "x[a-",
                Some("runtime error: index out of range [3] with length 3"),
            ),
            (
                "x[[:alpha:]-",
                Some("runtime error: index out of range [11] with length 11"),
            ),
            ("x[[:alpha", Some("unclosed character class")),
            (
                "a/[[:bogus:]]/b",
                Some("wildmatch: unknown class: \"bogus\""),
            ),
            ("[a-]b", None),
            ("a[[:]b", None),
            ("[]a]", None),
            ("[!]", None),
            ("x[\\", None),
            ("x[a\\]", None),
            ("trailing\\", None),
            // A backslash that escapes nothing is a slash.
            (
                "a\\b[[:bogus:]]",
                Some("wildmatch: unknown class: \"bogus\""),
            ),
            ("x\\[[:bogus:]]", None),
            ("[a\\b-", None),
            ("\\\\[[:space]]", Some("unclosed character class")),
            // A `[` without a `:` after it is a literal in a group.
            ("[a[b]", None),
            // So is the `[` that ends a range or follows a backslash.
            ("[a-[:x]", None),
            ("[a\\[:x]", None),
            // Each skip goes on from the right place.
            ("[xy[:]x[:bogus:]", None),
            (
                "[ab-x[:bogus:]]",
                Some("wildmatch: unknown class: \"bogus\""),
            ),
            (
                "[ab\\][:bogus:]]",
                Some("wildmatch: unknown class: \"bogus\""),
            ),
            // A group ends at its `]`.
            ("[a][:x", None),
        ] {
            assert_eq!(pattern_error(pattern).as_deref(), error, "{pattern}");
        }
    }

    #[test]
    fn classes_do_not_reach_across_slashes() {
        assert_eq!(
            pattern_error("a[[:space/x:]").as_deref(),
            Some("unclosed character class")
        );
    }
}
