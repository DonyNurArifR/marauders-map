//! Loader for the synthetic fixtures under `tests/fixtures/` (PLAN 9.3).
//! Test-only. Each fixture is a directory with `response.json`, `body.html`
//! and `expected.json`. Fixtures are synthetic; they are never copies of
//! third-party pages.

use std::path::PathBuf;

use serde_json::Value;
use url::Url;

use crate::types::ResponseParts;

/// One loaded fixture.
pub struct Fixture {
    pub url: Url,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub content_type: Option<String>,
    pub body: String,
    pub expected: Expected,
}

/// Expected values from `expected.json`. `kind` and `plan` use the names
/// that `plan_tag` and `kind_name` produce in the classify tests; `signal`
/// and `provider` are optional and checked only when present.
pub struct Expected {
    pub kind: String,
    pub plan: String,
    pub signal: Option<String>,
    pub provider: Option<String>,
}

impl Fixture {
    /// Borrowed view for classification.
    pub fn parts(&self) -> ResponseParts<'_> {
        ResponseParts {
            url: &self.url,
            status: self.status,
            headers: &self.headers,
            body_text: &self.body,
            content_type: self.content_type.as_deref(),
        }
    }
}

fn dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn read(name: &str, file: &str) -> String {
    let path = dir(name).join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

fn opt_string(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Loads `tests/fixtures/<name>/`. Panics on a missing or malformed fixture,
/// which is a test failure.
pub fn load(name: &str) -> Fixture {
    let response: Value = serde_json::from_str(&read(name, "response.json"))
        .unwrap_or_else(|e| panic!("fixture {name} response.json: {e}"));
    let expected_json: Value = serde_json::from_str(&read(name, "expected.json"))
        .unwrap_or_else(|e| panic!("fixture {name} expected.json: {e}"));

    let status = response
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .unwrap_or_else(|| panic!("fixture {name}: status"));
    let path = response.get("path").and_then(Value::as_str).unwrap_or("/");
    let url = Url::parse("https://fixture.test")
        .and_then(|base| base.join(path))
        .unwrap_or_else(|e| panic!("fixture {name}: path: {e}"));
    let headers = response
        .get("headers")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let pair = row.as_array()?;
                    let k = pair.first()?.as_str()?.to_ascii_lowercase();
                    let v = pair.get(1)?.as_str()?.to_owned();
                    Some((k, v))
                })
                .collect()
        })
        .unwrap_or_default();

    Fixture {
        url,
        status,
        headers,
        content_type: opt_string(&response, "content_type"),
        body: read(name, "body.html"),
        expected: Expected {
            kind: opt_string(&expected_json, "kind")
                .unwrap_or_else(|| panic!("fixture {name}: kind")),
            plan: opt_string(&expected_json, "plan")
                .unwrap_or_else(|| panic!("fixture {name}: plan")),
            signal: opt_string(&expected_json, "signal"),
            provider: opt_string(&expected_json, "provider"),
        },
    }
}
