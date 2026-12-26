//! Bounded HTML parsing (PLAN 4.5 step 8, 4.6.1). Owner: rust-extract.
//!
//! Every parse in the crate goes through [`parse_bounded`]. Two layers bound
//! time and memory:
//!
//! - `scan` refuses tags with too many attributes before the tokenizer reads
//!   them, because the tokenizer cost there is quadratic.
//! - The tree builder runs behind a `Gate` that drops every token once a limit
//!   on nodes, depth, attributes or formatting work is passed.
//!
//! Nothing here recurses on DOM depth.

mod scan;

use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::{RawKind, ScriptData, ScriptDataEscaped};
use html5ever::tokenizer::{
    BufferQueue, StartTag, TagToken, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use html5ever::tree_builder::{
    ElementFlags, NodeOrText, QuirksMode, Tracer, TreeBuilder, TreeBuilderOpts, TreeSink,
};
use html5ever::{Attribute, QualName, TokenizerResult};
use scraper::{Html, HtmlTreeSink};

use scan::{Mode, Refused, Scanner, Stop};

/// Why a parse was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseError {
    /// One tag has more than `max_tag_attrs` attributes.
    TagLimit,
    /// More than `max_long_names` distinct tag and attribute names over seven bytes.
    TooManyNames,
    /// The open depth went above `max_depth`.
    TooDeep,
    /// The node count went above `max_nodes`.
    TooManyNodes,
    /// All tags together, or the elements built (copies included), hold too
    /// many attributes or attribute bytes.
    AttributeBudget,
    /// Repeated copying of formatting elements passed `max_format_work`.
    FormattingWork,
}

/// Limits for one parse. [`Limits::DEFAULT`] is the production set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub chunk_bytes: usize,
    pub max_depth: u32,
    pub max_nodes: usize,
    /// Attributes on one tag, start or end.
    pub max_tag_attrs: usize,
    /// Attributes on all tags, and on all elements built.
    pub max_total_attrs: usize,
    /// Attribute bytes on all elements built: this plus three times the body.
    pub attr_bytes_floor: usize,
    /// Distinct tag and attribute names longer than seven bytes.
    pub max_long_names: usize,
    /// Attributes html5ever may copy or compare for formatting tags.
    pub max_format_work: u64,
}

impl Limits {
    pub(crate) const DEFAULT: Limits = Limits {
        chunk_bytes: 4096,
        max_depth: 512,
        max_nodes: 1_000_000,
        max_tag_attrs: 1_000,
        max_total_attrs: 3_000_000,
        attr_bytes_floor: 4 << 20,
        max_long_names: 2_000,
        max_format_work: 50_000_000,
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
    let mut parse = Parse::new(body, limits);
    let outcome = parse.run(limits);
    let guard = &parse.tokenizer.sink.tree.sink;
    let stats = (guard.nodes.get(), guard.max_depth.get());
    match outcome {
        Ok(()) => (Ok(parse.tokenizer.sink.tree.sink.finish()), stats),
        Err(e) => (Err(e), stats),
    }
}

/// The tokenizer, its input queue and how much of the body it has.
struct Parse<'a> {
    tokenizer: Tokenizer<Gate>,
    input: BufferQueue,
    body: &'a str,
    fed: usize,
    chunk_bytes: usize,
    /// What the scanner saw, when recording.
    #[cfg(test)]
    scanned: Option<Vec<(bool, usize)>>,
    #[cfg(test)]
    scanned_names: std::collections::BTreeSet<Vec<u8>>,
}

impl<'a> Parse<'a> {
    fn new(body: &'a str, limits: &Limits) -> Self {
        // html5ever drops a BOM at the start of every `feed` call, which would
        // make the text depend on where a chunk begins. Only the first one goes.
        let body = body.strip_prefix('\u{feff}').unwrap_or(body);
        let guard = Guard::new(body.len(), limits);
        let tree = TreeBuilder::new(guard, TreeBuilderOpts::default());
        Self {
            tokenizer: Tokenizer::new(
                Gate::new(tree),
                TokenizerOpts {
                    discard_bom: false,
                    ..TokenizerOpts::default()
                },
            ),
            input: BufferQueue::default(),
            body,
            fed: 0,
            chunk_bytes: limits.chunk_bytes,
            #[cfg(test)]
            scanned: None,
            #[cfg(test)]
            scanned_names: std::collections::BTreeSet::new(),
        }
    }

    /// Scans and parses the body. Only scanned bytes reach the tokenizer.
    fn run(&mut self, limits: &Limits) -> Result<(), ParseError> {
        let body = self.body;
        let mut scanner = Scanner::new(
            body,
            limits.max_tag_attrs,
            limits.max_total_attrs,
            limits.max_long_names,
        );
        #[cfg(test)]
        {
            scanner.tags.clone_from(&self.scanned);
        }
        loop {
            let stop = scanner.next_stop().map_err(|limit| match limit {
                Refused::TagAttributes => ParseError::TagLimit,
                Refused::TotalAttributes => ParseError::AttributeBudget,
                Refused::LongNames => ParseError::TooManyNames,
            })?;
            match stop {
                Stop::StartTag { upto } => {
                    self.feed(upto)?;
                    scanner.set_mode(self.tokenizer.sink.mode.get());
                }
                Stop::Cdata { upto } => {
                    self.feed(upto)?;
                    scanner.cdata(
                        self.tokenizer
                            .sink
                            .adjusted_current_node_present_but_not_in_html_namespace(),
                    );
                }
                Stop::End => break,
            }
        }
        #[cfg(test)]
        {
            self.scanned = scanner.tags.take();
            self.scanned_names = std::mem::take(&mut scanner.names);
        }
        self.feed(body.len())?;
        self.tokenizer.end();
        self.tokenizer.sink.tree.sink.check()
    }

    /// Parses the body up to `upto`, in chunks, and stops on a breach.
    fn feed(&mut self, upto: usize) -> Result<(), ParseError> {
        while self.fed < upto {
            let rest = self.body.get(self.fed..upto).unwrap_or_default();
            if rest.is_empty() {
                break;
            }
            let chunk = rest
                .get(..chunk_end(rest, self.chunk_bytes))
                .unwrap_or(rest);
            self.fed += chunk.len();
            self.input.push_back(StrTendril::from_slice(chunk));
            // `Script` and `EncodingIndicator` only pause the tokenizer.
            while !matches!(self.tokenizer.feed(&self.input), TokenizerResult::Done) {}
            self.tokenizer.sink.tree.sink.check()?;
        }
        Ok(())
    }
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

type Handle = <HtmlTreeSink as TreeSink>::Handle;

/// Elements html5ever keeps in its list of active formatting elements.
fn is_formatting(name: &str) -> bool {
    matches!(
        name,
        "a" | "b"
            | "big"
            | "code"
            | "em"
            | "font"
            | "i"
            | "nobr"
            | "s"
            | "small"
            | "strike"
            | "strong"
            | "tt"
            | "u"
    )
}

/// The token sink in front of the tree builder.
struct Gate {
    tree: TreeBuilder<Handle, Guard>,
    /// The tokenizer state the tree builder chose at the last start tag.
    mode: Cell<Mode>,
    #[cfg(test)]
    tags: RefCell<Option<Vec<(bool, usize, bool)>>>,
    /// Tag and attribute names over seven bytes, when recording.
    #[cfg(test)]
    names: RefCell<std::collections::BTreeSet<Vec<u8>>>,
}

impl Gate {
    fn new(tree: TreeBuilder<Handle, Guard>) -> Self {
        Self {
            tree,
            mode: Cell::new(Mode::Data),
            #[cfg(test)]
            tags: RefCell::new(None),
            #[cfg(test)]
            names: RefCell::default(),
        }
    }

    /// html5ever copies the attributes of listed formatting elements at
    /// formatting start and end tags. Charges an upper bound of that work: the
    /// attributes of every formatting element the tree builder holds.
    fn charge_formatting(&self) {
        let work = Work {
            guard: &self.tree.sink,
            units: Cell::new(0),
        };
        self.tree.trace_handles(&work);
        self.tree.sink.charge(work.units.get());
    }
}

struct Work<'a> {
    guard: &'a Guard,
    units: Cell<u64>,
}

impl Tracer for Work<'_> {
    type Handle = Handle;

    fn trace_handle(&self, node: &Handle) {
        if let Some(attrs) = self.guard.formatting.borrow().get(node) {
            self.units.set(self.units.get() + u64::from(*attrs) + 1);
        }
    }
}

impl TokenSink for Gate {
    type Handle = Handle;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<Handle> {
        if self.tree.sink.breach.get().is_some() {
            return TokenSinkResult::Continue;
        }
        let mut start = false;
        if let TagToken(tag) = &token {
            #[cfg(test)]
            if let Some(tags) = self.tags.borrow_mut().as_mut() {
                let attr_names = tag.attrs.iter().map(|a| &a.name.local);
                let long = std::iter::once(&tag.name)
                    .chain(attr_names)
                    .filter(|n| n.len() > 7)
                    .map(|n| n.as_bytes().to_vec());
                self.names.borrow_mut().extend(long);
                tags.push((
                    tag.kind != StartTag,
                    tag.attrs.len(),
                    tag.had_duplicate_attributes,
                ));
            }
            start = tag.kind == StartTag;
            // End tags too: the adoption agency copies the element's attributes
            // before it decides whether to act.
            if is_formatting(&tag.name) {
                self.charge_formatting();
                if self.tree.sink.breach.get().is_some() {
                    return TokenSinkResult::Continue;
                }
            }
        }
        let result = self.tree.process_token(token, line);
        if start {
            self.mode.set(match &result {
                TokenSinkResult::RawData(ScriptData | ScriptDataEscaped(_)) => Mode::Script,
                TokenSinkResult::RawData(RawKind::Rcdata | RawKind::Rawtext) => Mode::Rawtext,
                TokenSinkResult::Plaintext => Mode::Plaintext,
                _ => Mode::Data,
            });
        }
        result
    }

    fn end(&self) {
        self.tree.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.tree
            .adjusted_current_node_present_but_not_in_html_namespace()
    }
}

/// `HtmlTreeSink` with limits. Every call goes to the inner sink. A passed
/// limit is recorded in `breach`, and the [`Gate`] then drops all input.
struct Guard {
    sink: HtmlTreeSink,
    max_nodes: usize,
    depth_limit: u32,
    max_element_attrs: usize,
    breach: Cell<Option<ParseError>>,
    /// Created elements, comments and text nodes.
    nodes: Cell<usize>,
    max_depth: Cell<u32>,
    depths: RefCell<HashMap<Handle, u32>>,
    attrs_left: Cell<usize>,
    attr_bytes_left: Cell<usize>,
    work_left: Cell<u64>,
    /// Attribute count of each formatting element.
    formatting: RefCell<HashMap<Handle, u32>>,
}

impl Guard {
    fn new(body_len: usize, limits: &Limits) -> Self {
        Self {
            sink: HtmlTreeSink::new(Html::new_document()),
            max_nodes: limits.max_nodes,
            depth_limit: limits.max_depth,
            max_element_attrs: limits.max_tag_attrs,
            breach: Cell::new(None),
            nodes: Cell::new(0),
            max_depth: Cell::new(0),
            depths: RefCell::new(HashMap::new()),
            attrs_left: Cell::new(limits.max_total_attrs),
            attr_bytes_left: Cell::new(
                body_len
                    .saturating_mul(3)
                    .saturating_add(limits.attr_bytes_floor),
            ),
            work_left: Cell::new(limits.max_format_work),
            formatting: RefCell::new(HashMap::new()),
        }
    }

    fn check(&self) -> Result<(), ParseError> {
        self.breach.get().map_or(Ok(()), Err)
    }

    fn fail(&self, error: ParseError) {
        if self.breach.get().is_none() {
            self.breach.set(Some(error));
        }
    }

    fn charge(&self, units: u64) {
        match self.work_left.get().checked_sub(units) {
            Some(left) => self.work_left.set(left),
            None => self.fail(ParseError::FormattingWork),
        }
    }

    /// Takes `attrs` from the attribute budgets. False when they do not fit.
    fn take_attrs(&self, attrs: &[Attribute]) -> bool {
        let bytes: usize = attrs
            .iter()
            .map(|a| a.name.local.len() + a.value.len())
            .sum();
        let count = self.attrs_left.get().checked_sub(attrs.len());
        let bytes = self.attr_bytes_left.get().checked_sub(bytes);
        if let (Some(count), Some(bytes)) = (count, bytes) {
            self.attrs_left.set(count);
            self.attr_bytes_left.set(bytes);
            true
        } else {
            self.fail(ParseError::AttributeBudget);
            false
        }
    }

    fn count_node(&self) {
        self.nodes.set(self.nodes.get().saturating_add(1));
        if self.nodes.get() > self.max_nodes {
            self.fail(ParseError::TooManyNodes);
        }
    }

    fn depth_of(&self, handle: Handle) -> u32 {
        self.depths.borrow().get(&handle).copied().unwrap_or(0)
    }

    /// Records the depth of an element placed one level below `above`.
    fn attach(&self, above: Handle, child: Handle) {
        let depth = self.depth_of(above).saturating_add(1);
        self.depths.borrow_mut().insert(child, depth);
        self.max_depth.set(self.max_depth.get().max(depth));
        if depth > self.depth_limit {
            self.fail(ParseError::TooDeep);
        }
    }

    /// Whether the node next to a new text is already a text, which absorbs it.
    fn merges_text(&self, parent_or_sibling: Handle, before: bool) -> bool {
        let html = self.sink.0.borrow();
        html.tree
            .get(parent_or_sibling)
            .and_then(|n| {
                if before {
                    n.prev_sibling()
                } else {
                    n.last_child()
                }
            })
            .is_some_and(|n| n.value().is_text())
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
        // Over budget, the element is still made: the tree builder needs it.
        let attrs = if self.take_attrs(&attrs) {
            attrs
        } else {
            Vec::new()
        };
        let formatting = is_formatting(&name.local).then_some(attrs.len());
        let handle = TreeSink::create_element(&self.sink, name, attrs, flags);
        if let Some(count) = formatting {
            let count = u32::try_from(count).unwrap_or(u32::MAX);
            self.formatting.borrow_mut().insert(handle, count);
        }
        handle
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
        match &child {
            NodeOrText::AppendNode(node) => self.attach(*parent, *node),
            NodeOrText::AppendText(_) if !self.merges_text(*parent, false) => self.count_node(),
            NodeOrText::AppendText(_) => {}
        }
        TreeSink::append(&self.sink, parent, child);
    }

    // Both calls below are foster parenting: the new element sits above the
    // table on the open stack, so its depth counts from the table.
    fn append_based_on_parent_node(
        &self,
        element: &Handle,
        prev_element: &Handle,
        child: NodeOrText<Handle>,
    ) {
        match &child {
            NodeOrText::AppendNode(node) => self.attach(*element, *node),
            NodeOrText::AppendText(_) => self.count_node(),
        }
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
        let contents = TreeSink::get_template_contents(&self.sink, target);
        // The contents sit at the depth of their template, not at zero.
        let depth = self.depth_of(*target);
        self.depths.borrow_mut().insert(contents, depth);
        contents
    }

    fn same_node(&self, x: &Handle, y: &Handle) -> bool {
        TreeSink::same_node(&self.sink, x, y)
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        TreeSink::set_quirks_mode(&self.sink, mode);
    }

    fn append_before_sibling(&self, sibling: &Handle, new_node: NodeOrText<Handle>) {
        match &new_node {
            NodeOrText::AppendNode(node) => self.attach(*sibling, *node),
            NodeOrText::AppendText(_) if !self.merges_text(*sibling, true) => self.count_node(),
            NodeOrText::AppendText(_) => {}
        }
        TreeSink::append_before_sibling(&self.sink, sibling, new_node);
    }

    // Repeated `<html>` and `<body>` tags merge into one element, which costs
    // an insert into a sorted list per attribute: keep that list short.
    fn add_attrs_if_missing(&self, target: &Handle, mut attrs: Vec<Attribute>) {
        let has = self
            .sink
            .0
            .borrow()
            .tree
            .get(*target)
            .and_then(|n| n.value().as_element().map(|e| e.attrs.len()))
            .unwrap_or(0);
        attrs.truncate(self.max_element_attrs.saturating_sub(has));
        if self.take_attrs(&attrs) {
            TreeSink::add_attrs_if_missing(&self.sink, target, attrs);
        }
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

    /// `unit(0)` to `unit(n - 1)`, joined.
    fn each(n: usize, unit: impl Fn(usize) -> String) -> String {
        (0..n).map(unit).collect::<Vec<_>>().concat()
    }

    fn names(prefix: &str, n: usize, sep: &str) -> String {
        (0..n).fold(String::new(), |mut out, i| {
            out.push_str(sep);
            out.push_str(prefix);
            out.push_str(&i.to_string());
            out
        })
    }

    fn assert_ok(body: &str) {
        let result = parse_bounded(body);
        assert!(result.is_ok(), "rejected: {:?}", result.err());
    }

    #[test]
    fn attribute_flood_aborts_before_parse() {
        let body = format!("<b{}>x</b>", names("a", 2_000, " "));
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    #[test]
    fn end_tag_attribute_flood_aborts() {
        let body = format!("<p></p{}>", names("a", 2_000, " "));
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    #[test]
    fn slash_separated_attributes_are_counted() {
        let body = format!("<div{}>", names("a", 2_000, "/"));
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    #[test]
    fn quote_separated_attributes_are_counted() {
        let attrs: String = each(2_000, |i| format!("a{i}=\"\""));
        let body = format!("<div {attrs}>");
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    #[test]
    fn formatting_clone_bomb_is_refused() {
        let bold: String = each(500, |i| format!("<b i{i}{}>", names("a", 901, " ")));
        let body = format!("<p>{bold}</p>{}", "<p>x</p>".repeat(150));
        assert!(parse_bounded(&body).is_err());
    }

    #[test]
    fn formatting_compare_bomb_is_refused() {
        // Every later <b> makes html5ever clone and sort each listed <b>.
        let bold: String = each(400, |i| format!("<b i{i}{}>", names("a", 900, " ")));
        let body = format!("<p>{bold}</p>{}", "<b></b>".repeat(100_000));
        assert!(parse_bounded(&body).is_err());
    }

    #[test]
    fn formatting_end_tag_clone_bomb_is_refused() {
        // The table puts <b> out of scope: each `</b>` copies it and gives up.
        let body = format!(
            "<b{}><table>{}",
            names("a", 999, " "),
            "</b>".repeat(100_000)
        );
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::FormattingWork));
    }

    #[test]
    fn merged_body_attributes_are_capped() {
        let tags: String = each(50, |i| {
            format!("<body{}>", names(&format!("k{i}x"), 900, " "))
        });
        let doc = parse_bounded(&tags).unwrap_or_else(|e| panic!("{e:?}"));
        let most = elements_outside_template(&doc)
            .iter()
            .map(|e| e.value().attrs().count())
            .max();
        assert!(most <= Some(1_000), "{most:?}");
    }

    #[test]
    fn markup_text_inside_script_is_not_a_tag() {
        let words = "x ".repeat(1_500);
        let body = format!("<script>for(i=0;i<n;i++){{ {words} }}</script><p>ok</p>");
        assert_ok(&body);
    }

    #[test]
    fn markup_text_inside_comment_and_rawtext_is_not_a_tag() {
        let flood = format!("<n{}>", names("a", 2_000, " "));
        for body in [
            format!("<!--{flood}-->"),
            format!("<style>{flood}</style>"),
            format!("<textarea>{flood}</textarea>"),
            format!("<title>{flood}</title>"),
            format!("<script><!--<script></script>{flood}--></script>"),
            format!("<plaintext>{flood}"),
            format!("<svg><![CDATA[>{flood}]]></svg>"),
            format!("<?pi {}?>", names("a", 2_000, " ")),
        ] {
            assert_ok(&body);
        }
    }

    #[test]
    fn foreign_style_and_title_do_not_hide_tags() {
        // In SVG and MathML these names are not raw text.
        let flood = format!("<g{}>", names("a", 2_000, " "));
        for body in [
            format!("<svg><style>{flood}</style></svg>"),
            format!("<svg><script>{flood}</script></svg>"),
            format!("<math><title>{flood}</title></math>"),
            format!("<![CDATA[>{flood}]]>"),
        ] {
            assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
        }
    }

    #[test]
    fn long_attribute_values_are_accepted() {
        let long = "A".repeat(300_000);
        assert_ok(&format!("<img src=\"data:image/png;base64,{long}\">"));
        assert_ok(&format!("<div data-state='{{\"k\":\"{long}\"}}'></div>"));
        assert_ok(&format!(
            "<svg><path d=\"M0 0 {}\"/></svg>",
            "L1 1 ".repeat(60_000)
        ));
    }

    #[test]
    fn depth_is_counted_through_template_contents() {
        let body = "<template><div><div><div>".repeat(300);
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TooDeep));
    }

    #[test]
    fn many_newlines_are_not_counted_as_nodes() {
        let body = format!("<pre>{}</pre>", "a\n".repeat(600_000));
        assert_ok(&body);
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
    fn attribute_total_is_bounded_across_tags() {
        let limits = Limits {
            max_total_attrs: 100,
            ..Limits::DEFAULT
        };
        let body = "</p a b>".repeat(51);
        assert_eq!(
            parse_with(&body, &limits).err(),
            Some(ParseError::AttributeBudget)
        );
        assert!(parse_with(&"</p a b>".repeat(50), &limits).is_ok());
    }

    #[test]
    fn too_many_distinct_long_names_are_refused() {
        for body in [
            each(2_001, |i| format!("<br attribute{i}>")),
            each(2_001, |i| format!("<element{i}>x</element{i}>")),
            each(2_001, |i| format!("</element{i}>")),
            each(2_001, |i| format!("</p attribute{i}=1>")),
            // Six bytes here, eight once html5ever has replaced the NULs.
            each(2_001, |i| format!("<br {i:04}\0\0>")),
        ] {
            assert!(parse_bounded(&body).is_err(), "{}", &body[..30]);
        }
    }

    #[test]
    fn repeated_and_short_names_are_accepted() {
        assert_ok(&"<br data-testid DATA-REACTID aria-labelledby>".repeat(200_000));
        assert_ok(&each(2_000, |i| format!("<br attribute{i}>")));
        assert_ok(&each(20_000, |i| format!("<br a{i}>")));
    }

    #[test]
    fn unterminated_attribute_flood_aborts() {
        let body = format!("<a{}", names("a", 2_000, " "));
        assert_eq!(parse_bounded(&body).err(), Some(ParseError::TagLimit));
    }

    const MIB10: usize = 10 << 20;

    /// `head`, then `unit(i)` until the body reaches 10 MiB.
    fn fill(head: String, unit: impl Fn(usize) -> String) -> String {
        let mut body = head;
        let mut i = 0;
        while body.len() < MIB10 {
            body.push_str(&unit(i));
            i += 1;
        }
        body
    }

    fn bold(entries: usize, attrs: usize) -> String {
        let tags: String = each(entries, |i| format!("<b i{i}{}>", names("a", attrs, " ")));
        format!("<p>{tags}</p>")
    }

    /// `n` names over seven bytes that share one bucket of the `string_cache` table.
    fn colliding(n: usize) -> Vec<String> {
        (0u64..)
            .map(|i| format!("z{i:08x}"))
            .filter(|s| {
                html5ever::LocalName::from(s.as_str())
                    .get_hash()
                    .trailing_zeros()
                    >= 12
            })
            .take(n)
            .collect()
    }

    /// Two live elements hold 1,999 colliding names, then `unit` repeats the
    /// first interned one, which sits at the end of the chain.
    fn collide(unit: impl Fn(&str) -> String) -> String {
        let names = colliding(1_999);
        let (first, second) = names.split_at(999);
        let head = format!("<br {}><br {}>", first.join(" "), second.join(" "));
        let unit = names.first().map(|n| unit(n)).unwrap_or_default();
        fill(head, |_| unit.clone())
    }

    fn hostile(name: &str) -> String {
        let fixed = |unit: &'static str| fill(String::new(), move |_| unit.to_owned());
        match name {
            "end_tag_attrs" => fill("<p></p".to_owned(), |i| format!(" a{i}")) + ">",
            "slash_attrs" => fill("<div".to_owned(), |i| format!("/a{i}")) + ">",
            "clone_bomb" => fill(bold(500, 901), |_| "<p>x</p>".to_owned()),
            "compare_bomb" => fill(bold(400, 900), |_| "<b></b>".to_owned()),
            "compare_light" => fill(bold(505, 0), |_| "<b></b>".to_owned()),
            "value_clones" => fill(format!("<p><b a='{}'></p>", "v".repeat(1 << 20)), |_| {
                "<p>x</p>".to_owned()
            }),
            "start_tags_999_attrs" => {
                let tag = format!("<br{}>", names("a", 999, " "));
                fill(String::new(), |_| tag.clone())
            }
            "end_tags_999_attrs" => {
                let tag = format!("</p{}>", names("a", 999, " "));
                fill(String::new(), |_| tag.clone())
            }
            "distinct_attr_names" => fill(String::new(), |i| {
                format!("<br{}>", names(&format!("attribute{i}x"), 999, " "))
            }),
            "body_merge" => fill(String::new(), |i| {
                format!("<body{}>", names(&format!("k{i}x"), 999, " "))
            }),
            "deep_then_end_tags" => fill("<span>".repeat(505), |_| "</x>".to_owned()),
            "deep_then_p" => fill("<span>".repeat(505), |_| "<p></p>".to_owned()),
            "collide_end_tag" => collide(|n| format!("</{n}>")),
            "collide_end_attr" => collide(|n| format!("</p {n}>")),
            "collide_start_attr" => collide(|n| format!("<br {n}>")),
            "collide_tags_999" => {
                let tag = format!("<br {}>", colliding(999).join(" "));
                fill(String::new(), |_| tag.clone())
            }
            "bold_end_flood" => fill(format!("<p><b></b></p>{}", "<span>".repeat(505)), |_| {
                "</b>".to_owned()
            }),
            "end_tag_clones" => fill(format!("<b{}><table>", names("a", 999, " ")), |_| {
                "</b>".to_owned()
            }),
            "table_text" => fill("<table>".to_owned(), |_| "a\n<!---->".to_owned()),
            "table_newlines" => fill("<table>".to_owned(), |_| "a\n".to_owned()),
            "foster_nest" => fill("<table>".to_owned(), |_| "<div><table>".to_owned()),
            "adoption" => fixed("<b><i><div></b></i>"),
            "links_in_table" => fixed("<table><a>1<div>"),
            "template_depth" => fixed("<template><div>"),
            "nested_div" => fixed("<div>"),
            "flat_p" => fixed("<p>x</p>"),
            "script_with_lt" => fill("<script>".to_owned(), |_| "if(a<n){b = 1}\n".to_owned()),
            "data_uri" => format!("<img src='data:,{}'>", "A".repeat(MIB10)),
            "newlines" => fill("<pre>".to_owned(), |_| "a\n".to_owned()),
            "ampersands" => fixed("&amp;"),
            "bare_lt" => fixed("<"),
            "comments" => fixed("<!---->"),
            _ => String::new(),
        }
    }

    const HOSTILE: &[&str] = &[
        "collide_end_tag",
        "collide_end_attr",
        "collide_start_attr",
        "collide_tags_999",
        "bold_end_flood",
        "end_tag_attrs",
        "slash_attrs",
        "clone_bomb",
        "compare_bomb",
        "compare_light",
        "value_clones",
        "start_tags_999_attrs",
        "end_tags_999_attrs",
        "distinct_attr_names",
        "body_merge",
        "end_tag_clones",
        "table_text",
        "table_newlines",
        "foster_nest",
        "adoption",
        "links_in_table",
        "deep_then_end_tags",
        "deep_then_p",
        "template_depth",
        "nested_div",
        "flat_p",
        "script_with_lt",
        "data_uri",
        "newlines",
        "ampersands",
        "bare_lt",
        "comments",
    ];

    /// One process per case gives a peak memory figure:
    /// `HOSTILE=clone_bomb /usr/bin/time -l <test binary> hostile_timing_report --ignored --nocapture`
    #[test]
    #[ignore = "release timing report: cargo test --release -p marauders-core hostile_timing_report -- --ignored --nocapture"]
    fn hostile_timing_report() {
        let only = std::env::var("HOSTILE").ok();
        for name in HOSTILE {
            if only.as_deref().is_some_and(|o| o != *name) {
                continue;
            }
            let body = hostile(name);
            let start = std::time::Instant::now();
            let (result, (nodes, depth)) = parse_inner(&body, &Limits::DEFAULT);
            let elapsed = start.elapsed();
            let outcome = match &result {
                Ok(_) => "Ok".to_owned(),
                Err(e) => format!("Err({e:?})"),
            };
            println!(
                "REPORT {name}: bytes={} outcome={outcome} nodes={nodes} depth={depth} elapsed={elapsed:?}",
                body.len()
            );
        }
    }

    /// The scanner must see the same tags as html5ever, and never fewer
    /// attributes. It counts repeats, which html5ever drops.
    fn scanner_agrees(body: &str, chunk_bytes: usize) -> Result<(), String> {
        let limits = Limits {
            chunk_bytes,
            max_depth: u32::MAX,
            max_nodes: usize::MAX,
            max_tag_attrs: usize::MAX,
            max_total_attrs: usize::MAX,
            attr_bytes_floor: usize::MAX,
            max_long_names: usize::MAX,
            max_format_work: u64::MAX,
        };
        let mut parse = Parse::new(body, &limits);
        parse.scanned = Some(Vec::new());
        parse.tokenizer.sink.tags.replace(Some(Vec::new()));
        parse.run(&limits).map_err(|e| format!("{e:?}"))?;
        let parsed = parse.tokenizer.sink.tags.take().unwrap_or_default();
        let scanned = parse.scanned.take().unwrap_or_default();
        let same = parsed.len() == scanned.len()
            && parsed.iter().zip(&scanned).all(
                |(&(end, attrs, repeated), &(scanned_end, scanned))| {
                    end == scanned_end && (scanned == attrs || (repeated && scanned > attrs))
                },
            );
        let names = parse.tokenizer.sink.names.borrow();
        if !names.is_subset(&parse.scanned_names) {
            return Err(format!(
                "parser names {names:?} scanner {:?}",
                parse.scanned_names
            ));
        }
        if same {
            Ok(())
        } else {
            Err(format!("parser {parsed:?} scanner {scanned:?}"))
        }
    }

    const PIECES: &[&str] = &[
        "<",
        "</",
        ">",
        "/",
        "=",
        "\"",
        "'",
        "!",
        "?",
        "-",
        "--",
        "[",
        "]",
        "&",
        "&amp;",
        "&#x3c;",
        " ",
        "\t",
        "\r",
        "\n",
        "\x0c",
        "\0",
        "é",
        "\u{feff}",
        "a",
        "b",
        "x",
        "p",
        "script",
        "SCRIPT",
        "style",
        "title",
        "textarea",
        "noscript",
        "iframe",
        "xmp",
        "noembed",
        "noframes",
        "plaintext",
        "svg",
        "math",
        "mi",
        "desc",
        "foreignObject",
        "table",
        "select",
        "template",
        "frameset",
        "head",
        "body",
        "html",
        "<!--",
        "-->",
        "--!>",
        "<![CDATA[",
        "]]>",
        "<!DOCTYPE",
        "PUBLIC",
        "<script>",
        "</script>",
        "<style>",
        "</style>",
        "<svg>",
        "</svg>",
        "<math>",
        "<title>",
        "</title>",
        "<textarea>",
        "<noscript>",
        "<table>",
        "<template>",
        "<frameset>",
        "<plaintext>",
        " a",
        " b=",
        " c='",
        " d=\"",
        "abcdefgh",
        "Data-LONG",
        "\0\0\0",
    ];

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(20_000))]

        #[test]
        fn scanner_matches_html5ever_on_markup_soup(
            pieces in proptest::collection::vec(proptest::sample::select(PIECES), 0..60),
            chunk in 1usize..40,
        ) {
            let body = pieces.concat();
            proptest::prop_assert_eq!(scanner_agrees(&body, chunk), Ok(()), "{:?}", body);
        }

        #[test]
        fn scanner_matches_html5ever_on_any_text(body in "[<>/!?='\"a-zA-Z &#;\\[\\]\r\n\t-]{0,120}") {
            proptest::prop_assert_eq!(scanner_agrees(&body, 7), Ok(()), "{:?}", body);
        }
    }

    #[test]
    fn bom_at_a_chunk_boundary_is_not_dropped() {
        assert_eq!(scanner_agrees("<\u{feff}!<p a>", 1), Ok(()));
        let doc = parse_with("<p>a\u{feff}b</p>", &small(1_000_000, 512))
            .unwrap_or_else(|e| panic!("{e:?}"));
        let text: String = doc.root_element().text().collect();
        assert_eq!(text, "a\u{feff}b");
        let split = Limits {
            chunk_bytes: 4,
            ..Limits::DEFAULT
        };
        let doc =
            parse_with("\u{feff}<p>a\u{feff}</p>", &split).unwrap_or_else(|e| panic!("{e:?}"));
        let text: String = doc.root_element().text().collect();
        assert_eq!(text, "a\u{feff}");
    }

    #[test]
    fn scanner_interns_the_names_html5ever_interns() {
        let body = "<Element-LONG DATA-Name=1 ab\0\0cd/another-name></Element-long x-attribute>";
        assert_eq!(scanner_agrees(body, 3), Ok(()));
    }

    #[test]
    fn scanner_matches_html5ever_on_script_escapes() {
        for body in [
            "<script><!--<script></script><p a></script><p b>",
            "<script><!--<script>--></script><p a>",
            "<script><!--a--></script x y><p a>",
            "<script><!--<scriptx></script><p a>",
            "<script><!--<script/--></script><p a>",
            "<script><!-></script><p a>",
            "<style></stylex a></style/ b><p c>",
            "<!--><p a><!---><p b><!----!><p c><!--x--!><p d>",
            "<!DOCTYPE html PUBLIC \"a>b\"><p a>",
            "</ a><p b></><p c>",
        ] {
            assert_eq!(scanner_agrees(body, 3), Ok(()), "{body:?}");
        }
    }
}
