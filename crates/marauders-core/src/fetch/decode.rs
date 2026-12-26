//! Body decoding (PLAN 4.4.2): charset from the `Content-Type` parameter,
//! then from `<meta>` in the first 1024 bytes, then UTF-8. Invalid bytes are
//! replaced and reported.

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};

/// Warning when bytes were replaced with U+FFFD (4.4.2 step 4).
pub(crate) const LOSSY_WARNING: &str = "charset fell back to lossy UTF-8";

/// Bytes searched for a `<meta>` charset (4.4.2 step 2).
const META_WINDOW: usize = 1024;

/// Decoded text and any warnings it produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub(crate) text: String,
    pub(crate) warnings: Vec<String>,
}

/// The media type of a `Content-Type` value: lowercased, no parameters.
pub(crate) fn media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Decodes `body` using the charset rules of 4.4.2.
pub(crate) fn decode(body: &[u8], content_type: Option<&str>) -> Decoded {
    let encoding = header_charset(content_type)
        .or_else(|| meta_charset(body))
        .unwrap_or(UTF_8);
    let (text, _used, had_errors) = encoding.decode(body);
    let warnings = if had_errors {
        vec![LOSSY_WARNING.to_owned()]
    } else {
        Vec::new()
    };
    Decoded {
        text: text.into_owned(),
        warnings,
    }
}

fn label(raw: &str) -> Option<&'static Encoding> {
    let trimmed = raw.trim().trim_matches(['"', '\'']);
    Encoding::for_label(trimmed.as_bytes())
}

/// The `charset` parameter of a `Content-Type` value, if it names a known
/// encoding.
pub(crate) fn header_charset(content_type: Option<&str>) -> Option<&'static Encoding> {
    content_type?.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        if name.trim().eq_ignore_ascii_case("charset") {
            label(value)
        } else {
            None
        }
    })
}

/// The charset named by a `<meta>` tag within the first 1024 bytes. Covers
/// `<meta charset>` and `<meta http-equiv="Content-Type" content="...">`.
/// A UTF-16 declaration in a meta tag is read as UTF-8, as HTML requires.
pub(crate) fn meta_charset(body: &[u8]) -> Option<&'static Encoding> {
    let window = &body[..body.len().min(META_WINDOW)];
    let lower = String::from_utf8_lossy(window).to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower.get(from..).and_then(|rest| rest.find("<meta")) {
        let start = from + pos;
        let end = lower
            .get(start..)
            .and_then(|rest| rest.find('>'))
            .map_or(lower.len(), |e| start + e);
        if let Some(enc) = lower.get(start..end).and_then(charset_in_tag) {
            return Some(enc);
        }
        from = end.max(start + 1);
    }
    None
}

fn charset_in_tag(tag: &str) -> Option<&'static Encoding> {
    let idx = tag.find("charset")?;
    let rest = tag.get(idx + "charset".len()..)?.trim_start();
    let rest = rest
        .strip_prefix('=')?
        .trim_start()
        .trim_start_matches(['"', '\'']);
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let enc = Encoding::for_label(name.as_bytes())?;
    if enc == UTF_16LE || enc == UTF_16BE {
        Some(UTF_8)
    } else {
        Some(enc)
    }
}
