//! Measured signals (PLAN 4.6.1). Computed once per body. Owner: rust-extract.
//!
//! The DOM is walked iteratively (ego-tree's `traverse` and `children`), so
//! deep nesting does not recurse. Nothing here panics on hostile input.

use scraper::{ElementRef, Node};

use crate::dom::parse_bounded;

use crate::types::{ResponseParts, Signals};

/// Element ids and tag names that mark a client-side mount point (4.6.1).
const MOUNT_IDS: &[&str] = &["root", "app", "__next", "__nuxt", "svelte"];

/// Elements whose text is not visible (4.6.1).
fn is_hidden_text_element(name: &str) -> bool {
    matches!(name, "script" | "style" | "noscript" | "template")
}

/// Measures one response body. The status, headers and final URL come from
/// `parts`; the rest comes from the parsed document.
#[must_use]
pub fn measure(parts: &ResponseParts) -> Signals {
    let Ok(doc) = parse_bounded(parts.body_text) else {
        return over_limit_signals();
    };

    let mut acc = Acc::default();
    // Explicit depth-first walk. An element is pushed a second time, as a
    // close marker, so the depth counters can be undone after its children.
    // Children are pushed in reverse so they come off in document order.
    let mut stack = vec![(doc.tree.root(), false)];
    while let Some((node, closing)) = stack.pop() {
        if closing {
            if let Some(el) = node.value().as_element() {
                acc.close(el.name());
            }
            continue;
        }
        match node.value() {
            Node::Text(t) => {
                if acc.hidden_depth == 0 {
                    acc.text.push(t);
                }
                continue;
            }
            Node::Element(_) => {
                if let Some(el) = ElementRef::wrap(node) {
                    // A template's content is inert (4.7): skip the subtree.
                    if el.value().name() == "template" {
                        continue;
                    }
                    acc.open(&el);
                    stack.push((node, true));
                }
            }
            _ => {}
        }
        let children: Vec<_> = node.children().collect();
        stack.extend(children.into_iter().rev().map(|c| (c, false)));
    }

    php_markers_from_url_and_cookies(&mut acc, parts);
    let path = parts.url.path().to_ascii_lowercase();
    let login_path = path.contains("login") || path.contains("signin");

    Signals {
        visible_text_len: acc.text.len,
        script_count: acc.script_count,
        script_bytes: acc.script_bytes,
        has_next_data: acc.has_next_data,
        has_nuxt_data: parts.body_text.contains("window.__NUXT__"),
        has_sveltekit_data: acc.has_sveltekit_data,
        mount_point: acc.mount_point,
        php_markers: acc.php_markers,
        login_markers: parts.status == 200 && (acc.password_input || login_path),
        dom_nodes: acc.dom_nodes,
    }
}

/// Signals for a body that breached a parse limit (fix round 1). Only
/// `dom_nodes` is set, to `usize::MAX`, so the fetch step (4.5 step 8) returns
/// `Error::Extraction`.
fn over_limit_signals() -> Signals {
    Signals {
        visible_text_len: 0,
        script_count: 0,
        script_bytes: 0,
        has_next_data: false,
        has_nuxt_data: false,
        has_sveltekit_data: false,
        mount_point: false,
        php_markers: false,
        login_markers: false,
        dom_nodes: usize::MAX,
    }
}

/// Counters filled by the walk in [`measure`].
#[derive(Default)]
struct Acc {
    text: VisibleText,
    hidden_depth: usize,
    form_depth: usize,
    dom_nodes: usize,
    script_count: usize,
    script_bytes: usize,
    has_next_data: bool,
    has_sveltekit_data: bool,
    mount_point: bool,
    php_markers: bool,
    password_input: bool,
}

impl Acc {
    /// Work done when an element opens (before its children).
    fn open(&mut self, el: &ElementRef<'_>) {
        let element = el.value();
        let name = element.name();
        self.dom_nodes += 1;
        if is_hidden_text_element(name) {
            self.hidden_depth += 1;
        }
        match name {
            "form" => self.form_depth += 1,
            "script" => {
                self.script_count += 1;
                let text = child_text(el);
                self.script_bytes += text.len();
                if element.id() == Some("__NEXT_DATA__") {
                    self.has_next_data = next_data_has_props(&text);
                }
                if element.attr("data-sveltekit-fetched").is_some() {
                    self.has_sveltekit_data = true;
                }
            }
            "input" => {
                let input_type = element.attr("type").unwrap_or("");
                if input_type.eq_ignore_ascii_case("password") {
                    self.password_input = true;
                }
                if self.form_depth > 0
                    && input_type.eq_ignore_ascii_case("hidden")
                    && matches!(element.attr("name"), Some("_token" | "csrf_token"))
                {
                    self.php_markers = true;
                }
            }
            _ => {}
        }
        let is_mount_candidate =
            element.id().is_some_and(|id| MOUNT_IDS.contains(&id)) || name == "app-root";
        if is_mount_candidate && is_empty_element(el) {
            self.mount_point = true;
        }
    }

    /// Work done when an element closes (after its children).
    fn close(&mut self, name: &str) {
        if is_hidden_text_element(name) {
            self.hidden_depth = self.hidden_depth.saturating_sub(1);
        }
        if name == "form" {
            self.form_depth = self.form_depth.saturating_sub(1);
        }
    }
}

/// Sets the PHP markers that come from headers and the final URL.
fn php_markers_from_url_and_cookies(acc: &mut Acc, parts: &ResponseParts) {
    if header_has(parts.headers, "set-cookie", "PHPSESSID")
        || parts.url.path().to_ascii_lowercase().contains(".php")
    {
        acc.php_markers = true;
    }
}

/// Visible character count with whitespace runs collapsed to one space. Leading
/// and trailing whitespace are not counted.
#[derive(Default)]
struct VisibleText {
    len: usize,
    started: bool,
    pending_space: bool,
}

impl VisibleText {
    fn push(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_whitespace() {
                self.pending_space = self.started;
                continue;
            }
            if self.pending_space {
                self.len += 1;
                self.pending_space = false;
            }
            self.len += 1;
            self.started = true;
        }
    }
}

/// Concatenated text of the direct children. A script has only text children,
/// so this is its full text.
fn child_text(el: &ElementRef<'_>) -> String {
    el.children()
        .filter_map(|c| c.value().as_text().map(|t| String::from(&**t)))
        .collect()
}

/// True when the element has no element children and only whitespace text.
fn is_empty_element(el: &ElementRef<'_>) -> bool {
    el.children().all(|c| match c.value() {
        Node::Element(_) => false,
        Node::Text(t) => t.chars().all(char::is_whitespace),
        _ => true,
    })
}

/// `__NEXT_DATA__` text parses as JSON with a `props` key (4.6.1).
fn next_data_has_props(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text).is_ok_and(|v| v.get("props").is_some())
}

/// True when a header with this name has a value containing `needle`.
fn header_has(headers: &[(String, String)], name: &str, needle: &str) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case(name) && v.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn url_at(path: &str) -> Url {
        Url::parse("https://example.test")
            .and_then(|b| b.join(path))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    fn with_status(body: &str, status: u16, path: &str, headers: &[(&str, &str)]) -> Signals {
        let u = url_at(path);
        let hs: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let parts = ResponseParts {
            url: &u,
            status,
            headers: &hs,
            body_text: body,
            content_type: Some("text/html"),
        };
        measure(&parts)
    }

    fn m(body: &str) -> Signals {
        with_status(body, 200, "/", &[])
    }

    #[test]
    fn visible_text_collapses_whitespace() {
        assert_eq!(m("<p>  a \n\t b  </p>").visible_text_len, 3);
        assert_eq!(m("<p>a</p>\n\n<p>b</p>").visible_text_len, 3);
    }

    #[test]
    fn visible_text_excludes_script_style_noscript_template_and_comments() {
        let body = "<script>xxxx</script><style>yyyy</style><noscript>zzz</noscript>\
            <template>ttt</template><!-- cccc --><p>hi</p>";
        assert_eq!(m(body).visible_text_len, 2);
    }

    #[test]
    fn visible_text_counts_characters_not_bytes() {
        assert_eq!(m("<p>é日本</p>").visible_text_len, 3);
    }

    #[test]
    fn whitespace_only_page_has_no_visible_text() {
        assert_eq!(m("<div>   \n  </div>").visible_text_len, 0);
    }

    #[test]
    fn script_count_includes_external_and_inline() {
        let body = "<script src=\"/a.js\"></script><script>1</script><script></script>";
        assert_eq!(m(body).script_count, 3);
    }

    #[test]
    fn script_bytes_counts_inline_text_only() {
        let body = "<script>abc</script><script src=\"/ext.js\"></script>";
        assert_eq!(m(body).script_bytes, 3);
    }

    #[test]
    fn next_data_needs_props_key() {
        let good = "<script id=\"__NEXT_DATA__\" type=\"application/json\">{\"props\":{}}</script>";
        assert!(m(good).has_next_data);
        let no_props = "<script id=\"__NEXT_DATA__\">{\"page\":\"/\"}</script>";
        assert!(!m(no_props).has_next_data);
        let broken = "<script id=\"__NEXT_DATA__\">{\"props\":</script>";
        assert!(!m(broken).has_next_data);
        let other_id = "<script id=\"data\">{\"props\":{}}</script>";
        assert!(!m(other_id).has_next_data);
    }

    #[test]
    fn nuxt_marker_in_text() {
        assert!(m("<script>window.__NUXT__={data:[]}</script>").has_nuxt_data);
        assert!(!m("<p>nothing</p>").has_nuxt_data);
    }

    #[test]
    fn sveltekit_marker_is_attribute() {
        let with = "<script type=\"application/json\" data-sveltekit-fetched>{}</script>";
        assert!(m(with).has_sveltekit_data);
        let without = "<script type=\"application/json\">{}</script>";
        assert!(!m(without).has_sveltekit_data);
    }

    #[test]
    fn mount_point_empty_known_id() {
        assert!(m("<div id=\"root\"></div>").mount_point);
        assert!(m("<div id=\"root\">   </div>").mount_point);
        assert!(m("<div id=\"__next\"></div>").mount_point);
        assert!(m("<div id=\"svelte\"></div>").mount_point);
        assert!(m("<app-root></app-root>").mount_point);
    }

    #[test]
    fn mount_point_rejects_content_children_and_other_ids() {
        assert!(!m("<div id=\"root\"><p>x</p></div>").mount_point);
        assert!(!m("<div id=\"root\"><span></span></div>").mount_point);
        assert!(!m("<div id=\"other\"></div>").mount_point);
        assert!(!m("<div></div>").mount_point);
    }

    #[test]
    fn php_markers_form_token() {
        let body = "<form><input type=\"hidden\" name=\"_token\" value=\"x\"></form>";
        assert!(m(body).php_markers);
        let csrf = "<form><input type=\"HIDDEN\" name=\"csrf_token\"></form>";
        assert!(m(csrf).php_markers);
    }

    #[test]
    fn php_markers_token_outside_form_or_other_name_does_not_count() {
        let outside = "<input type=\"hidden\" name=\"_token\">";
        assert!(!m(outside).php_markers);
        let other = "<form><input type=\"hidden\" name=\"token\"></form>";
        assert!(!m(other).php_markers);
        let visible = "<form><input type=\"text\" name=\"_token\"></form>";
        assert!(!m(visible).php_markers);
    }

    #[test]
    fn php_markers_set_cookie_and_path() {
        let cookie = with_status(
            "<p>x</p>",
            200,
            "/",
            &[("set-cookie", "PHPSESSID=abc; path=/")],
        );
        assert!(cookie.php_markers);
        let path = with_status("<p>x</p>", 200, "/index.php", &[]);
        assert!(path.php_markers);
        assert!(!m("<p>x</p>").php_markers);
    }

    #[test]
    fn login_markers_password_input_on_200() {
        let body = "<form><input type=\"password\" name=\"pw\"></form>";
        assert!(m(body).login_markers);
    }

    #[test]
    fn login_markers_login_path_on_200() {
        assert!(with_status("<p>x</p>", 200, "/account/login", &[]).login_markers);
        assert!(with_status("<p>x</p>", 200, "/SignIn", &[]).login_markers);
        assert!(!with_status("<p>x</p>", 200, "/about", &[]).login_markers);
    }

    #[test]
    fn login_markers_need_status_200() {
        let body = "<form><input type=\"password\"></form>";
        assert!(!with_status(body, 404, "/", &[]).login_markers);
        assert!(!with_status(body, 403, "/", &[]).login_markers);
    }

    #[test]
    fn template_content_is_ignored() {
        let body = "<template><script>x</script><input type=\"password\"></template><p>hi</p>";
        let s = m(body);
        assert_eq!(s.script_count, 0);
        assert!(!s.login_markers);
        assert_eq!(s.visible_text_len, 2);
    }

    #[test]
    fn dom_nodes_counts_elements() {
        // html, head, body, p, span: five elements.
        assert_eq!(m("<p><span>x</span></p>").dom_nodes, 5);
    }

    #[test]
    fn deep_nesting_is_measured_without_recursion() {
        // Depth 5000 is over the 512 cap (fix round 1): the walk is not run.
        let body = format!("{}<p>deep</p>", "<div>".repeat(5_000));
        let s = m(&body);
        assert_eq!(s.dom_nodes, usize::MAX);
        // A depth inside the cap is measured normally.
        let shallow = format!("{}<p>deep</p>", "<div>".repeat(100));
        let t = m(&shallow);
        assert_eq!(t.visible_text_len, 4);
        assert!(t.dom_nodes >= 100);
    }

    #[test]
    fn non_ascii_and_malformed_input_no_panic() {
        let body = "<p>日本語 é \u{0}</p><script>\u{fffd}</script><div id=\"root\"\u{0}";
        let s = m(body);
        assert!(s.visible_text_len >= 4);
        assert_eq!(s.script_count, 1);
    }
}
