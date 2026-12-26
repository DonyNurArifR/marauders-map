//! Adaptive selector fallback and learned signatures (PLAN 4.14). Owner: rust-extract.
//!
//! When a `Css` field matches nothing, two strategies run in order: the text
//! anchor (a label such as `Price:` whose next visible element sibling holds
//! the value) and the saved attribute signature (`data-testid="price"` and the
//! like). A `JsonPath` field never uses this (G63). Every primary match and
//! every fallback hit teaches a [`Signature`] for the field. The signatures of
//! one schema and host are saved at the end of a successful extraction.

use scraper::{ElementRef, Html};
use serde_json::Value;
use url::Url;

use crate::dom::elements_outside_template;
use crate::error::Error;
use crate::extract::budget::Budget;
use crate::extract::coerce;
use crate::extract::main_content::{is_dropped, visible_elements};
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
pub(crate) const MAX_ANCHOR_CHARS: usize = 40;

/// How a signature was learned. An anchor hit never replaces the saved
/// attribute pair; a learned element without identity keeps the saved pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Primary,
    Anchor,
    Attribute,
}

/// The signatures of one schema and host, and what this extraction changed.
pub(crate) struct Learning<'a> {
    store: Option<&'a dyn SignatureStore>,
    schema: String,
    host: String,
    loaded: Signatures,
    current: Signatures,
    /// False after a failed load: the file on disk is unknown, so it is not written.
    may_save: bool,
}

impl<'a> Learning<'a> {
    /// Loads the signatures for `schema` and the host of `url`. A store that
    /// cannot be read is a warning, learning starts empty and nothing is saved (G62).
    pub(crate) fn open(store: Option<&'a dyn SignatureStore>, schema: &str, url: &Url) -> Self {
        let host = url.host_str().unwrap_or_default().to_owned();
        let mut may_save = true;
        let loaded = match store.map(|s| s.load(schema, &host)) {
            Some(Ok(Some(sigs))) => sigs,
            Some(Err(e)) => {
                tracing::warn!("signatures could not be read, starting empty: {e}");
                may_save = false;
                empty()
            }
            _ => empty(),
        };
        Self {
            store,
            schema: schema.to_owned(),
            host,
            current: Signatures(loaded.0.clone()),
            loaded,
            may_save,
        }
    }

    /// The signature saved for `field`, if any.
    pub(crate) fn saved(&self, field: &str) -> Option<&Signature> {
        self.current.0.get(field)
    }

    /// Learns the signature of `field` from `el`. Without a store nothing is
    /// learned. Merge rule: `text_anchor` is replaced when the element has one;
    /// the attribute pair is replaced only by a primary match that has an
    /// identity attribute. The last writer wins for the same field.
    pub(crate) fn learn(
        &mut self,
        field: &str,
        el: ElementRef<'_>,
        source: Source,
        budget: &Budget,
    ) -> Result<(), Error> {
        if self.store.is_none() {
            return Ok(());
        }
        let Some(found) = signature_of(el, budget)? else {
            return Ok(());
        };
        let old = self.current.0.get(field).cloned();
        let old_anchor = old.as_ref().and_then(|s| s.text_anchor.clone());
        let old_pair = old
            .as_ref()
            .map(|s| (s.attr_name.clone(), s.attr_value.clone()));
        let text_anchor = found.text_anchor.or(old_anchor);
        let (attr_name, attr_value) = match (source, found.identity, old_pair) {
            (Source::Primary, Some((name, value)), _) => (Some(name), Some(value)),
            (_, _, Some((name, value))) => (name, value),
            (_, _, None) => (None, None),
        };
        if text_anchor.is_none() && attr_name.is_none() {
            return Ok(());
        }
        self.current.0.insert(
            field.to_owned(),
            Signature {
                text_anchor,
                attr_name,
                attr_value,
            },
        );
        Ok(())
    }

    /// Saves the signatures if this extraction changed them. The file is read
    /// again first and the fields this run changed are written over it, so
    /// fields written by others meanwhile survive. A failed read or write is a
    /// warning, never an error (G62).
    pub(crate) fn finish(self) {
        let Some(store) = self.store else {
            return;
        };
        if !self.may_save {
            return;
        }
        let changed: Vec<(String, Signature)> = self
            .current
            .0
            .iter()
            .filter(|(field, sig)| self.loaded.0.get(*field) != Some(*sig))
            .map(|(field, sig)| (field.clone(), sig.clone()))
            .collect();
        if changed.is_empty() {
            return;
        }
        let mut merged = match store.load(&self.schema, &self.host) {
            Ok(found) => found.unwrap_or_else(empty),
            Err(e) => {
                tracing::warn!("signatures could not be re-read, not saved: {e}");
                return;
            }
        };
        for (field, sig) in changed {
            merged.0.insert(field, sig);
        }
        if let Err(e) = store.save(&self.schema, &self.host, &merged) {
            tracing::warn!("signatures could not be written: {e}");
        }
    }
}

fn empty() -> Signatures {
    Signatures(std::collections::BTreeMap::new())
}

/// What one element teaches: its text anchor and its identity attribute.
struct Learned {
    text_anchor: Option<String>,
    identity: Option<(String, String)>,
}

/// The identity of an element: the first identity attribute present and
/// non-empty, kept only when its value fits [`MAX_SIGNATURE_VALUE`]; and the
/// previous element sibling's text when it is 1 to 40 characters.
fn signature_of(el: ElementRef<'_>, budget: &Budget) -> Result<Option<Learned>, Error> {
    let identity = LEARN_ATTRS
        .iter()
        .find_map(|name| {
            el.value()
                .attr(name)
                .filter(|v| !v.is_empty())
                .map(|v| (*name, v))
        })
        .filter(|(_, value)| value.len() <= MAX_SIGNATURE_VALUE)
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
    // The anchor is read from the same visible sibling the search skips to
    // (see `prev_visible_sibling`), so a learned label is one the search finds.
    let text_anchor = match prev_visible_sibling(el) {
        Some(prev) => short_text(prev, budget)?,
        None => None,
    };
    if identity.is_none() && text_anchor.is_none() {
        return Ok(None);
    }
    Ok(Some(Learned {
        text_anchor,
        identity,
    }))
}

/// The collapsed text of `el` when it has 1 to [`MAX_ANCHOR_CHARS`] characters,
/// else `None`. Reading stops as soon as the limit is passed, so a huge
/// sibling costs only as much as its first characters (not its whole text).
fn short_text(el: ElementRef<'_>, budget: &Budget) -> Result<Option<String>, Error> {
    enum Visit<'a> {
        Text(&'a str),
        Element(ElementRef<'a>),
    }
    let mut out = String::new();
    let mut pending_space = false;
    let mut stack = vec![Visit::Element(el)];
    while let Some(visit) = stack.pop() {
        budget.check()?;
        let element = match visit {
            Visit::Text(raw) => {
                for c in raw.chars() {
                    if c.is_whitespace() {
                        pending_space = !out.is_empty();
                        continue;
                    }
                    if pending_space {
                        out.push(' ');
                        pending_space = false;
                    }
                    out.push(c);
                    if out.chars().count() > MAX_ANCHOR_CHARS {
                        return Ok(None);
                    }
                }
                continue;
            }
            Visit::Element(el) => el,
        };
        if matches!(element.value().name(), "script" | "style") {
            continue;
        }
        let mut kids = Vec::new();
        for child in element.children() {
            if let Some(raw) = child.value().as_text() {
                kids.push(Visit::Text(raw));
            } else if let Some(kid) = ElementRef::wrap(child) {
                kids.push(Visit::Element(kid));
            }
        }
        stack.extend(kids.into_iter().rev());
    }
    Ok(if out.is_empty() { None } else { Some(out) })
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
            .filter(|raw| !raw.trim().is_empty())
            .and_then(|raw| coerce::scalar(&spec.kind, &raw, url).ok())
    {
        learning.learn(&spec.name, hit, Source::Anchor, budget)?;
        return Ok(Some((value, "text_anchor")));
    }

    // Strategy 2: the saved attribute signature, compared directly (no CSS built).
    if let Some(sig) = &saved
        && let (Some(name), Some(wanted)) = (sig.attr_name.as_deref(), sig.attr_value.as_deref())
        && LEARN_ATTRS.contains(&name)
        && let Some(hit) = by_attribute(scan.everything(doc), name, wanted, budget)?
        && let Some(value) = value_of(hit, target.attr.as_deref(), &mut work, budget)?
            .filter(|raw| !raw.trim().is_empty())
            .and_then(|raw| coerce::scalar(&spec.kind, &raw, url).ok())
    {
        learning.learn(&spec.name, hit, Source::Attribute, budget)?;
        return Ok(Some((value, "attribute")));
    }
    Ok(None)
}

/// The next element sibling that is not skipped (hidden, `aria-hidden`,
/// script, style, template or br). Text nodes are not elements and are skipped too.
fn next_visible_sibling(el: ElementRef<'_>) -> Option<ElementRef<'_>> {
    el.next_siblings()
        .filter_map(ElementRef::wrap)
        .find(|sib| !is_skipped_sibling(*sib))
}

fn is_skipped_sibling(el: ElementRef<'_>) -> bool {
    matches!(el.value().name(), "script" | "style" | "template" | "br") || is_dropped(el)
}

/// The previous element sibling that is not skipped: the mirror of
/// [`next_visible_sibling`], used when learning the anchor.
fn prev_visible_sibling(el: ElementRef<'_>) -> Option<ElementRef<'_>> {
    el.prev_siblings()
        .filter_map(ElementRef::wrap)
        .find(|sib| !is_skipped_sibling(*sib))
}

/// The next visible sibling of the one unique visible element whose own text
/// equals `label` (whitespace collapsed). No match or several matches yield `None`.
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
    Ok(found.and_then(next_visible_sibling))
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

    use super::{Learning, Source};
    use crate::error::Error;
    use crate::extract::budget::Budget;
    use crate::extract::extract_with_warnings;
    use crate::types::{
        CacheError, FieldSpec, FieldType, Schema, Selector, Signature, SignatureStore, Signatures,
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
        // The hit element sits after a new label, so what it teaches changes and is saved.
        let moved =
            r#"<div><span>Cost</span><em class="cost-v2" data-testid="price">19.99</em></div>"#;
        let (out, _) = extract_with_warnings(moved, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fallback_used, vec!["price".to_owned()]);
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!(19.99)));
        // The hit element is learned and saved again.
        assert_eq!(store.saves.load(Ordering::SeqCst), 2);
        let saved = store.load("product", "shop.example").unwrap().unwrap();
        let sig = saved.0.get("price").unwrap();
        assert_eq!(sig.attr_name.as_deref(), Some("data-testid"));
        assert_eq!(sig.attr_value.as_deref(), Some("price"));
        assert_eq!(sig.text_anchor.as_deref(), Some("Cost"));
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

    /// Store with scripted loads (popped in order, `None` when empty). With
    /// `fail_first_load` the first load fails and later ones succeed. Records every save.
    #[derive(Default)]
    struct Scripted {
        loads: Mutex<std::collections::VecDeque<Option<Signatures>>>,
        fail_first_load: bool,
        calls: AtomicUsize,
        saves: Mutex<Vec<Signatures>>,
    }

    impl SignatureStore for Scripted {
        fn load(&self, _: &str, _: &str) -> Result<Option<Signatures>, CacheError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_first_load && call == 0 {
                return Err(CacheError::Io("denied".to_owned()));
            }
            let mut loads = self.loads.lock().unwrap_or_else(PoisonError::into_inner);
            Ok(loads.pop_front().flatten())
        }

        fn save(&self, _: &str, _: &str, sigs: &Signatures) -> Result<(), CacheError> {
            let mut saves = self.saves.lock().unwrap_or_else(PoisonError::into_inner);
            saves.push(sigs.clone());
            Ok(())
        }
    }

    fn sig(anchor: Option<&str>, name: Option<&str>, value: Option<&str>) -> Signature {
        Signature {
            text_anchor: anchor.map(str::to_owned),
            attr_name: name.map(str::to_owned),
            attr_value: value.map(str::to_owned),
        }
    }

    fn one(field: &str, s: Signature) -> Signatures {
        Signatures(std::collections::BTreeMap::from([(field.to_owned(), s)]))
    }

    fn str_schema(css: &str, anchor: Option<&str>) -> Schema {
        let mut spec = price_schema(anchor).fields.remove(0);
        spec.selector = Selector::Css(css.to_owned());
        spec.kind = FieldType::Str;
        Schema {
            name: "product".to_owned(),
            fields: vec![spec],
        }
    }

    #[test]
    fn saved_anchor_beats_configured() {
        // Learned label "Cost:"; the configured label "Price:" is on the page too.
        let store = MemStore::default();
        let schema = price_schema(Some("Price:"));
        let learn_page = r#"<div><span>Cost:</span><span class="price">12.50</span></div>"#;
        extract_with_warnings(learn_page, &url(), &schema, Some(&store)).unwrap();
        let page = r#"<div><span>Price:</span><span class="x">19.99</span></div>"#;
        let err = extract_with_warnings(page, &url(), &schema, Some(&store)).unwrap_err();
        assert!(
            matches!(err, Error::RequiredMissing(ref n) if n == "price"),
            "{err:?}"
        );
    }

    #[test]
    fn anchor_hit_never_replaces_saved_attr_pair() {
        let store = MemStore::default();
        let schema = price_schema(Some("Price:"));
        extract_with_warnings(FIRST, &url(), &schema, Some(&store)).unwrap();
        let other = r#"<div><b>Price:</b><span data-testid="other">19.99</span></div>"#;
        let (out, _) = extract_with_warnings(other, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fallback_used, vec!["price".to_owned()]);
        let saved = store.load("product", "shop.example").unwrap().unwrap();
        let s = saved.0.get("price").unwrap();
        assert_eq!(s.attr_value.as_deref(), Some("price"), "{s:?}");
    }

    #[test]
    fn hit_without_identity_keeps_saved_attr_pair() {
        let store = MemStore::default();
        let schema = price_schema(Some("Price:"));
        extract_with_warnings(FIRST, &url(), &schema, Some(&store)).unwrap();
        let anchor_only = r#"<div><b>Price:</b><span class="v">19.99</span></div>"#;
        let (out, _) = extract_with_warnings(anchor_only, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fallback_used, vec!["price".to_owned()]);
        // No label now: only the saved attribute can find the value.
        let by_attr = r#"<div><em data-testid="price">21.50</em></div>"#;
        let (out, _) = extract_with_warnings(by_attr, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!(21.5)));
    }

    #[test]
    fn anchor_skips_hidden_and_br_siblings() {
        let page = r#"<div><b>Price:</b><span hidden>old</span><br>
            <span aria-hidden="true">x</span><script>1</script><template>t</template>
            <span class="v">19.99</span></div>"#;
        let schema = price_schema(Some("Price:"));
        let (out, _) = extract_with_warnings(page, &url(), &schema, None).unwrap();
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!(19.99)));
        assert_eq!(out.fallback_used, vec!["price".to_owned()]);
    }

    #[test]
    fn empty_anchor_value_is_not_a_hit() {
        let schema = str_schema(".v", Some("Price:"));
        let page = r#"<div><b>Price:</b><span class="w"></span></div>"#;
        let err = extract_with_warnings(page, &url(), &schema, None).unwrap_err();
        assert!(
            matches!(err, Error::RequiredMissing(ref n) if n == "price"),
            "{err:?}"
        );
        // With a saved attribute, the attribute strategy answers instead.
        let store = Scripted::default();
        lock_loads(
            &store,
            vec![Some(one(
                "price",
                sig(Some("Price:"), Some("data-testid"), Some("price")),
            ))],
        );
        let page =
            r#"<div><b>Price:</b><span class="w"></span><em data-testid="price">x</em></div>"#;
        let (out, _) = extract_with_warnings(page, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!("x")));
        assert_eq!(out.fallback_used, vec!["price".to_owned()]);
    }

    fn lock_loads(store: &Scripted, loads: Vec<Option<Signatures>>) {
        let mut q = store.loads.lock().unwrap_or_else(PoisonError::into_inner);
        q.extend(loads);
    }

    #[test]
    fn learning_reads_only_short_anchor_text() {
        // A 9.8 MB sibling and 80 fields: each learns from that sibling.
        let big = "lorem ".repeat(1_633_334);
        let page = format!(
            r#"<html><body><div><span>{big}</span><span class="v" data-testid="v">1</span></div></body></html>"#
        );
        let fields: Vec<FieldSpec> = (0..80)
            .map(|i| {
                let mut f = str_schema(".v", None).fields.remove(0);
                f.name = format!("f{i}");
                f
            })
            .collect();
        let schema = Schema {
            name: "product".to_owned(),
            fields,
        };
        let store = MemStore::default();
        let (out, _) = extract_with_warnings(&page, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fields.len(), 80);
        let saved = store.load("product", "shop.example").unwrap().unwrap();
        assert!(saved.0.get("f0").unwrap().text_anchor.is_none());
    }

    #[test]
    fn no_learning_without_store() {
        let schema = price_schema(None);
        let u = url();
        let doc = crate::dom::parse_bounded(FIRST).unwrap();
        let budget = Budget::new(std::time::Duration::from_secs(60));
        let mut learning = Learning::open(None, "product", &u);
        let el = doc
            .select(&scraper::Selector::parse(".price").unwrap())
            .next()
            .unwrap();
        learning
            .learn("price", el, Source::Primary, &budget)
            .unwrap();
        assert!(learning.saved("price").is_none());
        let _ = schema;
    }

    #[test]
    fn save_skipped_after_failed_load() {
        let store = Scripted {
            fail_first_load: true,
            ..Scripted::default()
        };
        let schema = price_schema(None);
        let (out, _) = extract_with_warnings(FIRST, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!(12.5)));
        assert!(
            store
                .saves
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn save_merges_fields_written_by_others() {
        // Another writer adds "title" between this run's load and save.
        let store = Scripted::default();
        lock_loads(
            &store,
            vec![None, Some(one("title", sig(Some("Heading"), None, None)))],
        );
        let schema = price_schema(None);
        extract_with_warnings(FIRST, &url(), &schema, Some(&store)).unwrap();
        let saves = store.saves.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(saves.len(), 1);
        assert!(saves[0].0.contains_key("title"), "{:?}", saves[0]);
        assert!(saves[0].0.contains_key("price"), "{:?}", saves[0]);
    }

    #[test]
    fn anchor_learned_from_visible_sibling() {
        // The hidden span sits between the label and the value. The search
        // skips it, so the learned anchor must be the label, not "old".
        let store = MemStore::default();
        let mut spec = price_schema(Some("Price:")).fields.remove(0);
        spec.selector = Selector::Css(".v".to_owned());
        let schema = Schema {
            name: "product".to_owned(),
            fields: vec![spec],
        };
        let first =
            r#"<div><b>Price:</b><span hidden>old</span><span class="v">19.99</span></div>"#;
        let (out, _) = extract_with_warnings(first, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!(19.99)));
        let renamed =
            r#"<div><b>Price:</b><span hidden>old</span><span class="cost">19.99</span></div>"#;
        let (out, _) = extract_with_warnings(renamed, &url(), &schema, Some(&store)).unwrap();
        assert_eq!(out.fallback_used, vec!["price".to_owned()]);
        assert_eq!(out.fields.get("price"), Some(&serde_json::json!(19.99)));
    }
}
