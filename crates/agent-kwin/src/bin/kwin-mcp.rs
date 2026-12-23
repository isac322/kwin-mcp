//! `kwin-mcp` and `kwin-mcp-cli` of the PyPI package kwin-mcp: `agent-kwin mcp` and
//! `agent-kwin repl` under their former names.

use std::env;
use std::os::unix::process::CommandExt;
use std::process::{Command, exit};

fn main() {
    let subcommand = if env!("CARGO_BIN_NAME") == "kwin-mcp-cli" { "repl" } else { "mcp" };
    // The wheel installs both programs into one directory. This resolves the links that
    // `uv tool` and `pipx` put on the PATH.
    let program = match env::current_exe() {
        Ok(own) => own.with_file_name("agent-kwin"),
        Err(error) => {
            eprintln!("kwin-mcp: cannot find its own directory: {error}");
            exit(1);
        }
    };
    let mut command = Command::new(&program);
    command.arg(subcommand).args(env::args_os().skip(1));
    for name in ["ATSPI_DIRECT_START", "X11_SCREENSHOT"] {
        let new = format!("AGENT_KWIN_{name}");
        if let (Some(value), None) = (env::var_os(format!("KWIN_MCP_{name}")), env::var_os(&new)) {
            command.env(new, value);
        }
    }
    let error = command.exec();
    eprintln!("kwin-mcp: cannot run {}: {error}", program.display());
    exit(1);
}
