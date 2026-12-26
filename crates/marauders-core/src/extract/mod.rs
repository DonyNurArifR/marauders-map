//! Extraction (PLAN 4.12 to 4.14). Owner: rust-extract.
//!
//! Field resolution (PLAN 4.12.1): a JSON path reads the embedded documents
//! (T3.3); a CSS selector reads the HTML; a CSS field that matches nothing
//! uses the adaptive fallback (4.14); a field with no value is required
//! (error), optional with a default (the default), or optional without one
//! (listed in `missing_optional`). One [`Budget`] covers the whole call.

use serde_json::{Map, Value};
use url::Url;

use scraper::Html;

use crate::dom::parse_bounded;
use crate::error::Error;
use crate::extract::budget::{Budget, DEFAULT_BUDGET};
use crate::extract::embedded_json::Embedded;
use crate::extract::fallback::{Learning, Scan, Source, recover};
use crate::types::{
    ExtractSource, Extracted, FieldSpec, FieldType, Schema, Selector, SignatureStore,
};

pub(crate) mod budget;
pub(crate) mod coerce;
#[allow(dead_code, reason = "helpers for the T3.6 schema and API layer")]
pub(crate) mod embedded_json;
pub(crate) mod fallback;
pub(crate) mod jsonpath;
pub(crate) mod main_content;
pub(crate) mod schema;
#[allow(dead_code, reason = "helpers for the T3.6 schema and API layer")]
pub(crate) mod selectors;

/// Extracts every field of `schema` from `html`. `store`, when given, supplies
/// and keeps the signatures of `(schema.name, host of url)` (4.14). Warnings
/// are logged with `tracing`; they are not part of the result.
///
/// # Errors
/// [`Error::RequiredMissing`] for a required field with no match,
/// [`Error::Extraction`] for a required field that does not coerce, or a page
/// past the parse limits or the time budget. A store failure is a warning.
pub fn extract(
    html: &str,
    url: &Url,
    schema: &Schema,
    store: Option<&dyn SignatureStore>,
) -> Result<Extracted, Error> {
    extract_with_warnings(html, url, schema, store).map(|(extracted, _)| extracted)
}

/// The main content of `html` as plain text (PLAN 4.13): paragraphs are
/// separated by one blank line and `script`, `nav`, `header`, `footer`, `aside`,
/// `form` and hidden elements are left out.
///
/// # Errors
/// [`Error::Extraction`] for a page past the parse limits or the time budget.
pub fn main_content(html: &str) -> Result<String, Error> {
    let doc = parse_page(html)?;
    main_content::main_content(&doc, &Budget::new(DEFAULT_BUDGET))
}

/// [`extract`] that also returns the warnings it raised (dropped list items,
/// optional fields that failed to coerce, fallback hits).
///
/// # Errors
/// See [`extract`].
pub(crate) fn extract_with_warnings(
    html: &str,
    url: &Url,
    schema: &Schema,
    store: Option<&dyn SignatureStore>,
) -> Result<(Extracted, Vec<String>), Error> {
    let doc = parse_page(html)?;
    // The budget starts after the parse, which has its own limits (dom.rs).
    let budget = Budget::new(DEFAULT_BUDGET);
    let mut learning = Learning::open(store, &schema.name, url);
    let result = extract_doc(&doc, url, schema, &budget, &mut learning)?;
    learning.finish();
    Ok(result)
}

fn parse_page(html: &str) -> Result<Html, Error> {
    parse_bounded(html).map_err(|e| Error::Extraction(format!("page exceeds parse limits: {e:?}")))
}

/// Extracts from a parsed page within `budget`, which all fields share.
fn extract_doc(
    doc: &Html,
    url: &Url,
    schema: &Schema,
    budget: &Budget,
    learning: &mut Learning<'_>,
) -> Result<(Extracted, Vec<String>), Error> {
    let mut out = Extracted {
        url: url.clone(),
        fields: Map::new(),
        missing_optional: Vec::new(),
        source: ExtractSource::MainContent,
        fallback_used: Vec::new(),
    };
    let mut warnings = Vec::new();
    let mut embedded: Option<Embedded> = None;
    let mut scan = Scan::default();
    let (mut from_json, mut from_selector) = (false, false);
    for spec in &schema.fields {
        budget.check()?;
        let attempt = resolve(
            doc,
            url,
            spec,
            &mut embedded,
            &mut warnings,
            learning,
            budget,
        )?;
        let attempt = match attempt {
            Attempt::NoMatch => match recover(doc, url, spec, learning, &mut scan, budget)? {
                Some((value, strategy)) => {
                    push_warning(
                        &mut warnings,
                        format!(
                            "field `{}`: selector matched nothing; fallback `{strategy}` used",
                            spec.name
                        ),
                    );
                    out.fallback_used.push(spec.name.clone());
                    Attempt::Found(value, ExtractSource::Selector)
                }
                None => Attempt::Missing,
            },
            other => other,
        };
        match attempt {
            Attempt::Found(value, origin) => {
                match origin {
                    ExtractSource::EmbeddedJson => from_json = true,
                    _ => from_selector = true,
                }
                out.fields.insert(spec.name.clone(), value);
            }
            Attempt::Missing | Attempt::NoMatch => absent(spec, &mut out)?,
            Attempt::Invalid(msg) => {
                if spec.required {
                    return Err(Error::Extraction(format!("field `{}`: {msg}", spec.name)));
                }
                push_warning(
                    &mut warnings,
                    format!("field `{}`: {msg}; treated as missing", spec.name),
                );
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

/// Most warnings kept for one extraction. Later ones are counted, not stored.
const MAX_WARNINGS: usize = 100;

/// Records a warning, up to [`MAX_WARNINGS`]; one final line says more were dropped.
/// The type of a field as the schema writes it, for messages. Page values
/// never go into a message (PLAN 4.12.2, G31-style log hygiene).
fn type_label(kind: &FieldType) -> String {
    match kind {
        FieldType::Str => "str".to_owned(),
        FieldType::Int => "int".to_owned(),
        FieldType::Float => "float".to_owned(),
        FieldType::Bool => "bool".to_owned(),
        FieldType::Url => "url".to_owned(),
        FieldType::List(inner) => format!("list[{}]", type_label(inner)),
    }
}

/// The message for a value that does not coerce to a field's type.
fn invalid_message(kind: &FieldType) -> String {
    format!("value is not a valid {}", type_label(kind))
}

fn push_warning(warnings: &mut Vec<String>, message: String) {
    match warnings.len().cmp(&MAX_WARNINGS) {
        std::cmp::Ordering::Less => warnings.push(message),
        std::cmp::Ordering::Equal => {
            warnings.push(format!("further warnings suppressed after {MAX_WARNINGS}"));
        }
        std::cmp::Ordering::Greater => {}
    }
}

/// What one field produced.
enum Attempt {
    Found(Value, ExtractSource),
    /// A CSS selector matched no element: the fallback (4.14) may still resolve it.
    NoMatch,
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
    learning: &mut Learning<'_>,
    budget: &Budget,
) -> Result<Attempt, Error> {
    match &spec.selector {
        Selector::Css(css) => css_field(doc, url, spec, css, warnings, learning, budget),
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

fn css_field(
    doc: &Html,
    url: &Url,
    spec: &FieldSpec,
    css: &str,
    warnings: &mut Vec<String>,
    learning: &mut Learning<'_>,
    budget: &Budget,
) -> Result<Attempt, Error> {
    let target = selectors::compile(css)?;
    let (elements, truncated) = selectors::matches(doc, &target, budget)?;
    if elements.is_empty() {
        return Ok(Attempt::NoMatch);
    }
    if truncated {
        push_warning(
            warnings,
            format!(
                "field `{}`: more than {} matches, the rest were dropped",
                spec.name,
                selectors::MAX_MATCHES
            ),
        );
    }
    let mut work = 0_u64;
    let origin = ExtractSource::Selector;
    let first = elements[0];
    if let FieldType::List(inner) = &spec.kind {
        let mut items = Vec::with_capacity(elements.len());
        for el in elements {
            let raw = match &target.attr {
                Some(attr) => el.value().attr(attr).map(str::to_owned),
                None => Some(selectors::text_of(el, &mut work, budget)?),
            };
            match raw.map(|r| coerce::scalar(inner, &r, url)) {
                Some(Ok(value)) => items.push(value),
                Some(Err(_)) => {
                    // The coercion message quotes the page value: keep the type only.
                    push_warning(
                        warnings,
                        format!(
                            "field `{}`: dropped item (not a valid {})",
                            spec.name,
                            type_label(inner)
                        ),
                    );
                }
                None => {
                    push_warning(
                        warnings,
                        format!("field `{}`: dropped item (attribute missing)", spec.name),
                    );
                }
            }
        }
        if items.is_empty() {
            // Every item was dropped: no value, so a required field is missing.
            return Ok(Attempt::Missing);
        }
        learning.learn(&spec.name, first, Source::Primary, budget)?;
        return Ok(Attempt::Found(Value::Array(items), origin));
    }
    let el = elements[0];
    let raw = match &target.attr {
        Some(attr) => match el.value().attr(attr) {
            Some(value) => value.to_owned(),
            None => return Ok(Attempt::Invalid(format!("attribute `{attr}` missing"))),
        },
        None => selectors::text_of(el, &mut work, budget)?,
    };
    Ok(match coerce::scalar(&spec.kind, &raw, url) {
        Ok(value) => {
            learning.learn(&spec.name, el, Source::Primary, budget)?;
            Attempt::Found(value, origin)
        }
        Err(_) => Attempt::Invalid(invalid_message(&spec.kind)),
    })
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
        // A source that looked like a payload but did not parse may have held
        // the value: report that rather than a silent miss (PLAN 4.6.1).
        // A required field must not be silently lost, so it reports the
        // parse error. An optional field is listed as missing with a warning,
        // so one bad marker never fails the whole extraction.
        if !found.broken().is_empty() {
            let message = format!(
                "embedded JSON could not be read ({} source(s)) and none has `{path_text}`",
                found.broken().len()
            );
            if spec.required {
                return Err(Error::Extraction(message));
            }
            push_warning(warnings, format!("field `{}`: {message}", spec.name));
        }
        return Ok(Attempt::Missing);
    }
    if truncated {
        push_warning(
            warnings,
            format!(
                "field `{}`: more than {} matches, the rest were dropped",
                spec.name,
                jsonpath::MAX_WILDCARD_MATCHES
            ),
        );
    }
    let origin = ExtractSource::EmbeddedJson;
    if let FieldType::List(inner) = &spec.kind {
        // A list field takes the elements of an array match, and each other match as one item.
        let mut items = Vec::new();
        'matches: for value in matches {
            let candidates: Vec<&Value> = match value {
                Value::Array(elements) => elements.iter().collect(),
                other => vec![other],
            };
            for candidate in candidates {
                if items.len() == jsonpath::MAX_WILDCARD_MATCHES {
                    push_warning(
                        warnings,
                        format!(
                            "field `{}`: more than {} items, the rest were dropped",
                            spec.name,
                            jsonpath::MAX_WILDCARD_MATCHES
                        ),
                    );
                    break 'matches;
                }
                match coerce::json_value(inner, candidate, url) {
                    Ok(Some(item)) => items.push(item),
                    Ok(None) => {}
                    Err(_) => {
                        // The coercion message quotes the page value: keep the type only.
                        push_warning(
                            warnings,
                            format!(
                                "field `{}`: dropped item (not a valid {})",
                                spec.name,
                                type_label(inner)
                            ),
                        );
                    }
                }
            }
        }
        if items.is_empty() {
            return Ok(Attempt::Missing);
        }
        return Ok(Attempt::Found(Value::Array(items), origin));
    }
    Ok(match coerce::json_value(&spec.kind, matches[0], url) {
        Ok(Some(value)) => Attempt::Found(value, origin),
        Ok(None) => Attempt::Missing,
        Err(_) => Attempt::Invalid(invalid_message(&spec.kind)),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use url::Url;

    use super::extract_with_warnings as extract_inner;
    use crate::error::Error;
    use crate::extract::budget::Budget;
    use crate::extract::fallback::Learning;
    use crate::types::{Extracted, FieldSpec, FieldType, Schema, Selector};

    /// [`extract_with_warnings`](super::extract_with_warnings) without a store.
    fn extract_with_warnings(
        html: &str,
        url: &Url,
        schema: &Schema,
    ) -> Result<(Extracted, Vec<String>), Error> {
        extract_inner(html, url, schema, None)
    }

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

    fn run(page: &str, s: &Schema, budget: &Budget) -> Result<(), Error> {
        let doc = super::parse_page(page)?;
        let u = url();
        let mut learning = Learning::open(None, &s.name, &u);
        super::extract_doc(&doc, &u, s, budget, &mut learning).map(|_| ())
    }

    fn assert_over_budget(result: Result<(), Error>) {
        match result {
            Err(Error::Extraction(m)) => assert!(m.contains("time budget"), "{m}"),
            other => panic!("expected the time budget error, got {other:?}"),
        }
    }

    #[test]
    fn exhausted_budget_is_an_extraction_error() {
        let s = schema(vec![field("title", "h1", FieldType::Str, true)]);
        assert_over_budget(run(PAGE, &s, &Budget::checks(0)));
    }

    #[test]
    fn all_fields_share_one_budget() {
        let page = format!("<html><body>{}</body></html>", "<p>x</p>".repeat(100));
        let one = schema(vec![field("a", "p", FieldType::Str, true)]);
        let two = schema(vec![
            field("a", "p", FieldType::Str, true),
            field("b", "p", FieldType::Str, true),
        ]);
        // One field costs about a hundred checks; two cost about twice that.
        assert!(run(&page, &one, &Budget::checks(150)).is_ok());
        assert_over_budget(run(&page, &two, &Budget::checks(150)));
    }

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
    fn json_list_expands_array_matches() {
        let page =
            r#"<html><body><script id="__NEXT_DATA__">{"tags":["a","b"]}</script></body></html>"#;
        let mut tags = field("tags", "", FieldType::List(Box::new(FieldType::Str)), false);
        tags.selector = Selector::JsonPath("$.tags".to_owned());
        let (out, _) = extract_with_warnings(page, &url(), &schema(vec![tags])).unwrap();
        assert_eq!(out.fields.get("tags"), Some(&json!(["a", "b"])));
    }

    #[test]
    fn required_list_with_every_item_dropped_is_missing() {
        let page = r#"<html><body><span class="t">x</span><span class="t">y</span></body></html>"#;
        let s = schema(vec![field(
            "nums",
            "span.t",
            FieldType::List(Box::new(FieldType::Int)),
            true,
        )]);
        let err = extract_with_warnings(page, &url(), &s).unwrap_err();
        assert!(
            matches!(err, Error::RequiredMissing(ref n) if n == "nums"),
            "{err:?}"
        );
    }

    #[test]
    fn optional_list_all_dropped_uses_default() {
        let page = r#"<html><body><span class="t">x</span></body></html>"#;
        let mut nums = field(
            "nums",
            "span.t",
            FieldType::List(Box::new(FieldType::Int)),
            false,
        );
        nums.default = Some(json!([]));
        let (out, _) = extract_with_warnings(page, &url(), &schema(vec![nums])).unwrap();
        assert_eq!(out.fields.get("nums"), Some(&json!([])));
    }

    #[test]
    fn warnings_are_capped_and_echoes_clipped() {
        let long = "z".repeat(500);
        let items = format!(r#"<span class="t">{long}</span>"#).repeat(300);
        let page = format!("<html><body>{items}</body></html>");
        let s = schema(vec![field(
            "nums",
            "span.t",
            FieldType::List(Box::new(FieldType::Int)),
            false,
        )]);
        let (out, warnings) = extract_with_warnings(&page, &url(), &s).unwrap();
        assert_eq!(out.missing_optional, vec!["nums".to_owned()]);
        assert!(warnings.len() <= 101, "{}", warnings.len());
        assert!(warnings.iter().all(|w| w.len() < 300), "echo not clipped");
    }

    #[test]
    fn broken_source_is_warning_for_optional_field() {
        let page = "<html><body><script>// window.__NUXT__ = set by server\nvar s='window.__NUXT__=';</script><h1>T</h1></body></html>";
        let mut optional = field("price", "", FieldType::Float, false);
        optional.selector = Selector::JsonPath("$.price".to_owned());
        let mut required = optional.clone();
        required.required = true;
        let s = schema(vec![field("title", "h1", FieldType::Str, true), optional]);
        let (out, warnings) = extract_with_warnings(page, &url(), &s).unwrap();
        assert_eq!(out.fields.get("title"), Some(&json!("T")));
        assert_eq!(out.missing_optional, vec!["price".to_owned()]);
        assert!(warnings.iter().any(|w| w.contains("price")), "{warnings:?}");
        let s = schema(vec![required]);
        assert!(matches!(
            extract_with_warnings(page, &url(), &s),
            Err(Error::Extraction(_))
        ));
    }

    #[test]
    fn broken_source_surfaces_only_without_a_good_one() {
        let mut title = field("title", "", FieldType::Str, true);
        title.selector = Selector::JsonPath("$.data.title".to_owned());
        let broken = r#"<html><body><script>window.__NUXT__=(function(a){return a}("x"));</script></body></html>"#;
        let err = extract_with_warnings(broken, &url(), &schema(vec![title.clone()])).unwrap_err();
        assert!(matches!(err, Error::Extraction(_)), "{err:?}");
        let good = r#"<html><body><script id="__NEXT_DATA__">{"data":{"title":"T"}}</script><script>window.__NUXT__=(function(a){return a}("x"));</script></body></html>"#;
        let (out, _) = extract_with_warnings(good, &url(), &schema(vec![title])).unwrap();
        assert_eq!(out.fields.get("title"), Some(&json!("T")));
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
