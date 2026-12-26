//! CSS selectors (PLAN 4.12.1, 4.12.2). Owner: rust-extract.
//!
//! Only CSS runs in v1 (`XPath` is removed, see DECISIONS D-82). Each selector
//! is bounded before it runs:
//!
//! - at most 1,024 bytes, at most eight combinators, and no general sibling
//!   combinator `~` (a scan over wide pages is quadratic, measured in D-82);
//! - a `::attr(name)` suffix reads an attribute instead of text;
//! - a selector that may test classes runs only when the page has at most
//!   2,000 distinct class tokens longer than seven bytes (see [`class_budget`]).

use scraper::{ElementRef, Html, Selector};

use crate::error::Error;

/// Longest CSS selector accepted, in bytes.
pub(crate) const MAX_SELECTOR_BYTES: usize = 1024;
/// Most combinators (descendant, child, sibling) in one selector.
pub(crate) const MAX_COMBINATORS: usize = 8;
/// Matches kept for one field. A list field drops later matches with a warning.
pub(crate) const MAX_MATCHES: usize = 10_000;
/// Distinct class tokens longer than seven bytes allowed on one page.
pub(crate) const MAX_LONG_CLASS_TOKENS: usize = 2_000;
/// Work units (one per node visited and one per text byte) for one field.
pub(crate) const MAX_TEXT_WORK: u64 = 32 * 1024 * 1024;

/// A compiled CSS field: the selector and the attribute to read, if any.
#[derive(Debug)]
pub(crate) struct CssTarget {
    pub(crate) selector: Selector,
    pub(crate) attr: Option<String>,
    /// True when the selector text has a `.`, so it may test classes.
    pub(crate) may_test_class: bool,
}

/// Compiles a CSS field string, with an optional `::attr(name)` suffix.
///
/// # Errors
/// [`Error::Config`] for an empty, too long, too combinator-heavy or invalid
/// selector, or a malformed `::attr(...)` suffix.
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
    if top_level(sel_text).any(|c| c == '~') {
        return Err(Error::Config(
            "the ~ sibling combinator is not supported in v1".to_owned(),
        ));
    }
    let combinators = count_combinators(sel_text);
    if combinators > MAX_COMBINATORS {
        return Err(Error::Config(format!(
            "CSS selector has more than {MAX_COMBINATORS} combinators"
        )));
    }
    let selector = Selector::parse(sel_text)
        .map_err(|_| Error::Config(format!("invalid CSS selector `{sel_text}`")))?;
    Ok(CssTarget {
        selector,
        attr,
        may_test_class: sel_text.contains('.'),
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
        return Err(Error::Config(format!("invalid attribute name `{inner}`")));
    }
    Ok((&css[..at], Some(inner.to_ascii_lowercase())))
}

/// The characters of `css` outside brackets, parentheses and quotes.
fn top_level(css: &str) -> impl Iterator<Item = char> + '_ {
    let mut depth = 0_usize;
    let mut quote: Option<char> = None;
    css.chars().filter(move |&c| {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            return false;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                false
            }
            '[' | '(' => {
                depth += 1;
                false
            }
            ']' | ')' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => depth == 0,
        }
    })
}

/// Counts combinators at the top level: each `>`, `+` or `~`, and each
/// whitespace run. Over-counts, which is the safe side.
fn count_combinators(css: &str) -> usize {
    let mut count = 0_usize;
    let mut in_space = false;
    for c in top_level(css) {
        match c {
            '>' | '+' | '~' => count += 1,
            _ if c.is_whitespace() => {
                if !in_space {
                    count += 1;
                }
                in_space = true;
                continue;
            }
            _ => {}
        }
        in_space = false;
    }
    count
}

/// Refuses a page with more distinct long class tokens than the budget (see
/// the module comment). Runs over every element, template content included.
///
/// # Errors
/// [`Error::Extraction`] when the budget is passed.
pub(crate) fn class_budget(doc: &Html) -> Result<(), Error> {
    // Keyed randomly, so a page cannot aim its tokens at one hash value.
    let state = std::collections::hash_map::RandomState::new();
    let mut seen = std::collections::HashSet::new();
    for node in doc.tree.nodes() {
        let Some(el) = node.value().as_element() else {
            continue;
        };
        let Some(classes) = el.attr("class") else {
            continue;
        };
        for token in classes.split_ascii_whitespace() {
            // string_cache keeps tokens of up to seven bytes inline (no table).
            if token.len() > 7 {
                seen.insert(std::hash::BuildHasher::hash_one(&state, token));
                if seen.len() > MAX_LONG_CLASS_TOKENS {
                    return Err(Error::Extraction(format!(
                        "page has more than {MAX_LONG_CLASS_TOKENS} distinct long class names"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Elements matching `target`, in document order. The flag is true when
/// more than [`MAX_MATCHES`] matched and the rest were dropped.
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
/// and trimmed. `work` counts node visits and text bytes across calls for one
/// field, and stops with [`Error::Extraction`] past [`MAX_TEXT_WORK`].
///
/// # Errors
/// [`Error::Extraction`] when the work budget is passed.
pub(crate) fn text_of(el: ElementRef<'_>, work: &mut u64) -> Result<String, Error> {
    let mut raw = String::new();
    for node in el.descendants() {
        *work += 1;
        if let Some(text) = node.value().as_text() {
            *work += text.len() as u64;
            raw.push_str(text);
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
    fn class_budget_refuses_too_many_long_tokens() {
        let classes = (0..=super::MAX_LONG_CLASS_TOKENS)
            .map(|i| format!("token-{i:06}"))
            .collect::<Vec<_>>()
            .join(" ");
        let html = format!(r#"<html><body><p class="{classes}">x</p></body></html>"#);
        let doc = parse_bounded(&html).unwrap();
        let target = compile(".token-000001").unwrap();
        assert!(matches!(matches(&doc, &target), Err(Error::Extraction(_))));
        let plain = compile("p").unwrap();
        assert!(matches(&doc, &plain).is_ok());
    }
}
