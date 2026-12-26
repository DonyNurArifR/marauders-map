//! CSS selectors (PLAN 4.12.1, 4.12.2). Owner: rust-extract.
//!
//! Only CSS runs in v1 (`XPath` is removed, see DECISIONS D-82). A selector
//! is first validated by scraper's parser. Its text is then read by a small
//! lexer (quotes, brackets and escapes are skipped) to bound the work:
//!
//! - at most 1,024 bytes and eight top-level combinators;
//! - no `~`, no `:has(...)`, and no combinator inside parentheses (so
//!   `:is(a b) c` is refused). The `nth-*` arguments are the only parentheses
//!   with `+`, `-` or spaces, and they hold no selectors;
//! - a selector that tests a class (a `.` outside brackets and quotes) runs
//!   only when the page's class tokens are within the chain budget of
//!   [`class_budget`];
//! - a `::attr(name)` suffix reads an attribute instead of text.

use std::collections::{HashMap, HashSet};

use scraper::{ElementRef, Html, Selector};

use crate::error::Error;

/// Longest CSS selector accepted, in bytes.
pub(crate) const MAX_SELECTOR_BYTES: usize = 1024;
/// Most top-level combinators (descendant, child, sibling) in one selector.
pub(crate) const MAX_COMBINATORS: usize = 8;
/// Matches kept for one field. Later matches are dropped with a warning.
pub(crate) const MAX_MATCHES: usize = 10_000;
/// Distinct class tokens longer than seven bytes that may share one
/// `string_cache` bucket on a page (see [`class_budget`]).
pub(crate) const MAX_CHAIN: usize = 64;
/// Distinct class tokens longer than seven bytes allowed on one page.
pub(crate) const MAX_DISTINCT_LONG_CLASSES: usize = 100_000;
/// Work units (one per node visited and one per text byte) for one field.
pub(crate) const MAX_TEXT_WORK: u64 = 32 * 1024 * 1024;

/// A compiled CSS field: the selector and the attribute to read, if any.
#[derive(Debug)]
pub(crate) struct CssTarget {
    pub(crate) selector: Selector,
    pub(crate) attr: Option<String>,
    /// True when the selector tests a class, so the class budget applies.
    pub(crate) may_test_class: bool,
}

/// Compiles a CSS field string, with an optional `::attr(name)` suffix.
///
/// # Errors
/// [`Error::Config`] for an empty, too long, invalid or over-complex selector,
/// or a malformed `::attr(...)` suffix.
pub(crate) fn compile(css: &str) -> Result<CssTarget, Error> {
    let css = css.trim();
    if css.is_empty() {
        return Err(Error::Config("empty CSS selector".to_owned()));
    }
    if css.len() > MAX_SELECTOR_BYTES {
        return Err(Error::Config(format!(
            "CSS selector longer than {MAX_SELECTOR_BYTES} bytes"
        )));
    }
    let (sel_text, attr) = split_attr(css)?;
    let selector =
        Selector::parse(sel_text).map_err(|_| Error::Config("invalid CSS selector".to_owned()))?;
    let facts = lex(sel_text)?;
    if facts.combinators > MAX_COMBINATORS {
        return Err(Error::Config(format!(
            "CSS selector has more than {MAX_COMBINATORS} combinators"
        )));
    }
    Ok(CssTarget {
        selector,
        attr,
        may_test_class: facts.class,
    })
}

/// Splits a trailing `::attr(name)` off a field string.
fn split_attr(css: &str) -> Result<(&str, Option<String>), Error> {
    const MARK: &str = "::attr(";
    let Some(at) = css.rfind(MARK) else {
        if css.contains("::attr") {
            return Err(Error::Config("malformed ::attr(...) suffix".to_owned()));
        }
        return Ok((css, None));
    };
    let inner = css
        .get(at + MARK.len()..)
        .and_then(|rest| rest.strip_suffix(')'))
        .ok_or_else(|| Error::Config("malformed ::attr(...) suffix".to_owned()))?;
    let valid = !inner.is_empty()
        && inner.len() <= 128
        && inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(Error::Config(
            "invalid attribute name in ::attr(...)".to_owned(),
        ));
    }
    Ok((&css[..at], Some(inner.to_ascii_lowercase())))
}

/// What the lexer found in a validated selector.
#[derive(Debug, Default, PartialEq, Eq)]
struct Facts {
    /// Top-level combinators: each `>`, `+`, `~`, and each whitespace run.
    combinators: usize,
    /// A `.` that starts a class name.
    class: bool,
}

fn refuse(what: &str) -> Error {
    Error::Config(format!("{what} is not supported in v1"))
}

/// Reads the facts of a selector that scraper has already accepted.
fn lex(css: &str) -> Result<Facts, Error> {
    let chars: Vec<char> = css.chars().collect();
    let mut facts = Facts::default();
    let mut quote: Option<char> = None;
    let mut in_bracket = false;
    let mut escaped = false;
    // One entry per open parenthesis: true for an `nth-*` argument list.
    let mut parens: Vec<bool> = Vec::new();
    let mut in_space = false;
    for (i, &c) in chars.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        if in_bracket {
            match c {
                '"' | '\'' => quote = Some(c),
                ']' => in_bracket = false,
                _ => {}
            }
            continue;
        }
        let in_nth = parens.last().copied().unwrap_or(false);
        match c {
            '"' | '\'' => quote = Some(c),
            '[' => in_bracket = true,
            '(' => {
                let name: String = chars[..i]
                    .iter()
                    .rev()
                    .take_while(|ch| ch.is_ascii_alphabetic() || **ch == '-')
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                parens.push(name.to_ascii_lowercase().contains("nth-"));
            }
            ')' => {
                parens.pop();
            }
            '~' => return Err(refuse("the ~ sibling combinator")),
            ':' if chars[i + 1..]
                .iter()
                .take(4)
                .collect::<String>()
                .eq_ignore_ascii_case("has(") =>
            {
                return Err(refuse(":has()"));
            }
            '.' => facts.class = true,
            c if c.is_whitespace() => {
                if !in_nth && !parens.is_empty() {
                    let before = chars[..i].iter().rev().find(|ch| !ch.is_whitespace());
                    let after = chars[i + 1..].iter().find(|ch| !ch.is_whitespace());
                    let joins =
                        matches!(before, Some(',' | '(')) || matches!(after, Some(',' | ')'));
                    if !joins {
                        return Err(refuse("a complex selector inside a pseudo-class"));
                    }
                } else if !in_nth && parens.is_empty() && !in_space {
                    facts.combinators += 1;
                }
                in_space = true;
                continue;
            }
            '>' | '+' if !in_nth && !parens.is_empty() => {
                return Err(refuse("a complex selector inside a pseudo-class"));
            }
            '>' | '+' if !in_nth => facts.combinators += 1,
            _ => {}
        }
        in_space = false;
    }
    Ok(facts)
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
/// # Errors
/// [`Error::Extraction`] when a class-testing selector exceeds the class budget.
pub(crate) fn matches<'a>(
    doc: &'a Html,
    target: &CssTarget,
) -> Result<(Vec<ElementRef<'a>>, bool), Error> {
    if target.may_test_class {
        class_budget(doc)?;
    }
    let mut found: Vec<ElementRef<'a>> =
        doc.select(&target.selector).take(MAX_MATCHES + 1).collect();
    let truncated = found.len() > MAX_MATCHES;
    found.truncate(MAX_MATCHES);
    Ok((found, truncated))
}

/// Text of one element: text nodes in document order, whitespace collapsed
/// and trimmed. The text of `script` and `style` elements is not included.
/// `work` counts node visits and text bytes across calls for one field, and
/// stops with [`Error::Extraction`] past [`MAX_TEXT_WORK`].
///
/// # Errors
/// [`Error::Extraction`] when the work budget is passed.
pub(crate) fn text_of(el: ElementRef<'_>, work: &mut u64) -> Result<String, Error> {
    if matches!(el.value().name(), "script" | "style") {
        return Ok(String::new());
    }
    let mut raw = String::new();
    let mut stack: Vec<_> = el.children().collect();
    stack.reverse();
    while let Some(node) = stack.pop() {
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

    fn first_text(html: &str, css: &str) -> String {
        let doc = parse_bounded(html).unwrap();
        let target = compile(css).unwrap();
        let (found, _) = matches(&doc, &target).unwrap();
        let mut work = 0;
        text_of(found[0], &mut work).unwrap()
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
        let (found, _) = matches(&doc, &target).unwrap();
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
    fn nested_and_sibling_combinators_refused() {
        for bad in [
            ":is(q div x12) div",
            "p:not(a b)",
            "p:has(~ q)",
            "p:has(q)",
            "div:is(a > b)",
            "h2 ~ p",
            "p ~ p",
        ] {
            assert!(matches!(compile(bad), Err(Error::Config(_))), "{bad}");
        }
        for ok in [
            "div:is(.a, .b)",
            "p[data-x~='a~b']",
            "li:nth-child(2n+1)",
            "div > p",
        ] {
            assert!(compile(ok).is_ok(), "{ok}");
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
        let (found, _) = matches(&doc, &compile(".price").unwrap()).unwrap();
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
            matches(&doc, &compile(".price").unwrap()),
            Err(Error::Extraction(_))
        ));
        assert!(matches(&doc, &compile("a[href$=\".pdf\"]").unwrap()).is_ok());
    }

    #[test]
    fn str_excludes_script_and_style_text() {
        let html =
            "<html><body><p>Price <script>var x=1;</script><style>p{}</style>10</p></body></html>";
        assert_eq!(first_text(html, "p"), "Price 10");
    }
}
