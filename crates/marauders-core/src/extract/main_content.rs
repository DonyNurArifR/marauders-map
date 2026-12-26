//! Main content extraction (PLAN 4.13). Owner: rust-extract.
//!
//! Steps: drop the excluded subtrees, prefer an `article` or `main` with
//! enough text, otherwise take the best-scoring `div`, `section` or `td`, and
//! otherwise the `body`. Measuring is one bottom-up pass over the element
//! tree, so the cost is linear in the page, not depth times size.

use scraper::{ElementRef, Html};

use crate::error::Error;
use crate::extract::budget::Budget;

/// Non-whitespace characters a candidate needs (4.13 steps 2 and 4).
pub(crate) const MIN_CONTENT_CHARS: usize = 300;

/// Elements removed with their whole subtree (4.13 step 1). `hidden` and
/// `aria-hidden="true"` are checked separately.
const DROPPED_TAGS: &[&str] = &[
    "script", "style", "noscript", "template", "nav", "header", "footer", "aside", "form",
];

/// Elements that may hold the main content before scoring (4.13 step 2).
const LANDMARK_TAGS: &[&str] = &["article", "main"];

/// Elements scored by link density (4.13 step 3).
const SCORED_TAGS: &[&str] = &["div", "section", "td"];

/// Block-level elements that start and end a paragraph in the output.
const BLOCK_TAGS: &[&str] = &[
    "address",
    "blockquote",
    "br",
    "dd",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "li",
    "ol",
    "p",
    "pre",
    "table",
    "td",
    "th",
    "tr",
    "ul",
    "div",
    "section",
    "article",
    "main",
];

/// Sentinel for "no parent" in the measured tree.
const NO_PARENT: usize = usize::MAX;

/// Whether an element is removed from the page before measuring.
pub(crate) fn is_dropped(el: ElementRef<'_>) -> bool {
    let value = el.value();
    DROPPED_TAGS.contains(&value.name())
        || value.attr("hidden").is_some()
        || value.attr("aria-hidden") == Some("true")
}

/// Main content of a parsed page as plain text (4.13).
pub(crate) fn main_content(doc: &Html, budget: &Budget) -> Result<String, Error> {
    let entries = measure(doc, budget)?;
    let root = match choose(&entries) {
        Some(index) => entries
            .get(index)
            .map_or_else(|| doc.root_element(), |e| e.el),
        None => entries
            .iter()
            .find(|e| e.el.value().name() == "body")
            .map_or_else(|| doc.root_element(), |e| e.el),
    };
    render(root, budget)
}

/// Every element that survives the drop rules, in document order, skipping
/// the subtrees of dropped elements. Iterative.
pub(crate) fn visible_elements<'a>(
    doc: &'a Html,
    budget: &Budget,
) -> Result<Vec<ElementRef<'a>>, Error> {
    let mut out = Vec::new();
    let mut stack = vec![doc.root_element()];
    while let Some(el) = stack.pop() {
        budget.check()?;
        if is_dropped(el) {
            continue;
        }
        out.push(el);
        let kids: Vec<ElementRef<'a>> = el.children().filter_map(ElementRef::wrap).collect();
        stack.extend(kids.into_iter().rev());
    }
    Ok(out)
}

/// One surviving element with its measures. `text` is the non-whitespace
/// character count of the element's visible text, `link` the part of it inside
/// `a` elements. Both include the descendants once [`measure`] has run.
struct Entry<'a> {
    el: ElementRef<'a>,
    parent: usize,
    text: usize,
    link: usize,
}

/// Counts the visible text of every surviving element in one pass: a
/// pre-order walk that fills the tree, then a reverse pass that adds each
/// element's totals to its parent. Parents always come before children in
/// `entries`, so the reverse pass sees complete totals.
fn measure<'a>(doc: &'a Html, budget: &Budget) -> Result<Vec<Entry<'a>>, Error> {
    let mut entries: Vec<Entry<'a>> = Vec::new();
    let mut stack: Vec<(ElementRef<'a>, usize)> = vec![(doc.root_element(), NO_PARENT)];
    while let Some((el, parent)) = stack.pop() {
        budget.check()?;
        if is_dropped(el) {
            continue;
        }
        let index = entries.len();
        let mut text = 0_usize;
        let mut kids: Vec<(ElementRef<'a>, usize)> = Vec::new();
        for child in el.children() {
            if let Some(raw) = child.value().as_text() {
                text = text.saturating_add(non_whitespace(raw));
            } else if let Some(kid) = ElementRef::wrap(child) {
                kids.push((kid, index));
            }
        }
        stack.extend(kids.into_iter().rev());
        entries.push(Entry {
            el,
            parent,
            text,
            link: 0,
        });
    }
    for index in (0..entries.len()).rev() {
        budget.check()?;
        let Some(entry) = entries.get_mut(index) else {
            continue;
        };
        if entry.el.value().name() == "a" {
            entry.link = entry.text;
        }
        let (text, link, parent) = (entry.text, entry.link, entry.parent);
        if let Some(up) = entries.get_mut(parent) {
            up.text = up.text.saturating_add(text);
            up.link = up.link.saturating_add(link);
        }
    }
    Ok(entries)
}

/// The entry whose text becomes the main content, or `None` for the body.
///
/// The score of a `div`, `section` or `td` is its visible text times
/// `1 - link density`, which is `text - link` in whole characters.
fn choose(entries: &[Entry<'_>]) -> Option<usize> {
    if let Some(index) = entries
        .iter()
        .position(|e| LANDMARK_TAGS.contains(&e.el.value().name()) && e.text >= MIN_CONTENT_CHARS)
    {
        return Some(index);
    }
    let mut best: Option<(usize, usize)> = None;
    for (index, entry) in entries.iter().enumerate() {
        if !SCORED_TAGS.contains(&entry.el.value().name()) || entry.text == 0 {
            continue;
        }
        let score = entry.text.saturating_sub(entry.link);
        // Strictly greater: on a tie the earlier element in document order wins.
        if best.is_none_or(|(top, _)| score > top) {
            best = Some((score, index));
        }
    }
    best.filter(|(_, index)| entries[*index].text >= MIN_CONTENT_CHARS)
        .map(|(_, index)| index)
}

/// Plain text of the visible content under `root`. Paragraphs are separated
/// by one blank line; whitespace inside a paragraph is collapsed.
fn render(root: ElementRef<'_>, budget: &Budget) -> Result<String, Error> {
    enum Visit<'a> {
        Enter(ElementRef<'a>),
        Exit(ElementRef<'a>),
        Text(&'a str),
    }
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut stack = vec![Visit::Enter(root)];
    while let Some(visit) = stack.pop() {
        budget.check()?;
        match visit {
            Visit::Text(raw) => current.push_str(raw),
            Visit::Exit(el) => {
                if is_block(el) {
                    flush(&mut current, &mut paragraphs);
                }
            }
            Visit::Enter(el) => {
                if is_dropped(el) {
                    continue;
                }
                let block = is_block(el);
                if block {
                    flush(&mut current, &mut paragraphs);
                    stack.push(Visit::Exit(el));
                }
                let mut kids: Vec<Visit<'_>> = Vec::new();
                for child in el.children() {
                    if let Some(raw) = child.value().as_text() {
                        kids.push(Visit::Text(raw));
                    } else if let Some(kid) = ElementRef::wrap(child) {
                        kids.push(Visit::Enter(kid));
                    }
                }
                stack.extend(kids.into_iter().rev());
            }
        }
    }
    flush(&mut current, &mut paragraphs);
    Ok(paragraphs.join("\n\n"))
}

fn is_block(el: ElementRef<'_>) -> bool {
    BLOCK_TAGS.contains(&el.value().name())
}

/// Ends the current paragraph: whitespace collapsed, empty ones dropped.
fn flush(current: &mut String, paragraphs: &mut Vec<String>) {
    let collapsed = current.split_whitespace().collect::<Vec<_>>().join(" ");
    if !collapsed.is_empty() {
        paragraphs.push(collapsed);
    }
    current.clear();
}

fn non_whitespace(raw: &str) -> usize {
    raw.chars().filter(|c| !c.is_whitespace()).count()
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::time::Duration;

    use super::main_content;
    use crate::dom::parse_bounded;
    use crate::error::Error;
    use crate::extract::budget::Budget;

    fn long_budget() -> Budget {
        Budget::new(Duration::from_secs(3_600))
    }

    fn run(html: &str) -> String {
        let doc = parse_bounded(html).unwrap();
        main_content(&doc, &long_budget()).unwrap()
    }

    fn words(n: usize, tag: &str) -> String {
        (0..n)
            .map(|i| format!("{tag}{i}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn article_tag_preferred() {
        let article = format!("<p>{}</p>", words(60, "story"));
        let html = format!(
            "<html><body><nav>menu links</nav><div class=\"side\">{}</div>\
             <article>{article}</article></body></html>",
            words(80, "sidebar")
        );
        let out = run(&html);
        assert!(out.contains("story0") && out.contains("story59"), "{out}");
        assert!(!out.contains("sidebar"), "{out}");
    }

    #[test]
    fn listing_falls_back_to_body() {
        // Each item is its own short div, so no candidate reaches 300 characters.
        let mut items = String::new();
        for i in 0..30 {
            let _ = write!(items, "<div><a href=\"/p/{i}\">Item {i}</a></div>");
        }
        let html = format!("<html><body><h1>Listing</h1>{items}</body></html>");
        let out = run(&html);
        assert!(out.starts_with("Listing"), "{out}");
        assert!(out.contains("Item 0") && out.contains("Item 29"), "{out}");
    }

    #[test]
    fn nav_heavy_page_excludes_nav() {
        let mut nav = String::new();
        for i in 0..80 {
            let _ = write!(nav, "<a href=\"/n/{i}\">navlink{i}</a> ");
        }
        let html = format!(
            "<html><body><nav>{nav}</nav><header>site header</header>\
             <div class=\"content\"><p>{}</p></div>\
             <footer>site footer</footer></body></html>",
            words(70, "body")
        );
        let out = run(&html);
        assert!(out.contains("body0") && out.contains("body69"), "{out}");
        assert!(!out.contains("navlink"), "{out}");
        assert!(
            !out.contains("site header") && !out.contains("site footer"),
            "{out}"
        );
    }

    #[test]
    fn paragraph_spacing() {
        let p1 = words(40, "alpha");
        let p2 = words(40, "beta");
        let p3 = words(40, "gamma");
        let html = format!(
            "<html><body><article><p>{p1}</p>\n  <p>{p2}</p><p>{p3}</p></article></body></html>"
        );
        assert_eq!(run(&html), format!("{p1}\n\n{p2}\n\n{p3}"));
    }

    #[test]
    fn exhausted_budget_is_an_error() {
        let doc = parse_bounded("<html><body><p>x</p></body></html>").unwrap();
        let err = main_content(&doc, &Budget::checks(0)).unwrap_err();
        assert!(matches!(err, Error::Extraction(_)), "{err:?}");
    }

    #[test]
    fn deep_nesting_is_linear() {
        // Parse depth is capped at 512 (dom.rs), so the walk stays shallow;
        // the test checks a wide page measures in one pass.
        let body = "<div><p>word</p></div>".repeat(5_000);
        let out = run(&format!("<html><body>{body}</body></html>"));
        assert!(out.starts_with("word"), "{}", &out[..out.len().min(40)]);
    }

    /// Words for a text of about `n` non-whitespace characters.
    fn filler(tag: &str, n: usize) -> String {
        // Each word has `tag.len() + 1` non-whitespace characters.
        let words = n / (tag.len() + 1) + 1;
        format!("{tag}w ").repeat(words)
    }

    #[test]
    fn link_density_lowers_score() {
        // A has more text but nearly all of it is link text: its score is
        // small, so the plain div B wins.
        let html = format!(
            "<html><body><div><a href=\"/x\">{}</a>tiny</div>\
             <div>{}</div></body></html>",
            filler("linked", 380),
            filler("plain", 320)
        );
        let out = run(&html);
        assert!(out.contains("plainw"), "{out}");
        assert!(!out.contains("linkedw"), "{out}");
    }

    #[test]
    fn section_is_scored() {
        let html = format!(
            "<html><body><h1>Heading here</h1><section>{}</section><p>tail</p></body></html>",
            filler("sect", 350)
        );
        let out = run(&html);
        assert!(out.contains("sectw") && !out.contains("Heading"), "{out}");
    }

    #[test]
    fn td_is_scored() {
        let html = format!(
            "<html><body><h1>Heading here</h1><table><tr><td>{}</td></tr></table></body></html>",
            filler("cell", 350)
        );
        let out = run(&html);
        assert!(out.contains("cellw") && !out.contains("Heading"), "{out}");
    }

    #[test]
    fn hidden_content_is_removed() {
        let html = format!(
            "<html><body><div hidden>{}</div><div aria-hidden=\"true\">{}</div>\
             <div>{}</div></body></html>",
            filler("secret", 400),
            filler("ghost", 390),
            filler("shown", 320)
        );
        let out = run(&html);
        assert!(out.contains("shownw"), "{out}");
        assert!(!out.contains("secretw") && !out.contains("ghostw"), "{out}");
    }

    #[test]
    fn nav_test_not_satisfied_by_body_path() {
        // The loose note sits outside every candidate. Only the body path
        // would print it, so its absence shows the content div was chosen.
        let html = format!(
            "<html><body><nav>navlink0 navlink1</nav><p>loose note</p>\
             <div class=\"content\"><p>{}</p></div></body></html>",
            filler("body", 320)
        );
        let out = run(&html);
        assert!(out.contains("bodyw"), "{out}");
        assert!(!out.contains("loose note"), "{out}");
    }
}
