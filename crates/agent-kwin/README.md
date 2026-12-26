# agent-kwin

**MCP server and CLI for Linux desktop GUI automation on KDE Plasma 6 Wayland, in one native binary**

agent-kwin launches, observes and controls Wayland applications, either in an isolated virtual KWin session (headless GUI testing) or on a live KDE Plasma desktop. It has 29 tools, and one program offers three ways to use them:

| Command | Use |
|---------|-----|
| `agent-kwin mcp` | MCP server on stdio, for Claude Code and other MCP clients |
| `agent-kwin <group> <verb>` | One-shot shell commands, such as `agent-kwin pointer click 100,200`, that share a session |
| `agent-kwin repl` | Prompt or pipe that runs many tools in one process |

The PyPI package [agent-kwin](https://pypi.org/project/agent-kwin/) installs it. The package under the former name, [kwin-mcp](https://pypi.org/project/kwin-mcp/), adds the commands `kwin-mcp` (`agent-kwin mcp`) and `kwin-mcp-cli` (`agent-kwin repl`). The [main README](../../README.md#available-tools) documents every tool.

## Table of Contents

- [System Requirements](#system-requirements)
- [Installation](#installation)
- [MCP Client Configuration](#mcp-client-configuration)
- [Command Line](#command-line)
- [Sessions and the Daemon](#sessions-and-the-daemon)
- [Argument Shorthands](#argument-shorthands)
- [REPL](#repl)
- [Environment Variables](#environment-variables)
- [Differences from the Python Server](#differences-from-the-python-server)
- [License](#license)

## System Requirements

agent-kwin needs KDE Plasma 6 on Wayland. The binary links only libc, libm and libgcc_s, and speaks D-Bus, Wayland, EIS, AT-SPI2 and X11 itself. It uses these parts of the system:

| Component | Used for |
|-----------|----------|
| `kwin_wayland` | The compositor of a virtual session |
| KWin's EIS plugin | Mouse, keyboard and touch input (a separate package on Debian: `kwin-common`) |
| `dbus-daemon` | The private bus of a virtual session |
| `at-spi2-core` | The accessibility tree (`element query`, `element act`) |
| Qt 6 Wayland platform plugin | Opening windows of Qt applications |
| `libxkbcommon` | The keyboard layout of a live desktop. It comes with KWin |
| PipeWire (optional) | `pipewire`, `wireplumber` 0.5 or later and `pipewire-pulse`: the private, silent sound server of a virtual session |
| `spectacle` (optional) | Screenshot fallback when KWin's ScreenShot2 interface is unavailable |

If `kwin_wayland`, `dbus-daemon`, `libxkbcommon` or `spectacle` is needed but missing, the error names the package to install.

**Debian 13 (Trixie), and Ubuntu-based releases with Plasma 6**

```bash
sudo apt install kwin-wayland kwin-common qt6-wayland dbus-daemon at-spi2-core
sudo apt install kde-spectacle  # optional
```

**Arch Linux / Manjaro**

```bash
sudo pacman -S kwin qt6-wayland dbus at-spi2-core
sudo pacman -S spectacle  # optional
```

**Fedora**

```bash
sudo dnf install kwin qt6-qtwayland dbus-daemon at-spi2-core
sudo dnf install spectacle  # optional
```

**openSUSE Tumbleweed**

```bash
sudo zypper install kwin6 qt6-wayland dbus-1-daemon at-spi2-core
sudo zypper install spectacle  # optional
```

## Installation

```bash
uv tool install agent-kwin
```

`pip install agent-kwin` works too. The wheels are for x86_64 and aarch64 Linux with glibc 2.39 or later; elsewhere, uv and pip build the program from source.

To build it from a checkout, you need Rust 1.89 or later (use [rustup](https://rustup.rs/) if your distribution ships an older one) and a C linker such as the one in `gcc`:

```bash
git clone https://github.com/isac322/agent-kwin.git
cd agent-kwin
cargo install --path crates/agent-kwin
```

This installs `agent-kwin` into Cargo's binary directory, normally `~/.cargo/bin`. Add `--locked` to build with the exact dependency versions in `Cargo.lock`.

## MCP Client Configuration

For Claude Code, add this to your project's `.mcp.json`. Other clients that take a command and arguments use the same values:

```json
{
  "mcpServers": {
    "agent-kwin": {
      "command": "agent-kwin",
      "args": ["mcp"]
    }
  }
}
```

If the client does not have the directory of `agent-kwin` on its `PATH`, use the absolute path as `command`. `uvx agent-kwin mcp` runs the same server without an installation.

Server flags go after `mcp`. The main README describes them in its [Server Flags](../../README.md#server-flags) section:

| Flag | Effect |
|------|--------|
| `--default-live-session` | Tells the client that this server is meant for the live desktop |
| `--screenshot-images` | Attaches every captured frame to the tool result as an MCP image |
| `--screenshot-max-edge N` | Downscales captured frames so that the longer side is at most `N` pixels (`0` = no limit) |
| `--live-consent {elicit,refuse}` | Whether `window_close` on a live desktop asks the user or always refuses |

The MCP server keeps its session in its own process. It does not share sessions with the one-shot commands.

## Command Line

Every tool is a command: the tool name, split at its first underscore. `pointer_click` becomes `agent-kwin pointer click`.

| Group | Verbs |
|-------|-------|
| `session` | `start`, `connect`, `stop`, `info` |
| `app` | `launch`, `log` |
| `screen` | `capture` |
| `element` | `query`, `act` |
| `window` | `list`, `focus`, `place`, `close` |
| `desktop` | `list` |
| `pointer` | `click`, `move`, `scroll`, `drag`, `hold` |
| `keyboard` | `press`, `type`, `hold` |
| `touch` | `tap`, `swipe`, `pinch` |
| `clipboard` | `read`, `write` |
| `dbus` | `call` |
| `wayland` | `list` |

`agent-kwin --help` lists the groups, and `agent-kwin pointer click --help` describes one command and its flags.

### Worked Example

Calculate 7 + 3 in KCalc, without touching your desktop:

```bash
# Begin an isolated virtual session. It stays until 'session stop'.
agent-kwin session start --screen-width 1280 --screen-height 800
agent-kwin app launch kcalc

# Wait for the "Seven" button, then press it through the accessibility tree.
agent-kwin element query --locator app=kcalc,role=button,query=Seven,match=exact --wait timeout_ms=15000
agent-kwin element act app=kcalc,role=button,query=Seven,match=exact Press

# Type the rest with the keyboard.
agent-kwin window focus app_id=kcalc
agent-kwin keyboard type "+3"

# Press Return, take a screenshot once the result is drawn, and copy it before the session's
# files are removed.
cp "$(agent-kwin --json keyboard press Return --capture delays_ms=500 | jq -r '.frames[0].path')" result.png

agent-kwin session stop
```

`element query` prints a `ref` for each element, such as `e1.12`. Pass it wherever a target is expected: `agent-kwin pointer click e1.12`.

To keep all screenshots and application logs after the session, start it with `--retention artifacts=true`; `session stop` then prints their directory.

### Live Desktop

```bash
agent-kwin session connect
agent-kwin window list
agent-kwin session stop
```

`session connect` uses `$DBUS_SESSION_BUS_ADDRESS` and `$WAYLAND_DISPLAY` unless `--dbus-address` and `--wayland-display` say otherwise. `session stop` only disconnects from the desktop, and stops the applications that agent-kwin launched.

On a live desktop `window close` asks on the terminal first. `--yes` answers in advance. Without a terminal and without `--yes`, the window stays open and the result says why.

KWin restricts its ScreenShot2 interface on a live desktop to authorized executables; otherwise agent-kwin falls back to Spectacle. See the `screen_capture` entry in the main [Limitations](../../README.md#limitations). The executable to authorize is `agent-kwin` itself.

### Finding Names of kwin-mcp 0.12

`agent-kwin migrate` searches your skills, instruction files and settings for tool names and arguments of kwin-mcp 0.12, and prints each with its line and replacement. It needs no session and changes no file.

```bash
agent-kwin migrate          # Claude Code, Codex, Antigravity and OpenCode files that mention kwin
agent-kwin migrate .        # every text file of a directory, such as an AGENTS.md in a subdirectory
agent-kwin migrate --guide  # the guide with every old tool and argument, for you or your agent
```

### Output and Exit Codes

A result is printed to stdout as readable text. `--json` prints the structured result instead, with the same fields as the MCP tool's `structuredContent`. Errors go to stderr.

| Exit code | Meaning |
|-----------|---------|
| `0` | The tool ran |
| `1` | The tool failed, or no session is running |
| `2` | Usage error: unknown command or flag, or an invalid argument. Nothing was sent to the session |

A negative outcome that is not an error also exits with `0`: an `element query --wait` that times out reports `"satisfied": false`, and a refused `window close` reports its `refusal`. Scripts should read those fields from `--json`.

## Sessions and the Daemon

A one-shot command ends at once, but its session has to stay. `session start` and `session connect` therefore start a background daemon that holds the session, and later commands talk to it. Refs and held input (`pointer hold`, `keyboard hold`) carry over from one command to the next.

**Several sessions.** `--session NAME` selects a session; the default name is `default`. Each name has its own daemon:

```bash
agent-kwin --session a session start
agent-kwin --session b session start
agent-kwin --session a app launch kcalc
agent-kwin --session a session stop
agent-kwin --session b session stop
```

A name has 1 to 64 letters, digits, `-`, `_` or `.`, and does not start with `.`. Starting a name that already runs is an error.

Set `AGENT_KWIN_SESSION` to choose the session without the flag, for example once per terminal or per agent. `--session` takes precedence over it. Commands without either share the session `default`.

**Listing and stopping.** `session list` shows every session with a daemon: its name, whether it is virtual or live, how long it has run and when it was last used. `session stop --all` ends all of them; from a live desktop it only disconnects. Sessions of `agent-kwin mcp` and `agent-kwin repl` belong to those processes and are not listed.

```bash
agent-kwin session list
agent-kwin session stop --all
```

**Socket.** The daemon listens on `$XDG_RUNTIME_DIR/agent-kwin/<NAME>.sock`, or below `/run/user/<UID>` when `XDG_RUNTIME_DIR` is not set. The directory must be accessible only to you (mode 0700), and both sides reject a peer that runs as another user. `<NAME>.log` next to the socket holds the daemon's error output while it runs.

**Lifetime.** The daemon exits, and cleans up its session, when:

- `session stop` ends the session, or `session start` fails;
- the compositor is gone (checked every 2 seconds);
- no command used the session for its `--idle-timeout`;
- it receives `SIGTERM`, `SIGHUP` or `SIGINT`.

Without an idle timeout, a session you do not stop keeps running. Set one with `session start --idle-timeout 30m` (or `session connect`); it takes a whole number of seconds, minutes or hours (`90s`, `30m`, `2h`). A running command counts as use, `session list` does not. Closing the terminal or pressing Ctrl-C there does not end it. `SIGKILL` allows no cleanup and can leave processes and temporary directories behind.

**Environment.** The daemon inherits the environment and working directory of the `session start` or `session connect` that created it. Later commands do not change them; use `app launch --env KEY=VALUE` for one application.

## Argument Shorthands

Each tool argument is a flag in kebab-case: `hold_ms` is `--hold-ms`. Required arguments can also be given by position, in the order of the usage line. Objects and lists accept JSON or a shorthand:

| Argument | Shorthand | Example |
|----------|-----------|---------|
| Target | `X,Y`, a ref, or a ref with an offset | `100,200`, `e1.5`, `e1.5+10,-4` |
| Rectangle | `X,Y,W,H`, or `key=value` pairs | `--region 0,0,640,480`, `--frame x=40,y=50` |
| Locator, window selector, other objects | `key=value,...` | `--locator app=kcalc,role=button`, `caption=Notes` |
| Element of `element act` | A ref, or locator pairs for a strict search | `e2.7`, `app=kcalc,query=Seven` |
| List | `a,b` inside an object | `states=focused,enabled`, `delays_ms=0,100` |
| Waypoints | One `X,Y` per flag | `--waypoints 300,400 --waypoints 500,600` |
| Environment | One `KEY=VALUE` per flag | `--env LC_ALL=C.UTF-8 --env QT_SCALE_FACTOR=2` |
| D-Bus arguments | `type:value`, repeatable | `--args string:org.kde.KWin` |
| Boolean | `--flag` or `--flag=false` | `--include-cursor`, `--enable-clipboard=false` |

The same click with a shorthand, a flag and JSON:

```bash
agent-kwin pointer click 100,200
agent-kwin pointer click --target 100,200
agent-kwin pointer click '{"x": 100, "y": 200}'
```

More examples:

```bash
agent-kwin pointer click e1.5+10,-4 --button right
agent-kwin pointer drag 100,200 e1.4 --waypoints 300,400
agent-kwin pointer scroll 400,300 -3 --unit detent
agent-kwin element act e2.7 Press --capture delays_ms=0,100
agent-kwin window place app_id=kcalc --frame x=40,y=50
agent-kwin dbus call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus NameHasOwner --args string:org.kde.KWin
```

- A command line for `app launch` is one argument: `agent-kwin app launch "kwrite notes.txt"`. It is split like a shell would, but no shell runs.
- Put `--` before a positional text that starts with a dash: `agent-kwin keyboard type -- --help`. Negative numbers do not need it.

## REPL

`agent-kwin repl` runs all tools in one process, with the session inside that process. It uses the full tool names and `key=value` pairs. Objects and lists are JSON; the shorthands above do not apply.

```text
$ agent-kwin repl
agent-kwin> session_start
agent-kwin> app_launch command=kcalc
agent-kwin> element_query locator='{"app": "kcalc", "role": "button"}'
agent-kwin> pointer_click target='{"x": 100, "y": 200}'
agent-kwin> quit
```

- `help` lists the commands, and `help pointer_click` describes one.
- An empty line repeats the previous command.
- `quit`, `exit`, end of input or a signal stops the session and leaves.
- When stdin is not a terminal, the REPL reads commands without printing a prompt: `printf 'session_start\nwindow_list\n' | agent-kwin repl`.
- `--default-live-session` shows a live-session prompt. You still run `session_connect` yourself.
- It cannot ask for consent, so it refuses `window_close` on a live desktop.

## Environment Variables

Both are off unless set to exactly `1`. Set them for `agent-kwin mcp`, `agent-kwin repl` or the `session start` that creates the daemon; an application's `--env` does not affect them.

| Variable | Effect |
|----------|--------|
| `AGENT_KWIN_ATSPI_DIRECT_START` | When D-Bus activation of the accessibility bus fails in a virtual session, as some SELinux policies cause, start the AT-SPI launcher and registry directly from their service files. They then run in agent-kwin's own SELinux domain, so enable this only if you accept that |
| `AGENT_KWIN_X11_SCREENSHOT` | Capture the X11 display named by `DISPLAY` first. For tests that run KWin nested in an X server |

```bash
AGENT_KWIN_ATSPI_DIRECT_START=1 agent-kwin session start
```

The `kwin-mcp` and `kwin-mcp-cli` commands also accept these two under their old names, `KWIN_MCP_ATSPI_DIRECT_START` and `KWIN_MCP_X11_SCREENSHOT`.

## Differences from the Python Server

kwin-mcp up to 0.12 was a Python program. The [CHANGELOG](../../CHANGELOG.md) maps its tools and parameters to the ones of 1.0. Beyond the tools, these things differ:

- **Names.** The program is `agent-kwin`; `kwin-mcp` and `kwin-mcp-cli` start it as `agent-kwin mcp` and `agent-kwin repl`. The MCP server reports the name `agent-kwin`. Temporary directories start with `agent-kwin-`, and environment variables with `AGENT_KWIN_` instead of `KWIN_MCP_`; the new name wins when both are set. Below `XDG_RUNTIME_DIR`, the Wayland socket of a virtual session is `wayland-agent-kwin-ID`, and its services have the directory `ak-ID`.
- **No helper programs or Python.** wl-clipboard, wtype, wayland-utils, `dbus-send`, bash, scrot, xdotool, x11-utils, libei and Python are no longer used.
- **Unicode typing.** `keyboard_type` with `method=unicode` uses a built-in virtual-keyboard client instead of wtype. As before, it pastes through the clipboard when the compositor does not offer that protocol to it. The result still calls the direct route `wtype`.
- **Validation errors.** Errors from argument validation name the argument and the reason, but neither echo the rejected input (the `input_value=...` part) nor link to the documentation of pydantic. An integer beyond 64 bits is refused, except in the arguments of `dbus_call`, which checks it against the D-Bus type. Some invalid values, such as `"[]"` for `modifiers`, a lone surrogate in a text or an empty list of actions, are refused with another text. `max_depth` also takes `null`, which means the default.
- **Texts from libraries.** What follows this program's own words in an error, such as the reason of a failed D-Bus connection, a timeout or a program that cannot be started, comes from other libraries and is worded differently. So are the usage and help texts, and the message of a JSON-RPC error; its code is the same.
- **MCP details.** Capabilities that the server does not have are left out instead of declared as `false`, and results in protocol version 2026-07-28 carry no `serverInfo` metadata. A client that closes the server's output and then its input ends it with status 0. A failed tool call is not logged on stderr as well. Requests sent without waiting for the answers may be answered in another order, and of two open requests with the same id only one is answered. A connection that began with the old handshake may also send requests of protocol 2026-07-28. A first line with a byte order mark is accepted.
- **Consent question.** The `elicitation/create` request of `window_close` also carries a progress token and, in protocol 2026-07-28, a title and description of the form. A malformed answer to it is a tool error instead of the JSON-RPC error -32602.
- **Ending.** The end of input or a signal stops an `element_query` wait at once, and the session is stopped in the normal way. Python waited 2 s and then ended its processes.
- **Options.** Long options cannot be abbreviated.
- **`dbus_call`.** It sends the entries of a dictionary sorted by key. A file descriptor in a reply is printed as `<file descriptor>`. An argument that D-Bus cannot carry, such as a NUL in a string, a non-ASCII object path or more than 32 nested containers, is refused with a text of its own.
- **Accessibility bus.** Several sessions of one user no longer share one accessibility bus socket, so they do not replace each other's.
- **Cleanup.** `session_start` after a crash of the compositor first stops the apps and removes the files of the dead session. `session_stop` also stops what an app left running in its process group after the app itself exited. After SIGKILL nothing is cleaned up: the session's processes, its files in `/tmp` and those below `XDG_RUNTIME_DIR` stay.
- **Failed starts.** `session_start` checks the runtime directory first and gives up on a hanging KWin after about 35 s instead of 60 s. The error holds at most the last 4096 bytes of KWin's output, and does not repeat the start script after a teardown timeout. A session bus that prints a wrong address fails the start at once.
- **Accessibility errors.** A strict `element_act` also refuses when the accessibility registry answers with an error, and it fails, with the advice to check the UI, when the accessibility bus closes the connection right after the action was sent. When the registry does not answer at all, `element_query` says so in `warnings`.
- **Small improvements.** A server that reconnects many times leaks no file descriptors. Sessions leave fewer files in `/tmp` and `XDG_RUNTIME_DIR`, whose path may have up to 79 characters. The REPL works with stdin or stderr closed, a JSON-RPC parse error carries the request's id when it can be read, and huge scroll steps or drag distances end at once. Element positions are available with a full `TMPDIR`, and a touch call without a touch device leaves the input connection working. A program found through a relative `PATH` entry gets that path as `argv[0]`. The accessibility bus also starts after the package was removed from the disk. Activated services do not get stale `DBUS_SESSION_BUS_PID` and `WINDOWID` variables, and `clipboard_write` offers each text type once.
- **Private bus.** `session_start` fails when the session's bus refuses the environment for the services it starts, because they would then work on the host's directories.
- **Window placement.** `window_place` waits up to 0.5 s for the requested frame to be applied before it reports `applied` and `pending`.
- **Connecting.** `session_connect` waits up to 2 s for a compositor whose Wayland socket exists but whose D-Bus name does not yet.
- **REPL prompt.** Tab lists several matches at the second press, and ending the prompt with Ctrl-C or Ctrl-D prints one more line break.
- **REPL texts.** An argument out of range gives the same validation error as over MCP, and the summaries in `help` are the published tool descriptions. A line that is not UTF-8 gives an error instead of ending the REPL, and output that is closed early gives no notice.
- **Colour management.** `wayland_list` always lists what `wp_color_manager_v1` supports; `wayland-info` did so only in recent versions.
- **One-shot commands.** These are new, and so is the daemon behind them. The daemon ends when its compositor dies; the next command then reports that no session is running.

## License

[MIT](../../LICENSE). The notices of the linked crates are in [THIRD-PARTY-LICENSES.txt](../../THIRD-PARTY-LICENSES.txt).
