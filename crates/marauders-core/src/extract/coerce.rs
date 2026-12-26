//! Type coercion (PLAN 4.12.2). Owner: rust-extract.
//!
//! Every function bounds its input before it scans it: non-`str` text longer
//! than [`MAX_VALUE_BYTES`] is refused. Error messages echo at most 64
//! characters of the input.

use serde_json::Value;
use url::Url;

use crate::types::FieldType;

/// Longest non-`str` scalar text coerced, in bytes.
pub(crate) const MAX_VALUE_BYTES: usize = 16 * 1024;

/// Characters of an input echoed in an error message.
const MAX_ECHO_CHARS: usize = 64;

/// `text`, cut to [`MAX_ECHO_CHARS`] characters for an error message.
pub(crate) fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_ECHO_CHARS {
        text.to_owned()
    } else {
        let head: String = text.chars().take(MAX_ECHO_CHARS).collect();
        format!("{head}...")
    }
}

/// Coerces one scalar text to `kind`. `kind` must not be a list.
///
/// # Errors
/// The message of a coercion error, with the input clipped.
pub(crate) fn scalar(kind: &FieldType, raw: &str, base: &Url) -> Result<Value, String> {
    if *kind != FieldType::Str && raw.len() > MAX_VALUE_BYTES {
        return Err(format!("value longer than {MAX_VALUE_BYTES} bytes"));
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
/// The message of a coercion error, with the input clipped.
pub(crate) fn json_value(
    kind: &FieldType,
    value: &Value,
    base: &Url,
) -> Result<Option<Value>, String> {
    let mismatch = || {
        format!(
            "{} does not coerce to the field type",
            clip(&value.to_string())
        )
    };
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

/// Whitespace removed, so spaces (and no-break spaces) never separate digits.
fn compact(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_whitespace()).collect()
}

/// A leading `-` or `+`, and the rest.
fn split_sign(text: &str) -> (&str, &str) {
    match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text.strip_prefix('+').unwrap_or(text)),
    }
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// True when `text` splits on `sep` into thousands groups: a first group of
/// one to three digits, then groups of exactly three.
fn grouped(text: &str, sep: char) -> bool {
    let mut parts = text.split(sep);
    let Some(first) = parts.next() else {
        return false;
    };
    // A first group of "0" or with a leading zero is not a thousands group:
    // "0,999" is the decimal 0.999 and "012,345" is not an integer.
    (1..=3).contains(&first.len())
        && !first.starts_with('0')
        && digits(first)
        && parts.all(|p| p.len() == 3 && digits(p))
}

fn without_separators(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

fn int(raw: &str) -> Result<i64, String> {
    let bad = || format!("`{}` is not an integer", clip(raw));
    let text = compact(raw);
    let (sign, body) = split_sign(&text);
    let has_dot = body.contains('.');
    let has_comma = body.contains(',');
    let valid = match (has_dot, has_comma) {
        (false, false) => digits(body),
        (true, false) => grouped(body, '.'),
        (false, true) => grouped(body, ','),
        (true, true) => false,
    };
    if !valid {
        return Err(bad());
    }
    format!("{sign}{}", without_separators(body))
        .parse::<i64>()
        .map_err(|_| bad())
}

/// The integer part and the optional fraction digits of a float body, or
/// `None` when the separators do not form a valid number.
///
/// - A lone `.` or `,` is a thousands separator only when it leaves exactly
///   three digits after it and one to three before it (`1,234`, `1.234`).
///   Otherwise it is the decimal point (`4.5`, `1,5`, `.5`).
/// - Repeated single separators must be valid thousands groups.
/// - With both separators, the rightmost is the decimal point and the other
///   must form valid thousands groups on its own.
fn decimal_split(body: &str) -> Option<(String, Option<String>)> {
    let has_dot = body.contains('.');
    let has_comma = body.contains(',');
    match (has_dot, has_comma) {
        (false, false) => digits(body).then(|| (body.to_owned(), None)),
        (true, true) => {
            let p = body.rfind(['.', ','])?;
            let decimal = body[p..].chars().next()?;
            let other = if decimal == '.' { ',' } else { '.' };
            let (int_part, frac) = (&body[..p], &body[p + 1..]);
            (grouped(int_part, other) && digits(frac))
                .then(|| (without_separators(int_part), Some(frac.to_owned())))
        }
        (dot, _) => {
            let sep = if dot { '.' } else { ',' };
            let count = body.matches(sep).count();
            if count >= 2 {
                return grouped(body, sep).then(|| (without_separators(body), None));
            }
            let p = body.find(sep)?;
            let (before, after) = (&body[..p], &body[p + 1..]);
            if !digits(after) {
                return None;
            }
            let lead_zero = before.starts_with('0');
            if after.len() == 3 && (1..=3).contains(&before.len()) && !lead_zero && digits(before) {
                return Some((format!("{before}{after}"), None));
            }
            (before.is_empty() || digits(before))
                .then(|| (before.to_owned(), Some(after.to_owned())))
        }
    }
}

fn float(raw: &str) -> Result<Value, String> {
    let bad = || format!("`{}` is not a number", clip(raw));
    let text = compact(raw);
    let (sign, body) = split_sign(&text);
    let (int_part, frac) = decimal_split(body).ok_or_else(bad)?;
    let int_part = if int_part.is_empty() {
        "0".to_owned()
    } else {
        int_part
    };
    let number = match frac {
        Some(f) => format!("{sign}{int_part}.{f}"),
        None => format!("{sign}{int_part}"),
    };
    let value: f64 = number.parse().map_err(|_| bad())?;
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .ok_or_else(bad)
}

fn boolean(raw: &str) -> Result<Value, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Ok(Value::Bool(true)),
        "false" | "no" | "0" => Ok(Value::Bool(false)),
        _ => Err(format!("`{}` is not a boolean", clip(raw))),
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
        .map_err(|_| format!("`{}` is not a URL", clip(trimmed)))?;
    match resolved.scheme() {
        "http" | "https" => Ok(Value::String(resolved.into())),
        other => Err(format!("URL scheme `{}` is not http or https", clip(other))),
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
    fn int_rejects_non_group_separators() {
        let v = |s| scalar(&FieldType::Int, s, &base());
        for bad in ["19.99", "4.5", "1,5", ",,5", "1.234.5"] {
            assert!(v(bad).is_err(), "{bad}");
        }
        assert_eq!(v("1.234"), Ok(json!(1234)));
    }

    #[test]
    fn float_lone_separator_is_decimal() {
        let v = |s| scalar(&FieldType::Float, s, &base());
        let good: [(&str, f64); 14] = [
            ("4.5", 4.5),
            ("1.5", 1.5),
            ("0.5", 0.5),
            ("19.9", 19.9),
            ("1,5", 1.5),
            ("3,14158", 3.14158),
            ("1234.5", 1234.5),
            (".5", 0.5),
            ("1,234", 1234.0),
            ("1.234", 1234.0),
            ("1,234.56", 1234.56),
            ("1.234,56", 1234.56),
            ("1,234,567.89", 1_234_567.89),
            ("1.234.567", 1_234_567.0),
        ];
        for (s, n) in good {
            assert_eq!(v(s), Ok(json!(n)), "{s}");
        }
        for bad in ["1,23.45", "1.5,5", "1.234.5", "5.", ",,5", "1..5"] {
            assert!(v(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn zero_leading_group_is_not_thousands() {
        let f = |s| scalar(&FieldType::Float, s, &base());
        assert_eq!(f("0.125"), Ok(json!(0.125)));
        assert_eq!(f("0,999"), Ok(json!(0.999)));
        assert_eq!(f("-0.500"), Ok(json!(-0.5)));
        assert_eq!(f("012,345"), Ok(json!(12.345)));
        let i = |s| scalar(&FieldType::Int, s, &base());
        assert!(i("0.125").is_err());
        assert!(i("012,345").is_err());
    }

    #[test]
    fn coercion_limit_and_echo_are_bounded() {
        let long = "1".repeat(20_000);
        let err = scalar(&FieldType::Float, &long, &base()).unwrap_err();
        assert!(err.contains("bytes"), "{err}");
        let junk = format!("{}x", "9".repeat(3000));
        let err = scalar(&FieldType::Float, &junk, &base()).unwrap_err();
        assert!(err.len() < 200, "echo not clipped: {} bytes", err.len());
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
