//! Bounded HTML parsing (PLAN 4.5 step 8, 4.6.1; fix round 1). Owner: rust-extract.
//!
//! Every parse in the crate goes through [`parse_bounded`]. The body is
//! checked before parsing (tag size and attribute count), then fed to html5ever
//! in ~4 KiB chunks through `scraper::HtmlTreeSink`. After each chunk the node
//! count and the open depth are checked, and the parse stops on a breach.
//! Nothing here recurses on DOM depth.

use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;

use html5ever::driver::{self, ParseOpts};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::{Attribute, QualName};
use scraper::{Html, HtmlTreeSink};

/// Why a parse was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseError {
    /// One tag is longer than `max_tag_bytes` or has more than `max_tag_attrs` attributes.
    TagLimit,
    /// The open depth went above `max_depth`.
    TooDeep,
    /// The node count went above `max_nodes`.
    TooManyNodes,
}

/// Limits for one parse. [`Limits::DEFAULT`] is the production set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub chunk_bytes: usize,
    pub max_depth: u32,
    pub max_nodes: usize,
    pub max_tag_bytes: usize,
    pub max_tag_attrs: usize,
}

impl Limits {
    pub(crate) const DEFAULT: Limits = Limits {
        chunk_bytes: 4096,
        max_depth: 512,
        max_nodes: 1_000_000,
        max_tag_bytes: 65_536,
        max_tag_attrs: 1_000,
    };
}

/// Parses `body` with the production limits.
pub(crate) fn parse_bounded(body: &str) -> Result<Html, ParseError> {
    parse_with(body, &Limits::DEFAULT)
}

/// Parses `body` with the given limits.
pub(crate) fn parse_with(body: &str, limits: &Limits) -> Result<Html, ParseError> {
    parse_inner(body, limits).0
}

/// Counters at the end of a parse: the node count and the deepest element.
/// Used by the release timing report and by the tests.
pub(crate) type Stats = (usize, u32);

/// [`parse_with`] that also returns the counters reached when the parse ended.
pub(crate) fn parse_inner(body: &str, limits: &Limits) -> (Result<Html, ParseError>, Stats) {
    if let Err(e) = prescan(body, limits) {
        return (Err(e), (0, 0));
    }
    let guard = Guard::new();
    let mut parser = driver::parse_document(guard, ParseOpts::default());
    let mut rest = body;
    while !rest.is_empty() {
        let cut = chunk_end(rest, limits.chunk_bytes);
        let (chunk, tail) = rest.split_at(cut);
        TendrilSink::<html5ever::tendril::fmt::UTF8>::process(
            &mut parser,
            StrTendril::from_slice(chunk),
        );
        rest = tail;
        let guard = &parser.tokenizer.sink.sink;
        let stats = (guard.nodes.get(), guard.max_depth.get());
        if stats.0 > limits.max_nodes {
            return (Err(ParseError::TooManyNodes), stats);
        }
        if stats.1 > limits.max_depth {
            return (Err(ParseError::TooDeep), stats);
        }
    }
    let stats = (
        parser.tokenizer.sink.sink.nodes.get(),
        parser.tokenizer.sink.sink.max_depth.get(),
    );
    (
        Ok(TendrilSink::<html5ever::tendril::fmt::UTF8>::finish(parser)),
        stats,
    )
}

/// End of the next chunk: at most `size` bytes, on a char boundary. Always
/// moves forward, because a char is at most four bytes and `size` is at least one.
fn chunk_end(rest: &str, size: usize) -> usize {
    let mut cut = size.max(1).min(rest.len());
    while cut < rest.len() && !rest.is_char_boundary(cut) {
        cut -= 1;
    }
    if cut == 0 {
        // Only reachable when `size` is smaller than the first char: take the char.
        rest.chars().next().map_or(rest.len(), char::len_utf8)
    } else {
        cut
    }
}

/// Element nodes of a parsed document in document order, skipping the
/// subtree of every `<template>` (its content is inert, 4.7). Walks every node,
/// not only elements: template content sits under a `Fragment` node. Iterative.
pub(crate) fn elements_outside_template(doc: &Html) -> Vec<scraper::ElementRef<'_>> {
    let mut out = Vec::new();
    let mut stack = vec![doc.tree.root()];
    while let Some(node) = stack.pop() {
        if let Some(el) = scraper::ElementRef::wrap(node) {
            if el.value().name() == "template" {
                continue;
            }
            out.push(el);
        }
        let children: Vec<_> = node.children().collect();
        stack.extend(children.into_iter().rev());
    }
    out
}

/// Byte scan before parsing. A tag ends at the first `>` outside quotes. A
/// quote opens only right after `=`, as in HTML attribute values. The scan
/// rejects a tag longer than `max_tag_bytes` or with more than `max_tag_attrs`
/// attribute tokens. Attribute counting is an estimate (whitespace-separated
/// tokens inside the tag). Text outside tags is not interpreted.
fn prescan(body: &str, limits: &Limits) -> Result<(), ParseError> {
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let starts_tag = bytes[i] == b'<' && bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic);
        if !starts_tag {
            i += 1;
            continue;
        }
        let mut quote: Option<u8> = None;
        let mut after_eq = false;
        let mut in_token = false;
        let mut attrs = 0usize;
        let mut j = i + 1;
        while j < bytes.len() {
            if j - i > limits.max_tag_bytes {
                return Err(ParseError::TagLimit);
            }
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'>' {
                break;
            } else if after_eq && (b == b'"' || b == b'\'') {
                quote = Some(b);
            }
            after_eq = b == b'=' || (after_eq && b.is_ascii_whitespace());
            if quote.is_none() && b.is_ascii_whitespace() {
                in_token = false;
            } else if quote.is_none() && !in_token {
                in_token = true;
                attrs += 1;
                if attrs > limits.max_tag_attrs {
                    return Err(ParseError::TagLimit);
                }
            }
            j += 1;
        }
        if j - i > limits.max_tag_bytes {
            return Err(ParseError::TagLimit);
        }
        i = j + 1;
    }
    Ok(())
}

type Handle = <HtmlTreeSink as TreeSink>::Handle;

/// `HtmlTreeSink` with counters. Every call goes to the inner sink. The
/// counters are read between chunks: `nodes` counts created nodes and text
/// appends (an overcount, which is the safe direction), and `max_depth` is
/// the deepest element seen, from a parent-depth map.
pub(crate) struct Guard {
    sink: HtmlTreeSink,
    pub(crate) nodes: Cell<usize>,
    pub(crate) max_depth: Cell<u32>,
    depths: RefCell<HashMap<Handle, u32>>,
}

impl Guard {
    fn new() -> Self {
        Self {
            sink: HtmlTreeSink::new(Html::new_document()),
            nodes: Cell::new(0),
            max_depth: Cell::new(0),
            depths: RefCell::new(HashMap::new()),
        }
    }

    fn count_node(&self) {
        self.nodes.set(self.nodes.get().saturating_add(1));
    }

    fn depth_of(&self, handle: Handle) -> u32 {
        self.depths.borrow().get(&handle).copied().unwrap_or(0)
    }

    /// Records the depth of an element attached under `parent`.
    fn attach(&self, parent: Handle, child: &NodeOrText<Handle>) {
        match child {
            NodeOrText::AppendNode(handle) => {
                let depth = self.depth_of(parent).saturating_add(1);
                self.depths.borrow_mut().insert(*handle, depth);
                if depth > self.max_depth.get() {
                    self.max_depth.set(depth);
                }
            }
            NodeOrText::AppendText(_) => self.count_node(),
        }
    }

    /// Parent of a node in the tree, if it has one.
    fn parent_of(&self, handle: Handle) -> Option<Handle> {
        let html = self.sink.0.borrow();
        html.tree
            .get(handle)
            .and_then(|n| n.parent())
            .map(|p| p.id())
    }
}

impl TreeSink for Guard {
    type Handle = Handle;
    type Output = Html;
    type ElemName<'a>
        = Ref<'a, QualName>
    where
        Self: 'a;

    fn finish(self) -> Html {
        TreeSink::finish(self.sink)
    }

    fn parse_error(&self, msg: Cow<'static, str>) {
        TreeSink::parse_error(&self.sink, msg);
    }

    fn get_document(&self) -> Handle {
        TreeSink::get_document(&self.sink)
    }

    fn elem_name<'a>(&'a self, target: &'a Handle) -> Ref<'a, QualName> {
        TreeSink::elem_name(&self.sink, target)
    }

    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> Handle {
        self.count_node();
        TreeSink::create_element(&self.sink, name, attrs, flags)
    }

    fn create_comment(&self, text: StrTendril) -> Handle {
        self.count_node();
        TreeSink::create_comment(&self.sink, text)
    }

    fn create_pi(&self, target: StrTendril, data: StrTendril) -> Handle {
        self.count_node();
        TreeSink::create_pi(&self.sink, target, data)
    }

    fn append(&self, parent: &Handle, child: NodeOrText<Handle>) {
        self.attach(*parent, &child);
        TreeSink::append(&self.sink, parent, child);
    }

    fn append_based_on_parent_node(
        &self,
        element: &Handle,
        prev_element: &Handle,
        child: NodeOrText<Handle>,
    ) {
        let parent = self.parent_of(*element).unwrap_or(*prev_element);
        self.attach(parent, &child);
        TreeSink::append_based_on_parent_node(&self.sink, element, prev_element, child);
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    ) {
        self.count_node();
        TreeSink::append_doctype_to_document(&self.sink, name, public_id, system_id);
    }

    fn mark_script_already_started(&self, node: &Handle) {
        TreeSink::mark_script_already_started(&self.sink, node);
    }

    fn pop(&self, node: &Handle) {
        TreeSink::pop(&self.sink, node);
    }

    fn get_template_contents(&self, target: &Handle) -> Handle {
        TreeSink::get_template_contents(&self.sink, target)
    }

    fn same_node(&self, x: &Handle, y: &Handle) -> bool {
        TreeSink::same_node(&self.sink, x, y)
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        TreeSink::set_quirks_mode(&self.sink, mode);
    }

    fn append_before_sibling(&self, sibling: &Handle, new_node: NodeOrText<Handle>) {
        if let Some(parent) = self.parent_of(*sibling) {
            self.attach(parent, &new_node);
        } else if let NodeOrText::AppendText(_) = new_node {
            self.count_node();
        }
        TreeSink::append_before_sibling(&self.sink, sibling, new_node);
    }

    fn add_attrs_if_missing(&self, target: &Handle, attrs: Vec<Attribute>) {
        TreeSink::add_attrs_if_missing(&self.sink, target, attrs);
    }

    fn associate_with_form(
        &self,
        target: &Handle,
        form: &Handle,
        nodes: (&Handle, Option<&Handle>),
    ) {
        TreeSink::associate_with_form(&self.sink, target, form, nodes);
    }

    fn remove_from_parent(&self, target: &Handle) {
        TreeSink::remove_from_parent(&self.sink, target);
    }

    fn reparent_children(&self, node: &Handle, new_parent: &Handle) {
        TreeSink::reparent_children(&self.sink, node, new_parent);
    }

    fn is_mathml_annotation_xml_integration_point(&self, handle: &Handle) -> bool {
        TreeSink::is_mathml_annotation_xml_integration_point(&self.sink, handle)
    }

    fn set_current_line(&self, line_number: u64) {
        TreeSink::set_current_line(&self.sink, line_number);
    }

    fn allow_declarative_shadow_roots(&self, intended_parent: &Handle) -> bool {
        TreeSink::allow_declarative_shadow_roots(&self.sink, intended_parent)
    }

    fn attach_declarative_shadow(
        &self,
        location: &Handle,
        template: &Handle,
        attrs: &[Attribute],
    ) -> bool {
        TreeSink::attach_declarative_shadow(&self.sink, location, template, attrs)
    }

    fn maybe_clone_an_option_into_selectedcontent(&self, option: &Handle) {
        TreeSink::maybe_clone_an_option_into_selectedcontent(&self.sink, option);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small(max_nodes: usize, max_depth: u32) -> Limits {
        Limits {
            chunk_bytes: 64,
            max_depth,
            max_nodes,
            ..Limits::DEFAULT
        }
    }

    #[test]
    fn small_page_parses() {
        let doc = parse_bounded("<p>hi</p>").unwrap_or_else(|e| panic!("{e:?}"));
        let text: String = doc.root_element().text().collect();
        assert_eq!(text, "hi");
    }

    #[test]
    fn nested_divs_abort_on_depth() {
        // 60k nested divs: the depth cap stops the parse after the first chunk.
        let body = "<div>".repeat(60_000);
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TooDeep));
    }

    #[test]
    fn moderate_nesting_is_allowed() {
        let body = format!("{}x", "<div>".repeat(200));
        assert!(parse_bounded(&body).is_ok());
    }

    #[test]
    fn depth_limit_is_enforced_with_small_limits() {
        let body = "<div>".repeat(40);
        assert_eq!(
            parse_with(&body, &small(1_000_000, 20)).err(),
            Some(ParseError::TooDeep)
        );
        assert!(parse_with(&body, &small(1_000_000, 64)).is_ok());
    }

    #[test]
    fn node_cap_aborts_mid_parse() {
        let body = "<p>x</p>".repeat(5_000);
        assert_eq!(
            parse_with(&body, &small(1_000, 512)).err(),
            Some(ParseError::TooManyNodes)
        );
    }

    #[test]
    fn default_node_cap_is_one_million() {
        // 1.3 million paragraphs (2 nodes each) over 10 MB: aborts at the cap.
        let body = "<p>x</p>".repeat(1_300_000);
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TooManyNodes));
    }

    #[test]
    fn oversized_tag_aborts_before_parse() {
        let body = format!("<a title=\"{}\">x</a>", "y".repeat(70_000));
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    #[test]
    fn attribute_flood_aborts_before_parse() {
        let body = format!("<b{}>x</b>", " a=1".repeat(2_000));
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    #[test]
    fn quoted_gt_inside_attribute_does_not_end_tag() {
        // A '>' inside quotes is not the end of the tag, so the size check still applies.
        let body = format!("<a title=\"{}>\">x</a>", "y".repeat(70_000));
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    #[test]
    fn multibyte_text_across_chunk_boundary_parses() {
        let body = format!("<p>{}</p>", "é".repeat(5_000));
        let doc = parse_with(&body, &small(1_000_000, 512)).unwrap_or_else(|e| panic!("{e:?}"));
        let text: String = doc.root_element().text().collect();
        assert_eq!(text.chars().count(), 5_000);
    }

    #[test]
    fn empty_body_parses() {
        assert!(parse_bounded("").is_ok());
    }

    #[test]
    fn unterminated_huge_tag_aborts() {
        let body = format!("<a {}", "b".repeat(70_000));
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    #[test]
    #[ignore = "release timing report: cargo test --release -p marauders-core hostile_timing_report -- --ignored --nocapture"]
    fn hostile_timing_report() {
        let attrs_1000: String = (0..1000)
            .map(|i| format!("<b a{i}>"))
            .collect::<Vec<_>>()
            .concat();
        let cases: Vec<(&str, String)> = vec![
            ("nested_div_60k", "<div>".repeat(60_000)),
            (
                "p_b_attrs_then_2000_p",
                format!("<p>{attrs_1000}</p>{}", "<p>x</p>".repeat(2_000)),
            ),
            (
                "one_tag_40k_attrs",
                format!(
                    "<b{}>",
                    (0..40_000)
                        .map(|i| format!(" a{i}=1"))
                        .collect::<Vec<_>>()
                        .concat()
                ),
            ),
            ("chunk_worst_italic", "<i>".repeat(4096 / 3)),
            ("flat_p_10mib", "<p>x</p>".repeat(1_310_720)),
        ];
        for (name, body) in cases {
            let start = std::time::Instant::now();
            let (result, (nodes, depth)) = parse_inner(&body, &Limits::DEFAULT);
            let elapsed = start.elapsed();
            let outcome = match &result {
                Ok(_) => "Ok".to_owned(),
                Err(e) => format!("Err({e:?})"),
            };
            println!(
                "REPORT {name}: bytes={} outcome={outcome} nodes_at_end={nodes} max_depth={depth} elapsed={elapsed:?}",
                body.len()
            );
        }
    }
}
