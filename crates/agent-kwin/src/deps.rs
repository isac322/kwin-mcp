//! Programs that have no library equivalent, and what to install when one is missing.

use std::env;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use crate::error::{Error, Result};

struct Program {
    name: &'static str,
    arch: &'static str,
    debian: &'static str,
}

const PROGRAMS: &[Program] = &[
    Program { name: "kwin_wayland", arch: "kwin", debian: "kwin-wayland" },
    Program { name: "dbus-daemon", arch: "dbus", debian: "dbus-daemon" },
    Program { name: "spectacle", arch: "spectacle", debian: "kde-spectacle" },
];

/// The executable `name` on `PATH`, if any.
pub fn find(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?).map(|dir| dir.join(name)).find(|path| {
        path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

/// The error for a program that is not installed.
pub fn missing(name: &str) -> Error {
    match PROGRAMS.iter().find(|program| program.name == name) {
        Some(Program { arch, debian, .. }) => Error::Runtime(format!(
            "{name} not found. Install {name} \
             (e.g. 'sudo pacman -S {arch}' or 'sudo apt install {debian}')."
        )),
        None => Error::Runtime(format!("{name} not found.")),
    }
}

/// The executable `name` on `PATH`, or an error that says how to install it.
pub fn require(name: &str) -> Result<PathBuf> {
    find(name).ok_or_else(|| missing(name))
}
