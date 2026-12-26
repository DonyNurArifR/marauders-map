//! Embedded JSON payloads (PLAN 4.6.1, 4.12.1 step 1). Owner: rust-extract.
//!
//! Three sources are read: the `__NEXT_DATA__` script (Next.js), the
//! `window.__NUXT__` assignment (Nuxt), and `SvelteKit` fetched-data scripts.
//! Every payload is parsed with `serde_json`, whose recursion limit applies.
//! Nothing here recurses on input depth.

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
}

impl Embedded {
    /// Finds and parses the embedded documents of a parsed page.
    ///
    /// # Errors
    /// [`Error::Extraction`] for a payload that is not valid JSON, or when the
    /// payloads together exceed the byte budget.
    pub(crate) fn find(doc: &Html) -> Result<Self, Error> {
        let mut out = Self::default();
        let mut budget = Budget(MAX_EMBEDDED_BYTES);
        for el in crate::dom::elements_outside_template(doc) {
            if el.value().name() != "script" {
                continue;
            }
            let id = el.value().attr("id");
            let sveltekit = el.value().attr("data-sveltekit-fetched").is_some();
            if id != Some("__NEXT_DATA__") && !sveltekit && !has_nuxt_marker(el) {
                continue;
            }
            let text = budget.take_text(el)?;
            if id == Some("__NEXT_DATA__") {
                let value = parse_json(&text, "__NEXT_DATA__")?;
                out.docs.push(EmbeddedDoc {
                    source: EmbeddedSource::NextData,
                    value,
                });
            } else if sveltekit {
                // data-b64 bodies are base64 and are not decoded in v1 (PLAN 4.12).
                if el.value().attr("data-b64").is_none() {
                    let value = sveltekit_document(&text)?;
                    out.docs.push(EmbeddedDoc {
                        source: EmbeddedSource::SvelteKit,
                        value,
                    });
                }
            } else if let Some(value) = nuxt_assignment(&text)? {
                out.docs.push(EmbeddedDoc {
                    source: EmbeddedSource::Nuxt,
                    value,
                });
            }
        }
        Ok(out)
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

fn parse_json(text: &str, what: &str) -> Result<Value, Error> {
    serde_json::from_str(text.trim())
        .map_err(|e| Error::Extraction(format!("{what} is not valid JSON: {e}")))
}

/// `SvelteKit` wraps each fetched response in an object with `status`,
/// `statusText`, `headers` and `body`. The document exposed is the response body parsed as JSON when it
/// is a JSON string, otherwise the wrapper itself.
fn sveltekit_document(text: &str) -> Result<Value, Error> {
    let envelope = parse_json(text, "SvelteKit fetched data")?;
    let body = envelope.get("body").and_then(Value::as_str);
    Ok(body
        .and_then(|b| serde_json::from_str::<Value>(b).ok())
        .unwrap_or(envelope))
}

/// The JSON value assigned to the first `window.__NUXT__ =` in `text`. Only a
/// literal JSON value is read: a payload that uses JavaScript-only syntax is
/// an extraction error. Trailing text after the value is ignored.
fn nuxt_assignment(text: &str) -> Result<Option<Value>, Error> {
    const MARK: &str = "window.__NUXT__";
    for (at, _) in text.match_indices(MARK) {
        let rest = text.get(at + MARK.len()..).unwrap_or_default().trim_start();
        let Some(literal) = rest.strip_prefix('=') else {
            continue;
        };
        let mut values =
            serde_json::Deserializer::from_str(literal.trim_start()).into_iter::<Value>();
        return match values.next() {
            Some(Ok(value)) => Ok(Some(value)),
            Some(Err(e)) => Err(Error::Extraction(format!(
                "window.__NUXT__ is not a JSON literal: {e}"
            ))),
            None => Err(Error::Extraction("window.__NUXT__ has no value".to_owned())),
        };
    }
    Ok(None)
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
        assert!(matches!(find(next), Err(Error::Extraction(_))));
        assert!(matches!(find(nuxt_broken), Err(Error::Extraction(_))));
    }

    #[test]
    fn missing_script_returns_none() {
        let found = find("<html><body><p>plain</p></body></html>").unwrap();
        assert!(found.is_empty());
        assert_eq!(found.lookup_pointer("/props"), None);
    }
}
