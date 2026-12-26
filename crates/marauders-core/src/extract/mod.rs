//! Extraction (PLAN 4.12 to 4.13). Owner: rust-extract.
//!
//! Field resolution (PLAN 4.12.1): a JSON path reads the embedded documents
//! (T3.3); a CSS selector reads the HTML; a field with no match is required
//! (error), optional with a default (the default), or optional without one
//! (listed in `missing_optional`). Fallback (4.14) is added in T3.5.

use serde_json::{Map, Value};
use url::Url;

use scraper::Html;

use crate::dom::parse_bounded;
use crate::error::Error;
use crate::extract::embedded_json::Embedded;
use crate::types::{ExtractSource, Extracted, FieldSpec, FieldType, Schema, Selector};

#[allow(dead_code, reason = "wired into extract_fields by T3.6")]
pub(crate) mod coerce;
#[allow(dead_code, reason = "wired into extract_fields by T3.6")]
pub(crate) mod embedded_json;
#[allow(dead_code, reason = "wired into extract_fields by T3.6")]
pub(crate) mod jsonpath;
#[allow(dead_code, reason = "called by the schema API in T3.6")]
pub(crate) mod schema;
#[allow(dead_code, reason = "wired into extract_fields by T3.6")]
pub(crate) mod selectors;

/// Extracts every field of `schema` from `html`. Warnings are logged with
/// `tracing` (see [`extract_with_warnings`]).
///
/// # Errors
/// See [`extract_with_warnings`].
#[allow(dead_code, reason = "called by the public extract API in T3.6")]
pub(crate) fn extract_fields(html: &str, url: &Url, schema: &Schema) -> Result<Extracted, Error> {
    extract_with_warnings(html, url, schema).map(|(extracted, _)| extracted)
}

/// [`extract_fields`] that also returns the warnings it raised (dropped list
/// items, optional fields that failed to coerce).
///
/// # Errors
/// [`Error::RequiredMissing`] for a required field with no match,
/// [`Error::Extraction`] for a required field that does not coerce, or a page
/// past the parse or text limits.
pub(crate) fn extract_with_warnings(
    html: &str,
    url: &Url,
    schema: &Schema,
) -> Result<(Extracted, Vec<String>), Error> {
    let doc = parse_bounded(html)
        .map_err(|e| Error::Extraction(format!("page exceeds parse limits: {e:?}")))?;
    let mut out = Extracted {
        url: url.clone(),
        fields: Map::new(),
        missing_optional: Vec::new(),
        source: ExtractSource::MainContent,
        fallback_used: Vec::new(),
    };
    let mut warnings = Vec::new();
    let mut embedded: Option<Embedded> = None;
    let (mut from_json, mut from_selector) = (false, false);
    for spec in &schema.fields {
        match resolve(&doc, url, spec, &mut embedded, &mut warnings)? {
            Attempt::Found(value, origin) => {
                match origin {
                    ExtractSource::EmbeddedJson => from_json = true,
                    _ => from_selector = true,
                }
                out.fields.insert(spec.name.clone(), value);
            }
            Attempt::Missing => absent(spec, &mut out)?,
            Attempt::Invalid(msg) => {
                if spec.required {
                    return Err(Error::Extraction(format!("field `{}`: {msg}", spec.name)));
                }
                warnings.push(format!("field `{}`: {msg}; treated as missing", spec.name));
                absent(spec, &mut out)?;
            }
        }
    }
    out.source = if from_json {
        ExtractSource::EmbeddedJson
    } else if from_selector {
        ExtractSource::Selector
    } else {
        ExtractSource::MainContent
    };
    for w in &warnings {
        tracing::warn!("{w}");
    }
    Ok((out, warnings))
}

/// What one field produced.
enum Attempt {
    Found(Value, ExtractSource),
    /// Nothing matched.
    Missing,
    /// Something matched but does not coerce to the field type.
    Invalid(String),
}

/// A field with no value: an error when required, else its default, else
/// listed as missing.
fn absent(spec: &FieldSpec, out: &mut Extracted) -> Result<(), Error> {
    if spec.required {
        return Err(Error::RequiredMissing(spec.name.clone()));
    }
    match &spec.default {
        Some(default) => {
            out.fields.insert(spec.name.clone(), default.clone());
        }
        None => out.missing_optional.push(spec.name.clone()),
    }
    Ok(())
}

fn resolve(
    doc: &Html,
    url: &Url,
    spec: &FieldSpec,
    embedded: &mut Option<Embedded>,
    warnings: &mut Vec<String>,
) -> Result<Attempt, Error> {
    match &spec.selector {
        Selector::Css(css) => css_field(doc, url, spec, css, warnings),
        Selector::JsonPath(path) => {
            // Parsed once per page, and only when a JSON field needs it (4.12.1).
            let found = match embedded {
                Some(found) => found,
                None => embedded.insert(Embedded::find(doc)?),
            };
            json_field(found, url, spec, path, warnings)
        }
        Selector::XPath(_) => Err(Error::Config(
            "xpath selectors are not supported in v1".to_owned(),
        )),
    }
}

/// A JSON path field. The first embedded document with a match is used.
/// A JSON path never falls back to HTML (4.12.1 step 3).
fn json_field(
    found: &Embedded,
    url: &Url,
    spec: &FieldSpec,
    path_text: &str,
    warnings: &mut Vec<String>,
) -> Result<Attempt, Error> {
    let path = jsonpath::parse(path_text)?;
    let mut matches: Vec<&Value> = Vec::new();
    let mut truncated = false;
    for doc in found.docs() {
        let (hits, cut) = jsonpath::eval(&path, &doc.value);
        if !hits.is_empty() {
            matches = hits;
            truncated = cut;
            break;
        }
    }
    if matches.is_empty() {
        return Ok(Attempt::Missing);
    }
    if truncated {
        warnings.push(format!(
            "field `{}`: more than {} matches, the rest were dropped",
            spec.name,
            jsonpath::MAX_WILDCARD_MATCHES
        ));
    }
    let origin = ExtractSource::EmbeddedJson;
    if let FieldType::List(inner) = &spec.kind {
        let mut items = Vec::with_capacity(matches.len());
        for value in matches {
            match coerce::json_value(inner, value, url) {
                Ok(Some(item)) => items.push(item),
                Ok(None) => {}
                Err(msg) => warnings.push(format!("field `{}`: dropped item ({msg})", spec.name)),
            }
        }
        return Ok(Attempt::Found(Value::Array(items), origin));
    }
    Ok(match coerce::json_value(&spec.kind, matches[0], url) {
        Ok(Some(value)) => Attempt::Found(value, origin),
        Ok(None) => Attempt::Missing,
        Err(msg) => Attempt::Invalid(msg),
    })
}

fn css_field(
    doc: &Html,
    url: &Url,
    spec: &FieldSpec,
    css: &str,
    warnings: &mut Vec<String>,
) -> Result<Attempt, Error> {
    let target = selectors::compile(css)?;
    let (elements, truncated) = selectors::matches(doc, &target)?;
    if elements.is_empty() {
        return Ok(Attempt::Missing);
    }
    if truncated {
        warnings.push(format!(
            "field `{}`: more than {} matches, the rest were dropped",
            spec.name,
            selectors::MAX_MATCHES
        ));
    }
    let mut work = 0_u64;
    let origin = ExtractSource::Selector;
    if let FieldType::List(inner) = &spec.kind {
        let mut items = Vec::with_capacity(elements.len());
        for el in elements {
            let raw = match &target.attr {
                Some(attr) => el.value().attr(attr).map(str::to_owned),
                None => Some(selectors::text_of(el, &mut work)?),
            };
            match raw.map(|r| coerce::scalar(inner, &r, url)) {
                Some(Ok(value)) => items.push(value),
                Some(Err(msg)) => {
                    warnings.push(format!("field `{}`: dropped item ({msg})", spec.name));
                }
                None => {
                    warnings.push(format!(
                        "field `{}`: dropped item (attribute missing)",
                        spec.name
                    ));
                }
            }
        }
        return Ok(Attempt::Found(Value::Array(items), origin));
    }
    let el = elements[0];
    let raw = match &target.attr {
        Some(attr) => match el.value().attr(attr) {
            Some(value) => value.to_owned(),
            None => return Ok(Attempt::Invalid(format!("attribute `{attr}` missing"))),
        },
        None => selectors::text_of(el, &mut work)?,
    };
    Ok(match coerce::scalar(&spec.kind, &raw, url) {
        Ok(value) => Attempt::Found(value, origin),
        Err(msg) => Attempt::Invalid(msg),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use url::Url;

    use super::extract_with_warnings;
    use crate::error::Error;
    use crate::types::{FieldSpec, FieldType, Schema, Selector};

    fn url() -> Url {
        Url::parse("https://shop.example/items/1").unwrap()
    }

    fn field(name: &str, css: &str, kind: FieldType, required: bool) -> FieldSpec {
        FieldSpec {
            name: name.to_owned(),
            selector: Selector::Css(css.to_owned()),
            kind,
            required,
            default: None,
            text_anchor: None,
        }
    }

    fn schema(fields: Vec<FieldSpec>) -> Schema {
        Schema {
            name: "product".to_owned(),
            fields,
        }
    }

    const PAGE: &str = r#"<html><body>
        <h1> Blue   Widget </h1>
        <span class="tag">1</span><span class="tag">x</span><span class="tag">3</span>
        </body></html>"#;

    #[test]
    fn required_missing_raises() {
        let s = schema(vec![field("price", ".price", FieldType::Float, true)]);
        let err = extract_with_warnings(PAGE, &url(), &s).unwrap_err();
        assert!(
            matches!(err, Error::RequiredMissing(ref n) if n == "price"),
            "{err:?}"
        );
    }

    #[test]
    fn optional_missing_listed() {
        let s = schema(vec![
            field("title", "h1", FieldType::Str, true),
            field("price", ".price", FieldType::Float, false),
        ]);
        let (out, _) = extract_with_warnings(PAGE, &url(), &s).unwrap();
        assert_eq!(out.missing_optional, vec!["price".to_owned()]);
        assert!(!out.fields.contains_key("price"));
        assert_eq!(out.fields.get("title"), Some(&json!("Blue Widget")));
    }

    #[test]
    fn default_used() {
        let mut price = field("price", ".price", FieldType::Float, false);
        price.default = Some(json!(null));
        let mut sku = field("sku", ".sku", FieldType::Str, false);
        sku.default = Some(json!("n/a"));
        let s = schema(vec![price, sku]);
        let (out, _) = extract_with_warnings(PAGE, &url(), &s).unwrap();
        assert_eq!(out.fields.get("price"), Some(&json!(null)));
        assert_eq!(out.fields.get("sku"), Some(&json!("n/a")));
        assert!(out.missing_optional.is_empty());
    }

    #[test]
    fn json_path_field_reads_embedded() {
        let page = r#"<html><body><script id="__NEXT_DATA__">{"props":{"pageProps":{"next":"/p/2"}}}</script><h1>T</h1></body></html>"#;
        let mut next = field("next", "", FieldType::Url, false);
        next.selector = Selector::JsonPath("$.props.pageProps.next".to_owned());
        let s = schema(vec![field("title", "h1", FieldType::Str, true), next]);
        let (out, _) = extract_with_warnings(page, &url(), &s).unwrap();
        assert_eq!(
            out.fields.get("next"),
            Some(&json!("https://shop.example/p/2"))
        );
        assert_eq!(out.source, crate::types::ExtractSource::EmbeddedJson);
    }

    #[test]
    fn list_drops_bad_items_with_warning() {
        let s = schema(vec![field(
            "tags",
            "span.tag",
            FieldType::List(Box::new(FieldType::Int)),
            false,
        )]);
        let (out, warnings) = extract_with_warnings(PAGE, &url(), &s).unwrap();
        assert_eq!(out.fields.get("tags"), Some(&json!([1, 3])));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("tags"), "{warnings:?}");
    }
}
