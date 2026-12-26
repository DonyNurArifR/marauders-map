//! Embedded JSON payloads (PLAN 4.6.1, 4.12.1 step 1). Owner: rust-extract.
//!
//! Three sources are read: the `__NEXT_DATA__` script (Next.js), the
//! `window.__NUXT__` assignment (Nuxt), and `SvelteKit` fetched-data scripts.
//! Every payload is parsed with `serde_json`, whose recursion limit applies.
//! Nothing here recurses on input depth.
//!
//! A source that matches a marker but does not parse is recorded in
//! [`Embedded::broken`], not raised: it becomes an error only when no other
//! source has the requested path (see `extract::json_field`).

use scraper::Html;
use serde_json::Value;

use crate::error::Error;

/// Where an embedded document came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmbeddedSource {
    NextData,
    Nuxt,
    SvelteKit,
}

/// One parsed embedded document.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EmbeddedDoc {
    pub(crate) source: EmbeddedSource,
    pub(crate) value: Value,
}

/// Every embedded document of one page, in document order.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Embedded {
    docs: Vec<EmbeddedDoc>,
    /// Sources that matched a marker but did not parse, as messages without
    /// any payload text.
    broken: Vec<String>,
}

impl Embedded {
    /// Finds and parses the embedded documents of a parsed page.
    ///
    /// # Errors
    /// [`Error::Extraction`] only when the script text read exceeds the byte budget.
    pub(crate) fn find(doc: &Html) -> Result<Self, Error> {
        let mut out = Self::default();
        let mut budget = Budget(MAX_EMBEDDED_BYTES);
        for el in crate::dom::elements_outside_template(doc) {
            if el.value().name() != "script" {
                continue;
            }
            let is_next = el.value().attr("id") == Some("__NEXT_DATA__");
            let sveltekit = el.value().attr("data-sveltekit-fetched").is_some();
            // Nuxt payloads are read only from JavaScript scripts (see is_javascript).
            let nuxt_candidate = is_javascript(el.value().attr("type")) && has_nuxt_marker(el);
            if !is_next && !sveltekit && !nuxt_candidate {
                continue;
            }
            let text = budget.take_text(el)?;
            if is_next {
                match parse_json(&text, "__NEXT_DATA__") {
                    Ok(value) => out.docs.push(EmbeddedDoc {
                        source: EmbeddedSource::NextData,
                        value,
                    }),
                    Err(message) => out.broken.push(message),
                }
            } else if sveltekit {
                // data-b64 bodies are base64 and are not decoded in v1 (PLAN 4.12).
                if el.value().attr("data-b64").is_none() {
                    match sveltekit_document(&text) {
                        Ok(value) => out.docs.push(EmbeddedDoc {
                            source: EmbeddedSource::SvelteKit,
                            value,
                        }),
                        Err(message) => out.broken.push(message),
                    }
                }
            } else {
                match nuxt_assignments(&text) {
                    (Some(value), _) => out.docs.push(EmbeddedDoc {
                        source: EmbeddedSource::Nuxt,
                        value,
                    }),
                    (None, Some(message)) => out.broken.push(message),
                    (None, None) => {}
                }
            }
        }
        Ok(out)
    }

    /// Sources that matched a marker but did not parse. Errors only when no
    /// other source has the requested path.
    pub(crate) fn broken(&self) -> &[String] {
        &self.broken
    }

    /// The parsed documents, in document order.
    pub(crate) fn docs(&self) -> &[EmbeddedDoc] {
        &self.docs
    }

    /// True when the page has no embedded document.
    pub(crate) fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// The value at an RFC 6901 pointer in the first document that has it.
    pub(crate) fn lookup_pointer(&self, pointer: &str) -> Option<&Value> {
        self.docs.iter().find_map(|d| d.value.pointer(pointer))
    }
}

/// Total bytes of script text read for embedded JSON on one page.
const MAX_EMBEDDED_BYTES: usize = 16 * 1024 * 1024;

/// Byte budget shared by every embedded script of one page.
struct Budget(usize);

impl Budget {
    /// The text of one script element, charged to the budget.
    fn take_text(&mut self, el: scraper::ElementRef<'_>) -> Result<String, Error> {
        let mut text = String::new();
        for chunk in el.text() {
            if chunk.len() > self.0 {
                return Err(Error::Extraction(format!(
                    "embedded JSON exceeds {MAX_EMBEDDED_BYTES} bytes"
                )));
            }
            self.0 -= chunk.len();
            text.push_str(chunk);
        }
        Ok(text)
    }
}

fn has_nuxt_marker(el: scraper::ElementRef<'_>) -> bool {
    el.text().any(|t| t.contains("window.__NUXT__"))
}

/// True for a script that runs as JavaScript: no type, or a JavaScript MIME
/// type. `application/ld+json`, `application/json` and template types are not.
fn is_javascript(script_type: Option<&str>) -> bool {
    match script_type.map(|t| t.trim().to_ascii_lowercase()) {
        None => true,
        Some(t) => matches!(
            t.as_str(),
            "" | "text/javascript"
                | "application/javascript"
                | "text/ecmascript"
                | "application/ecmascript"
                | "module"
        ),
    }
}

fn parse_json(text: &str, what: &str) -> Result<Value, String> {
    serde_json::from_str(text.trim()).map_err(|e| format!("{what} is not valid JSON: {e}"))
}

/// `SvelteKit` wraps each fetched response in an object with `status`,
/// `statusText`, `headers` and `body`. The document exposed is the response
/// body parsed as JSON when it is a JSON string, otherwise the wrapper itself.
fn sveltekit_document(text: &str) -> Result<Value, String> {
    let envelope = parse_json(text, "SvelteKit fetched data")?;
    let body = envelope.get("body").and_then(Value::as_str);
    Ok(body
        .and_then(|b| serde_json::from_str::<Value>(b).ok())
        .unwrap_or(envelope))
}

/// The first JSON literal assigned to `window.__NUXT__` in `text`, and the
/// first failure. Only an assignment counts: `==`, `===` and `!=` do not, and
/// a right-hand side that is not a JSON literal (a JavaScript expression, an
/// IIFE) is a failure, with no payload in its message.
fn nuxt_assignments(text: &str) -> (Option<Value>, Option<String>) {
    const MARK: &str = "window.__NUXT__";
    let mut failure = None;
    for (at, _) in text.match_indices(MARK) {
        let rest = text.get(at + MARK.len()..).unwrap_or_default().trim_start();
        let Some(rhs) = rest.strip_prefix('=') else {
            continue;
        };
        if rhs.starts_with('=') {
            continue;
        }
        let mut values = serde_json::Deserializer::from_str(rhs.trim_start()).into_iter::<Value>();
        match values.next() {
            Some(Ok(value)) => return (Some(value), failure),
            _ => {
                failure.get_or_insert_with(|| "window.__NUXT__ is not a JSON literal".to_owned());
            }
        }
    }
    (None, failure)
}

#[cfg(test)]
mod tests {
    use super::Embedded;
    use crate::dom::parse_bounded;
    use crate::error::Error;

    fn find(html: &str) -> Result<Embedded, Error> {
        let doc = parse_bounded(html).expect("fixture parses within limits");
        Embedded::find(&doc)
    }

    #[test]
    fn next_data_props_extracted() {
        let html = r#"<html><body><script id="__NEXT_DATA__" type="application/json">
            {"props":{"pageProps":{"title":"Next title"}}}</script></body></html>"#;
        let found = find(html).unwrap();
        assert_eq!(
            found
                .lookup_pointer("/props/pageProps/title")
                .and_then(|v| v.as_str()),
            Some("Next title")
        );
    }

    #[test]
    fn nuxt_payload_extracted() {
        let html = r#"<html><body><script>window.__NUXT__={"data":{"title":"Nuxt title"}};</script></body></html>"#;
        let found = find(html).unwrap();
        assert_eq!(
            found.lookup_pointer("/data/title").and_then(|v| v.as_str()),
            Some("Nuxt title")
        );
    }

    #[test]
    fn sveltekit_data_extracted() {
        let html = r#"<html><body><script type="application/json" data-sveltekit-fetched data-url="/api/item">{"status":200,"statusText":"OK","headers":{},"body":"{\"title\":\"Svelte title\"}"}</script></body></html>"#;
        let found = find(html).unwrap();
        assert_eq!(
            found.lookup_pointer("/title").and_then(|v| v.as_str()),
            Some("Svelte title")
        );
    }

    #[test]
    fn broken_json_is_extraction_error_not_panic() {
        let next = r#"<html><body><script id="__NEXT_DATA__">{"props": </script></body></html>"#;
        let nuxt_broken = r#"<html><body><script>window.__NUXT__={"data":</script></body></html>"#;
        let next_found = find(next).unwrap();
        assert_eq!(next_found.broken().len(), 1);
        assert!(next_found.lookup_pointer("/props").is_none());
        assert_eq!(find(nuxt_broken).unwrap().broken().len(), 1);
    }

    #[test]
    fn script_that_only_mentions_marker_is_ignored() {
        let html = r#"<html><body><script type="application/ld+json">{"d":"window.__NUXT__={}"}</script><script>if(window.__NUXT__ === undefined){}if(window.__NUXT__ == 1){}</script><script id="__NEXT_DATA__">{"props":{"a":1}}</script></body></html>"#;
        let found = find(html).unwrap();
        assert!(found.broken().is_empty());
        assert_eq!(found.docs().len(), 1);
        assert_eq!(
            found.lookup_pointer("/props/a"),
            Some(&serde_json::json!(1))
        );
    }

    #[test]
    fn nuxt_assignment_that_is_not_a_literal_is_recorded_not_fatal() {
        let html = r#"<html><body><script>window.__NUXT__=(function(a){return {data:a}}("x"));</script><script>window.__NUXT__ = window.__NUXT__ || {};</script></body></html>"#;
        let found = find(html).unwrap();
        assert!(found.is_empty());
        assert_eq!(found.broken().len(), 2);
    }

    #[test]
    fn missing_script_returns_none() {
        let found = find("<html><body><p>plain</p></body></html>").unwrap();
        assert!(found.is_empty());
        assert_eq!(found.lookup_pointer("/props"), None);
    }
}
