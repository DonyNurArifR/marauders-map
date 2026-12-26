//! CSS selectors (PLAN 4.12.1, 4.12.2). Owner: rust-extract.
//!
//! Only CSS runs in v1 (`XPath` is removed, see DECISIONS D-82). A field
//! selector is accepted only if a strict grammar parses all of it (an allow
//! list, not a deny list). Anything else is a schema error. The text handed to
//! scraper is the canonical form written from the parsed value, never the
//! input.
//!
//! Grammar (ASCII only):
//!
//! - a list of at most 16 complex selectors, separated by commas;
//! - a complex selector is compounds joined by a descendant space, `>` or `+`
//!   (at most 8 combinators in all);
//! - a compound is a type name or `*`, then any of `#id`, `.class`,
//!   `[attr]`, `[attr OP value]` (`OP` one of `=`, `~=`, `^=`, `$=`, `*=`,
//!   `|=`; the value a quoted string without backslashes or an identifier),
//!   `:first-child`, `:first-of-type`, `:last-child`, `:last-of-type`,
//!   `:nth-child(arg)`, `:nth-of-type(arg)` and `:not(one simple)`;
//! - a compound that is not the last one in its complex (the left side of a
//!   combinator) may use only a type, `*`, `#id`, `.class`, `[attr]` and
//!   `[attr=value]`;
//! - nothing else: no backslash, comment, `~` combinator, `:has`, `:is`,
//!   `:where` or other pseudo-class, no pseudo-element, no `|` namespace.
//!
//! The `::attr(name)` suffix is recognised only at the very end.
//!
//! Time (D-87): matching tests one element at a time in document order and
//! checks the extraction [`Budget`] between tests. The grammar caps the work of
//! one test: identical simple selectors in a compound are kept once, at most
//! [`MAX_COMPOUND_SIMPLES`] distinct ones per compound, [`MAX_SIMPLES`] per
//! list and [`MAX_SCAN_SIMPLES`] of the operators that scan a whole value.

use std::collections::{HashMap, HashSet};

use scraper::selector::{Parser as ScraperParser, Simple as ScraperImpl};
use scraper::{ElementRef, Html};
use selectors::context::{
    MatchingContext, MatchingForInvalidation, MatchingMode, NeedsSelectorFlags, QuirksMode,
    SelectorCaches,
};
use selectors::parser::{ParseRelative, SelectorList};

use crate::error::Error;
use crate::extract::budget::Budget;

/// Longest CSS field string accepted, in bytes.
pub(crate) const MAX_SELECTOR_BYTES: usize = 1024;
/// Most top-level combinators (descendant, child, adjacent) in one field.
pub(crate) const MAX_COMBINATORS: usize = 8;
/// Most complex selectors in one comma list.
pub(crate) const MAX_LIST: usize = 16;
/// Longest name (type, class, id, attribute), in bytes.
const MAX_NAME: usize = 128;
/// Longest attribute value, in bytes.
const MAX_VALUE: usize = 256;
/// Longest `nth-*` argument, in bytes.
const MAX_NTH: usize = 16;
/// Most distinct simple selectors in one compound.
pub(crate) const MAX_COMPOUND_SIMPLES: usize = 8;
/// Most simple selectors in a whole list.
pub(crate) const MAX_SIMPLES: usize = 32;
/// Most `~=` and `*=` tests in a whole list.
pub(crate) const MAX_SCAN_SIMPLES: usize = 4;
/// Matches kept for one field. Later matches are dropped with a warning.
pub(crate) const MAX_MATCHES: usize = 10_000;
/// Distinct class tokens longer than seven bytes that may share one
/// `string_cache` bucket on a page (see [`class_budget`]).
pub(crate) const MAX_CHAIN: usize = 64;
/// Distinct class tokens longer than seven bytes allowed on one page.
pub(crate) const MAX_DISTINCT_LONG_CLASSES: usize = 100_000;
/// Work units (one per node visited and one per text byte) for one field.
pub(crate) const MAX_TEXT_WORK: u64 = 32 * 1024 * 1024;

/// Nodes visited by [`text_of`] between two budget checks.
const TEXT_CHECK_STEPS: usize = 1024;

/// A compiled CSS field: the selector and the attribute to read, if any.
#[derive(Debug)]
pub(crate) struct CssTarget {
    pub(crate) selector: SelectorList<ScraperImpl>,
    pub(crate) attr: Option<String>,
    /// True when the selector tests a class (anywhere, including `:not`), so
    /// the class budget applies. `#id` does not intern, so it does not count.
    pub(crate) may_test_class: bool,
    /// The text handed to the selector parser: the canonical form of what was parsed.
    pub(crate) canonical: String,
}

/// One simple selector of the grammar.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Simple {
    Id(String),
    Class(String),
    Attr {
        name: String,
        op: Option<&'static str>,
        value: Option<String>,
    },
    FirstChild,
    FirstOfType,
    LastChild,
    LastOfType,
    NthChild(String),
    NthOfType(String),
    Not(Box<Simple>),
    /// A type name, only as the argument of `:not`.
    Type(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Compound {
    /// A type name, or `*`.
    tag: Option<String>,
    simples: Vec<Simple>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comb {
    Descendant,
    Child,
    Adjacent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Complex {
    /// The first compound has no combinator before it.
    parts: Vec<(Option<Comb>, Compound)>,
}

fn bad(what: &str) -> Error {
    Error::Config(format!("CSS selector: {what}"))
}

/// Recursive descent over the bytes of one field. Only ASCII is consumed, so
/// every slice taken is valid UTF-8.
struct Grammar<'a> {
    s: &'a [u8],
    pos: usize,
    combinators: usize,
}

fn text(bytes: &[u8]) -> Result<String, Error> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| bad("not valid text"))
}

fn starts_name(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn starts_compound(c: u8) -> bool {
    starts_name(c) || matches!(c, b'*' | b'#' | b'.' | b'[' | b':')
}

impl Grammar<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn ident(&mut self) -> Result<String, Error> {
        let start = self.pos;
        match self.peek() {
            Some(c) if starts_name(c) => self.pos += 1,
            _ => return Err(bad("expected a name")),
        }
        while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            self.pos += 1;
        }
        if self.pos - start > MAX_NAME {
            return Err(bad("name too long"));
        }
        text(&self.s[start..self.pos])
    }

    /// A quoted value with no backslash and no line break.
    fn quoted(&mut self) -> Result<String, Error> {
        let Some(quote) = self.peek().filter(|c| matches!(c, b'"' | b'\'')) else {
            return Err(bad("expected a quoted value"));
        };
        self.pos += 1;
        let start = self.pos;
        loop {
            match self.peek() {
                None => return Err(bad("unterminated string")),
                Some(c) if c == quote => break,
                Some(b'\\') => return Err(bad("backslash is not supported")),
                Some(c) if c < 0x20 => return Err(bad("line break in string")),
                Some(_) => self.pos += 1,
            }
        }
        let value = text(&self.s[start..self.pos])?;
        self.pos += 1;
        if value.len() > MAX_VALUE {
            return Err(bad("attribute value too long"));
        }
        Ok(value)
    }

    fn attr(&mut self) -> Result<Simple, Error> {
        self.skip_ws();
        let name = self.ident()?;
        self.skip_ws();
        if self.eat(b']') {
            return Ok(Simple::Attr {
                name,
                op: None,
                value: None,
            });
        }
        let op = ["~=", "^=", "$=", "*=", "|=", "="]
            .into_iter()
            .find(|op| self.s[self.pos..].starts_with(op.as_bytes()))
            .ok_or_else(|| bad("unsupported attribute operator"))?;
        self.pos += op.len();
        self.skip_ws();
        let value = if matches!(self.peek(), Some(b'"' | b'\'')) {
            self.quoted()?
        } else {
            let v = self.ident()?;
            if v.len() > MAX_VALUE {
                return Err(bad("attribute value too long"));
            }
            v
        };
        self.skip_ws();
        if !self.eat(b']') {
            return Err(bad("expected ]"));
        }
        Ok(Simple::Attr {
            name,
            op: Some(op),
            value: Some(value),
        })
    }

    fn simple(&mut self) -> Result<Simple, Error> {
        match self.peek() {
            Some(b'#') => {
                self.pos += 1;
                Ok(Simple::Id(self.ident()?))
            }
            Some(b'.') => {
                self.pos += 1;
                Ok(Simple::Class(self.ident()?))
            }
            Some(b'[') => {
                self.pos += 1;
                self.attr()
            }
            Some(b':') => {
                self.pos += 1;
                if self.peek() == Some(b':') {
                    return Err(bad("pseudo-elements are not supported"));
                }
                self.pseudo()
            }
            _ => Err(bad("expected a selector")),
        }
    }

    fn pseudo(&mut self) -> Result<Simple, Error> {
        let name = self.ident()?.to_ascii_lowercase();
        let plain = match name.as_str() {
            "first-child" => Some(Simple::FirstChild),
            "first-of-type" => Some(Simple::FirstOfType),
            "last-child" => Some(Simple::LastChild),
            "last-of-type" => Some(Simple::LastOfType),
            _ => None,
        };
        if let Some(simple) = plain {
            return Ok(simple);
        }
        match name.as_str() {
            "nth-child" | "nth-of-type" => {
                if !self.eat(b'(') {
                    return Err(bad("expected ("));
                }
                let start = self.pos;
                while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'+' || c == b'-')
                {
                    self.pos += 1;
                }
                if self.pos - start > MAX_NTH {
                    return Err(bad("nth argument too long"));
                }
                let arg = text(&self.s[start..self.pos])?.to_ascii_lowercase();
                if !valid_nth(&arg) || !self.eat(b')') {
                    return Err(bad("unsupported nth argument"));
                }
                Ok(if name == "nth-child" {
                    Simple::NthChild(arg)
                } else {
                    Simple::NthOfType(arg)
                })
            }
            "not" => {
                if !self.eat(b'(') {
                    return Err(bad("expected ("));
                }
                self.skip_ws();
                let inner = match self.peek() {
                    Some(c) if starts_name(c) => Simple::Type(self.ident()?),
                    Some(b'#' | b'.' | b'[') => self.simple()?,
                    _ => return Err(bad(":not takes one simple selector")),
                };
                self.skip_ws();
                if !self.eat(b')') {
                    return Err(bad(":not takes one simple selector"));
                }
                Ok(Simple::Not(Box::new(inner)))
            }
            _ => Err(bad("pseudo-class not allowed")),
        }
    }

    fn compound(&mut self) -> Result<Compound, Error> {
        let tag = match self.peek() {
            Some(b'*') => {
                self.pos += 1;
                Some("*".to_owned())
            }
            Some(c) if starts_name(c) => Some(self.ident()?),
            _ => None,
        };
        let mut simples = Vec::new();
        while matches!(self.peek(), Some(b'#' | b'.' | b'[' | b':')) {
            let simple = self.simple()?;
            // A repeat changes no result, only the cost of every test.
            if !simples.contains(&simple) {
                if simples.len() == MAX_COMPOUND_SIMPLES {
                    return Err(bad("too many simple selectors in one compound"));
                }
                simples.push(simple);
            }
        }
        if tag.is_none() && simples.is_empty() {
            return Err(bad("expected a selector"));
        }
        Ok(Compound { tag, simples })
    }

    fn complex(&mut self) -> Result<Complex, Error> {
        let mut parts = vec![(None, self.compound()?)];
        loop {
            let spaced = self.skip_ws();
            let comb = match self.peek() {
                Some(b'>') => {
                    self.pos += 1;
                    self.skip_ws();
                    Comb::Child
                }
                Some(b'+') => {
                    self.pos += 1;
                    self.skip_ws();
                    Comb::Adjacent
                }
                Some(c) if spaced && starts_compound(c) => Comb::Descendant,
                _ => break,
            };
            self.combinators += 1;
            if self.combinators > MAX_COMBINATORS {
                return Err(bad("too many combinators"));
            }
            parts.push((Some(comb), self.compound()?));
        }
        Ok(Complex { parts })
    }
}

/// `an+b` in its CSS forms, `odd`, `even`, or an integer. Digits are capped at
/// four, so the value fits in scraper's `i32` arithmetic.
fn valid_nth(arg: &str) -> bool {
    if matches!(arg, "odd" | "even") {
        return true;
    }
    let b = arg.as_bytes();
    let digits_at = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut i = 0;
    if matches!(b.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let d1 = digits_at(i);
    i += d1;
    if d1 > 4 {
        return false;
    }
    if b.get(i) == Some(&b'n') {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
            let d2 = digits_at(i);
            if d2 == 0 || d2 > 4 {
                return false;
            }
            i += d2;
        }
        return i == b.len();
    }
    d1 >= 1 && i == b.len()
}

/// The parsed comma list. Every complex selector except its last compound is
/// checked against the non-subject rule.
fn parse_list(text_in: &str) -> Result<Vec<Complex>, Error> {
    let mut g = Grammar {
        s: text_in.as_bytes(),
        pos: 0,
        combinators: 0,
    };
    let mut out = Vec::new();
    loop {
        g.skip_ws();
        let complex = g.complex()?;
        check_non_subject(&complex)?;
        check_of_type(&complex)?;
        out.push(complex);
        if out.len() > MAX_LIST {
            return Err(bad("too many selectors in one list"));
        }
        g.skip_ws();
        if !g.eat(b',') {
            break;
        }
    }
    if g.pos != g.s.len() {
        return Err(bad("unexpected character"));
    }
    Ok(out)
}

/// A compound left of a combinator may use only type, `*`, `#id`, `.class`,
/// `[attr]` and `[attr=value]`. Pseudo-classes and the other operators are
/// refused there: scraper evaluates them once per candidate ancestor, and that
/// cost is not bounded (measured: `[class~=x] p` over a 2 MB class attribute
/// took 19.9 s).
fn check_non_subject(c: &Complex) -> Result<(), Error> {
    let last = c.parts.len().saturating_sub(1);
    for (i, (_, compound)) in c.parts.iter().enumerate() {
        if i == last {
            continue;
        }
        for simple in &compound.simples {
            let allowed = match simple {
                Simple::Id(_) | Simple::Class(_) => true,
                Simple::Attr { op, .. } => matches!(op, None | Some("=")),
                _ => false,
            };
            if !allowed {
                return Err(bad("only a plain selector may come before a combinator"));
            }
        }
    }
    Ok(())
}

/// `:first-of-type`, `:last-of-type`, `:nth-of-type` need a type name. Without
/// one (`*:nth-of-type(2)`, bare `:last-of-type`) scraper evaluates every
/// element against its sibling run, which was quadratic over distinct tag
/// names (measured 0.43 s for 20,000 siblings).
fn check_of_type(c: &Complex) -> Result<(), Error> {
    for (_, compound) in &c.parts {
        let typed = matches!(compound.tag.as_deref(), Some(tag) if tag != "*");
        let of_type = compound.simples.iter().any(|s| {
            matches!(
                s,
                Simple::FirstOfType | Simple::LastOfType | Simple::NthOfType(_)
            )
        });
        if of_type && !typed {
            return Err(bad("an of-type pseudo needs a type name"));
        }
    }
    Ok(())
}

/// Caps the simple selectors of the whole list, which bounds one element test.
fn check_work(list: &[Complex]) -> Result<(), Error> {
    let (mut all, mut scans) = (0_usize, 0_usize);
    for (_, compound) in list.iter().flat_map(|c| &c.parts) {
        all += compound.simples.len();
        scans += compound.simples.iter().filter(|s| scans_value(s)).count();
    }
    if all > MAX_SIMPLES {
        return Err(bad("too many simple selectors in one field"));
    }
    if scans > MAX_SCAN_SIMPLES {
        return Err(bad("too many `~=` and `*=` tests in one field"));
    }
    Ok(())
}

/// `~=` and `*=` read the whole attribute value, so their cost is not bounded
/// by the length of the selector.
fn scans_value(simple: &Simple) -> bool {
    match simple {
        Simple::Attr { op, .. } => matches!(op, Some("~=" | "*=")),
        Simple::Not(inner) => scans_value(inner),
        _ => false,
    }
}

fn has_class(simple: &Simple) -> bool {
    match simple {
        Simple::Class(_) => true,
        Simple::Not(inner) => has_class(inner),
        _ => false,
    }
}

fn write_simple(simple: &Simple, out: &mut String) {
    match simple {
        Simple::Id(id) => {
            out.push('#');
            out.push_str(id);
        }
        Simple::Class(class) => {
            out.push('.');
            out.push_str(class);
        }
        Simple::Attr { name, op, value } => {
            out.push('[');
            out.push_str(name);
            if let (Some(op), Some(value)) = (op, value) {
                out.push_str(op);
                // A value came from one kind of quote, so the other kind is free.
                let quote = if value.contains('"') { '\'' } else { '"' };
                out.push(quote);
                out.push_str(value);
                out.push(quote);
            }
            out.push(']');
        }
        Simple::FirstChild => out.push_str(":first-child"),
        Simple::FirstOfType => out.push_str(":first-of-type"),
        Simple::LastChild => out.push_str(":last-child"),
        Simple::LastOfType => out.push_str(":last-of-type"),
        Simple::NthChild(arg) => {
            out.push_str(":nth-child(");
            out.push_str(arg);
            out.push(')');
        }
        Simple::NthOfType(arg) => {
            out.push_str(":nth-of-type(");
            out.push_str(arg);
            out.push(')');
        }
        Simple::Not(inner) => {
            out.push_str(":not(");
            write_simple(inner, out);
            out.push(')');
        }
        Simple::Type(name) => out.push_str(name),
    }
}

/// The canonical text of a parsed list.
fn canonical(list: &[Complex]) -> String {
    let mut out = String::new();
    for (n, complex) in list.iter().enumerate() {
        if n > 0 {
            out.push_str(", ");
        }
        for (comb, compound) in &complex.parts {
            match comb {
                None => {}
                Some(Comb::Descendant) => out.push(' '),
                Some(Comb::Child) => out.push_str(" > "),
                Some(Comb::Adjacent) => out.push_str(" + "),
            }
            if let Some(tag) = &compound.tag {
                out.push_str(tag);
            }
            for simple in &compound.simples {
                write_simple(simple, &mut out);
            }
        }
    }
    out
}

/// Split a trailing `::attr(name)` off a field string. Only the very end is
/// recognised, and only a plain name may sit between the parentheses.
fn split_attr(css: &str) -> Result<(&str, Option<String>), Error> {
    const MARK: &str = "::attr(";
    let Some(at) = css.rfind(MARK) else {
        return Ok((css, None));
    };
    let inner = css
        .get(at + MARK.len()..)
        .and_then(|rest| rest.strip_suffix(')'))
        .ok_or_else(|| bad("malformed ::attr(...) suffix"))?;
    let valid = !inner.is_empty()
        && inner.len() <= MAX_NAME
        && inner
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphanumeric() || b == b'_' || (b == b'-' && i > 0));
    if !valid {
        return Err(bad("invalid attribute name in ::attr(...)"));
    }
    Ok((&css[..at], Some(inner.to_ascii_lowercase())))
}

/// Compiles a CSS field string, with an optional `::attr(name)` suffix.
///
/// # Errors
/// [`Error::Config`] for an empty, too long, or unsupported selector, or a
/// malformed `::attr(...)` suffix.
pub(crate) fn compile(css: &str) -> Result<CssTarget, Error> {
    let css = css.trim();
    if css.is_empty() {
        return Err(bad("empty selector"));
    }
    if css.len() > MAX_SELECTOR_BYTES {
        return Err(bad("longer than 1024 bytes"));
    }
    let (sel_text, attr) = split_attr(css)?;
    let list = parse_list(sel_text)?;
    check_work(&list)?;
    let may_test_class = list
        .iter()
        .any(|c| c.parts.iter().any(|(_, p)| p.simples.iter().any(has_class)));
    let canonical = canonical(&list);
    let selector = SelectorList::parse(
        &ScraperParser,
        &mut cssparser::Parser::new(&canonical),
        ParseRelative::No,
    )
    .map_err(|_| bad("not accepted by the parser"))?;
    Ok(CssTarget {
        selector,
        attr,
        may_test_class,
        canonical,
    })
}

/// Refuses a page with more class tokens than the budget allows. Only a
/// selector that tests classes reaches this check (see [`matches`]).
///
/// Why: scraper's `has_class` interns every class token of an element into
/// `string_cache`'s process-wide table, which has a fixed hash and 4,096
/// buckets. A token of up to seven bytes is stored inline and never enters
/// the table. Longer tokens do, and an attacker can choose tokens that share
/// one bucket, making each lookup walk a long chain. The budget counts, per
/// bucket, the distinct long tokens of the page, and refuses past
/// [`MAX_CHAIN`]. Ordinary pages spread their tokens over the buckets, so a
/// page with tens of thousands of distinct class names still passes.
///
/// # Errors
/// [`Error::Extraction`] when one bucket chain or the total exceeds the budget.
pub(crate) fn class_budget(doc: &Html) -> Result<(), Error> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut chains: HashMap<usize, usize> = HashMap::new();
    for node in doc.tree.nodes() {
        let Some(el) = node.value().as_element() else {
            continue;
        };
        let Some(classes) = el.attr("class") else {
            continue;
        };
        for token in classes.split_ascii_whitespace() {
            // string_cache keeps tokens of up to seven bytes inline (no table).
            if token.len() <= 7 || !seen.insert(token) {
                continue;
            }
            let chain = chains.entry(bucket_of(token)).or_insert(0);
            *chain += 1;
            if *chain > MAX_CHAIN {
                return Err(Error::Extraction(format!(
                    "page has more than {MAX_CHAIN} class names that collide in one hash bucket"
                )));
            }
            if seen.len() > MAX_DISTINCT_LONG_CLASSES {
                return Err(Error::Extraction(format!(
                    "page has more than {MAX_DISTINCT_LONG_CLASSES} distinct long class names"
                )));
            }
        }
    }
    Ok(())
}

/// The `string_cache` bucket of `token`, computed without interning it. This
/// is the hash `string_cache` uses for dynamic atoms: the `phf` hash of the
/// string under the static set's key, low twelve bits.
pub(crate) fn bucket_of(token: &str) -> usize {
    let key = <html5ever::LocalNameStaticSet as string_cache::StaticAtomSet>::get().key;
    (phf_shared::hash(token, &key).f1 & 0xFFF) as usize
}

/// Elements matching `target`, in document order. The flag is true when more
/// than [`MAX_MATCHES`] matched and the rest were dropped.
///
/// One [`SelectorCaches`] serves the whole walk, so `nth-*` indexes stay
/// linear. scraper keeps its cached matcher private, so `selectors` is called
/// directly, with the arguments scraper uses.
///
/// # Errors
/// [`Error::Extraction`] when a class-testing selector exceeds the class
/// budget, or the time budget is used up.
pub(crate) fn matches<'a>(
    doc: &'a Html,
    target: &CssTarget,
    budget: &Budget,
) -> Result<(Vec<ElementRef<'a>>, bool), Error> {
    if target.may_test_class {
        class_budget(doc)?;
    }
    // The caches key on selector addresses: they must not outlive `target`.
    let mut caches = SelectorCaches::default();
    let mut context = MatchingContext::new(
        MatchingMode::Normal,
        None,
        &mut caches,
        QuirksMode::NoQuirks,
        NeedsSelectorFlags::No,
        MatchingForInvalidation::No,
    );
    let mut found: Vec<ElementRef<'a>> = Vec::new();
    for element in doc.tree.root().descendants().filter_map(ElementRef::wrap) {
        for selector in target.selector.slice() {
            budget.check()?;
            if selectors::matching::matches_selector(selector, 0, None, &element, &mut context) {
                if found.len() == MAX_MATCHES {
                    return Ok((found, true));
                }
                found.push(element);
                break;
            }
        }
    }
    Ok((found, false))
}

/// Text of one element: text nodes in document order, whitespace collapsed
/// and trimmed. The text of `script` and `style` elements is not included.
/// `work` counts node visits and text bytes across calls for one field, and
/// stops with [`Error::Extraction`] past [`MAX_TEXT_WORK`].
///
/// # Errors
/// [`Error::Extraction`] when the work or the time budget is passed.
pub(crate) fn text_of(
    el: ElementRef<'_>,
    work: &mut u64,
    budget: &Budget,
) -> Result<String, Error> {
    if matches!(el.value().name(), "script" | "style") {
        return Ok(String::new());
    }
    let mut raw = String::new();
    let mut stack: Vec<_> = el.children().collect();
    stack.reverse();
    let mut steps = 0_usize;
    while let Some(node) = stack.pop() {
        if steps.is_multiple_of(TEXT_CHECK_STEPS) {
            budget.check()?;
        }
        steps += 1;
        *work += 1;
        if let Some(text) = node.value().as_text() {
            *work += text.len() as u64;
            raw.push_str(text);
        } else if !node
            .value()
            .as_element()
            .is_some_and(|e| matches!(e.name(), "script" | "style"))
        {
            let kids: Vec<_> = node.children().collect();
            stack.extend(kids.into_iter().rev());
        }
        if *work > MAX_TEXT_WORK {
            return Err(Error::Extraction(format!(
                "text work exceeds {MAX_TEXT_WORK} units for one field"
            )));
        }
    }
    Ok(raw.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::{compile, matches, text_of};
    use crate::dom::parse_bounded;
    use crate::error::Error;
    use crate::extract::budget::Budget;

    fn long() -> Budget {
        Budget::new(std::time::Duration::from_secs(3_600))
    }

    fn first_text(html: &str, css: &str) -> String {
        let doc = parse_bounded(html).unwrap();
        let target = compile(css).unwrap();
        let (found, _) = matches(&doc, &target, &long()).unwrap();
        let mut work = 0;
        text_of(found[0], &mut work, &long()).unwrap()
    }

    #[test]
    fn css_text_trimmed() {
        let html = "<html><body><h1>\n   Blue   \n  Widget \t</h1></body></html>";
        assert_eq!(first_text(html, "h1"), "Blue Widget");
    }

    #[test]
    fn css_attribute() {
        let html = r#"<html><body><img class="hero" src="/a.png"></body></html>"#;
        let doc = parse_bounded(html).unwrap();
        let target = compile("img.hero::attr(src)").unwrap();
        assert_eq!(target.attr.as_deref(), Some("src"));
        let (found, _) = matches(&doc, &target, &long()).unwrap();
        assert_eq!(found[0].value().attr("src"), Some("/a.png"));
    }

    #[test]
    fn selector_bounds_are_enforced() {
        let long = "a".repeat(super::MAX_SELECTOR_BYTES + 1);
        assert!(matches!(compile(&long), Err(Error::Config(_))));
        let many = ["a"; super::MAX_COMBINATORS + 2].join(" ");
        assert!(matches!(compile(&many), Err(Error::Config(_))));
        assert!(matches!(
            compile("a::attr(bad name)"),
            Err(Error::Config(_))
        ));
        assert!(matches!(compile("a::attr(href"), Err(Error::Config(_))));
        assert!(matches!(compile("h2 ~ p"), Err(Error::Config(_))));
        assert!(compile("p[data-x~='a~b']").is_ok());
    }

    #[test]
    fn strict_grammar_refuses_bypasses() {
        for bad in [
            "p/*\"*/ ~ p",
            "p/*[*/ ~ p",
            "p/*\"*/:has(q)",
            "p:\\68 as(q)",
            "p/*\"*/.price",
            "p ~ p",
            "p:has(q)",
            ":empty p",
            ":last-child p",
            "[class~=zz] p",
            "p:first-child q",
            "p::before",
            "p:hover",
            "div:is(.a, .b)",
            "div:not(p q)",
            "p,",
            ",p",
            "p >",
            "p:nth-child(x)",
            "p\\,q",
            "a{}",
            "p:not(:first-child)",
            "*|p",
            "p|q",
        ] {
            assert!(compile(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn strict_grammar_accepts_allowed_forms() {
        for ok in [
            "div",
            "*",
            "#main",
            ".price",
            "a[href$=\".pdf\"]",
            "li:nth-child(2n+1)",
            "li:nth-of-type(odd)",
            "p:last-child",
            "ul > li + li:first-child",
            "div .a, p#x",
            "p:not(.x)",
            "div > p",
            "[data-x]",
            "input[type=text]",
        ] {
            assert!(compile(ok).is_ok(), "refused: {ok}");
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(4_000))]

        #[test]
        fn accepted_selectors_are_clean_and_never_panic(
            input in "[a-z0-9 .#:\\[\\]\"'=~*/(),>+|^$-]{0,48}"
        ) {
            if let Ok(target) = compile(&input) {
                assert_clean(&target.canonical);
            }
        }
    }

    /// Re-tokenises the canonical text with cssparser and fails on any token
    /// outside the grammar: a comment, `~` as a combinator, a backslash, an
    /// `@` rule, or a pseudo or function name that is not allowed.
    fn assert_clean(css: &str) {
        let mut parser = cssparser::Parser::new(css);
        walk(&mut parser, css);
    }

    fn walk(parser: &mut cssparser::Parser<'_>, css: &str) {
        use cssparser::Token;
        while let Ok(token) = parser.next_including_whitespace_and_comments().cloned() {
            match token {
                Token::Comment(_) | Token::AtKeyword(_) => {
                    panic!("rejected construct in canonical selector: {css}");
                }
                Token::Delim(c) => assert!(
                    matches!(c, '.' | '*' | '>' | '+' | ',' | '='),
                    "rejected delimiter {c:?} in canonical selector: {css}"
                ),
                Token::Colon => {
                    let next = parser.next_including_whitespace().cloned();
                    match next {
                        Ok(Token::Ident(name)) => assert!(
                            matches!(
                                name.to_ascii_lowercase().as_str(),
                                "first-child" | "first-of-type" | "last-child" | "last-of-type"
                            ),
                            "pseudo not allowed: {name} in {css}"
                        ),
                        Ok(Token::Function(name)) => assert!(
                            matches!(
                                name.to_ascii_lowercase().as_str(),
                                "nth-child" | "nth-of-type" | "not"
                            ),
                            "function not allowed: {name} in {css}"
                        ),
                        _ => panic!("bad colon in canonical selector: {css}"),
                    }
                }
                Token::Function(name) => {
                    assert!(
                        matches!(
                            name.to_ascii_lowercase().as_str(),
                            "nth-child" | "nth-of-type" | "not"
                        ),
                        "function not allowed: {name} in {css}"
                    );
                    let _ = parser.parse_nested_block(|p| {
                        walk(p, css);
                        Ok::<(), cssparser::ParseError<()>>(())
                    });
                }
                Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                    let _ = parser.parse_nested_block(|p| {
                        walk(p, css);
                        Ok::<(), cssparser::ParseError<()>>(())
                    });
                }
                _ => {}
            }
        }
    }

    #[test]
    fn class_test_is_found_by_selector_not_by_dots() {
        assert!(!compile("a[href$=\".pdf\"]").unwrap().may_test_class);
        assert!(compile(".price").unwrap().may_test_class);
        assert!(compile("div:not(.x)").unwrap().may_test_class);
    }

    #[test]
    fn many_distinct_classes_are_accepted() {
        let classes: Vec<String> = (0..20_000).map(|i| format!("post-{i:06}")).collect();
        let html = format!(
            r#"<html><body><p class="{}">x</p><span class="price">1</span></body></html>"#,
            classes.join(" ")
        );
        let doc = parse_bounded(&html).unwrap();
        let (found, _) = matches(&doc, &compile(".price").unwrap(), &long()).unwrap();
        assert_eq!(found.len(), 1);
    }

    fn colliding_tokens(n: usize) -> Vec<String> {
        let target = super::bucket_of("tok-000000");
        let mut out = Vec::new();
        let mut i = 0_usize;
        while out.len() < n {
            let token = format!("tok-{i:06}");
            if super::bucket_of(&token) == target {
                out.push(token);
            }
            i += 1;
        }
        out
    }

    #[test]
    fn colliding_class_chain_is_refused() {
        let tokens = colliding_tokens(super::MAX_CHAIN + 1);
        let html = format!(
            r#"<html><body><p class="{}">x</p></body></html>"#,
            tokens.join(" ")
        );
        let doc = parse_bounded(&html).unwrap();
        assert!(matches!(
            matches(&doc, &compile(".price").unwrap(), &long()),
            Err(Error::Extraction(_))
        ));
        assert!(matches(&doc, &compile("a[href$=\".pdf\"]").unwrap(), &long()).is_ok());
    }

    #[test]
    fn str_excludes_script_and_style_text() {
        let html =
            "<html><body><p>Price <script>var x=1;</script><style>p{}</style>10</p></body></html>";
        assert_eq!(first_text(html, "p"), "Price 10");
    }

    /// `n` formatted items joined into one string.
    fn repeat_fmt(n: usize, f: impl Fn(usize) -> String) -> String {
        let mut s = String::new();
        for i in 0..n {
            s += &f(i);
        }
        s
    }

    #[test]
    fn of_type_pseudo_needs_a_type_name() {
        for bad in [
            "*:nth-of-type(2)",
            ":last-of-type",
            ":first-of-type",
            "*:last-of-type",
            "div > :nth-of-type(odd)",
        ] {
            assert!(compile(bad).is_err(), "accepted: {bad}");
        }
        for ok in ["p:last-of-type", "li:nth-of-type(2)", "p:first-of-type"] {
            assert!(compile(ok).is_ok(), "refused: {ok}");
        }
    }

    fn page(body: &str) -> scraper::Html {
        parse_bounded(&format!("<html><body>{body}</body></html>")).unwrap()
    }

    fn over_budget<T: std::fmt::Debug>(result: Result<T, Error>) {
        match result {
            Err(Error::Extraction(m)) => assert!(m.contains("time budget"), "{m}"),
            other => panic!("expected the time budget error, got {other:?}"),
        }
    }

    #[test]
    fn matching_stops_between_elements() {
        // No element matches, so the check cannot depend on finding one.
        let doc = page(&"<p>x</p>".repeat(100));
        let target = compile("x + div p, .zz").unwrap();
        over_budget(matches(&doc, &target, &Budget::checks(10)));
        assert!(matches(&doc, &target, &long()).is_ok());
    }

    #[test]
    fn text_collection_is_under_the_budget() {
        let doc = page(&format!("<div>{}</div>", "<b>x</b>".repeat(5_000)));
        let (found, _) = matches(&doc, &compile("div").unwrap(), &long()).unwrap();
        let mut work = 0;
        over_budget(text_of(found[0], &mut work, &Budget::checks(2)));
    }

    #[test]
    fn matches_are_in_document_order() {
        // The second `p` is foster-parented before the table after the first
        // one was created.
        let doc = page("<table><tr><td><p>in</p></td></tr><p>out</p></table>");
        let (found, _) = matches(&doc, &compile("p").unwrap(), &long()).unwrap();
        let mut work = 0;
        assert_eq!(text_of(found[0], &mut work, &long()).unwrap(), "out");
    }

    #[test]
    fn nth_and_list_selectors_match_the_same_elements() {
        let doc = page("<ul><li>a</li><!----><li class=x>b</li>t<li>c</li></ul>");
        for (css, want) in [
            ("li:nth-child(2)", "b"),
            ("li:nth-of-type(2n+3)", "c"),
            ("li:last-child", "c"),
            (".x, .x, li:first-child", "a b"),
            ("ul > li + li:not(.x)", "c"),
        ] {
            let (found, _) = matches(&doc, &compile(css).unwrap(), &long()).unwrap();
            let got: Vec<String> = found
                .into_iter()
                .map(|e| text_of(e, &mut 0, &long()).unwrap())
                .collect();
            assert_eq!(got.join(" "), want, "{css}");
        }
    }

    #[test]
    fn repeated_simples_are_evaluated_once() {
        let css = format!("{}{} p", ".zz".repeat(100), "[z]".repeat(100));
        assert_eq!(compile(&css).unwrap().canonical, ".zz[z] p");
    }

    #[test]
    fn work_of_one_match_is_bounded() {
        let distinct = |n: usize| repeat_fmt(n, |i| format!("[a{i}]"));
        assert!(compile(&distinct(super::MAX_COMPOUND_SIMPLES)).is_ok());
        assert!(compile(&distinct(super::MAX_COMPOUND_SIMPLES + 1)).is_err());
        // Across the whole list.
        let list = |n: usize| {
            (0..n)
                .map(|i| format!("[a{i}]"))
                .collect::<Vec<_>>()
                .join(",")
        };
        assert!(compile(&list(super::MAX_LIST)).is_ok());
        let heavy = vec![distinct(3); super::MAX_LIST].join(" ,");
        assert!(compile(&heavy).is_err());
        // Operators that scan a whole attribute value.
        let scans = |n: usize| repeat_fmt(n, |i| format!("[a*=\"v{i}\"]"));
        assert!(compile(&scans(super::MAX_SCAN_SIMPLES)).is_ok());
        assert!(compile(&scans(super::MAX_SCAN_SIMPLES + 1)).is_err());
    }

    #[test]
    fn ordinary_utility_css_page_is_within_budget() {
        // 100,000 elements, 20 classes each, nested about 30 deep, with a span at every other level.
        let cls: String = repeat_fmt(20, |i| format!("u{i} "));
        let mut h = String::from("<html><body>");
        let mut open = 0;
        for i in 0..100_000 {
            h.push_str("<div class=\"");
            h.push_str(&cls);
            h.push_str("\">");
            open += 1;
            if i % 2 == 1 {
                h.push_str("<span>t</span>");
            }
            if open == 30 {
                for _ in 0..open {
                    h.push_str("</div>");
                }
                open = 0;
            }
        }
        for _ in 0..open {
            h.push_str("</div>");
        }
        h.push_str("</body></html>");
        let doc = parse_bounded(&h).unwrap();
        // 24 compounds, the most the grammar allows.
        let mut parts = vec![".u1 span"; 8];
        parts.extend(["b.zz"; 8]);
        let list = parts.join(", ");
        let target = compile(&list).unwrap();
        let (found, _) = matches(&doc, &target, &long()).unwrap();
        assert!(!found.is_empty());
    }

    #[test]
    fn sibling_runs_with_comments_and_text_still_match() {
        let mut h = String::from("<html><body><p>a</p>");
        h.push_str(&"<!---->".repeat(5_000));
        h.push_str(&"<p>b</p>".repeat(5_000));
        h.push_str("</body></html>");
        let doc = parse_bounded(&h).unwrap();
        let (found, _) = matches(&doc, &compile("p:nth-of-type(2)").unwrap(), &long()).unwrap();
        assert_eq!(found.len(), 1);
        let (found, _) = matches(&doc, &compile("p:last-of-type").unwrap(), &long()).unwrap();
        assert_eq!(found.len(), 1);
    }
}
