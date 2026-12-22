//! Byte-faithful path string encoding, mirroring Bazel's `StringEncoding`.
//!
//! Bazel stores paths internally as "raw byte" strings where every `char` is one byte of the
//! on-disk name (Latin-1). Converting an OS path through [`std::path::Path::to_string_lossy`]
//! instead replaces non-UTF-8 bytes with U+FFFD, which silently changes artifact paths and
//! digests. These helpers convert losslessly in both directions.

use std::ffi::{OsStr, OsString};

/// Decodes raw bytes as ISO-8859-1: one `char` per byte (`StringEncoding.platformToInternal`).
pub fn latin1_from_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// Encodes a Latin-1 internal string back to raw bytes. Returns `None` if any `char` is above
/// U+00FF, i.e. the string is not a raw-byte string.
pub fn latin1_to_bytes(s: &str) -> Option<Vec<u8>> {
    s.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect()
}

/// Renders a path with `/` separators for display, manifests and string matching.
///
/// Equivalent to `p.to_string_lossy().replace('\\', "/")`: every `\` becomes `/` (also on Unix,
/// where it is a legal file-name character, which matches the pre-existing call sites) and
/// non-UTF-8 bytes become U+FFFD. Use [`os_str_to_internal`] where byte-faithful names matter.
pub fn slash_separated(p: &std::path::Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// Converts an OS string to Bazel's internal representation without loss.
///
/// Every byte of the name maps to one `char` (raw-byte string). On Unix those are the on-disk
/// bytes, so this always succeeds. On other platforms names are Unicode and, like Bazel, the
/// internal form is the UTF-8 bytes as Latin-1; `None` is returned for names that are not
/// valid Unicode (e.g. unpaired surrogates on Windows), which cannot be represented.
#[cfg(unix)]
pub fn os_str_to_internal(s: &OsStr) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    Some(latin1_from_bytes(s.as_bytes()))
}

#[cfg(not(unix))]
pub fn os_str_to_internal(s: &OsStr) -> Option<String> {
    s.to_str().map(|u| latin1_from_bytes(u.as_bytes()))
}

/// Inverse of [`os_str_to_internal`]. Returns `None` if `s` is not a raw-byte
/// string (or, on non-Unix platforms, not valid UTF-8 once decoded).
#[cfg(unix)]
pub fn internal_to_os_string(s: &str) -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;
    latin1_to_bytes(s).map(OsString::from_vec)
}

#[cfg(not(unix))]
pub fn internal_to_os_string(s: &str) -> Option<OsString> {
    String::from_utf8(latin1_to_bytes(s)?)
        .ok()
        .map(OsString::from)
}

#[cfg(test)]
mod tests {
    #[test]
    fn slash_separated_replaces_backslashes() {
        use std::path::Path;
        assert_eq!(super::slash_separated(Path::new("a\\b/c")), "a/b/c");
        assert_eq!(super::slash_separated(Path::new("/x/y")), "/x/y");
    }

    use super::*;

    #[test]
    fn latin1_roundtrips_all_bytes() {
        let all: Vec<u8> = (0..=255).collect();
        let s = latin1_from_bytes(&all);
        assert_eq!(s.chars().count(), 256);
        assert_eq!(latin1_to_bytes(&s).unwrap(), all);
    }

    #[test]
    fn non_latin1_string_is_rejected() {
        assert_eq!(latin1_to_bytes("\u{20ac}"), None);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_name_is_not_mangled() {
        use std::os::unix::ffi::OsStrExt;
        let name = OsStr::from_bytes(b"caf\xe9-\xff.txt");
        assert!(name.to_str().is_none());
        assert!(name.to_string_lossy().contains('\u{fffd}'));
        let internal = os_str_to_internal(name).unwrap();
        assert_eq!(internal, "caf\u{e9}-\u{ff}.txt");
        assert_eq!(internal_to_os_string(&internal).unwrap(), name);
    }

    #[cfg(unix)]
    #[test]
    fn utf8_name_becomes_one_char_per_byte() {
        // Bazel's internal form of "é" (UTF-8 C3 A9) is two chars, not one.
        let internal = os_str_to_internal(OsStr::new("\u{e9}")).unwrap();
        assert_eq!(internal, "\u{c3}\u{a9}");
        assert_eq!(
            internal_to_os_string(&internal).unwrap(),
            OsString::from("\u{e9}")
        );
    }
}
