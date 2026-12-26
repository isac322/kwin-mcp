//! One-shot commands: every tool as `agent-kwin <group> <verb>`, generated from tools.json.

use std::env;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::thread;

use clap::builder::PossibleValuesParser;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::daemon::{self, Consent, Kind, Reply, Request, Status};
use crate::migrate;
use crate::repl;
use crate::schema::{self, ToolDef};

const POSITIONALS: &str = "@positionals";
const SESSION_VARIABLE: &str = "AGENT_KWIN_SESSION";

/// Run the command line `args` (without the program name); returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let argv = std::iter::once("agent-kwin").chain(args.iter().map(String::as_str));
    let matches = match command().try_get_matches_from(argv) {
        Ok(matches) => matches,
        Err(error) => {
            let _ = error.print();
            return error.exit_code();
        }
    };
    match matches.subcommand().expect("clap requires a subcommand") {
        // `agent-kwin mcp ...` never gets here: main hands it to the server.
        ("mcp", _) => usage_error("options must follow 'mcp'", "mcp"),
        ("repl", matches) => {
            for option in ["session", "json"] {
                if matches.value_source(option) == Some(ValueSource::CommandLine) {
                    return usage_error(&format!("unexpected argument '--{option}' found"), "repl");
                }
            }
            repl::run(matches.get_flag("default-live-session"))
        }
        ("migrate", matches) => {
            if matches.value_source("session") == Some(ValueSource::CommandLine) {
                return usage_error("unexpected argument '--session' found", "migrate");
            }
            run_migrate(matches)
        }
        (group, matches) => {
            let (verb, matches) = matches.subcommand().expect("clap requires a verb");
            match (group, verb) {
                ("session", "list") => list_sessions(matches.get_flag("json")),
                ("session", "stop") if matches.get_flag("all") => stop_all(matches),
                _ => {
                    let name = format!("{group}_{verb}");
                    run_tool(schema::tool(&name).expect("the other commands are tools"), matches)
                }
            }
        }
    }
}

fn run_migrate(matches: &ArgMatches) -> i32 {
    if matches.get_flag("guide") {
        return print(migrate::GUIDE.trim_end());
    }
    let paths: Vec<PathBuf> = matches.get_many("path").unwrap_or_default().cloned().collect();
    let report = if paths.is_empty() { migrate::search_known() } else { migrate::search(&paths) };
    let report = match report {
        Ok(report) => report,
        Err(error) => return failure(&error),
    };
    for warning in &report.warnings {
        eprintln!("Warning: {warning}");
    }
    print(&if matches.get_flag("json") { report.structured().to_string() } else { report.text() })
}

fn run_tool(tool: &ToolDef, matches: &ArgMatches) -> i32 {
    let command = tool.name.replacen('_', " ", 1);
    let session = &session_name(matches.get_one("session"), env::var_os(SESSION_VARIABLE));
    if let Err(error) = daemon::check_session_name(session) {
        return usage_error(&error, &command);
    }
    let idle_timeout_s = matches.try_get_one::<u64>("idle-timeout").ok().flatten().copied();
    let arguments = match arguments(tool, matches) {
        Ok(arguments) => arguments,
        Err(error) => return usage_error(&error, &command),
    };
    // Checked here as well as in the daemon, so that a bad call starts no daemon.
    if let Err(error) = schema::parse_call(&tool.name, &arguments) {
        return usage_error(&daemon::message(&tool.name, &error), &command);
    }

    let can_ask = io::stdin().is_terminal() && io::stderr().is_terminal();
    let consent = if tool.name == "window_close" && matches.get_flag("yes") {
        Consent::Accepted
    } else if can_ask {
        Consent::Ask
    } else {
        Consent::Unsupported
    };
    let mut request = Request { tool: tool.name.clone(), arguments, consent, idle_timeout_s };
    let mut reply = daemon::request(session, &request);
    if let Ok(Reply::Confirm { question, window_id, .. }) = &reply {
        request.consent = ask(question);
        request.arguments.insert("window".into(), json!({ "id": window_id }));
        reply = daemon::request(session, &request);
    }

    let error = match reply {
        Ok(Reply::Done { text, structured, .. }) => {
            let output = if matches.get_flag("json") { structured.to_string() } else { text };
            return print(&output);
        }
        Ok(Reply::Failed { error, .. }) => error,
        Ok(Reply::Confirm { question, .. }) => question,
        Err(error) => error.to_string(),
    };
    eprintln!("Error: {error}");
    1
}

fn print(output: &str) -> i32 {
    match writeln!(io::stdout(), "{output}") {
        // `agent-kwin ... | head` is no failure.
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            eprintln!("Error: cannot write the result: {error}");
            1
        }
        _ => 0,
    }
}

fn usage_error(error: &str, command: &str) -> i32 {
    eprintln!("error: {error}\n\nFor more information, try 'agent-kwin {command} --help'.");
    2
}

fn ask(question: &str) -> Consent {
    eprint!("{question}\nClose it? [y/N] ");
    let mut answer = String::new();
    match io::stdin().lock().read_line(&mut answer) {
        Ok(0) | Err(_) => Consent::Cancelled,
        Ok(_) if matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") => Consent::Accepted,
        Ok(_) => Consent::Declined,
    }
}

// -- Sessions ------------------------------------------------------------------------------

/// The flag, else the variable, else the default. An empty variable counts as unset.
fn session_name(flag: Option<&String>, variable: Option<std::ffi::OsString>) -> String {
    let variable = variable.filter(|name| !name.is_empty());
    flag.cloned()
        .or_else(|| variable.map(|name| name.to_string_lossy().into_owned()))
        .unwrap_or_else(|| daemon::DEFAULT_SESSION.into())
}

fn list_sessions(as_json: bool) -> i32 {
    let sessions = match daemon::sessions() {
        Ok(sessions) => sessions,
        Err(error) => return failure(&error.to_string()),
    };
    if as_json {
        let sessions: Vec<Value> = sessions
            .iter()
            .map(|(name, status)| {
                let mut entry = json!({ "name": name, "responding": status.is_some() });
                if let Some(status) = status {
                    let status = serde_json::to_value(status).expect("a status is plain data");
                    let fields = status.as_object().expect("a status is a struct").clone();
                    entry.as_object_mut().expect("just made").extend(fields);
                }
                entry
            })
            .collect();
        return print(&json!({ "sessions": sessions }).to_string());
    }
    print(&session_table(&sessions))
}

fn session_table(sessions: &[(String, Option<Status>)]) -> String {
    if sessions.is_empty() {
        return "No sessions running.".into();
    }
    let mut rows = vec![["NAME", "KIND", "RUNNING", "LAST USED", "IDLE TIMEOUT"].map(String::from)];
    rows.extend(sessions.iter().map(|(name, status)| {
        let Some(status) = status else {
            return [name.as_str(), "not responding", "-", "-", "-"].map(String::from);
        };
        let kind = match status.kind {
            Kind::Starting => "starting",
            Kind::Virtual => "virtual",
            Kind::Live => "live",
        };
        let used = match status.idle_s {
            0 => "now".into(),
            idle => format!("{} ago", render_duration(idle)),
        };
        let limit = status.idle_timeout_s.map_or_else(|| "-".into(), render_duration);
        [name.clone(), kind.into(), render_duration(status.running_s), used, limit]
    }));
    let widths: [usize; 5] =
        std::array::from_fn(|i| rows.iter().map(|row| row[i].len()).max().unwrap_or(0));
    let lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let cells = row.iter().zip(widths).map(|(cell, width)| format!("{cell:<width$}"));
            cells.collect::<Vec<_>>().join("  ").trim_end().to_owned()
        })
        .collect();
    lines.join("\n")
}

/// Stop every session at once, so that one that hangs delays no other.
fn stop_all(matches: &ArgMatches) -> i32 {
    if matches.get_one::<String>("session").is_some() {
        return usage_error("'--all' cannot be used with '--session'", "session stop");
    }
    let sessions = match daemon::sessions() {
        Ok(sessions) => sessions,
        Err(error) => return failure(&error.to_string()),
    };
    let request = Request {
        tool: "session_stop".into(),
        arguments: Map::new(),
        consent: Consent::Unsupported,
        idle_timeout_s: None,
    };
    let results: Vec<(&str, Result<String, String>)> = thread::scope(|scope| {
        let stops: Vec<_> = sessions
            .iter()
            .map(|(name, status)| {
                let request = &request;
                let stop = scope.spawn(move || match status {
                    None => Err("The session daemon does not respond.".into()),
                    Some(_) => match daemon::request(name, request) {
                        Ok(Reply::Done { text, .. }) => Ok(text),
                        Ok(Reply::Failed { error, .. }) => Err(error),
                        Ok(Reply::Confirm { question, .. }) => Err(question),
                        Err(error) => Err(error.to_string()),
                    },
                });
                (name.as_str(), stop)
            })
            .collect();
        stops
            .into_iter()
            .map(|(name, stop)| (name, stop.join().expect("a stop does not panic")))
            .collect()
    });

    let failed = results.iter().any(|(_, result)| result.is_err());
    let code = if matches.get_flag("json") {
        let results: Vec<Value> = results
            .iter()
            .map(|(name, result)| match result {
                Ok(text) => json!({ "name": name, "ok": true, "text": text }),
                Err(error) => json!({ "name": name, "ok": false, "error": error }),
            })
            .collect();
        print(&json!({ "sessions": results }).to_string())
    } else if results.is_empty() {
        print("No sessions running.")
    } else {
        let mut code = 0;
        for (name, result) in &results {
            match result {
                Ok(text) => code = code.max(print(&format!("{name}: {text}"))),
                Err(error) => eprintln!("Error: {name}: {error}"),
            }
        }
        code
    };
    code.max(i32::from(failed))
}

fn failure(error: &str) -> i32 {
    eprintln!("Error: {error}");
    1
}

/// Seconds from a whole number with a unit: `90s`, `30m`, `2h`.
fn parse_duration(text: &str) -> Result<u64, String> {
    let units = [('s', 1), ('m', 60), ('h', 3600)];
    units
        .iter()
        .find_map(|(unit, seconds)| {
            let digits = text.strip_suffix(*unit)?;
            let plain = digits.bytes().all(|byte| byte.is_ascii_digit());
            digits.parse::<u64>().ok().filter(|_| plain)?.checked_mul(*seconds)
        })
        .filter(|seconds| *seconds > 0)
        .ok_or_else(|| "expected a duration such as 90s, 30m or 2h".into())
}

fn render_duration(seconds: u64) -> String {
    let (hours, minutes, rest) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match (hours, minutes, rest) {
        (0, 0, rest) => format!("{rest}s"),
        (0, minutes, 0) => format!("{minutes}m"),
        (0, minutes, rest) => format!("{minutes}m {rest}s"),
        (hours, 0, _) => format!("{hours}h"),
        (hours, minutes, _) => format!("{hours}h {minutes}m"),
    }
}

// -- The command tree ----------------------------------------------------------------------

fn command() -> Command {
    let mut groups: Vec<(&str, Vec<(&str, &ToolDef)>)> = Vec::new();
    for tool in schema::tools() {
        let (group, verb) = tool.name.split_once('_').expect("tool names are group_verb");
        match groups.iter_mut().find(|(name, _)| *name == group) {
            Some((_, verbs)) => verbs.push((verb, tool)),
            None => groups.push((group, vec![(verb, tool)])),
        }
    }

    let session =
        Arg::new("session").long("session").value_name("NAME").global(true).help(format!(
            "The session to use; each name is a separate session [env: {SESSION_VARIABLE}] \
             [default: {}]",
            daemon::DEFAULT_SESSION
        ));
    let json = Arg::new("json")
        .long("json")
        .action(ArgAction::SetTrue)
        .global(true)
        .help("Print the structured result as JSON");
    // The REPL has neither. Its own hidden copies replace the global ones, which its help would
    // list; `run` refuses them, also when they come before `repl`.
    let not_in_repl = [&session, &json].map(|arg| arg.clone().global(false).hide(true));
    let no_session = session.clone().global(false).hide(true);
    let live = Arg::new("default-live-session")
        .long("default-live-session")
        .action(ArgAction::SetTrue)
        .help(
            "Show the live-session prompt; session_connect (the live desktop) is the \
             intended session command instead of session_start (an isolated virtual session)",
        );
    Command::new("agent-kwin")
        .version(env!("CARGO_PKG_VERSION"))
        .about(
            "GUI automation for KDE Plasma 6 Wayland, in a virtual session or on the live desktop",
        )
        .after_help(
            "'session start' or 'session connect' begins a session that lasts until \
             'session stop'; the other commands act on it.",
        )
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(session)
        .arg(json)
        .subcommands(groups.into_iter().map(|(group, verbs)| {
            let mut names: Vec<&str> = verbs.iter().map(|(verb, _)| *verb).collect();
            let list = (group == "session").then(|| {
                names.push("list");
                Command::new("list")
                    .about("List the sessions that 'session start' and 'session connect' began")
            });
            Command::new(group)
                .about(format!("Commands: {}", names.join(", ")))
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommands(verbs.into_iter().map(|(verb, tool)| tool_command(verb, tool)))
                .subcommands(list)
        }))
        .subcommand(
            Command::new("mcp")
                .about("Run the MCP server on stdio ('agent-kwin mcp --help' lists its flags)"),
        )
        .subcommand(
            Command::new("repl")
                .about("Run the tools as commands from a prompt or a pipe, in one process")
                .arg(live)
                .args(not_in_repl),
        )
        .subcommand(
            Command::new("migrate")
                .about("Find tool names of kwin-mcp 0.12 in skills, instruction files and settings")
                .long_about(
                    "Find tool names and arguments of kwin-mcp 0.12 in your skills, instruction \
                     files and settings, and print what replaces them. It changes no file.\n\n\
                     Without PATH it searches the files of Claude Code, Codex, Antigravity and \
                     OpenCode in the current directory and in your home directory that mention \
                     kwin.",
                )
                .arg(
                    Arg::new("path")
                        .value_name("PATH")
                        .num_args(0..)
                        .value_parser(value_parser!(PathBuf))
                        .help("Files or directories to search instead"),
                )
                .arg(
                    Arg::new("guide")
                        .long("guide")
                        .action(ArgAction::SetTrue)
                        .conflicts_with("path")
                        .help("Print the migration guide with every tool and argument"),
                )
                .arg(no_session),
        )
}

fn tool_command(verb: &'static str, tool: &'static ToolDef) -> Command {
    let mut usage = format!("agent-kwin {} [OPTIONS]", tool.name.replacen('_', " ", 1));
    let mut command = Command::new(verb).about(summary(tool)).long_about(tool.description.as_str());
    for (name, property) in properties(tool) {
        let required = is_required(tool, name);
        if required {
            usage.push_str(&format!(" <{}>", name.to_uppercase()));
        }
        command = command.arg(flag(&tool.input_schema, name, property, required));
    }
    // One list for all of them: which value belongs to which property depends on the flags
    // that were given. The usage line names them.
    command = command.override_usage(usage).arg(
        Arg::new(POSITIONALS)
            .num_args(0..)
            .action(ArgAction::Append)
            .allow_negative_numbers(true)
            .hide(true),
    );
    match tool.name.as_str() {
        "window_close" => command.arg(
            Arg::new("yes")
                .long("yes")
                .action(ArgAction::SetTrue)
                .help("Close a window of the live desktop without asking"),
        ),
        "session_stop" => command.arg(
            Arg::new("all")
                .long("all")
                .action(ArgAction::SetTrue)
                .help("End every session of 'session list'"),
        ),
        "session_start" | "session_connect" => command.arg(
            Arg::new("idle-timeout")
                .long("idle-timeout")
                .allow_hyphen_values(true)
                .value_name("DURATION")
                .value_parser(parse_duration)
                .help("End the session after this time without a command, e.g. 90s, 30m or 2h"),
        ),
        _ => command,
    }
}

fn flag(root: &Value, name: &'static str, property: &'static Value, required: bool) -> Arg {
    let shape = shape(root, property);
    let mut help: Vec<String> = Vec::new();
    help.extend(property["description"].as_str().map(str::to_owned));
    if let Shape::Object(keys) | Shape::Element(keys) = &shape {
        help.push(format!("Keys: {}.", key_list(keys)));
    }
    if required {
        help.push("[required]".into());
    }
    match &property["default"] {
        Value::Null => {}
        Value::String(text) if text.is_empty() => {}
        Value::String(text) => help.push(format!("[default: {text}]")),
        default => help.push(format!("[default: {default}]")),
    }

    let arg = Arg::new(name)
        .long(kebab(name))
        .value_name(value_name(root, &shape))
        .allow_hyphen_values(true)
        .help(help.join(" "));
    match shape {
        // `=` only: a positional value after a bare `--flag` must not become its value.
        Shape::Bool => arg.num_args(0..=1).require_equals(true).default_missing_value("true"),
        Shape::Map | Shape::List(_) => arg.action(ArgAction::Append),
        _ => match property["enum"].as_array() {
            Some(choices) => arg.value_parser(PossibleValuesParser::new(
                choices.iter().filter_map(Value::as_str).collect::<Vec<&'static str>>(),
            )),
            None => arg,
        },
    }
}

fn value_name(root: &Value, shape: &Shape) -> String {
    match shape {
        Shape::Bool => "BOOL".into(),
        Shape::Int => "INT".into(),
        Shape::Text => "TEXT".into(),
        Shape::DbusArg => "TYPE:VALUE".into(),
        Shape::Point => "X,Y".into(),
        Shape::Target => "X,Y|REF[+DX,DY]".into(),
        Shape::Rect(_) => "X,Y,W,H".into(),
        Shape::Element(_) => "REF|KEY=VALUE,...".into(),
        Shape::Object(_) => "KEY=VALUE,...".into(),
        Shape::Map => "KEY=VALUE".into(),
        Shape::List(items) => value_name(root, &self::shape(root, items)),
    }
}

/// The first sentence of a tool's description.
pub fn summary(tool: &ToolDef) -> &str {
    static END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\. [A-Z]|\n").expect("valid"));
    let text = &tool.description;
    // The period belongs to the sentence, a line break does not.
    let end = END
        .find(text)
        .map_or(text.len(), |end| if end.as_str() == "\n" { end.start() } else { end.start() + 1 });
    &text[..end]
}

/// The arguments of `tool`: name to JSON schema, in order.
pub fn properties(tool: &ToolDef) -> &Map<String, Value> {
    tool.input_schema["properties"].as_object().expect("every input schema has properties")
}

pub fn is_required(tool: &ToolDef, name: &str) -> bool {
    tool.input_schema["required"].as_array().is_some_and(|all| all.iter().any(|key| key == name))
}

fn kebab(name: &str) -> String {
    name.replace('_', "-")
}

// -- Values --------------------------------------------------------------------------------

/// What a JSON schema describes, as far as writing it on a command line is concerned.
pub enum Shape<'a> {
    Bool,
    Int,
    Text,
    /// A dbus-send string (or, as JSON, a typed argument).
    DbusArg,
    Point,
    /// A point or an element ref with an offset.
    Target,
    /// A rectangle; the keys may be optional.
    Rect(&'a Map<String, Value>),
    /// An element ref or a strict locator with these keys.
    Element(&'a Map<String, Value>),
    Object(&'a Map<String, Value>),
    Map,
    List(&'a Value),
}

impl Shape<'_> {
    /// Whether the value is an object or an array, which can always be given as JSON.
    pub fn is_json(&self) -> bool {
        !matches!(self, Self::Bool | Self::Int | Self::Text)
    }
}

fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let pointer = schema["$ref"].as_str().and_then(|target| target.strip_prefix('#'));
    pointer.and_then(|pointer| root.pointer(pointer)).unwrap_or(schema)
}

/// Classify `schema`, a part of the input schema `root`.
pub fn shape<'a>(root: &'a Value, schema: &'a Value) -> Shape<'a> {
    let schema = resolve(root, schema);
    if let Some(arms) = schema["anyOf"].as_array() {
        let mut arms = arms.iter().map(|arm| resolve(root, arm));
        return arms
            .find_map(|arm| {
                if arm["type"] == "string" {
                    return Some(Shape::DbusArg);
                }
                let locator = resolve(root, &arm["properties"]["strict"]);
                locator["properties"].as_object().map(Shape::Element)
            })
            .unwrap_or(Shape::Target);
    }
    match schema["type"].as_str() {
        Some("boolean") => Shape::Bool,
        Some("integer") => Shape::Int,
        Some("array") => Shape::List(&schema["items"]),
        Some("object") => match schema["properties"].as_object() {
            Some(keys) if keys.contains_key("width") => Shape::Rect(keys),
            Some(keys) if keys.contains_key("x") => Shape::Point,
            Some(keys) => Shape::Object(keys),
            None => Shape::Map,
        },
        _ => Shape::Text,
    }
}

/// The JSON arguments of a call, from flags and positional values.
fn arguments(tool: &ToolDef, matches: &ArgMatches) -> Result<Map<String, Value>, String> {
    let mut positionals = matches.get_many::<String>(POSITIONALS).into_iter().flatten();
    let mut arguments = Map::new();
    let mut missing = Vec::new();
    for (name, property) in properties(tool) {
        let required = is_required(tool, name);
        let mut texts: Vec<&String> =
            matches.get_many::<String>(name).into_iter().flatten().collect();
        if texts.is_empty() && required {
            texts.extend(positionals.next());
        }
        if texts.is_empty() {
            if required {
                missing.push(format!("<{}>", name.to_uppercase()));
            }
            continue;
        }
        let value = join(&tool.input_schema, property, &texts)
            .map_err(|error| format!("invalid value for '--{}': {error}", kebab(name)))?;
        arguments.insert(name.clone(), value);
    }
    if let Some(extra) = positionals.next() {
        return Err(format!("unexpected argument '{extra}'"));
    }
    if !missing.is_empty() {
        return Err(format!("missing required arguments: {}", missing.join(" ")));
    }
    Ok(arguments)
}

/// Convert every occurrence of one flag and join them: lists and maps can be repeated.
fn join(root: &Value, property: &Value, texts: &[&String]) -> Result<Value, String> {
    let shape = shape(root, property);
    match shape {
        Shape::List(_) => {
            let mut all = Vec::new();
            for text in texts {
                match convert(root, &shape, text)? {
                    Value::Array(items) => all.extend(items),
                    item => all.push(item),
                }
            }
            Ok(Value::Array(all))
        }
        Shape::Map => {
            let mut all = Map::new();
            for text in texts {
                match convert(root, &shape, text)? {
                    Value::Object(entries) => all.extend(entries),
                    _ => return Err("expected a JSON object".into()),
                }
            }
            Ok(Value::Object(all))
        }
        // clap accepts these only once.
        _ => convert(root, &shape, texts[0]),
    }
}

/// Convert JSON or the shorthand of `shape`. Ranges, choices and required keys are left to
/// [`schema::parse_call`], which knows them.
fn convert(root: &Value, shape: &Shape, text: &str) -> Result<Value, String> {
    if shape.is_json() && text.trim_start().starts_with(['{', '[']) {
        return serde_json::from_str(text).map_err(|error| format!("invalid JSON: {error}"));
    }
    match shape {
        Shape::Bool => parse_bool(text).map(Value::Bool),
        Shape::Int => parse_int(text).map(Value::from),
        Shape::Text | Shape::DbusArg => Ok(Value::from(text)),
        Shape::Point => {
            let [x, y] = parse_ints(text).ok_or_else(|| format!("expected X,Y, got '{text}'"))?;
            Ok(json!({ "x": x, "y": y }))
        }
        Shape::Target => parse_ref(text)
            .or_else(|| parse_ints(text).map(|[x, y]| json!({ "x": x, "y": y })))
            .ok_or_else(|| {
                format!("expected X,Y or a ref such as e1.5 or e1.5+10,-4, got '{text}'")
            }),
        Shape::Rect(keys) => match parse_ints(text) {
            Some([x, y, width, height]) => {
                Ok(json!({ "x": x, "y": y, "width": width, "height": height }))
            }
            None if text.contains('=') => parse_object(root, keys, text),
            None => Err(format!("expected X,Y,W,H, got '{text}'")),
        },
        Shape::Element(keys) => match parse_ref(text) {
            Some(value) if value.get("dx").is_none() => Ok(value),
            Some(_) => Err(format!("an element has no offset, got '{text}'")),
            None => Ok(json!({ "strict": parse_object(root, keys, text)? })),
        },
        Shape::Object(keys) => parse_object(root, keys, text),
        Shape::Map => match text.split_once('=') {
            Some((key, value)) if !key.is_empty() => Ok(json!({ key: value })),
            _ => Err(format!("expected KEY=VALUE, got '{text}'")),
        },
        Shape::List(items) => {
            let shape = self::shape(root, items);
            let parts = match shape {
                Shape::DbusArg => split_dbus_args(text),
                Shape::Bool | Shape::Int | Shape::Text => text.split(',').collect(),
                // A comma is part of the shorthand of one item.
                _ => vec![text],
            };
            parts.into_iter().map(|part| convert(root, &shape, part)).collect()
        }
    }
}

/// `true`, `1`, `yes` and their opposites, in any case.
pub fn parse_bool(text: &str) -> Result<bool, String> {
    match text.to_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!(
            "Invalid boolean literal {}; use true/false, 1/0, yes/no.",
            crate::pyfmt::repr_str(text)
        )),
    }
}

fn parse_int(text: &str) -> Result<i64, String> {
    text.trim().parse().map_err(|_| format!("expected an integer, got '{text}'"))
}

/// Exactly `N` integers separated by commas.
fn parse_ints<const N: usize>(text: &str) -> Option<[i64; N]> {
    let numbers: Option<Vec<i64>> = text.split(',').map(|part| parse_int(part).ok()).collect();
    numbers?.try_into().ok()
}

/// `e1.5` or `e1.5+10,-4`.
fn parse_ref(text: &str) -> Option<Value> {
    static REF: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(e[0-9]+\.[0-9]+)(?:([+-][0-9]+),([+-]?[0-9]+))?$").expect("valid")
    });
    let found = REF.captures(text)?;
    let mut target = json!({ "ref": &found[1] });
    if let (Some(dx), Some(dy)) = (found.get(2), found.get(3)) {
        target["dx"] = parse_int(dx.as_str()).ok()?.into();
        target["dy"] = parse_int(dy.as_str()).ok()?.into();
    }
    Some(target)
}

/// `key=value,key=value`. A comma ends a value only when another `key=` follows, so lists
/// (`states=focused,enabled`) and captions with commas need no quoting.
fn parse_object(root: &Value, keys: &Map<String, Value>, text: &str) -> Result<Value, String> {
    static NEXT_KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r",[A-Za-z_]+=").expect("valid"));
    let mut object = Map::new();
    let mut start = 0;
    let ends = NEXT_KEY.find_iter(text).map(|next| next.start()).chain([text.len()]);
    for end in ends {
        let part = &text[start..end];
        start = end + 1;
        let Some((key, value)) = part.split_once('=') else {
            return Err(format!("expected KEY=VALUE, got '{part}' (keys: {})", key_list(keys)));
        };
        let Some(schema) = keys.get(key) else {
            return Err(format!("unknown key '{key}' (keys: {})", key_list(keys)));
        };
        let value = convert(root, &shape(root, schema), value)
            .map_err(|error| format!("{key}: {error}"))?;
        if object.insert(key.to_owned(), value).is_some() {
            return Err(format!("'{key}' is given twice"));
        }
    }
    Ok(Value::Object(object))
}

fn key_list(keys: &Map<String, Value>) -> String {
    keys.keys().map(String::as_str).collect::<Vec<_>>().join(", ")
}

/// Split at the commas that a `type:` follows. The elements of a container also look like
/// that, so a container extends to the end; `--args` can be repeated to pass more.
fn split_dbus_args(text: &str) -> Vec<&str> {
    static NEXT_TYPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            ",(?:string|u?int(?:16|32|64)|byte|double|boolean|objpath|signature",
            "|array|dict|variant):"
        ))
        .expect("valid")
    });
    let mut parts = Vec::new();
    let mut start = 0;
    for next in NEXT_TYPE.find_iter(text) {
        if ["array:", "dict:", "variant:"].iter().any(|kind| text[start..].starts_with(kind)) {
            break;
        }
        parts.push(&text[start..next.start()]);
        start = next.start() + 1;
    }
    parts.push(&text[start..]);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &[&str]) -> Result<Value, String> {
        let matches = command()
            .try_get_matches_from(["agent-kwin"].iter().chain(line))
            .map_err(|error| error.to_string())?;
        let (group, matches) = matches.subcommand().unwrap();
        let (verb, matches) = matches.subcommand().unwrap();
        let tool = schema::tool(&format!("{group}_{verb}")).unwrap();
        let arguments = arguments(tool, matches)?;
        schema::parse_call(&tool.name, &arguments).map_err(|error| error.to_string())?;
        Ok(Value::Object(arguments))
    }

    #[test]
    fn the_command_tree_is_consistent() {
        command().debug_assert();
    }

    #[test]
    fn durations_need_a_unit_and_a_positive_number() {
        for (text, seconds) in [("90s", 90), ("30m", 1800), ("2h", 7200)] {
            assert_eq!(parse_duration(text), Ok(seconds));
        }
        for text in ["", "30", "m", "0s", "-1m", "+1m", "1.5h", "1d", "1 m", "9999999999999999999h"]
        {
            assert!(parse_duration(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn the_flag_beats_the_variable_which_beats_the_default() {
        let flag = "a".to_owned();
        assert_eq!(session_name(Some(&flag), Some("b".into())), "a");
        assert_eq!(session_name(None, Some("b".into())), "b");
        assert_eq!(session_name(None, Some("".into())), "default");
        assert_eq!(session_name(None, None), "default");
    }

    #[test]
    fn sessions_are_listed_as_a_table() {
        let status = Status {
            kind: Kind::Virtual,
            pid: 1,
            running_s: 3725,
            idle_s: 61,
            idle_timeout_s: Some(1800),
        };
        let sessions = [("default".to_owned(), Some(status)), ("ci".to_owned(), None)];
        assert_eq!(
            session_table(&sessions),
            "NAME     KIND            RUNNING  LAST USED  IDLE TIMEOUT\n\
             default  virtual         1h 2m    1m 1s ago  30m\n\
             ci       not responding  -        -          -"
        );
        assert_eq!(session_table(&[]), "No sessions running.");
    }

    #[test]
    fn arguments_become_the_tool_call() {
        let cases: &[(&[&str], Value)] = &[
            (&["pointer", "click", "100,200"], json!({"target": {"x": 100, "y": 200}})),
            (&["pointer", "click", "e1.5"], json!({"target": {"ref": "e1.5"}})),
            (
                &["pointer", "click", "e1.5+10,-4", "--button", "right", "--hold-ms=30"],
                json!({"target": {"ref": "e1.5", "dx": 10, "dy": -4}, "button": "right",
                       "hold_ms": 30}),
            ),
            (&["pointer", "move", "--target=-5,10"], json!({"target": {"x": -5, "y": 10}})),
            (&["pointer", "move", r#"{"x":1,"y":2}"#], json!({"target": {"x": 1, "y": 2}})),
            // A flag takes its property out of the positional order.
            (
                &["pointer", "scroll", "--target", "1,2", "-3"],
                json!({"target": {"x": 1, "y": 2}, "delta": -3}),
            ),
            (
                &["pointer", "scroll", "1,2", "--unit", "detent", "-3"],
                json!({"target": {"x": 1, "y": 2}, "delta": -3, "unit": "detent"}),
            ),
            (
                &["pointer", "drag", "1,2", "e1.4", "--waypoints", "3,4", "--waypoints", "5,6"],
                json!({"from": {"x": 1, "y": 2}, "to": {"ref": "e1.4"},
                       "waypoints": [{"x": 3, "y": 4}, {"x": 5, "y": 6}]}),
            ),
            (
                &["app", "launch", "kcalc", "--env", "A=1", "--env", "B=x=y,z"],
                json!({"command": "kcalc", "env": {"A": "1", "B": "x=y,z"}}),
            ),
            (
                &["screen", "capture", "--region", "0,0,10,20", "--include-cursor"],
                json!({"region": {"x": 0, "y": 0, "width": 10, "height": 20},
                       "include_cursor": true}),
            ),
            (&["screen", "capture", "--include-cursor=no"], json!({"include_cursor": false})),
            (
                &["element", "query", "--locator", "app=kcalc,states=focused,enabled,role=button"],
                json!({"locator": {"app": "kcalc", "states": ["focused", "enabled"],
                       "role": "button"}}),
            ),
            (
                &["element", "act", "app=kcalc,query=OK", "Press"],
                json!({"element": {"strict": {"app": "kcalc", "query": "OK"}},
                       "action": "Press"}),
            ),
            (
                &["element", "act", "e2.7", "Press", "--capture", "delays_ms=0,100"],
                json!({"element": {"ref": "e2.7"}, "action": "Press",
                       "capture": {"delays_ms": [0, 100]}}),
            ),
            (
                &["window", "place", "caption=Hello, world,active=true", "--frame", "x=5,width=9"],
                json!({"window": {"caption": "Hello, world", "active": true},
                       "frame": {"x": 5, "width": 9}}),
            ),
            (
                &["session", "start", "--retention", "artifacts=true"],
                json!({"retention": {"artifacts": true}}),
            ),
            (&["keyboard", "type", "a,b=c {x}"], json!({"text": "a,b=c {x}"})),
            (&["keyboard", "type", "--", "--foo"], json!({"text": "--foo"})),
        ];
        for (line, expected) in cases {
            assert_eq!(parse(line).as_ref(), Ok(expected), "{line:?}");
        }
    }

    #[test]
    fn dbus_arguments_split_at_types_only() {
        let args = |text: &str| {
            parse(&["dbus", "call", "a.b", "/", "a.b", "M", "--args", text]).unwrap()["args"].take()
        };
        assert_eq!(args("string:a,int32:5"), json!(["string:a", "int32:5"]));
        assert_eq!(args("string:Hello, world"), json!(["string:Hello, world"]));
        assert_eq!(args("int32:1,array:string:a,b"), json!(["int32:1", "array:string:a,b"]));
        let dict = "dict:string:variant:name,string:x,n,int32:3";
        assert_eq!(args(dict), json!([dict]));
        assert_eq!(
            args(r#"["string:a", {"type": "int32", "value": 5}]"#),
            json!(["string:a", {"type": "int32", "value": 5}])
        );
    }

    #[test]
    fn mistakes_are_usage_errors() {
        let cases: &[(&[&str], &str)] = &[
            (&["pointer", "click"], "missing required arguments: <TARGET>"),
            (&["pointer", "click", "1,2", "3"], "unexpected argument '3'"),
            (&["pointer", "click", "1"], "expected X,Y"),
            (&["pointer", "click", "1,2", "--count", "9"], "validation error"),
            (&["pointer", "click", "1,2", "--count", "x"], "expected an integer"),
            (&["pointer", "click", "1,2", "--button", "lefty"], "lefty"),
            (&["pointer", "click", "1,2", "--taget", "1"], "--taget"),
            (&["pointer", "click", r#"{"x":1"#], "invalid JSON"),
            (&["element", "query", "--locator", "app=kcalc,roel=button"], "unknown key 'roel'"),
            (&["element", "query", "--locator", "app=a,app=b"], "given twice"),
            (&["element", "act", "e1.2+1,1", "Press"], "no offset"),
            (&["session", "start", "--enable-clipboard=banana"], "Invalid boolean"),
        ];
        for (line, expected) in cases {
            let error = parse(line).unwrap_err();
            assert!(error.contains(expected), "{line:?}: {error}");
        }
    }

    #[test]
    fn help_shows_the_shipped_texts() {
        let help = command()
            .try_get_matches_from(["agent-kwin", "pointer", "click", "--help"])
            .unwrap_err()
            .to_string();
        let tool = schema::tool("pointer_click").unwrap();
        assert!(help.contains(&tool.description), "{help}");
        for (name, property) in properties(tool) {
            assert!(help.contains(&format!("--{}", kebab(name))), "{name}: {help}");
            if let Some(description) = property["description"].as_str() {
                assert!(help.contains(description), "{name}: {help}");
            }
        }
    }
}
