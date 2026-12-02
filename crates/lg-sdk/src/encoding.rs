//! URL and XML encoding helpers shared by the client and the WebDAV bridge.
//!
//! Object names travel inside the URL path of `/v1/objects/{*name}`, and the
//! daemon percent-decodes that path before using it. Any byte outside the
//! RFC 3986 unreserved set must therefore be escaped, or it is reinterpreted on
//! the way: `#` starts a fragment, `?` a query, `%` an escape sequence. A name
//! such as `report#2` would otherwise silently address `report`.

use crate::error::{Error, Result};

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

/// Percent-encode one URL path segment.
///
/// Every byte outside the RFC 3986 unreserved set (`A-Z a-z 0-9 - . _ ~`),
/// including `/`, is written as `%XX`. Non-ASCII characters are encoded as
/// their UTF-8 bytes.
pub fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for &byte in segment.as_bytes() {
        if is_unreserved(byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX_UPPER[usize::from(byte >> 4)]));
            out.push(char::from(HEX_UPPER[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// Encode an object name for the `/v1/objects/{*name}` route.
///
/// `/` is kept as the segment separator and every segment is percent-encoded
/// with [`encode_path_segment`].
///
/// Names that a URL cannot carry faithfully are rejected instead of being sent:
/// the empty name, and `.` / `..` segments. URL parsers collapse dot segments,
/// even percent-encoded ones, so such a request would act on a different
/// object than the one named. The daemon rejects `..` segments anyway.
pub fn encode_object_path(name: &str) -> Result<String> {
    if name.is_empty() {
        return Err(Error::InvalidName {
            name: name.to_string(),
            reason: "object names must not be empty",
        });
    }
    let mut out = String::with_capacity(name.len() + name.len() / 4);
    for (index, segment) in name.split('/').enumerate() {
        if segment == "." || segment == ".." {
            return Err(Error::InvalidName {
                name: name.to_string(),
                reason: "object names may not contain '.' or '..' path segments",
            });
        }
        if index > 0 {
            out.push('/');
        }
        out.push_str(&encode_path_segment(segment));
    }
    Ok(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a URL path into a UTF-8 string.
///
/// Returns `None` for a malformed escape (a `%` not followed by two hex
/// digits) or when the decoded bytes are not valid UTF-8.
pub fn percent_decode_path(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%' {
            let high = bytes.get(index + 1).copied().and_then(hex_value)?;
            let low = bytes.get(index + 2).copied().and_then(hex_value)?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Escape text for an XML element body or attribute value.
///
/// The five XML special characters are escaped. Characters that XML 1.0
/// forbids outright (most C0 controls, U+FFFE, U+FFFF) cannot be represented
/// even as character references, so they are replaced with U+FFFD.
pub fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_escape_everything_but_unreserved() {
        assert_eq!(encode_path_segment("report#2"), "report%232");
        assert_eq!(encode_path_segment("a?b=c"), "a%3Fb%3Dc");
        assert_eq!(encode_path_segment("100%"), "100%25");
        assert_eq!(encode_path_segment("sp ace"), "sp%20ace");
        assert_eq!(encode_path_segment("plus+sign"), "plus%2Bsign");
        assert_eq!(encode_path_segment("a/b"), "a%2Fb");
        assert_eq!(encode_path_segment("ü"), "%C3%BC");
        assert_eq!(encode_path_segment("Az09-._~"), "Az09-._~");
    }

    #[test]
    fn object_paths_keep_separators_and_reject_dot_segments() {
        assert_eq!(
            encode_object_path("ünï/cødé").unwrap(),
            "%C3%BCn%C3%AF/c%C3%B8d%C3%A9"
        );
        assert_eq!(encode_object_path("dir/sub/file").unwrap(), "dir/sub/file");
        assert_eq!(encode_object_path("/lead").unwrap(), "/lead");
        assert_eq!(encode_object_path(".hidden/...").unwrap(), ".hidden/...");
        assert!(encode_object_path("").is_err());
        assert!(encode_object_path("a/./b").is_err());
        assert!(encode_object_path("a/../b").is_err());
        assert!(encode_object_path("..").is_err());
    }

    #[test]
    fn decode_inverts_encode() {
        for name in [
            "report#2",
            "a?b=c",
            "100%",
            "sp ace",
            "plus+sign",
            "ünï/cødé",
        ] {
            let encoded = encode_object_path(name).unwrap();
            assert_eq!(percent_decode_path(&encoded).as_deref(), Some(name));
        }
        assert_eq!(percent_decode_path("bad%2"), None);
        assert_eq!(percent_decode_path("bad%zz"), None);
        assert_eq!(percent_decode_path("%FF"), None);
    }

    #[test]
    fn xml_escape_handles_specials_and_forbidden_controls() {
        assert_eq!(
            xml_escape(r#"a&b<c>"d"'e"#),
            "a&amp;b&lt;c&gt;&quot;d&quot;&apos;e"
        );
        assert_eq!(xml_escape("bell\u{7}"), "bell\u{FFFD}");
    }
}
