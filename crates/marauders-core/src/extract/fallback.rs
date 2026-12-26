//! Adaptive selector fallback and learned signatures (PLAN 4.14). Owner: rust-extract.
//!
//! When a `Css` field matches nothing, two strategies run in order: the text
//! anchor (a label such as `Price:` whose next element sibling holds the value)
//! and the saved attribute signature (`data-testid="price"` and the like). A
//! `JsonPath` field never uses this (G63). Every successful primary match and
//! every fallback hit teaches a [`Signature`] for the field; the signatures of
//! one schema and host are saved at the end of a successful extraction.

use scraper::{ElementRef, Html};
use serde_json::Value;
use url::Url;

use crate::dom::elements_outside_template;
use crate::error::Error;
use crate::extract::budget::Budget;
use crate::extract::coerce;
use crate::extract::main_content::visible_elements;
use crate::extract::selectors;
use crate::types::{FieldSpec, FieldType, Selector, Signature, SignatureStore, Signatures};

/// Attributes that identify an element when learning, first present wins (4.14).
pub(crate) const LEARN_ATTRS: [&str; 6] = [
    "data-testid",
    "data-test",
    "data-qa",
    "id",
    "name",
    "itemprop",
];

/// Longest page-derived attribute value kept in a signature, in bytes.
pub(crate) const MAX_SIGNATURE_VALUE: usize = 256;

/// Longest learned text anchor, in characters (4.14: 1 to 40).
const MAX_ANCHOR_CHARS: usize = 40;

/// The signatures of one schema and host, and what this extraction changed.
pub(crate) struct Learning<'a> {
    store: Option<&'a dyn SignatureStore>,
    schema: String,
    host: String,
    loaded: Signatures,
    current: Signatures,
}

impl<'a> Learning<'a> {
    /// Loads the signatures for `schema` and the host of `url`. A store that
    /// cannot be read is a warning, and learning starts empty (G62).
    pub(crate) fn open(store: Option<&'a dyn SignatureStore>, schema: &str, url: &Url) -> Self {
        let host = url.host_str().unwrap_or_default().to_owned();
        let loaded = match store.map(|s| s.load(schema, &host)) {
            Some(Ok(Some(sigs))) => sigs,
            Some(Err(e)) => {
                tracing::warn!("signatures could not be read, starting empty: {e}");
                Signatures(std::collections::BTreeMap::new())
            }
            _ => Signatures(std::collections::BTreeMap::new()),
        };
        Self {
            store,
            schema: schema.to_owned(),
            host,
            current: loaded.clone(),
            loaded,
        }
    }

    /// The signature saved for `field`, if any.
    pub(crate) fn saved(&self, field: &str) -> Option<&Signature> {
        self.current.0.get(field)
    }

    /// Learns the signature of `field` from the element it matched.
    pub(crate) fn learn(
        &mut self,
        field: &str,
        el: ElementRef<'_>,
        budget: &Budget,
        work: &mut u64,
    ) -> Result<(), Error> {
        if let Some(sig) = signature_of(el, budget, work)? {
            self.current.0.insert(field.to_owned(), sig);
        }
        Ok(())
    }

    /// Saves the signatures if this extraction changed them. A failed write is
    /// a warning, never an error (G62).
    pub(crate) fn finish(self) {
        let Some(store) = self.store else {
            return;
        };
        if self.current == self.loaded {
            return;
        }
        if let Err(e) = store.save(&self.schema, &self.host, &self.current) {
            tracing::warn!("signatures could not be written: {e}");
        }
    }
}

/// The signature of one element: the first identity attribute present (only
/// when its value fits [`MAX_SIGNATURE_VALUE`]) and the previous element
/// sibling's text when it is 1 to 40 characters.
fn signature_of(
    el: ElementRef<'_>,
    budget: &Budget,
    work: &mut u64,
) -> Result<Option<Signature>, Error> {
    let identity = LEARN_ATTRS.iter().find_map(|name| {
        el.value()
            .attr(name)
            .filter(|v| !v.is_empty())
            .map(|v| (*name, v))
    });
    let (attr_name, attr_value) = match identity {
        Some((name, value)) if value.len() <= MAX_SIGNATURE_VALUE => {
            (Some(name.to_owned()), Some(value.to_owned()))
        }
        _ => (None, None),
    };
    let text_anchor = match el.prev_siblings().find_map(ElementRef::wrap) {
        Some(prev) => {
            let text = selectors::text_of(prev, work, budget)?;
            (1..=MAX_ANCHOR_CHARS)
                .contains(&text.chars().count())
                .then_some(text)
        }
        None => None,
    };
    if attr_name.is_none() && text_anchor.is_none() {
        return Ok(None);
    }
    Ok(Some(Signature {
        text_anchor,
        attr_name,
        attr_value,
    }))
}

/// Element lists of one page, built on first use and shared by the fields.
#[derive(Default)]
pub(crate) struct Scan<'a> {
    visible: Option<Vec<ElementRef<'a>>>,
    everything: Option<Vec<ElementRef<'a>>>,
}

impl<'a> Scan<'a> {
    /// The elements that survive the drop rules, in document order.
    pub(crate) fn visible(
        &mut self,
        doc: &'a Html,
        budget: &Budget,
    ) -> Result<&[ElementRef<'a>], Error> {
        if self.visible.is_none() {
            self.visible = Some(visible_elements(doc, budget)?);
        }
        Ok(self.visible.as_deref().unwrap_or_default())
    }

    /// Every element outside `template` content, in document order.
    fn everything(&mut self, doc: &'a Html) -> &[ElementRef<'a>] {
        self.everything
            .get_or_insert_with(|| elements_outside_template(doc))
    }
}

/// Tries the fallback strategies for a `Css` field that matched nothing.
///
/// Returns the value and the strategy name (`text_anchor` or `attribute`) on a
/// hit, after learning the hit element. `None` when no strategy applies.
///
/// # Errors
/// [`Error::Extraction`] when the time budget is used up.
pub(crate) fn recover<'a>(
    doc: &'a Html,
    url: &Url,
    spec: &FieldSpec,
    learning: &mut Learning<'_>,
    scan: &mut Scan<'a>,
    budget: &Budget,
) -> Result<Option<(Value, &'static str)>, Error> {
    let Selector::Css(css) = &spec.selector else {
        return Ok(None);
    };
    if matches!(spec.kind, FieldType::List(_)) {
        return Ok(None);
    }
    let target = selectors::compile(css)?;
    let saved = learning.saved(&spec.name).cloned();
    let mut work = 0_u64;

    // Strategy 1: the text anchor. The saved one wins over the configured one.
    let anchor = saved
        .as_ref()
        .and_then(|s| s.text_anchor.clone())
        .or_else(|| spec.text_anchor.clone());
    if let Some(label) = anchor
        && let Some(hit) = by_anchor(scan.visible(doc, budget)?, &label, budget)?
        && let Some(value) = value_of(hit, target.attr.as_deref(), &mut work, budget)?
            .and_then(|raw| coerce::scalar(&spec.kind, &raw, url).ok())
    {
        learning.learn(&spec.name, hit, budget, &mut work)?;
        return Ok(Some((value, "text_anchor")));
    }

    // Strategy 2: the saved attribute signature, compared directly (no CSS built).
    if let Some(sig) = &saved
        && let (Some(name), Some(wanted)) = (sig.attr_name.as_deref(), sig.attr_value.as_deref())
        && LEARN_ATTRS.contains(&name)
        && let Some(hit) = by_attribute(scan.everything(doc), name, wanted, budget)?
        && let Some(value) = value_of(hit, target.attr.as_deref(), &mut work, budget)?
            .and_then(|raw| coerce::scalar(&spec.kind, &raw, url).ok())
    {
        learning.learn(&spec.name, hit, budget, &mut work)?;
        return Ok(Some((value, "attribute")));
    }
    Ok(None)
}

/// The element after the one unique visible element whose own text equals
/// `label` (whitespace collapsed). No match, several matches or no next
/// element sibling yield `None`.
fn by_anchor<'a>(
    visible: &[ElementRef<'a>],
    label: &str,
    budget: &Budget,
) -> Result<Option<ElementRef<'a>>, Error> {
    let wanted = squash(label);
    if wanted.is_empty() {
        return Ok(None);
    }
    let mut found: Option<ElementRef<'a>> = None;
    for &el in visible {
        budget.check()?;
        if own_text(el).is_some_and(|text| text == wanted) {
            if found.is_some() {
                return Ok(None);
            }
            found = Some(el);
        }
    }
    Ok(found.and_then(|label_el| label_el.next_siblings().find_map(ElementRef::wrap)))
}

/// The first element, in document order, whose attribute `name` equals `value`.
fn by_attribute<'a>(
    everything: &[ElementRef<'a>],
    name: &str,
    value: &str,
    budget: &Budget,
) -> Result<Option<ElementRef<'a>>, Error> {
    for &el in everything {
        budget.check()?;
        if el.value().attr(name) == Some(value) {
            return Ok(Some(el));
        }
    }
    Ok(None)
}

/// The text of the element's own text nodes, whitespace collapsed. `None`
/// when it has no text node, so most elements cost no allocation.
fn own_text(el: ElementRef<'_>) -> Option<String> {
    let mut raw: Option<String> = None;
    for child in el.children() {
        if let Some(text) = child.value().as_text() {
            raw.get_or_insert_with(String::new).push_str(text);
        }
    }
    raw.map(|text| squash(&text))
}

/// The attribute value when the selector reads one, else the element text.
fn value_of(
    el: ElementRef<'_>,
    attr: Option<&str>,
    work: &mut u64,
    budget: &Budget,
) -> Result<Option<String>, Error> {
    match attr {
        Some(name) => Ok(el.value().attr(name).map(str::to_owned)),
        None => selectors::text_of(el, work, budget).map(Some),
    }
}

fn squash(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, PoisonError};

    use url::Url;

    use crate::error::Error;
    use crate::extract::extract_with_warnings;
    use crate::types::{
        CacheError, FieldSpec, FieldType, Schema, Selector, SignatureStore, Signatures,
    };

    /// In-memory store that counts saves.
    #[derive(Default)]
    struct MemStore {
        data: Mutex<HashMap<(String, String), Signatures>>,
        saves: AtomicUsize,
    }

    impl SignatureStore for MemStore {
        fn load(&self, schema: &str, host: &str) -> Result<Option<Signatures>, CacheError> {
            let data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
            Ok(data.get(&(schema.to_owned(), host.to_owned())).cloned())
        }

        fn save(&self, schema: &str, host: &str, sigs: &Signatures) -> Result<(), CacheError> {
            self.saves.fetch_add(1, Ordering::SeqCst);
            let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
            data.insert((schema.to_owned(), host.to_owned()), sigs.clone());
            Ok(())
        }
    }

    fn url() -> Url {
        Url::parse("https://shop.example/items/1").unwrap()
    }

    fn price_schema(anchor: Option<&str>) -> Schema {
        Schema {
            name: "product".to_owned(),
            fields: vec![FieldSpec {
                name: "price".to_owned(),
                selector: Selector::Css(".price".to_owned()),
                kind: FieldType::Float,
                required: true,
                default: None,
                text_anchor: anchor.map(str::to_owned),
            }],
        }
    }

    /// The page as first published: the price has a class and a test id.
    const FIRST: &str = r#"<html><body><div><span>Price:</span>
        <span class="price" data-testid="price">12.50</span></div></body></html>"#;

    /// After a redesign: the class is gone, the label and test id remain.
    const RENAMED: &str = r#"<html><body><div><span>Price:</span>
        <span class="cost-v2">19.99</span></div></body></html>"#;

    /// Only the test id survives: no label in the page.
    const NO_LABEL: &str = r#"<html><body><div>
        <em class="cost-v2" data-testid="price">19.99</em></div></body></html>"#;

    #[test]
    fn text_anchor_fallback_resolves_renamed_class() {
        let store = MemStore::default();
        let schema = price_schema(Some("Price:"));
        let (first, _) = extract_with_warnings(FIRST, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(first.fallback_used, Vec::<String>::new());
        let (out, _) = extract_with_warnings(RENAMED, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!(19.99)));
        assert_eq!(out.fallback_used, vec!["price".to_owned()]);
    }

    #[test]
    fn anchor_without_unique_match_resolves_nothing() {
        let page = r"<html><body><div><span>Price:</span><b>1</b></div>
            <div><span>Price:</span><b>2</b></div></body></html>";
        let schema = price_schema(Some("Price:"));
        let err = extract_with_warnings(page, &url(), &schema, None).unwrap_err();
        assert!(
            matches!(err, Error::RequiredMissing(ref n) if n == "price"),
            "{err:?}"
        );
    }

    #[test]
    fn signature_saved_on_fallback_hit() {
        let store = MemStore::default();
        let schema = price_schema(None);
        extract_with_warnings(FIRST, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(store.saves.load(Ordering::SeqCst), 1);
        let (out, _) = extract_with_warnings(NO_LABEL, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fallback_used, vec!["price".to_owned()]);
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!(19.99)));
        // The hit element is learned and saved again.
        assert_eq!(store.saves.load(Ordering::SeqCst), 2);
        let saved = store.load("product", "shop.example").unwrap().unwrap();
        let sig = saved.0.get("price").unwrap();
        assert_eq!(sig.attr_name.as_deref(), Some("data-testid"));
        assert_eq!(sig.attr_value.as_deref(), Some("price"));
    }

    #[test]
    fn fallback_logs_warning() {
        let store = MemStore::default();
        let schema = price_schema(None);
        extract_with_warnings(FIRST, &url(), &schema, Some(&store)).unwrap();
        let (_, warnings) = extract_with_warnings(NO_LABEL, &url(), &schema, Some(&store)).unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("price") && w.contains("fallback") && w.contains("attribute")),
            "{warnings:?}"
        );
        // The warning names the field and strategy, never the page text.
        assert!(
            warnings.iter().all(|w| !w.contains("19.99")),
            "{warnings:?}"
        );
    }

    #[test]
    fn json_path_never_uses_fallback() {
        let page = r#"<html><body><span class="other">1</span></body></html>"#;
        let mut spec = price_schema(Some("Price:")).fields.remove(0);
        spec.selector = Selector::JsonPath("$.price".to_owned());
        spec.required = false;
        let schema = Schema {
            name: "product".to_owned(),
            fields: vec![spec],
        };
        let (out, _) = extract_with_warnings(page, &url(), &schema, None).unwrap();
        assert!(out.fallback_used.is_empty());
        assert_eq!(out.missing_optional, vec!["price".to_owned()]);
    }
}
