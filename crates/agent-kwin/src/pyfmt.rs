//! Python's text formatting. The tools' texts were defined by Python's `repr`, `str`, `:g` and
//! `json.dumps`, and clients keep seeing exactly those bytes.

use serde_json::{Number, Value};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

/// Caller text up to this length is echoed as its repr; longer text only as its length, so a
/// large payload does not come back into the client's context.
const ECHO_MAX_CHARS: usize = 200;

/// Echoes caller text in a result: its repr, or `<N characters>` when long.
pub fn text_echo(text: &str) -> String {
    let chars = text.chars().count();
    if chars <= ECHO_MAX_CHARS { repr_str(text) } else { format!("<{chars} characters>") }
}

/// `repr(str)`.
pub fn repr_str(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_printable(c) => out.push(c),
            c => {
                let code = u32::from(c);
                out.push_str(&match code {
                    0..=0xff => format!("\\x{code:02x}"),
                    0x100..=0xffff => format!("\\u{code:04x}"),
                    _ => format!("\\U{code:08x}"),
                });
            }
        }
    }
    out.push(quote);
    out
}

/// `repr(list[str])`.
pub fn repr_list(items: &[String]) -> String {
    let items: Vec<String> = items.iter().map(|item| repr_str(item)).collect();
    format!("[{}]", items.join(", "))
}

/// `format(value, "g")`: six significant digits without trailing zeros.
pub fn fmt_g(value: f64) -> String {
    if !value.is_finite() {
        return if value.is_nan() { "nan".to_owned() } else { value.to_string() };
    }
    // The exponent after rounding to six digits decides between the two notations.
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = split_exponent(&scientific).unwrap_or((&scientific, 0));
    if (-4..6).contains(&exponent) {
        let decimals = usize::try_from(5 - exponent).unwrap_or(0);
        strip_zeros(&format!("{value:.decimals$}")).to_owned()
    } else {
        format!("{}e{exponent:+03}", strip_zeros(mantissa))
    }
}

/// `str(float)` of a finite value.
fn repr_float(value: f64) -> String {
    // `Debug` picks the shortest digits and switches notation at the same magnitudes as Python;
    // only the spelling of the exponent differs ("1e16" for "1e+16").
    let text = format!("{value:?}");
    match split_exponent(&text) {
        Some((mantissa, exponent)) => format!("{mantissa}e{exponent:+03}"),
        None => text,
    }
}

/// `str()` of a JSON number.
pub fn repr_number(number: &Number) -> String {
    match number.as_f64() {
        Some(value) if number.is_f64() => repr_float(value),
        _ => number.to_string(),
    }
}

/// `json.dumps(value)`: ", " and ": " separators, ASCII only.
pub fn json_dumps(value: &Value) -> String {
    let mut out = String::new();
    write_json(&mut out, value);
    out
}

/// `str.isspace()` of one character, which is also what `str.split()` and `str.strip()` use.
/// Unlike Unicode's White_Space it includes the four ASCII information separators.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

fn split_exponent(text: &str) -> Option<(&str, i32)> {
    let (mantissa, exponent) = text.split_once('e')?;
    Some((mantissa, exponent.parse().ok()?))
}

fn strip_zeros(digits: &str) -> &str {
    if digits.contains('.') { digits.trim_end_matches('0').trim_end_matches('.') } else { digits }
}

/// `str.isprintable()` of one character.
fn is_printable(c: char) -> bool {
    if c.is_ascii() {
        return !c.is_ascii_control();
    }
    !matches!(
        c.general_category(),
        GeneralCategory::SpaceSeparator
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
            | GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::Surrogate
            | GeneralCategory::PrivateUse
            | GeneralCategory::Unassigned
    )
}

fn write_json(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&repr_number(number)),
        Value::String(text) => write_json_string(out, text),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_json(out, item);
            }
            out.push(']');
        }
        Value::Object(entries) => {
            out.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_json_string(out, key);
                out.push_str(": ");
                write_json(out, item);
            }
            out.push('}');
        }
    }
}

fn write_json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repr_str_matches_python() {
        for (text, expected) in [
            ("plain", "'plain'"),
            ("it's", r#""it's""#),
            (r#"say "hi""#, r#"'say "hi"'"#),
            (r#"both ' and ""#, r#"'both \' and "'"#),
            ("a\\b\t\n\r", r"'a\\b\t\n\r'"),
            ("\0\u{1f}\u{7f}\u{85}\u{a0}\u{ad}", r"'\x00\x1f\x7f\x85\xa0\xad'"),
            ("é한😀", "'é한😀'"),
            ("\u{200b}\u{2028}\u{feff}\u{3000}", r"'\u200b\u2028\ufeff\u3000'"),
            ("\u{e0001}\u{10ffff}\u{e000}", r"'\U000e0001\U0010ffff\ue000'"),
            ("e\u{301}", "'e\u{301}'"),
        ] {
            assert_eq!(repr_str(text), expected);
        }
    }

    #[test]
    fn repr_list_quotes_each_item() {
        assert_eq!(repr_list(&[]), "[]");
        assert_eq!(repr_list(&["a".to_owned(), "b's".to_owned()]), r#"['a', "b's"]"#);
    }

    #[test]
    fn fmt_g_matches_python() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (12.5, "12.5"),
            (100.0, "100"),
            (1.0 / 3.0, "0.333333"),
            (2.0 / 3.0, "0.666667"),
            (999_999.5, "1e+06"),
            (123_456.0, "123456"),
            (1_234_567.0, "1.23457e+06"),
            (0.0001, "0.0001"),
            (0.000_012_345_67, "1.23457e-05"),
            (1e-5, "1e-05"),
            (1e100, "1e+100"),
            (-2.5, "-2.5"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(fmt_g(value), expected);
        }
    }

    #[test]
    fn text_echo_is_bounded_by_characters_not_bytes() {
        for c in ["a", "é", "한"] {
            let at_limit = c.repeat(200);
            assert_eq!(text_echo(&at_limit), format!("'{at_limit}'"));
            assert_eq!(text_echo(&c.repeat(201)), "<201 characters>");
        }
        assert_eq!(text_echo("Ab\tc\n"), r"'Ab\tc\n'");
    }
}
