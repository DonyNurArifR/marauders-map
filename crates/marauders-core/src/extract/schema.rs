use std::collections::HashSet;
use std::fmt;
use std::io::Read;
use std::path::Path;

use serde::Deserialize;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use url::Url;

use crate::error::Error;
use crate::extract::{jsonpath, selectors};
use crate::types::{FieldSpec, FieldType, Schema, Selector};

/// Largest schema file or string accepted, in bytes.
pub(crate) const MAX_SCHEMA_BYTES: usize = 256 * 1024;
/// Most fields in one schema.
pub(crate) const MAX_FIELDS: usize = 256;
/// Longest field or schema name, in bytes.
const MAX_NAME_BYTES: usize = 128;

/// Loads a schema from a JSON string.
///
/// # Errors
/// [`Error::Config`] for any malformed or invalid schema.
pub fn from_json_str(text: &str) -> Result<Schema, Error> {
    check_size(text)?;
    let raw: RawSchema = serde_json::from_str(text)
        .map_err(|e| parse_error("JSON", Some((e.line(), e.column())), &e.to_string()))?;
    build(raw).map_err(|msg| Error::Config(format!("schema: {msg}")))
}

/// Loads a schema from a YAML string, read with `serde_yaml_ng`.
///
/// # Errors
/// [`Error::Config`] for any malformed or invalid schema.
pub fn from_yaml_str(text: &str) -> Result<Schema, Error> {
    check_size(text)?;
    let raw: RawSchema = serde_yaml_ng::from_str(text).map_err(|e| {
        let at = e.location().map(|at| (at.line(), at.column()));
        parse_error("YAML", at, &e.to_string())
    })?;
    build(raw).map_err(|msg| Error::Config(format!("schema: {msg}")))
}

/// Loads a schema file. The extension selects JSON (`.json`) or YAML (`.yaml`
/// or `.yml`).
///
/// # Errors
/// [`Error::Config`] for an unknown extension, an unreadable or oversized
/// file, or an invalid schema.
pub fn load_file(path: &Path) -> Result<Schema, Error> {
    let is_json = match path.extension().and_then(|e| e.to_str()) {
        Some("json") => true,
        Some("yaml" | "yml") => false,
        _ => {
            return Err(Error::Config(
                "schema: file must end in .json, .yaml or .yml".to_owned(),
            ));
        }
    };
    // Check the kind and size before opening: a FIFO or device would block the
    // open (or the read), and a directory is not a schema.
    let meta = std::fs::metadata(path)
        .map_err(|e| Error::Config(format!("schema: cannot open file: {e}")))?;
    if !meta.is_file() {
        return Err(Error::Config(
            "schema: path is not a regular file".to_owned(),
        ));
    }
    if meta.len() > MAX_SCHEMA_BYTES as u64 {
        return Err(Error::Config(format!(
            "schema: larger than {MAX_SCHEMA_BYTES} bytes"
        )));
    }
    let file = std::fs::File::open(path)
        .map_err(|e| Error::Config(format!("schema: cannot open file: {e}")))?;
    // One byte past the limit, so an oversized file is seen without being read whole.
    let mut bytes = Vec::new();
    file.take(MAX_SCHEMA_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::Config(format!("schema: cannot read file: {e}")))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::Config("schema: file is not UTF-8".to_owned()))?;
    if is_json {
        from_json_str(&text)
    } else {
        from_yaml_str(&text)
    }
}

/// A parse error for a schema text: the position and the parser's wording.
/// The parser quotes the offending text (keys, values) in backticks or double
/// quotes, and that text may come from a file that is not a schema, so quoted
/// spans are removed. A file's content never reaches an error message.
fn parse_error(format: &str, at: Option<(usize, usize)>, parser_message: &str) -> Error {
    // serde appends " at line L column C"; the position is reported separately.
    let wording = parser_message
        .rsplit_once(" at line ")
        .map_or(parser_message, |(head, _)| head);
    let mut kept = String::new();
    let mut quote: Option<char> = None;
    for c in wording.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '`' || c == '"' => quote = Some(c),
            None => kept.push(c),
        }
    }
    let wording: String = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    let wording: String = wording.chars().take(120).collect();
    match at {
        Some((line, column)) => Error::Config(format!(
            "schema: not valid {format} at line {line} column {column}: {wording}"
        )),
        None => Error::Config(format!("schema: not valid {format}: {wording}")),
    }
}

fn check_size(text: &str) -> Result<(), Error> {
    if text.len() > MAX_SCHEMA_BYTES {
        return Err(Error::Config(format!(
            "schema: larger than {MAX_SCHEMA_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Reads an optional value and keeps an explicit `null` as `Some(Null)`.
/// A non-finite number (`.nan`, `.inf` in YAML) is an error here: `serde_json`
/// would otherwise turn it into `null`, which an optional field accepts silently.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    d.deserialize_any(DefaultVisitor).map(Some)
}

struct DefaultVisitor;

impl<'de> Visitor<'de> for DefaultVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        if v.is_finite() {
            Ok(Value::from(v))
        } else {
            Err(E::custom("a default must be a finite number"))
        }
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Value, A::Error> {
        Value::deserialize(de::value::SeqAccessDeserializer::new(seq)).map_err(de::Error::custom)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Value, A::Error> {
        Value::deserialize(de::value::MapAccessDeserializer::new(map)).map_err(de::Error::custom)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSchema {
    name: String,
    fields: RawFields,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawField {
    #[serde(default)]
    css: Option<String>,
    #[serde(default, deserialize_with = "present")]
    xpath: Option<Value>,
    #[serde(default)]
    json_path: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    required: bool,
    #[serde(default, deserialize_with = "present")]
    default: Option<Value>,
    #[serde(default)]
    text_anchor: Option<String>,
}

/// The `fields` map, read entry by entry so a repeated name is seen.
struct RawFields(Vec<(String, RawField)>);

impl<'de> Deserialize<'de> for RawFields {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Entries;
        impl<'de> Visitor<'de> for Entries {
            type Value = RawFields;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map from field name to field definition")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawFields, A::Error> {
                let mut out = Vec::new();
                while let Some((name, field)) = map.next_entry::<String, RawField>()? {
                    if out.len() == MAX_FIELDS {
                        return Err(de::Error::custom(format!("more than {MAX_FIELDS} fields")));
                    }
                    out.push((name, field));
                }
                Ok(RawFields(out))
            }
        }
        d.deserialize_map(Entries)
    }
}

fn build(raw: RawSchema) -> Result<Schema, String> {
    if raw.name.is_empty() || raw.name.len() > MAX_NAME_BYTES {
        return Err(format!("schema name must be 1 to {MAX_NAME_BYTES} bytes"));
    }
    let mut seen = HashSet::new();
    let mut fields = Vec::with_capacity(raw.fields.0.len());
    for (name, field) in raw.fields.0 {
        if name.is_empty() || name.len() > MAX_NAME_BYTES {
            return Err(format!("field name must be 1 to {MAX_NAME_BYTES} bytes"));
        }
        if !seen.insert(name.clone()) {
            return Err(format!("duplicate field name `{name}`"));
        }
        fields.push(field_spec(name, field)?);
    }
    Ok(Schema {
        name: raw.name,
        fields,
    })
}

fn field_spec(name: String, raw: RawField) -> Result<FieldSpec, String> {
    if raw.xpath.is_some() {
        return Err(format!(
            "field `{name}`: xpath selectors are not supported in v1"
        ));
    }
    let chosen = usize::from(raw.css.is_some()) + usize::from(raw.json_path.is_some());
    if chosen != 1 {
        return Err(format!(
            "field `{name}`: exactly one selector (css or json_path) is required"
        ));
    }
    let selector = match (raw.css, raw.json_path) {
        (Some(css), None) => {
            selectors::compile(&css).map_err(|e| format!("field `{name}`: {}", message(&e)))?;
            Selector::Css(css)
        }
        (None, Some(path)) => {
            jsonpath::parse(&path).map_err(|e| format!("field `{name}`: {}", message(&e)))?;
            Selector::JsonPath(path)
        }
        _ => return Err(format!("field `{name}`: exactly one selector is required")),
    };
    let kind = parse_type(&raw.kind).map_err(|m| format!("field `{name}`: {m}"))?;
    if let Some(default) = &raw.default {
        check_default(&kind, default, raw.required).map_err(|m| format!("field `{name}`: {m}"))?;
    }
    Ok(FieldSpec {
        name,
        selector,
        kind,
        required: raw.required,
        default: raw.default,
        text_anchor: raw.text_anchor,
    })
}

fn message(e: &Error) -> String {
    match e {
        Error::Config(m) => m.clone(),
        other => other.to_string(),
    }
}

/// `str`, `int`, `float`, `bool`, `url`, or `list[T]` for a non-list `T`.
fn parse_type(text: &str) -> Result<FieldType, String> {
    if let Some(inner) = text.strip_prefix("list[").and_then(|t| t.strip_suffix(']')) {
        return scalar_type(inner)
            .map(|t| FieldType::List(Box::new(t)))
            .ok_or_else(|| format!("unknown list item type `{inner}`"));
    }
    scalar_type(text).ok_or_else(|| format!("unknown type `{text}`"))
}

fn scalar_type(text: &str) -> Option<FieldType> {
    match text {
        "str" => Some(FieldType::Str),
        "int" => Some(FieldType::Int),
        "float" => Some(FieldType::Float),
        "bool" => Some(FieldType::Bool),
        "url" => Some(FieldType::Url),
        _ => None,
    }
}

/// A default must match its type. `null` is allowed only on an optional field.
fn check_default(kind: &FieldType, value: &Value, required: bool) -> Result<(), String> {
    if value.is_null() {
        return if required {
            Err("default null is not allowed on a required field".to_owned())
        } else {
            Ok(())
        };
    }
    if value_matches(kind, value) {
        Ok(())
    } else {
        Err("default does not match the field type".to_owned())
    }
}

fn value_matches(kind: &FieldType, value: &Value) -> bool {
    match kind {
        FieldType::Str => value.is_string(),
        FieldType::Int => value.as_i64().is_some(),
        FieldType::Float => value.is_number(),
        FieldType::Bool => value.is_boolean(),
        FieldType::Url => value
            .as_str()
            .is_some_and(|s| Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))),
        FieldType::List(inner) => value.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| !item.is_null() && value_matches(inner, item))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{from_json_str, from_yaml_str};
    use crate::error::Error;

    const JSON: &str = r#"{
        "name": "product",
        "fields": {
            "title": {"css": "h1", "type": "str", "required": true},
            "price": {"css": ".price", "type": "float", "default": null},
            "tags": {"css": ".tag", "type": "list[str]"},
            "next": {"json_path": "$.props.pageProps.next", "type": "url"}
        }
    }"#;

    const YAML: &str = r#"
name: product
fields:
  title: { css: "h1", type: str, required: true }
  price: { css: ".price", type: float, default: null }
  tags:  { css: ".tag", type: "list[str]" }
  next:  { json_path: "$.props.pageProps.next", type: url }
"#;

    fn config_msg(result: Result<crate::types::Schema, Error>) -> String {
        match result {
            Err(Error::Config(msg)) => msg,
            other => panic!("expected Config error, got {other:?}"),
        }
    }

    #[test]
    fn xpath_attribute() {
        let text = r#"{"name":"p","fields":{"image":{"xpath":"//img/@src","type":"url"}}}"#;
        let msg = config_msg(from_json_str(text));
        assert!(msg.contains("xpath"), "{msg}");
    }

    #[test]
    fn schema_rejects_unknown_key() {
        let text = r#"{"name":"p","fields":{"a":{"css":"a","type":"str","colour":"red"}}}"#;
        // Parse-level messages give the position only, not the key (no file text in errors).
        assert!(config_msg(from_json_str(text)).contains("line 1"));
        let top = r#"{"name":"p","fields":{},"extra":1}"#;
        assert!(config_msg(from_json_str(top)).contains("line 1"));
    }

    #[test]
    fn schema_rejects_two_selectors() {
        let text = r#"{"name":"p","fields":{"a":{"css":"a","json_path":"$.a","type":"str"}}}"#;
        assert!(config_msg(from_json_str(text)).contains("exactly one"));
        let none = r#"{"name":"p","fields":{"a":{"type":"str"}}}"#;
        assert!(config_msg(from_json_str(none)).contains("exactly one"));
    }

    #[test]
    fn schema_rejects_duplicate_names() {
        let text =
            r#"{"name":"p","fields":{"a":{"css":"a","type":"str"},"a":{"css":"b","type":"str"}}}"#;
        assert!(config_msg(from_json_str(text)).contains("duplicate"));
        let yaml = "name: p\nfields:\n  a: { css: a, type: str }\n  a: { css: b, type: str }\n";
        assert!(config_msg(from_yaml_str(yaml)).contains("duplicate"));
    }

    #[test]
    fn schema_default_type_mismatch_rejected() {
        let text = r#"{"name":"p","fields":{"n":{"css":"a","type":"int","default":"abc"}}}"#;
        assert!(config_msg(from_json_str(text)).contains("default"));
        let null_required = r#"{"name":"p","fields":{"n":{"css":"a","type":"int","required":true,"default":null}}}"#;
        assert!(config_msg(from_json_str(null_required)).contains("default"));
        let ok = r#"{"name":"p","fields":{"n":{"css":"a","type":"int","default":0}}}"#;
        assert!(from_json_str(ok).is_ok());
    }

    #[test]
    fn schema_yaml_loads_same_model_as_json() {
        let from_json = from_json_str(JSON).unwrap();
        let from_yaml = from_yaml_str(YAML).unwrap();
        assert_eq!(from_json, from_yaml);
        assert_eq!(from_json.fields.len(), 4);
    }

    #[test]
    fn schema_yaml_alias_bomb_is_refused() {
        // Ten levels of ten aliases would expand to 10^10 items. The parser's
        // repetition limit must stop it with an error, not memory or time.
        let mut lines = vec!["name: p".to_owned(), "fields:".to_owned()];
        lines.push("  f0: { css: a, type: \"list[str]\", default: &l0 [\"x\"] }".to_owned());
        for level in 1..=9 {
            let refs = vec![format!("*l{}", level - 1); 10].join(", ");
            lines.push(format!(
                "  f{level}: {{ css: a, type: \"list[str]\", default: &l{level} [{refs}] }}"
            ));
        }
        let refs = vec!["*l9".to_owned(); 10].join(", ");
        lines.push(format!(
            "  f10: {{ css: a, type: \"list[str]\", default: [{refs}] }}"
        ));
        let yaml = lines.join("\n");
        let msg = config_msg(from_yaml_str(&yaml));
        assert!(msg.contains("repetition"), "{msg}");
    }

    #[test]
    fn schema_rejects_non_finite_default() {
        for literal in [".nan", ".inf", "-.inf"] {
            let yaml =
                format!("name: p\nfields:\n  x: {{ css: a, type: float, default: {literal} }}\n");
            assert!(
                config_msg(from_yaml_str(&yaml)).contains("finite"),
                "{literal}"
            );
        }
    }

    #[test]
    fn schema_yaml_unknown_alias_is_error_not_panic() {
        let yaml = "name: p\nfields:\n  a: { css: a, type: str, default: *missing }\n";
        assert!(matches!(from_yaml_str(yaml), Err(Error::Config(_))));
        let cyclic = "name: p\nfields:\n  a: { css: a, type: \"list[str]\", default: &x [*x] }\n";
        assert!(matches!(from_yaml_str(cyclic), Err(Error::Config(_))));
    }
}
