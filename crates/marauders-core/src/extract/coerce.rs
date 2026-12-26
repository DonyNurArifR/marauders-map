//! Type coercion (PLAN 4.12.2). Owner: rust-extract.
//!
//! Every function bounds its input before it scans it: text longer than
//! [`MAX_VALUE_CHARS`] is refused, so number and URL work is linear in a
//! small constant.

use serde_json::Value;
use url::Url;

use crate::types::FieldType;

/// Longest scalar text coerced, in characters.
pub(crate) const MAX_VALUE_CHARS: usize = 4096;

/// Coerces one scalar text to `kind`. `kind` must not be a list.
///
/// # Errors
/// The message of a coercion error, which the caller wraps in a field error.
pub(crate) fn scalar(kind: &FieldType, raw: &str, base: &Url) -> Result<Value, String> {
    if *kind != FieldType::Str && raw.len() > MAX_VALUE_CHARS * 4 {
        return Err(format!("value longer than {MAX_VALUE_CHARS} characters"));
    }
    match kind {
        FieldType::Str => Ok(Value::String(
            raw.split_whitespace().collect::<Vec<_>>().join(" "),
        )),
        FieldType::Int => int(raw).map(Value::from),
        FieldType::Float => float(raw),
        FieldType::Bool => boolean(raw),
        FieldType::Url => url(raw, base),
        FieldType::List(_) => Err("a list type is not a scalar".to_owned()),
    }
}

/// Coerces one JSON value. `null` is no value (`Ok(None)`). Numbers and
/// booleans coerce only to their own type, or to `str`.
///
/// # Errors
/// The message of a coercion error.
pub(crate) fn json_value(
    kind: &FieldType,
    value: &Value,
    base: &Url,
) -> Result<Option<Value>, String> {
    let mismatch = || format!("{value} does not coerce to the field type");
    match value {
        Value::Null => Ok(None),
        Value::String(text) => scalar(kind, text, base).map(Some),
        Value::Number(n) => match kind {
            FieldType::Int => n
                .as_i64()
                .map(|i| Some(Value::from(i)))
                .ok_or_else(mismatch),
            FieldType::Float => Ok(Some(Value::Number(n.clone()))),
            FieldType::Str => Ok(Some(Value::String(n.to_string()))),
            _ => Err(mismatch()),
        },
        Value::Bool(flag) => match kind {
            FieldType::Bool => Ok(Some(Value::Bool(*flag))),
            FieldType::Str => Ok(Some(Value::String(flag.to_string()))),
            _ => Err(mismatch()),
        },
        Value::Array(_) | Value::Object(_) => {
            Err("a JSON array or object is not a scalar".to_owned())
        }
    }
}

fn is_ignored_in_number(c: char) -> bool {
    c.is_whitespace() || c == '\u{a0}' || c == ',' || c == '.'
}

/// Digits after dropping spaces, commas and dots, with a leading sign.
fn int(raw: &str) -> Result<i64, String> {
    let cleaned: String = raw.chars().filter(|c| !is_ignored_in_number(*c)).collect();
    cleaned
        .parse::<i64>()
        .map_err(|_| format!("`{raw}` is not an integer"))
}

/// Like [`int`], with one decimal separator. The rightmost `.` or `,` is the
/// decimal point when exactly two digits follow it; other separators are
/// thousands separators.
fn float(raw: &str) -> Result<Value, String> {
    let bad = || format!("`{raw}` is not a number");
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let (sign, body) = match compact.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", compact.strip_prefix('+').unwrap_or(&compact)),
    };
    let last_sep = body.rfind(['.', ',']);
    let (int_part, frac) = match last_sep {
        Some(p) if body.len() - p - 1 == 2 => (&body[..p], Some(&body[p + 1..])),
        _ => (body, None),
    };
    let int_digits: String = int_part
        .chars()
        .filter(|c| *c != '.' && *c != ',')
        .collect();
    let int_digits = if int_digits.is_empty() && frac.is_some() {
        "0".to_owned()
    } else {
        int_digits
    };
    let frac_ok = frac.is_none_or(|f| f.bytes().all(|b| b.is_ascii_digit()));
    let int_ok = !int_digits.is_empty() && int_digits.bytes().all(|b| b.is_ascii_digit());
    if !int_ok || !frac_ok {
        return Err(bad());
    }
    let text = match frac {
        Some(f) => format!("{sign}{int_digits}.{f}"),
        None => format!("{sign}{int_digits}"),
    };
    let value: f64 = text.parse().map_err(|_| bad())?;
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .ok_or_else(bad)
}

fn boolean(raw: &str) -> Result<Value, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Ok(Value::Bool(true)),
        "false" | "no" | "0" => Ok(Value::Bool(false)),
        _ => Err(format!("`{raw}` is not a boolean")),
    }
}

/// Resolved against the page URL. Only http and https are accepted.
fn url(raw: &str, base: &Url) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty URL".to_owned());
    }
    let resolved = base
        .join(trimmed)
        .map_err(|_| format!("`{trimmed}` is not a URL"))?;
    match resolved.scheme() {
        "http" | "https" => Ok(Value::String(resolved.into())),
        other => Err(format!("URL scheme `{other}` is not http or https")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use url::Url;

    use super::scalar;
    use crate::types::FieldType;

    fn base() -> Url {
        Url::parse("https://shop.example/items/1").unwrap()
    }

    #[test]
    fn int_strips_thousands() {
        let v = |s| scalar(&FieldType::Int, s, &base());
        assert_eq!(v("1,234,567"), Ok(json!(1_234_567)));
        assert_eq!(v("1.234.567"), Ok(json!(1_234_567)));
        assert_eq!(v(" 1 234 "), Ok(json!(1234)));
        assert_eq!(v("-42"), Ok(json!(-42)));
        assert!(v("12a").is_err());
        assert!(v("99999999999999999999999").is_err());
    }

    #[test]
    fn float_decimal_comma_heuristic() {
        let v = |s| scalar(&FieldType::Float, s, &base());
        assert_eq!(v("1,234.56"), Ok(json!(1234.56)));
        assert_eq!(v("1.234,56"), Ok(json!(1234.56)));
        assert_eq!(v("3,15"), Ok(json!(3.15)));
        assert_eq!(v("1,234"), Ok(json!(1234.0)));
        assert_eq!(v("19.99"), Ok(json!(19.99)));
        assert!(v("1.2.3a").is_err());
    }

    #[test]
    fn bool_accepts_yes_no_1_0() {
        let v = |s| scalar(&FieldType::Bool, s, &base());
        assert_eq!(v("Yes"), Ok(json!(true)));
        assert_eq!(v("1"), Ok(json!(true)));
        assert_eq!(v("no"), Ok(json!(false)));
        assert_eq!(v("0"), Ok(json!(false)));
        assert!(v("maybe").is_err());
    }

    #[test]
    fn url_resolves_relative() {
        let v = |s| scalar(&FieldType::Url, s, &base());
        assert_eq!(v("/img/a.png"), Ok(json!("https://shop.example/img/a.png")));
        assert_eq!(v("b?x=1"), Ok(json!("https://shop.example/items/b?x=1")));
        assert!(v("javascript:alert(1)").is_err());
        assert!(v("ftp://shop.example/a").is_err());
    }
}
