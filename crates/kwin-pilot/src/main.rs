use std::ffi::OsString;
use std::process::exit;

use kwin_pilot::{cli, clipboard, daemon, mcp, service_file, supervisor};

fn main() {
    let args: Result<Vec<String>, OsString> =
        std::env::args_os().skip(1).map(OsString::into_string).collect();
    let args = match args {
        Ok(args) => args,
        Err(argument) => {
            eprintln!("error: argument is not valid UTF-8: {}", argument.display());
            exit(2);
        }
    };
    exit(dispatch(&args));
}

fn dispatch(args: &[String]) -> i32 {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        // Helper processes of the program itself: they come first and bypass the CLI, because
        // their start-up time is part of a tool call.
        Some("__supervisor") => supervisor::main(rest),
        Some("__service-exec") => service_file::main(rest),
        Some("__clipboard-owner") => clipboard::owner_main(rest),
        Some("__clipboard-paste") => clipboard::paste_main(),
        Some("__daemon") => daemon::main(rest),
        // The server parses its own flags, with its own usage text.
        Some("mcp") => mcp::main(rest),
        _ => cli::run(args),
    }
}
