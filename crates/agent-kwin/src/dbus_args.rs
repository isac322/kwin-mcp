//! Parser for the arguments of the generic `dbus_call` tool.
//!
//! Text arguments use the grammar of `dbus-send(1)`, plus recursive array nesting:
//!
//! ```text
//! string, int16, uint16, int32, uint32, int64, uint64, double, byte,
//! boolean, objpath, signature
//! array:TYPE:V1,V2,...
//! dict:KTYPE:VTYPE:K1,V1,K2,V2,...
//! dict:KTYPE:variant:K1,TYPE:V1,K2,TYPE:V2,...
//! variant:TYPE:VALUE
//! ```
//!
//! Dict keys must be basic types and dict values basic types or `variant`, whose values
//! carry their own `TYPE:VALUE`. When an array's element type is itself a container, its
//! elements are separated by `:` instead of `,`.
//!
//! Integer literals are an optional sign plus `0x` hexadecimal or a decimal without a
//! leading `0`: what dbus-send's `strtol(value, NULL, 0)` can express, except that octal is
//! rejected instead of reinterpreted, and that the whole literal must parse and fit.
//!
//! Typed arguments (`{"type": ..., "value": ...}`) express the same set of types.

use std::fmt::Display;

use serde::ser::{Serialize, SerializeStruct, SerializeTupleStruct, Serializer};
use serde_json::{Number, Value};
use zbus::{Array, Dict, DynamicType, ObjectPath, Signature, Variant};

use crate::error::{Error, Result};
use crate::models::{DbusArg, TypedArg};
use crate::pyfmt::{repr_list, repr_str};

/// A parsed argument. Its `value_signature()` is the complete type it is sent as; an
/// explicit `variant` is `Variant::Variant`. A `Variant::Signature` holds a list of complete
/// types, which only [`Body`] sends correctly.
pub type Parsed = Variant<'static>;

/// D-Bus allows 32 nested arrays; a deeper argument could never be sent.
const MAX_NESTING: usize = 32;

pub fn parse_arg(arg: &DbusArg) -> Result<Parsed> {
    match arg {
        DbusArg::Text(text) => parse_text(text),
        DbusArg::Typed(typed) => parse_typed(typed),
    }
}

fn err(message: impl Display) -> Error {
    Error::Invalid(format!("dbus-send arg: {message}"))
}

fn is_container(name: &str) -> bool {
    matches!(name, "array" | "dict" | "variant")
}

fn basic_signature(name: &str) -> Option<Signature> {
    Some(match name {
        "string" => Signature::Str,
        "int16" => Signature::I16,
        "uint16" => Signature::U16,
        "int32" => Signature::I32,
        "uint32" => Signature::U32,
        "int64" => Signature::I64,
        "uint64" => Signature::U64,
        "byte" => Signature::U8,
        "double" => Signature::F64,
        "boolean" => Signature::Bool,
        "objpath" => Signature::ObjectPath,
        "signature" => Signature::Signature,
        _ => return None,
    })
}

// -- Basic values ------------------------------------------------------------

fn parse_int<T: TryFrom<i128> + Display>(value: &str, name: &str, lo: T, hi: T) -> Result<T> {
    let unsigned = value.strip_prefix(['+', '-']).unwrap_or(value);
    let (digits, radix) = match unsigned.strip_prefix("0x").or(unsigned.strip_prefix("0X")) {
        Some(hex) => (hex, 16),
        None => (unsigned, 10),
    };
    let well_formed = !digits.is_empty()
        && digits.chars().all(|c| c.is_digit(radix))
        && (radix == 16 || digits == "0" || !digits.starts_with('0'));
    if !well_formed {
        return Err(err(format_args!("invalid {name} value {}", repr_str(value))));
    }
    let number = i128::from_str_radix(digits, radix)
        .ok()
        .map(|magnitude| if value.starts_with('-') { -magnitude } else { magnitude });
    number.and_then(|number| T::try_from(number).ok()).ok_or_else(|| {
        let shown = match number {
            Some(number) => number.to_string(),
            None => value.trim_start_matches('+').to_owned(),
        };
        err(format_args!("{name} value {shown} out of range [{lo}, {hi}]"))
    })
}

/// Python's `float()` grammar: surrounding whitespace, and `_` between digits.
fn parse_double(value: &str) -> Result<f64> {
    let invalid = || err(format_args!("invalid double value {}", repr_str(value)));
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    let digit_at = |index: usize| bytes.get(index).is_some_and(u8::is_ascii_digit);
    let separators_ok = bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'_')
        .all(|(index, _)| index > 0 && digit_at(index - 1) && digit_at(index + 1));
    if !separators_ok {
        return Err(invalid());
    }
    trimmed.replace('_', "").parse().map_err(|_| invalid())
}

fn string(value: &str) -> Result<Parsed> {
    // libdbus refuses these too; the bus would drop the connection over one.
    if value.contains('\0') {
        return Err(Error::invalid("embedded null byte"));
    }
    Ok(Variant::Str(value.to_owned().into()))
}

fn object_path(value: &str) -> Result<Parsed> {
    if !value.starts_with('/') {
        return Err(err(format_args!("objpath must start with '/', got {}", repr_str(value))));
    }
    validate_object_path(value).map_err(Error::Invalid)?;
    let path = ObjectPath::try_from(value.to_owned());
    path.map(Variant::ObjectPath).map_err(err)
}

fn signature(value: &str) -> Result<Parsed> {
    // The length has one byte on the wire. Parsed as a list, which keeps "ss" and "(ss)" apart.
    Some(value)
        .filter(|value| value.len() <= usize::from(u8::MAX))
        .and_then(|value| Signature::from_message_body_bytes(value.as_bytes()).ok())
        .map(Variant::Signature)
        .ok_or_else(|| Error::invalid("Corrupt type signature"))
}

fn parse_basic(name: &str, value: &str) -> Result<Parsed> {
    Ok(match name {
        "string" => string(value)?,
        "objpath" => object_path(value)?,
        "signature" => signature(value)?,
        "boolean" => Variant::Bool(match value.to_lowercase().as_str() {
            "true" => true,
            "false" => false,
            _ => {
                return Err(err(format_args!(
                    "boolean must be 'true' or 'false', got {}",
                    repr_str(value)
                )));
            }
        }),
        "double" => Variant::F64(parse_double(value)?),
        "byte" => Variant::U8(parse_int(value, name, u8::MIN, u8::MAX)?),
        "int16" => Variant::I16(parse_int(value, name, i16::MIN, i16::MAX)?),
        "uint16" => Variant::U16(parse_int(value, name, u16::MIN, u16::MAX)?),
        "int32" => Variant::I32(parse_int(value, name, i32::MIN, i32::MAX)?),
        "uint32" => Variant::U32(parse_int(value, name, u32::MIN, u32::MAX)?),
        "int64" => Variant::I64(parse_int(value, name, i64::MIN, i64::MAX)?),
        "uint64" => Variant::U64(parse_int(value, name, u64::MIN, u64::MAX)?),
        _ => return Err(unknown_type(name)),
    })
}

fn unknown_type(name: &str) -> Error {
    err(format_args!("unknown type {}", repr_str(name)))
}

fn boxed(value: Parsed) -> Parsed {
    Variant::Variant(Box::new(value))
}

fn array_of(element: &Signature, items: impl Iterator<Item = Result<Parsed>>) -> Result<Parsed> {
    let mut array = Array::new(element);
    for item in items {
        array.append(item?).map_err(err)?;
    }
    Ok(Variant::Array(array))
}

fn dict_of(
    key: &Signature,
    value: &Signature,
    entries: impl Iterator<Item = Result<(Parsed, Parsed)>>,
) -> Result<Parsed> {
    let mut dict = Dict::new(key, value);
    for entry in entries {
        let (key, value) = entry?;
        dict.append(key, value).map_err(err)?;
    }
    Ok(Variant::Dict(dict))
}

// -- Sending -----------------------------------------------------------------

/// The arguments of a call as its message body.
///
/// Not a `zbus::Structure`, which writes a signature argument of several types, "ss", as the
/// one structure "(ss)".
pub struct Body(pub Vec<Parsed>);

impl DynamicType for Body {
    fn signature(&self) -> Signature {
        let types: Vec<Signature> =
            self.0.iter().map(|arg| arg.value_signature().clone()).collect();
        Signature::structure(types)
    }
}

impl Serialize for Body {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = serializer.serialize_tuple_struct("Structure", self.0.len())?;
        for arg in &self.0 {
            fields.serialize_field(&Wire(arg))?;
        }
        fields.end()
    }
}

/// One value without its signature, unlike `Variant`, which serializes as a D-Bus variant.
struct Wire<'a>(&'a Parsed);

impl Serialize for Wire<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Variant::Signature(types) => serializer.serialize_str(&types.to_string_no_parens()),
            Variant::Variant(value) => {
                let mut variant = serializer.serialize_struct("Variant", 2)?;
                variant.serialize_field("signature", value.value_signature())?;
                variant.serialize_field("value", &Wire(value))?;
                variant.end()
            }
            Variant::Array(array) => serializer.collect_seq(array.inner().iter().map(Wire)),
            Variant::Dict(dict) => {
                serializer.collect_map(dict.iter().map(|(key, value)| (Wire(key), Wire(value))))
            }
            Variant::U8(value) => value.serialize(serializer),
            Variant::Bool(value) => value.serialize(serializer),
            Variant::I16(value) => value.serialize(serializer),
            Variant::U16(value) => value.serialize(serializer),
            Variant::I32(value) => value.serialize(serializer),
            Variant::U32(value) => value.serialize(serializer),
            Variant::I64(value) => value.serialize(serializer),
            Variant::U64(value) => value.serialize(serializer),
            Variant::F64(value) => value.serialize(serializer),
            Variant::Str(value) => value.serialize(serializer),
            Variant::ObjectPath(value) => value.serialize(serializer),
            Variant::Structure(_) | Variant::Fd(_) => {
                unreachable!("no argument syntax has structures or file descriptors")
            }
        }
    }
}

// -- Text arguments ----------------------------------------------------------

fn split_type(text: &str) -> Result<(&str, &str)> {
    text.split_once(':')
        .ok_or_else(|| err(format_args!("expected 'type:value' format, got {}", repr_str(text))))
}

fn parse_text(text: &str) -> Result<Parsed> {
    let nesting = text
        .split(':')
        .take_while(|name| is_container(name) || basic_signature(name).is_some())
        .filter(|name| is_container(name))
        .count();
    if nesting > MAX_NESTING {
        return Err(err(format_args!("more than {MAX_NESTING} nested containers")));
    }
    parse_spec(text)
}

fn parse_spec(text: &str) -> Result<Parsed> {
    let (name, rest) = split_type(text)?;
    match name {
        "array" => parse_array(rest),
        "dict" => parse_dict(rest),
        "variant" => parse_spec(rest).map(boxed),
        _ => parse_basic(name, rest),
    }
}

/// The type prefix of a container's elements, split off the values that follow it.
struct Element<'t> {
    /// The colon-joined type chain, e.g. `dict:string:int32`.
    prefix: &'t str,
    signature: Signature,
    values: &'t str,
}

fn peel_element(text: &str) -> Result<Element<'_>> {
    let (name, rest) = split_type(text)?;
    let (signature, values) = match name {
        "array" => {
            let element = peel_element(rest)?;
            (Signature::array(element.signature), element.values)
        }
        "variant" => (Signature::Variant, peel_element(rest)?.values),
        "dict" => {
            let key = peel_element(rest)?;
            if basic_signature(key.prefix).is_none() {
                return Err(bad_dict_key(key.prefix));
            }
            let value = peel_element(key.values)?;
            (Signature::dict(key.signature, value.signature), value.values)
        }
        _ => (basic_signature(name).ok_or_else(|| unknown_type(name))?, rest),
    };
    Ok(Element { prefix: &text[..text.len() - values.len() - 1], signature, values })
}

fn bad_dict_key(name: &str) -> Error {
    err(format_args!("dict key type must be basic, got {}", repr_str(name)))
}

fn parse_array(rest: &str) -> Result<Parsed> {
    let Element { prefix, signature, values } = peel_element(rest)?;
    if values.is_empty() {
        return Ok(Variant::Array(Array::new(&signature)));
    }
    let separator = if basic_signature(prefix).is_some() { ',' } else { ':' };
    let items = values.split(separator).map(|piece| parse_spec(&format!("{prefix}:{piece}")));
    array_of(&signature, items)
}

/// Follows dbus-send's `append_dict`: one comma-separated list alternating keys and values.
fn parse_dict(rest: &str) -> Result<Parsed> {
    let (key_type, after_key) = split_type(rest)?;
    let key_signature = basic_signature(key_type).ok_or_else(|| bad_dict_key(key_type))?;
    let (value_type, values) = split_type(after_key)?;
    let value_signature = dict_value_signature(value_type).ok_or_else(|| {
        err(format_args!("dict value type must be basic or variant, got {}", repr_str(value_type)))
    })?;
    if values.is_empty() {
        return Ok(Variant::Dict(Dict::new(&key_signature, &value_signature)));
    }
    let items: Vec<&str> = values.split(',').collect();
    if !items.len().is_multiple_of(2) {
        return Err(err(format_args!(
            "dict entries must alternate key,value separated by ',', got {}",
            repr_str(values)
        )));
    }
    let entries = items.as_chunks::<2>().0.iter().map(|entry| {
        let key = parse_basic(key_type, entry[0])?;
        let value = if value_type == "variant" {
            parse_variant_basic(entry[1])?
        } else {
            parse_basic(value_type, entry[1])?
        };
        Ok((key, value))
    });
    dict_of(&key_signature, &value_signature, entries)
}

fn dict_value_signature(name: &str) -> Option<Signature> {
    if name == "variant" { Some(Signature::Variant) } else { basic_signature(name) }
}

fn parse_variant_basic(spec: &str) -> Result<Parsed> {
    let (name, value) = split_type(spec)?;
    if basic_signature(name).is_none() {
        return Err(err(format_args!(
            "dict variant value must have a basic type, got {}",
            repr_str(name)
        )));
    }
    parse_basic(name, value).map(boxed)
}

// -- Typed arguments ---------------------------------------------------------

/// Whether Python reads this JSON number as a `float`. Unlike `is_f64`, true for `1e999`.
fn is_float(number: &Number) -> bool {
    number.as_str().contains(['.', 'e', 'E'])
}

/// The Python type name of a JSON value, as the error texts show it.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if is_float(number) => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `repr()` of the Python value a JSON value decodes to.
fn repr_json(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => repr_str(text),
        Value::Array(items) => {
            format!("[{}]", items.iter().map(repr_json).collect::<Vec<_>>().join(", "))
        }
        Value::Object(map) => {
            let entries = map.iter().map(|(k, v)| format!("{}: {}", repr_str(k), repr_json(v)));
            format!("{{{}}}", entries.collect::<Vec<_>>().join(", "))
        }
    }
}

fn repr_option(value: Option<&str>) -> String {
    value.map_or_else(|| "None".to_owned(), repr_str)
}

fn coerce_basic(name: &str, value: &Value) -> Result<Parsed> {
    let wrong = |expected: &str| {
        Err(err(format_args!("{name} value must be {expected}, got {}", type_name(value))))
    };
    match name {
        "string" | "objpath" | "signature" => match value {
            Value::String(text) => parse_basic(name, text),
            _ => wrong("str"),
        },
        "boolean" => match value {
            Value::Bool(flag) => Ok(Variant::Bool(*flag)),
            _ => wrong("bool"),
        },
        "double" => match value {
            Value::Number(number) if is_float(number) || number.as_f64().is_some() => {
                parse_basic(name, number.as_str())
            }
            Value::Number(_) => Err(Error::invalid("int too large to convert to float")),
            _ => wrong("number"),
        },
        _ => match value {
            Value::Number(number) if !is_float(number) => parse_basic(name, number.as_str()),
            _ if basic_signature(name).is_some() => wrong("int"),
            _ => Err(unknown_type(name)),
        },
    }
}

/// A dict value stored in a variant: `{"type": <basic>, "value": ...}`.
fn typed_variant_payload(value: &Value) -> Result<Parsed> {
    let (Some(name), Some(payload)) = (value.get("type"), value.get("value")) else {
        return Err(err(format_args!(
            "typed-JSON dict with value_type 'variant' needs values shaped \
             {{\"type\": <basic>, \"value\": ...}}; got {}",
            repr_json(value)
        )));
    };
    match name.as_str() {
        Some(name) if basic_signature(name).is_some() => coerce_basic(name, payload).map(boxed),
        _ => Err(err(format_args!(
            "typed-JSON variant payload type must be basic, got {}",
            repr_json(name)
        ))),
    }
}

/// The basic type a typed argument's `field` names.
fn required_basic<'t>(
    kind: &str,
    field: &str,
    name: Option<&'t str>,
) -> Result<(&'t str, Signature)> {
    name.and_then(|name| Some((name, basic_signature(name)?))).ok_or_else(|| {
        err(format_args!(
            "typed-JSON {kind} requires '{field}' = a basic type name; got {}",
            repr_option(name)
        ))
    })
}

fn parse_typed(arg: &TypedArg) -> Result<Parsed> {
    let TypedArg { r#type: name, value, element_type, key_type, value_type } = arg;
    // A null value counts as absent, like every other null field.
    if value.is_null() {
        let keys: Vec<String> = [
            ("element_type", element_type.is_some()),
            ("key_type", key_type.is_some()),
            ("type", true),
            ("value_type", value_type.is_some()),
        ]
        .into_iter()
        .filter(|(_, present)| *present)
        .map(|(key, _)| key.to_owned())
        .collect();
        return Err(err(format_args!(
            "typed-JSON arg must have 'type' and 'value' keys; got keys {}",
            repr_list(&keys)
        )));
    }
    match name.as_str() {
        "array" => {
            let (element, signature) =
                required_basic("array", "element_type", element_type.as_deref())?;
            let Value::Array(items) = value else {
                return Err(err(format_args!(
                    "typed-JSON array 'value' must be a list, got {}",
                    type_name(value)
                )));
            };
            array_of(&signature, items.iter().map(|item| coerce_basic(element, item)))
        }
        "dict" => {
            let (key_name, key_signature) =
                required_basic("dict", "key_type", key_type.as_deref())?;
            let value_name = value_type.as_deref();
            let Some((value_name, value_signature)) =
                value_name.and_then(|name| Some((name, dict_value_signature(name)?)))
            else {
                return Err(err(format_args!(
                    "typed-JSON dict requires 'value_type' = a basic type name or 'variant'; \
                     got {}",
                    repr_option(value_name)
                )));
            };
            let Value::Object(map) = value else {
                return Err(err(format_args!(
                    "typed-JSON dict 'value' must be a dict, got {}",
                    type_name(value)
                )));
            };
            let entries = map.iter().map(|(key, value)| {
                let key = coerce_basic(key_name, &Value::String(key.clone()))?;
                let value = if value_name == "variant" {
                    typed_variant_payload(value)?
                } else {
                    coerce_basic(value_name, value)?
                };
                Ok((key, value))
            });
            dict_of(&key_signature, &value_signature, entries)
        }
        "variant" => {
            let (name, _) = required_basic("variant", "value_type", value_type.as_deref())?;
            coerce_basic(name, value).map(boxed)
        }
        name if basic_signature(name).is_some() => coerce_basic(name, value),
        name => Err(err(format_args!("unknown typed-JSON type {}", repr_str(name)))),
    }
}

/// Check an object path, with dbus-python's error texts.
pub fn validate_object_path(path: &str) -> Result<(), String> {
    let fail = |why: &str| Err(format!("Invalid object path '{path}': {why}"));
    let Some(rest) = path.strip_prefix('/') else {
        return fail("does not start with '/'");
    };
    let mut last = '/';
    for c in rest.chars() {
        if c == '/' && last == '/' {
            return fail("contains substring '//'");
        }
        if c != '/' && c != '_' && !c.is_ascii_alphanumeric() {
            return fail(&format!("contains invalid character '{}'", c.escape_debug()));
        }
        last = c;
    }
    if last == '/' && !rest.is_empty() {
        return fail("ends with '/' and is not just '/'");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::schema::{Call, parse_call};

    fn text(arg: &str) -> Result<Parsed> {
        parse_arg(&DbusArg::Text(arg.to_owned()))
    }

    fn typed(arg: Value) -> Result<Parsed> {
        let field = |name: &str| arg.get(name).and_then(Value::as_str).map(str::to_owned);
        parse_arg(&DbusArg::Typed(TypedArg {
            r#type: field("type").unwrap(),
            value: arg.get("value").cloned().unwrap_or(Value::Null),
            element_type: field("element_type"),
            key_type: field("key_type"),
            value_type: field("value_type"),
        }))
    }

    fn message(result: Result<Parsed>) -> String {
        match result {
            Err(Error::Invalid(message)) => message,
            other => panic!("expected an argument error, got {other:?}"),
        }
    }

    fn strings(items: &[&str]) -> Parsed {
        let items = items.iter().map(|item| string(item));
        array_of(&Signature::Str, items).unwrap()
    }

    fn entries(value: &Signature, items: Vec<(&str, Parsed)>) -> Parsed {
        let items = items.into_iter().map(|(key, value)| Ok((string(key)?, value)));
        dict_of(&Signature::Str, value, items).unwrap()
    }

    #[test]
    fn basic_text_values() {
        for (arg, expected) in [
            ("string:hello", string("hello").unwrap()),
            ("string:", string("").unwrap()),
            ("string:a:b:c", string("a:b:c").unwrap()),
            ("int16:-32768", Variant::I16(i16::MIN)),
            ("uint16:65535", Variant::U16(u16::MAX)),
            ("int32:+42", Variant::I32(42)),
            ("int32:-0x10", Variant::I32(-16)),
            ("uint32:0XfF", Variant::U32(255)),
            ("uint32:4294967295", Variant::U32(u32::MAX)),
            ("int64:-9223372036854775808", Variant::I64(i64::MIN)),
            ("uint64:18446744073709551615", Variant::U64(u64::MAX)),
            ("byte:255", Variant::U8(255)),
            ("double: 1_000.5 ", Variant::F64(1000.5)),
            ("boolean:TRUE", Variant::Bool(true)),
            ("boolean:False", Variant::Bool(false)),
            ("objpath:/org/kde/KWin", object_path("/org/kde/KWin").unwrap()),
            ("signature:a{sv}", Variant::Signature(Signature::try_from("a{sv}").unwrap())),
        ] {
            assert_eq!(text(arg).unwrap(), expected, "{arg}");
        }
    }

    #[test]
    fn text_containers_and_their_signatures() {
        let int = Variant::I32;
        let numbers = |items: &[i32]| {
            array_of(&Signature::I32, items.iter().map(|item| Ok(int(*item)))).unwrap()
        };
        for (arg, signature, expected) in [
            ("array:string:a,b,c", "as", strings(&["a", "b", "c"])),
            ("array:string:only", "as", strings(&["only"])),
            ("array:string:", "as", strings(&[])),
            (
                "array:int64:100,200",
                "ax",
                array_of(&Signature::I64, [100, 200].map(|n| Ok(Variant::I64(n))).into_iter())
                    .unwrap(),
            ),
            (
                "array:boolean:true,false",
                "ab",
                array_of(&Signature::Bool, [true, false].map(|b| Ok(Variant::Bool(b))).into_iter())
                    .unwrap(),
            ),
            (
                "array:array:int32:1,2:3",
                "aai",
                array_of(
                    &Signature::array(Signature::I32),
                    [Ok(numbers(&[1, 2])), Ok(numbers(&[3]))].into_iter(),
                )
                .unwrap(),
            ),
            (
                "array:variant:int32:1:2",
                "av",
                array_of(&Signature::Variant, [1, 2].map(|n| Ok(boxed(int(n)))).into_iter())
                    .unwrap(),
            ),
            (
                "dict:string:int32:a,1,b,2",
                "a{si}",
                entries(&Signature::I32, vec![("a", int(1)), ("b", int(2))]),
            ),
            ("dict:string:string:", "a{ss}", entries(&Signature::Str, vec![])),
            (
                "dict:string:string:url,http://x",
                "a{ss}",
                entries(&Signature::Str, vec![("url", string("http://x").unwrap())]),
            ),
            (
                "dict:string:variant:name,string:x,n,int32:3",
                "a{sv}",
                entries(
                    &Signature::Variant,
                    vec![("name", boxed(string("x").unwrap())), ("n", boxed(int(3)))],
                ),
            ),
            ("variant:int32:5", "v", boxed(int(5))),
            ("variant:string:hello", "v", boxed(string("hello").unwrap())),
            ("variant:boolean:true", "v", boxed(Variant::Bool(true))),
            ("variant:array:string:a", "v", boxed(strings(&["a"]))),
        ] {
            let value = text(arg).unwrap();
            assert_eq!(value, expected, "{arg}");
            assert_eq!(value.value_signature().to_string(), signature, "{arg}");
        }
    }

    #[test]
    fn text_errors() {
        for (arg, expected) in [
            ("hello", "expected 'type:value' format, got 'hello'"),
            ("foo:1", "unknown type 'foo'"),
            ("array:foo:1", "unknown type 'foo'"),
            ("int32:12x3", "invalid int32 value '12x3'"),
            ("int32:0b11", "invalid int32 value '0b11'"),
            ("int32:010", "invalid int32 value '010'"),
            ("int32:1_000", "invalid int32 value '1_000'"),
            ("int32: 1", "invalid int32 value ' 1'"),
            ("int32:", "invalid int32 value ''"),
            ("int32:2147483648", "int32 value 2147483648 out of range [-2147483648, 2147483647]"),
            ("int32:1.5", "invalid int32 value '1.5'"),
            ("int64:abc", "invalid int64 value 'abc'"),
            ("byte:256", "byte value 256 out of range [0, 255]"),
            ("int16:70000", "int16 value 70000 out of range [-32768, 32767]"),
            ("uint32:-1", "uint32 value -1 out of range [0, 4294967295]"),
            ("double:1__0", "invalid double value '1__0'"),
            ("double:abc", "invalid double value 'abc'"),
            ("boolean:1", "boolean must be 'true' or 'false', got '1'"),
            ("objpath:a", "objpath must start with '/', got 'a'"),
            (
                "dict:string:string:a,b,c",
                "dict entries must alternate key,value separated by ',', got 'a,b,c'",
            ),
            (
                "dict:string:string:keyonly",
                "dict entries must alternate key,value separated by ',', got 'keyonly'",
            ),
            // The key:value pair form is not dbus-send syntax.
            (
                "dict:string:string:k1:v1",
                "dict entries must alternate key,value separated by ',', got 'k1:v1'",
            ),
            ("dict:array:string:a", "dict key type must be basic, got 'array'"),
            ("array:dict:array:string:x:y", "dict key type must be basic, got 'array:string'"),
            ("dict:string:array:x", "dict value type must be basic or variant, got 'array'"),
            (
                "dict:string:variant:a,array:string",
                "dict variant value must have a basic type, got 'array'",
            ),
        ] {
            assert_eq!(message(text(arg)), format!("dbus-send arg: {expected}"), "{arg}");
        }
        assert_eq!(
            message(text("objpath:/a//b")),
            "Invalid object path '/a//b': contains substring '//'"
        );
        let long = format!("signature:{}", "s".repeat(256));
        for corrupt in ["signature:a", "signature:sa", "signature:(s", &long] {
            assert_eq!(message(text(corrupt)), "Corrupt type signature");
        }
        assert_eq!(message(text("string:a\0b")), "embedded null byte");
    }

    #[test]
    fn integers_are_checked_at_both_limits_of_their_type() {
        for (name, lo, hi) in [
            ("byte", 0, i128::from(u8::MAX)),
            ("int16", i16::MIN.into(), i16::MAX.into()),
            ("uint16", 0, u16::MAX.into()),
            ("int32", i32::MIN.into(), i32::MAX.into()),
            ("uint32", 0, u32::MAX.into()),
            ("int64", i64::MIN.into(), i64::MAX.into()),
            ("uint64", 0, u64::MAX.into()),
        ] {
            let typed = |value: i128| {
                let call = format!(
                    r#"{{"service": "s", "path": "/", "interface": "i", "method": "m",
"args": [{{"type": "{name}", "value": {value}}}]}}"#
                );
                match parse_call("dbus_call", &serde_json::from_str(&call).unwrap()) {
                    Ok(Call::DbusCall(call)) => parse_arg(&call.args.unwrap()[0]),
                    other => panic!("{other:?}"),
                }
            };
            for value in [lo, hi] {
                let parsed = typed(value).unwrap();
                assert_eq!(parsed, text(&format!("{name}:{value}")).unwrap());
                assert_eq!(
                    serde_json::to_value(Wire(&parsed)).unwrap().to_string(),
                    value.to_string()
                );
            }
            for value in [lo - 1, hi + 1] {
                let expected =
                    format!("dbus-send arg: {name} value {value} out of range [{lo}, {hi}]");
                assert_eq!(message(typed(value)), expected);
                assert_eq!(message(text(&format!("{name}:{value}"))), expected);
            }
        }
    }

    #[test]
    fn typed_numbers_beyond_64_bits_keep_their_kind() {
        let number = |name: &str, literal: &str| {
            let arg = format!(r#"{{"type": "{name}", "value": {literal}}}"#);
            typed(serde_json::from_str(&arg).unwrap())
        };
        for literal in ["1.0", "1e20", "1e999"] {
            let expected = "dbus-send arg: uint64 value must be int, got float";
            assert_eq!(message(number("uint64", literal)), expected);
        }
        assert_eq!(number("double", "1e999"), Ok(Variant::F64(f64::INFINITY)));
        assert_eq!(number("double", "18446744073709551616"), Ok(Variant::F64(2f64.powi(64))));
        assert_eq!(
            message(number("double", &"9".repeat(400))),
            "int too large to convert to float"
        );
    }

    #[test]
    fn deep_nesting_is_an_error_not_a_stack_overflow() {
        let arg = format!("{}int32:1", "variant:".repeat(100_000));
        assert_eq!(message(text(&arg)), "dbus-send arg: more than 32 nested containers");
    }

    #[test]
    fn typed_values() {
        for (arg, expected) in [
            (json!({"type": "string", "value": "a:b"}), string("a:b").unwrap()),
            (json!({"type": "int32", "value": -3}), Variant::I32(-3)),
            (json!({"type": "boolean", "value": true}), Variant::Bool(true)),
            (json!({"type": "double", "value": 2}), Variant::F64(2.0)),
            (
                json!({"type": "array", "element_type": "string", "value": ["a,b", "c"]}),
                strings(&["a,b", "c"]),
            ),
            (json!({"type": "array", "element_type": "string", "value": []}), strings(&[])),
            (
                json!({"type": "array", "element_type": "int32", "value": [1, 2]}),
                array_of(&Signature::I32, [1, 2].map(|n| Ok(Variant::I32(n))).into_iter()).unwrap(),
            ),
            (
                json!({"type": "objpath", "value": "/org/kde/KWin"}),
                object_path("/org/kde/KWin").unwrap(),
            ),
            (
                json!({"type": "dict", "key_type": "string", "value_type": "int32",
                       "value": {"k1": 1, "k2": 2}}),
                entries(&Signature::I32, vec![("k1", Variant::I32(1)), ("k2", Variant::I32(2))]),
            ),
            (
                json!({"type": "dict", "key_type": "string", "value_type": "variant",
                       "value": {"n": {"type": "int32", "value": 3}}}),
                entries(&Signature::Variant, vec![("n", boxed(Variant::I32(3)))]),
            ),
            (json!({"type": "variant", "value_type": "int32", "value": 7}), boxed(Variant::I32(7))),
        ] {
            assert_eq!(typed(arg.clone()).unwrap(), expected, "{arg}");
        }
    }

    #[test]
    fn typed_errors() {
        for (arg, expected) in [
            (
                json!({"type": "string", "key_type": "string"}),
                "typed-JSON arg must have 'type' and 'value' keys; got keys ['key_type', 'type']",
            ),
            (json!({"type": "foo", "value": 1}), "unknown typed-JSON type 'foo'"),
            (json!({"type": "string", "value": 1}), "string value must be str, got int"),
            (json!({"type": "int32", "value": "1"}), "int32 value must be int, got str"),
            (json!({"type": "int32", "value": true}), "int32 value must be int, got bool"),
            (json!({"type": "int32", "value": 1.5}), "int32 value must be int, got float"),
            (json!({"type": "byte", "value": 256}), "byte value 256 out of range [0, 255]"),
            (json!({"type": "boolean", "value": 1}), "boolean value must be bool, got int"),
            (json!({"type": "double", "value": false}), "double value must be number, got bool"),
            (
                json!({"type": "array", "value": []}),
                "typed-JSON array requires 'element_type' = a basic type name; got None",
            ),
            (
                json!({"type": "array", "element_type": "string", "value": "a"}),
                "typed-JSON array 'value' must be a list, got str",
            ),
            (
                json!({"type": "dict", "key_type": "string", "value_type": "array", "value": {}}),
                "typed-JSON dict requires 'value_type' = a basic type name or 'variant'; \
                 got 'array'",
            ),
            (
                json!({"type": "dict", "key_type": "string", "value_type": "string",
                       "value": []}),
                "typed-JSON dict 'value' must be a dict, got list",
            ),
            (
                json!({"type": "dict", "key_type": "string", "value_type": "variant",
                       "value": {"a": {"x": [1, null, true]}}}),
                "typed-JSON dict with value_type 'variant' needs values shaped \
                 {\"type\": <basic>, \"value\": ...}; got {'x': [1, None, True]}",
            ),
            (
                json!({"type": "dict", "key_type": "string", "value_type": "variant",
                       "value": {"k": 7}}),
                "typed-JSON dict with value_type 'variant' needs values shaped \
                 {\"type\": <basic>, \"value\": ...}; got 7",
            ),
        ] {
            let shown = arg.to_string();
            assert_eq!(message(typed(arg)), format!("dbus-send arg: {expected}"), "{shown}");
        }
    }

    #[test]
    fn object_path_validation() {
        assert_eq!(validate_object_path("/"), Ok(()));
        assert_eq!(validate_object_path("/a_1/B"), Ok(()));
        for (path, why) in [
            ("", "does not start with '/'"),
            ("//", "contains substring '//'"),
            ("/a/", "ends with '/' and is not just '/'"),
            ("/a-b", "contains invalid character '-'"),
        ] {
            assert_eq!(
                validate_object_path(path),
                Err(format!("Invalid object path '{path}': {why}"))
            );
        }
    }
}
