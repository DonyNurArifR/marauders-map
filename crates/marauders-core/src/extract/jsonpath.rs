//! JSON path subset (PLAN 4.12.3). Owner: rust-extract.
//!
//! Supported: `$`, `.name`, `['name']`, `[n]`, `[*]`. Filters, recursive
//! descent (`..`), slices and every other syntax are refused at schema load
//! (see `schema.rs`). A path is at most 512 bytes and 32 segments. A wildcard
//! yields at most [`MAX_WILDCARD_MATCHES`] values per field.

use serde_json::Value;

use crate::error::Error;

/// Longest path accepted, in bytes.
pub(crate) const MAX_PATH_BYTES: usize = 512;
/// Most segments in one path.
pub(crate) const MAX_SEGMENTS: usize = 32;
/// Values a wildcard may collect for one field.
pub(crate) const MAX_WILDCARD_MATCHES: usize = 10_000;

/// One step of a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Segment {
    Key(String),
    Index(usize),
    Wildcard,
}

/// A parsed path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsonPath {
    pub(crate) segments: Vec<Segment>,
}

/// Parses a path in the supported subset.
///
/// # Errors
/// [`Error::Config`] for unsupported or malformed syntax, or a path past the
/// length or segment limit.
pub(crate) fn parse(text: &str) -> Result<JsonPath, Error> {
    if text.len() > MAX_PATH_BYTES {
        return Err(Error::Config(format!(
            "json_path longer than {MAX_PATH_BYTES} bytes"
        )));
    }
    let Some(mut rest) = text.strip_prefix('$') else {
        return Err(Error::Config(format!(
            "json_path `{text}` must start with `$`"
        )));
    };
    let mut segments = Vec::new();
    while !rest.is_empty() {
        if segments.len() >= MAX_SEGMENTS {
            return Err(Error::Config(format!(
                "json_path has more than {MAX_SEGMENTS} segments"
            )));
        }
        let (segment, tail) = if let Some(after) = rest.strip_prefix('.') {
            let len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if len == 0 {
                return Err(unsupported(text));
            }
            (Segment::Key(after[..len].to_owned()), &after[len..])
        } else if let Some(inner) = rest.strip_prefix('[') {
            let close = inner.find(']').ok_or_else(|| unsupported(text))?;
            let (body, tail) = (&inner[..close], &inner[close + 1..]);
            let segment = if body == "*" {
                Segment::Wildcard
            } else if let Some(name) = body
                .strip_prefix('\'')
                .and_then(|b| b.strip_suffix('\''))
                .filter(|n| !n.is_empty() && !n.contains(['\'', '\\', '[', ']']))
            {
                Segment::Key(name.to_owned())
            } else if is_index(body) {
                Segment::Index(body.parse().map_err(|_| unsupported(text))?)
            } else {
                return Err(unsupported(text));
            };
            (segment, tail)
        } else {
            return Err(unsupported(text));
        };
        segments.push(segment);
        rest = tail;
    }
    Ok(JsonPath { segments })
}

fn is_index(body: &str) -> bool {
    !body.is_empty()
        && body.bytes().all(|b| b.is_ascii_digit())
        && (body == "0" || !body.starts_with('0'))
        && body.len() <= 9
}

fn unsupported(text: &str) -> Error {
    Error::Config(format!(
        "json_path `{text}` uses syntax outside the supported subset"
    ))
}

/// Evaluates `path` against `root`. Returns the matches and whether a
/// wildcard stopped at [`MAX_WILDCARD_MATCHES`].
pub(crate) fn eval<'v>(path: &JsonPath, root: &'v Value) -> (Vec<&'v Value>, bool) {
    let mut current: Vec<&'v Value> = vec![root];
    let mut truncated = false;
    for segment in &path.segments {
        let mut next: Vec<&'v Value> = Vec::new();
        for value in current {
            match segment {
                Segment::Key(key) => next.extend(value.get(key.as_str())),
                Segment::Index(i) => next.extend(value.get(*i)),
                Segment::Wildcard => {
                    let children: Box<dyn Iterator<Item = &'v Value>> = match value {
                        Value::Array(items) => Box::new(items.iter()),
                        Value::Object(map) => Box::new(map.values()),
                        _ => Box::new(std::iter::empty()),
                    };
                    for child in children {
                        if next.len() == MAX_WILDCARD_MATCHES {
                            truncated = true;
                            break;
                        }
                        next.push(child);
                    }
                }
            }
        }
        current = next;
    }
    (current, truncated)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{MAX_WILDCARD_MATCHES, Segment, eval, parse};
    use crate::error::Error;

    #[test]
    fn jsonpath_dot_and_index() {
        let doc = json!({"props": {"pageProps": {"items": [{"name": "a"}, {"name": "b"}]}}});
        let path = parse("$.props.pageProps.items[1].name").unwrap();
        let (found, truncated) = eval(&path, &doc);
        assert!(!truncated);
        assert_eq!(found, vec![&json!("b")]);
        let quoted = parse("$['props']['pageProps']").unwrap();
        assert_eq!(eval(&quoted, &doc).0.len(), 1);
        assert_eq!(parse("$").unwrap().segments, Vec::<Segment>::new());
    }

    #[test]
    fn jsonpath_wildcard() {
        let doc = json!({"items": [{"p": 1}, {"p": 2}, {"p": 3}]});
        let path = parse("$.items[*].p").unwrap();
        assert_eq!(eval(&path, &doc).0, vec![&json!(1), &json!(2), &json!(3)]);
        let big = json!((0..(MAX_WILDCARD_MATCHES + 5)).collect::<Vec<_>>());
        let (found, truncated) = eval(&parse("$[*]").unwrap(), &big);
        assert_eq!(found.len(), MAX_WILDCARD_MATCHES);
        assert!(truncated);
    }

    #[test]
    fn jsonpath_rejects_filter() {
        for bad in [
            "$[?(@.a)]",
            "$..a",
            "$[0:2]",
            "a.b",
            "$.a b",
            "$[-1]",
            "$[01]",
            "$.a..b",
        ] {
            assert!(matches!(parse(bad), Err(Error::Config(_))), "{bad}");
        }
        let long = format!("$.{}", "a".repeat(super::MAX_PATH_BYTES));
        assert!(matches!(parse(&long), Err(Error::Config(_))));
    }
}
