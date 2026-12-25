//! The generic `dbus_call` tool: overload selection by introspection, the call itself, and
//! the reply as JSON.
//!
//! Error names and texts are the ones libdbus reports, because callers read them.

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use zbus::{DBusError, DynamicType, Message, Signature, Variant};

use crate::bus::{Bus, BusError};
use crate::dbus_args::{Body, Parsed, parse_arg, validate_object_path};
use crate::error::{Error, Result};
use crate::models::{DbusArg, DbusReply, DbusValue};
use crate::pyfmt::{prose_field, repr_float, repr_str};

const SERVICE_GRACE: Duration = Duration::from_secs(2);
const SERVICE_POLL: Duration = Duration::from_millis(50);
/// Upper bound of the introspection and of the method call, each.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// libdbus's default reply timeout, for the bus daemon and the start of a service.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(25);

const BUS_NAME: &str = "org.freedesktop.DBus";
const LOCAL_PATH: &str = "/org/freedesktop/DBus/Local";

/// Call any D-Bus method on the bus at `dbus_address`.
///
/// When the object is introspectable, the arguments must match one of the method's declared
/// input signatures; types may differ only where the signature expects a variant. Qt
/// overloads and slots with default arguments declare several signatures; the first one that
/// fits is used. Argument errors send nothing. When the object does not introspect, the call
/// is sent with each argument's own signature and the remote side validates it.
pub fn call(
    dbus_address: &str,
    service: &str,
    path: &str,
    interface: &str,
    method: &str,
    args: &[DbusArg],
) -> Result<DbusReply> {
    if dbus_address.is_empty() {
        return Err(Error::runtime("D-Bus call failed: session has no D-Bus address"));
    }
    let args: Vec<Parsed> = args
        .iter()
        .map(parse_arg)
        .collect::<Result<_>>()
        .map_err(|error| Error::Invalid(format!("D-Bus call failed: {error}")))?;
    let refused =
        |why: String| Error::Invalid(format!("D-Bus call failed: {interface}.{method}: {why}"));
    validate_name(NameKind::Bus, service).map_err(refused)?;
    validate_object_path(path).map_err(refused)?;

    let bus = connect(dbus_address)?;
    activate(&bus, service)?;
    if path == LOCAL_PATH {
        let why = format!("Methods may not be called on the reserved path {LOCAL_PATH}");
        return Err(Failure::new("DBusException", why).into());
    }

    let candidates = introspect(&bus, service, path)
        .and_then(|xml| introspected_in_signatures(&xml, interface, method));
    let args = match candidates {
        Some(candidates) => fit_arguments(args, &candidates).map_err(|sent| {
            let shown: Vec<String> = candidates.iter().map(|c| repr_str(c)).collect();
            Error::Invalid(format!(
                "D-Bus call failed: {interface}.{method} takes {}, got signature '{sent}'",
                shown.join("/")
            ))
        })?,
        None => args,
    };
    validate_name(NameKind::Member, method).map_err(refused)?;
    validate_name(NameKind::Interface, interface).map_err(refused)?;

    let send = Call { bus: &bus, service, path, interface, method, timeout: CALL_TIMEOUT };
    let reply = if args.is_empty() { send.exchange(&())? } else { send.exchange(&Body(args))? };
    decode_reply(&reply)
}

/// Check that `service` can be reached on the bus at `dbus_address`, starting it if the bus
/// can. The error is `<name>: <message>`.
///
/// A compositor opens its Wayland socket before it takes its bus name, so a service that is
/// unknown gets a moment to appear.
pub fn require_service(dbus_address: &str, service: &str) -> Result<(), String> {
    let deadline = Instant::now() + SERVICE_GRACE;
    let outcome = connect(dbus_address).and_then(|bus| {
        loop {
            match activate(&bus, service) {
                Err(failure)
                    if failure.name == "org.freedesktop.DBus.Error.ServiceUnknown"
                        && Instant::now() < deadline =>
                {
                    thread::sleep(SERVICE_POLL);
                }
                settled => return settled,
            }
        }
    });
    outcome.map_err(|Failure { name, message }| format!("{name}: {message}"))
}

fn connect(dbus_address: &str) -> Result<Bus, Failure> {
    Bus::connect(dbus_address, CALL_TIMEOUT)
        .map_err(|error| Failure::new("org.freedesktop.DBus.Error.NoServer", error.to_string()))
}

// -- Exchanges ---------------------------------------------------------------

/// A D-Bus error by name, as `DBusException` carried it.
#[derive(Debug, PartialEq)]
struct Failure {
    name: String,
    message: String,
}

impl Failure {
    fn new(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self { name: name.into(), message: message.into() }
    }
}

impl From<zbus::Error> for Failure {
    fn from(error: zbus::Error) -> Self {
        match error {
            zbus::Error::MethodError(name, message, _) => {
                Self::new(name.to_string(), message.unwrap_or_default())
            }
            zbus::Error::FDO(error) => {
                Self::new(error.name().to_string(), error.description().unwrap_or_default())
            }
            zbus::Error::InputOutput(_) => Self::new(
                "org.freedesktop.DBus.Error.Disconnected",
                "Connection was disconnected before a reply was received",
            ),
            other => Self::new("org.freedesktop.DBus.Error.Failed", other.to_string()),
        }
    }
}

impl From<BusError> for Failure {
    fn from(error: BusError) -> Self {
        match error {
            BusError::Timeout(_) => Self::new(
                "org.freedesktop.DBus.Error.NoReply",
                "Did not receive a reply. Possible causes include: the remote application did \
                 not send a reply, the message bus security policy blocked the reply, the reply \
                 timeout expired, or the network connection was broken.",
            ),
            BusError::Remote { name, message } => Self::new(name, message),
            BusError::Local(message) => Self::new("org.freedesktop.DBus.Error.Failed", message),
        }
    }
}

impl From<Failure> for Error {
    fn from(Failure { name, message }: Failure) -> Self {
        // dbus-python showed "<name>: " as the detail of an error without a message.
        let detail =
            if message.is_empty() { format!("{name}: ").into() } else { prose_field(&message) };
        Self::Runtime(format!("D-Bus error: {name}: {detail}"))
    }
}

struct Call<'a> {
    bus: &'a Bus,
    service: &'a str,
    path: &'a str,
    interface: &'a str,
    method: &'a str,
    timeout: Duration,
}

impl Call<'_> {
    fn exchange<B: serde::Serialize + DynamicType>(&self, body: &B) -> Result<Message, Failure> {
        let Self { bus, service, path, interface, method, timeout } = *self;
        let reply = bus.block_on(timeout, async {
            let connection = bus.connection();
            Ok(connection.call_method(Some(service), path, Some(interface), method, body).await)
        });
        Ok(reply??)
    }
}

/// Start `service` when nobody owns its name, with the time a service start may take.
fn activate(bus: &Bus, service: &str) -> Result<(), Failure> {
    if service.starts_with(':') || service == BUS_NAME {
        return Ok(());
    }
    let daemon = |method| Call {
        bus,
        service: BUS_NAME,
        path: "/org/freedesktop/DBus",
        interface: BUS_NAME,
        method,
        timeout: ACTIVATION_TIMEOUT,
    };
    match daemon("GetNameOwner").exchange(&service) {
        Err(failure) if failure.name == "org.freedesktop.DBus.Error.NameHasNoOwner" => {
            daemon("StartServiceByName").exchange(&(service, 0u32)).map(drop)
        }
        owner => owner.map(drop),
    }
}

/// The object's introspection XML, or None when it has none: the call then reports the real
/// error, or the remote side checks the arguments.
fn introspect(bus: &Bus, service: &str, path: &str) -> Option<String> {
    let interface = "org.freedesktop.DBus.Introspectable";
    let call = Call { bus, service, path, interface, method: "Introspect", timeout: CALL_TIMEOUT };
    call.exchange(&()).ok()?.body().deserialize::<String>().ok()
}

// -- Overload selection ------------------------------------------------------

/// Every input signature the introspection XML declares for `interface.method`.
///
/// Qt exports overloaded slots and slots with default arguments as several `<method>`
/// entries under one name (KWin's `loadScript` has `s` and `ss`). None when the XML is
/// malformed or does not describe the method.
fn introspected_in_signatures(xml: &str, interface: &str, method: &str) -> Option<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    let mut signatures: Vec<String> = Vec::new();
    // Depth of the enclosing element: 1 inside <node>, 2 inside its <interface>, ...
    let mut depth = 0;
    let mut in_interface = false;
    let mut in_method = false;
    loop {
        let (element, opens) = match reader.read_event().ok()? {
            Event::Start(element) => (element, true),
            Event::Empty(element) => (element, false),
            Event::End(_) => {
                depth -= 1;
                continue;
            }
            Event::Eof if depth == 0 => break,
            Event::Eof => return None,
            _ => continue,
        };
        match (depth, element.name().as_ref()) {
            (1, tag) => {
                in_interface = tag == b"interface"
                    && attribute(&element, "name")?.as_deref() == Some(interface);
                in_method = false;
            }
            (2, tag) => {
                in_method = in_interface
                    && tag == b"method"
                    && attribute(&element, "name")?.as_deref() == Some(method);
                if in_method {
                    signatures.push(String::new());
                }
            }
            (3, b"arg") if in_method => {
                let direction = attribute(&element, "direction")?;
                if direction.is_none_or(|direction| direction == "in")
                    && let Some(signature) = signatures.last_mut()
                {
                    signature.push_str(&attribute(&element, "type")?.unwrap_or_default());
                }
            }
            _ => {}
        }
        if opens {
            depth += 1;
        }
    }
    (!signatures.is_empty()).then_some(signatures)
}

/// The outer None means malformed XML, the inner one an absent attribute.
fn attribute(element: &BytesStart<'_>, name: &str) -> Option<Option<String>> {
    match element.try_get_attribute(name).ok()? {
        Some(attribute) => {
            Some(Some(attribute.normalized_value(XmlVersion::Implicit1_0).ok()?.into_owned()))
        }
        None => Some(None),
    }
}

/// The complete types a signature lists, or None when it is invalid.
fn complete_types(signature: &str) -> Option<Vec<Signature>> {
    Some(match Signature::from_message_body_bytes(signature.as_bytes()).ok()? {
        Signature::Unit => Vec::new(),
        Signature::Structure(fields) => fields.iter().cloned().collect(),
        single => vec![single],
    })
}

/// Shape `args` for the first candidate signature they fit exactly, where a `v` position
/// accepts any value. The error is the signature the arguments have.
fn fit_arguments(args: Vec<Parsed>, candidates: &[String]) -> Result<Vec<Parsed>, String> {
    let fits = |types: &Vec<Signature>| {
        types.len() == args.len()
            && types.iter().zip(&args).all(|(expected, arg)| {
                *expected == Signature::Variant || expected == arg.value_signature()
            })
    };
    let Some(types) = candidates.iter().filter_map(|c| complete_types(c)).find(fits) else {
        return Err(args.iter().map(|arg| arg.value_signature().to_string()).collect());
    };
    let shaped = types.into_iter().zip(args).map(|(expected, arg)| {
        if expected == Signature::Variant && !matches!(arg, Variant::Variant(_)) {
            Variant::Variant(Box::new(arg))
        } else {
            arg
        }
    });
    Ok(shaped.collect())
}

// -- Names -------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum NameKind {
    Bus,
    Interface,
    Member,
}

/// Check a D-Bus name, with dbus-python's error texts.
fn validate_name(kind: NameKind, name: &str) -> Result<(), String> {
    let what = match kind {
        NameKind::Bus => "bus name",
        NameKind::Interface => "interface or error name",
        NameKind::Member => "member name",
    };
    if name.is_empty() {
        return Err(format!("Invalid {what}: may not be empty"));
    }
    let fail = |why: &str| Err(format!("Invalid {what} '{name}': {why}"));
    if name.len() > 255 {
        return fail("too long (> 255 characters)");
    }
    let unique = kind == NameKind::Bus && name.starts_with(':');
    let mut last = None;
    for c in name.chars().skip(usize::from(unique)) {
        match c {
            '.' if kind != NameKind::Member => match last {
                Some('.') => return fail("contains substring '..'"),
                None => return fail("must not start with '.'"),
                _ => {}
            },
            '0'..='9' if !unique => match last {
                Some('.') if kind == NameKind::Bus => {
                    return fail(
                        "a digit may not follow '.' except in a unique name starting with ':'",
                    );
                }
                Some('.') => return fail("a digit may not follow '.'"),
                None => return fail("must not start with a digit"),
                _ => {}
            },
            '0'..='9' | 'a'..='z' | 'A'..='Z' | '_' => {}
            '-' if kind == NameKind::Bus => {}
            _ => return fail(&format!("contains invalid character '{}'", c.escape_debug())),
        }
        last = Some(c);
    }
    if kind != NameKind::Member {
        if last == Some('.') {
            return fail("must not end with '.'");
        }
        if !name.contains('.') {
            return fail("must contain '.'");
        }
    }
    Ok(())
}

// -- Replies -----------------------------------------------------------------

fn decode_reply(message: &Message) -> Result<DbusReply> {
    let body = message.body();
    let signature = body.signature();
    if *signature == Signature::Unit {
        return Ok(DbusReply { reply: DbusValue::Void, signature: String::new() });
    }
    let (mut reply, _) =
        body.data().deserialize_with_seed(JsonSeed(signature)).map_err(Failure::from)?;
    // Several out arguments are the fields of one structure. A lone structure argument is
    // wrapped in one too, but is a single value.
    if let (Signature::Structure(fields), DbusValue::List(values)) = (signature, &mut reply)
        && fields.len() == 1
    {
        reply = values.pop().unwrap_or(DbusValue::Void);
    }
    Ok(DbusReply { reply, signature: signature.to_string_no_parens() })
}

/// Decodes a value of this signature: variants are transparent and
/// structures become arrays.
///
/// Not through `zbus::Variant`, whose dicts are sorted by key: a reply keeps the order in
/// which the service sent its entries.
#[derive(Clone, Copy)]
struct JsonSeed<'s>(&'s Signature);

impl DynamicType for JsonSeed<'_> {
    fn signature(&self) -> Signature {
        self.0.clone()
    }
}

impl<'de> DeserializeSeed<'de> for JsonSeed<'_> {
    type Value = DbusValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<DbusValue, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for JsonSeed<'_> {
    type Value = DbusValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a value of signature `{}`", self.0)
    }

    fn visit_bool<E: de::Error>(self, flag: bool) -> Result<DbusValue, E> {
        Ok(DbusValue::Bool(flag))
    }

    fn visit_i32<E: de::Error>(self, number: i32) -> Result<DbusValue, E> {
        // A file descriptor arrives as its number, which means nothing to the caller.
        if *self.0 == Signature::Fd {
            self.visit_str("<file descriptor>")
        } else {
            self.visit_i64(number.into())
        }
    }

    fn visit_i64<E: de::Error>(self, number: i64) -> Result<DbusValue, E> {
        Ok(DbusValue::Int(number))
    }

    fn visit_u64<E: de::Error>(self, number: u64) -> Result<DbusValue, E> {
        Ok(DbusValue::Uint(number))
    }

    fn visit_f64<E: de::Error>(self, number: f64) -> Result<DbusValue, E> {
        Ok(DbusValue::Double(number))
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<DbusValue, E> {
        Ok(DbusValue::Text(text.to_owned()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<DbusValue, A::Error> {
        let mut values = Vec::new();
        match self.0 {
            Signature::Variant => {
                let missing = || de::Error::custom("incomplete variant");
                let signature: Signature = items.next_element()?.ok_or_else(missing)?;
                return items.next_element_seed(JsonSeed(&signature))?.ok_or_else(missing);
            }
            Signature::Array(element) => {
                while let Some(value) = items.next_element_seed(JsonSeed(element))? {
                    values.push(value);
                }
            }
            Signature::Structure(fields) => {
                for field in fields.iter() {
                    values.extend(items.next_element_seed(JsonSeed(field))?);
                }
            }
            _ => return Err(de::Error::invalid_type(de::Unexpected::Seq, &self)),
        }
        Ok(DbusValue::List(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<DbusValue, A::Error> {
        let Signature::Dict { key, value } = self.0 else {
            return Err(de::Error::invalid_type(de::Unexpected::Map, &self));
        };
        let mut map = IndexMap::new();
        while let Some((key, value)) = entries.next_entry_seed(JsonSeed(key), JsonSeed(value))? {
            map.insert(json_key(key), value);
        }
        Ok(DbusValue::Dict(map))
    }
}

/// `str()` of the Python value a dict key decoded to.
fn json_key(key: DbusValue) -> String {
    match key {
        DbusValue::Text(text) => text,
        DbusValue::Bool(true) => "True".to_owned(),
        DbusValue::Bool(false) => "False".to_owned(),
        DbusValue::Int(number) => number.to_string(),
        DbusValue::Uint(number) => number.to_string(),
        DbusValue::Double(number) => repr_float(number),
        DbusValue::Void | DbusValue::List(_) | DbusValue::Dict(_) => {
            unreachable!("D-Bus dict keys have a basic type")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::{Value, json, to_string, to_value};
    use zbus::Structure;

    use super::*;

    const XML: &str = r#"<!DOCTYPE node PUBLIC "x" "y">
<node>
  <interface name="org.kde.kwin.Scripting">
    <method name="loadScript">
      <arg name="path" type="s" direction="in"/>
      <arg type="i" direction="out"/>
      <arg name="plugin" type="s"/>
    </method>
    <method name="loadScript"><arg type="s" direction="in"></arg></method>
    <method name="start"/>
    <signal name="loadScript"><arg type="u"/></signal>
  </interface>
  <interface name="other"><method name="loadScript"><arg type="x"/></method></interface>
  <node name="child"/>
</node>"#;

    fn parse(args: &[&str]) -> Vec<Parsed> {
        args.iter().map(|arg| parse_arg(&DbusArg::Text((*arg).to_owned())).unwrap()).collect()
    }

    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn introspection_lists_every_overload_of_one_interface() {
        let find = |interface, method| introspected_in_signatures(XML, interface, method);
        assert_eq!(find("org.kde.kwin.Scripting", "loadScript"), Some(owned(&["ss", "s"])));
        assert_eq!(find("org.kde.kwin.Scripting", "start"), Some(owned(&[""])));
        assert_eq!(find("org.kde.kwin.Scripting", "stop"), None);
        assert_eq!(find("missing", "loadScript"), None);
        assert_eq!(introspected_in_signatures("<node><interface", "a", "b"), None);
        assert_eq!(introspected_in_signatures("<node>", "a", "b"), None);
    }

    #[test]
    fn arguments_pick_the_first_overload_that_fits() {
        let args = parse(&["string:a"]);
        assert_eq!(fit_arguments(args, &owned(&["ss", "s"])), Ok(parse(&["string:a"])));

        // int32 does not silently become int64, and surplus arguments are not dropped.
        assert_eq!(fit_arguments(parse(&["int32:1"]), &owned(&["x"])), Err("i".to_owned()));
        assert_eq!(fit_arguments(parse(&["int32:1"]), &owned(&[""])), Err("i".to_owned()));
        assert_eq!(
            fit_arguments(parse(&["dict:string:variant:", "byte:1"]), &owned(&["a{sv}"])),
            Err("a{sv}y".to_owned())
        );
    }

    #[test]
    fn a_variant_position_accepts_any_value_once_wrapped() {
        for arg in ["int32:1", "variant:int32:1"] {
            let shaped = fit_arguments(parse(&[arg]), &owned(&["v"]));
            assert_eq!(shaped, Ok(parse(&["variant:int32:1"])), "{arg}");
        }
    }

    #[test]
    fn name_errors() {
        use NameKind::{Bus, Interface, Member};
        for (kind, name) in
            [(Bus, "org.kde.KWin"), (Bus, ":1.2"), (Bus, "a-b.c"), (Interface, "a.b1")]
        {
            assert_eq!(validate_name(kind, name), Ok(()), "{name}");
        }
        assert_eq!(validate_name(Member, "loadScript2"), Ok(()));
        for (kind, name, expected) in [
            (Bus, "", "Invalid bus name: may not be empty"),
            (Bus, "a", "Invalid bus name 'a': must contain '.'"),
            (Bus, ":1", "Invalid bus name ':1': must contain '.'"),
            (Bus, ".a", "Invalid bus name '.a': must not start with '.'"),
            (Bus, "a..b", "Invalid bus name 'a..b': contains substring '..'"),
            (Bus, "a.b.", "Invalid bus name 'a.b.': must not end with '.'"),
            (
                Bus,
                "a.1b",
                "Invalid bus name 'a.1b': a digit may not follow '.' except in a unique name \
                 starting with ':'",
            ),
            (Interface, "", "Invalid interface or error name: may not be empty"),
            (
                Interface,
                "a-c.b",
                "Invalid interface or error name 'a-c.b': contains invalid character '-'",
            ),
            (Member, "1a", "Invalid member name '1a': must not start with a digit"),
            (Member, "a.b", "Invalid member name 'a.b': contains invalid character '.'"),
        ] {
            assert_eq!(validate_name(kind, name), Err(expected.to_owned()));
        }
    }

    fn message<B: serde::Serialize + DynamicType>(body: &B) -> Message {
        Message::method_call("/", "Test").build(body).unwrap()
    }

    #[test]
    fn replies_become_json_with_their_signature() {
        let void = decode_reply(&message(&())).unwrap();
        assert_eq!((to_value(void.reply).unwrap(), void.signature.as_str()), (Value::Null, ""));

        let one = decode_reply(&message(&vec![1u8, 2])).unwrap();
        assert_eq!((to_value(one.reply).unwrap(), one.signature.as_str()), (json!([1, 2]), "ay"));

        let several = decode_reply(&message(&("a", 1.5f64))).unwrap();
        assert_eq!(
            (to_value(several.reply).unwrap(), several.signature.as_str()),
            (json!(["a", 1.5]), "sd")
        );

        // One structure is one value, not several out arguments.
        let structure = decode_reply(&message(&(("a", true),))).unwrap();
        assert_eq!(
            (to_value(structure.reply).unwrap(), structure.signature.as_str()),
            (json!(["a", true]), "(sb)")
        );

        let map = HashMap::from([(true, Variant::from(3u32))]);
        let dict = decode_reply(&message(&map)).unwrap();
        assert_eq!(
            (to_value(dict.reply).unwrap(), dict.signature.as_str()),
            (json!({"True": 3}), "a{bv}")
        );
    }

    #[test]
    fn signature_arguments_may_list_several_types() {
        for types in ["", "s", "ss", "(ss)", "a{sv}(ii)s", &"s".repeat(255)] {
            for (arg, signature) in [
                (format!("signature:{types}"), "g"),
                (format!("variant:signature:{types}"), "v"),
                (format!("array:signature:{types},{types}"), "ag"),
                (format!("dict:signature:signature:{types},{types}"), "a{gg}"),
            ] {
                let reply = decode_reply(&message(&Body(parse(&[&arg])))).unwrap();
                assert_eq!(reply.signature, signature);
                let expected = match signature {
                    "ag" => json!([types, types]),
                    "a{gg}" => json!({ types: types }),
                    _ => json!(types),
                };
                assert_eq!(to_value(reply.reply).unwrap(), expected, "{arg}");
            }
        }
    }

    #[test]
    fn a_body_is_the_structure_of_its_arguments() {
        let args = [
            "string:hi",
            "byte:7",
            "boolean:true",
            "int16:-2",
            "uint16:2",
            "int32:-3",
            "uint32:3",
            "int64:-4",
            "uint64:4",
            "double:1.5",
            "objpath:/a/b",
            "signature:s",
            "array:byte:1,2,3",
            "array:int64:",
            "array:array:string:a,b:c",
            "dict:string:variant:a,int32:1,b,double:2",
            "variant:array:variant:string:x",
            "variant:variant:byte:1",
        ];
        let mut structure = Structure::builder();
        for arg in parse(&args) {
            structure.push_value(arg);
        }
        let (body, expected) = (message(&Body(parse(&args))), message(&structure.build().unwrap()));
        assert_eq!(body.body().signature(), expected.body().signature());
        assert_eq!(body.body().data().bytes(), expected.body().data().bytes());
    }

    #[test]
    fn non_finite_doubles_show_in_the_text_and_are_null_in_json() {
        let (inf, nan) = (f64::INFINITY, f64::NAN);
        let check = |message: Message, json: Value, text: &str| {
            let reply = decode_reply(&message).unwrap();
            assert_eq!(reply.render(), format!("(reply signature '{}')\n{text}", reply.signature));
            assert_eq!(to_value(reply.reply).unwrap(), json, "{text}");
        };
        check(message(&inf), Value::Null, "inf");
        check(message(&-inf), Value::Null, "-inf");
        check(message(&nan), Value::Null, "nan");
        check(message(&Variant::from(nan)), Value::Null, "nan");
        check(
            message(&vec![1.0, inf, -inf, nan]),
            json!([1.0, null, null, null]),
            "[1.0, Infinity, -Infinity, NaN]",
        );
        check(message(&(1, inf)), json!([1, null]), "[1, Infinity]");
        let map = HashMap::from([("a", Variant::from(nan))]);
        check(message(&map), json!({"a": null}), r#"{"a": NaN}"#);
    }

    /// A dict sent in this order; zbus's own `Dict` sorts its entries.
    struct Ordered<T>(Vec<(&'static str, T)>);

    impl<T: zbus::Type> zbus::Type for Ordered<T> {
        const SIGNATURE: &'static Signature =
            &Signature::static_dict(&Signature::Str, T::SIGNATURE);
    }

    impl<T: serde::Serialize> serde::Serialize for Ordered<T> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_map(self.0.iter().map(|(key, value)| (key, value)))
        }
    }

    #[test]
    fn dict_replies_keep_the_order_they_were_sent_in() {
        let body = Ordered(vec![("name", Variant::from("x")), ("n", Variant::from(3i32))]);
        let flat = decode_reply(&message(&body)).unwrap();
        assert_eq!(to_string(&flat.reply).unwrap(), r#"{"name":"x","n":3}"#);
        assert_eq!(flat.signature, "a{sv}");

        let body = Ordered(vec![
            ("z", Ordered(vec![("b", 1i32), ("a", 2)])),
            ("y", Ordered(vec![])),
            ("x", Ordered(vec![("d", 3), ("c", 4)])),
        ]);
        let nested = decode_reply(&message(&body)).unwrap();
        // Compared as text: equality of JSON objects ignores the order.
        assert_eq!(
            to_string(&nested.reply).unwrap(),
            r#"{"z":{"b":1,"a":2},"y":{},"x":{"d":3,"c":4}}"#
        );
        assert_eq!(nested.signature, "a{sa{si}}");
    }

    #[test]
    fn error_replies_keep_the_name_and_message() {
        let unknown = zbus::Error::FDO(Box::new(zbus::fdo::Error::ServiceUnknown(
            "The name a.b was not provided by any .service files".to_owned(),
        )));
        assert_eq!(
            Error::from(Failure::from(unknown)).to_string(),
            "D-Bus error: org.freedesktop.DBus.Error.ServiceUnknown: \
             The name a.b was not provided by any .service files"
        );
        assert_eq!(Error::from(Failure::new("a.b", "")).to_string(), "D-Bus error: a.b: a.b: ");
        let timeout = Failure::from(BusError::Timeout(CALL_TIMEOUT));
        assert_eq!(timeout.name, "org.freedesktop.DBus.Error.NoReply");
    }
}
