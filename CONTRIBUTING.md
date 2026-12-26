# Contributing to agent-kwin

Thank you for your interest in contributing to agent-kwin, an MCP server and CLI for Linux desktop GUI automation on KDE Plasma 6 Wayland.

The product is `agent-kwin`, a Rust program in `crates/agent-kwin`. The PyPI packages `agent-kwin` and `kwin-mcp` (the former name, with the commands `kwin-mcp` and `kwin-mcp-cli`) ship its binary. Python is only used for the tests and the repository's scripts.

## Development Setup

### Prerequisites

- [Rust](https://rustup.rs/) 1.89 or later, and a C linker such as the one in `gcc`
- [uv](https://docs.astral.sh/uv/) package manager, for the Python tests and scripts (Python 3.12+)
- KDE Plasma 6 on Wayland, for running the program

### System Dependencies

Install the runtime packages from the README's [Installing System Dependencies](README.md#installing-system-dependencies) section. That section is the single maintained source; this guide does not duplicate its package lists.

`uv sync` also installs the test dependencies, and builds PyGObject and dbus-python from source for them. On Debian 13 (Trixie) that needs:

```bash
sudo apt install build-essential pkg-config python3-dev libcairo2-dev libgirepository-2.0-dev libdbus-1-dev
```

Only the tests need these packages, not the program.

### Clone and Install

```bash
git clone https://github.com/isac322/agent-kwin.git
cd agent-kwin
uv sync
```

`uv sync` compiles the program and puts `agent-kwin`, `kwin-mcp` and `kwin-mcp-cli` into `.venv/bin`, where `uv run` finds them. For work on the Rust code alone, `cargo build` in `crates/agent-kwin` is enough. After changing its dependencies, run `python3 scripts/third_party_licenses.py`; CI checks that `THIRD-PARTY-LICENSES.txt` matches `Cargo.lock`.

### Building the Package

```bash
uv build                       # sdist and wheel in dist/
uvx maturin build --release    # wheel in crates/agent-kwin/target/wheels/
```

### Documentation Consistency Check

The project includes two consistency checkers that run in CI on pull requests:

1. **`scripts/check_docs_seo.py`** — validates SEO keywords, canonical tool counts (29), and plugin manifest keyword alignment across `README.md`, `CLAUDE.md`, `ROADMAP.md`, `CONTRIBUTING.md`, `pyproject.toml`, and `integrations/*`, and verifies that the Claude Code source `SKILL.md` and the OpenCode plugin's bundled `SKILL.md` remain byte-identical.
2. **`scripts/sync_plugin_version.py --check`** — verifies that `pyproject.toml [project].version` matches the version recorded in every plugin manifest, and that the OpenCode plugin's bundled `SKILL.md` mirrors the Claude Code source. Without `--check`, the script *writes* the synced state.

Invoke locally:

```bash
python3 scripts/check_docs_seo.py
python3 scripts/sync_plugin_version.py --check
```

## Code Style

Rust, from `crates/agent-kwin`:

```bash
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
```

Python tests and scripts, from the repository root, with [ruff](https://docs.astral.sh/ruff/) and [ty](https://docs.astral.sh/ty/):

```bash
uv run ruff check .
uv run ruff format --check .
uv run ty check tests
```

Key style rules:

- Line length: 100 characters
- Python: 3.12+ syntax (use `type` aliases, `|` unions, etc.), double quotes, type hints on all function signatures
- All code comments and documentation in English

## Testing Changes

### Unit Tests (No KWin)

```bash
(cd crates/agent-kwin && cargo test --locked)
uv run pytest tests/unit
```

The Rust tests cover the program's modules; some start a private `dbus-daemon`. `tests/unit` checks the published schemas of all 29 tools against the design, the shard-status aggregation, and the documentation gates: the README tool tables, the CHANGELOG migration table, and a repository-wide scan that keeps removed tool names out of current docs. It runs the binary named by `AGENT_KWIN_BINARY`, or else `agent-kwin` on `PATH`. After a change to the Rust code, point it at a fresh build:

```bash
(cd crates/agent-kwin && cargo build --release)
AGENT_KWIN_BINARY="$PWD/crates/agent-kwin/target/release/agent-kwin" uv run pytest tests/unit
```

Mark a test that covers a QA item with `@pytest.mark.qa("QA-...")`.

### Manual Checks

Build the binary and call it from the shell. This starts an isolated virtual session that does not touch your desktop:

```bash
cd crates/agent-kwin
cargo build --release
target/release/agent-kwin session start
target/release/agent-kwin app launch kcalc
target/release/agent-kwin element query --locator app=kcalc --wait timeout_ms=15000
target/release/agent-kwin session stop
```

To attach to your running KDE Plasma desktop instead (the `session_connect` tool), when a change needs a real session or an application that is already open:

```bash
target/release/agent-kwin session connect
target/release/agent-kwin window list
target/release/agent-kwin session stop
```

`session connect` uses `$DBUS_SESSION_BUS_ADDRESS` and `$WAYLAND_DISPLAY`; `--dbus-address` and `--wayland-display` override them. `target/release/agent-kwin repl` offers the same tools at a prompt.

> **Note**: A session daemon or MCP server that started before your change still runs the old code. Stop it and start a new one.

### Complete Docker End-to-End Proof

Before opening a pull request with runtime changes, run the installed-package Docker suite from the repository root:

```bash
scripts/run-e2e-docker.sh
```

Pass pytest selectors after `--` when you need a focused run:

```bash
scripts/run-e2e-docker.sh -- -k screenshot -v
```

The runner builds `docker/e2e.Dockerfile`, which compiles the wheel, installs it, and contains the suite. The image pins its Rust and Debian base-image digests and its dated Debian package snapshot. You can also use the image without the runner:

```bash
docker build -f docker/e2e.Dockerfile -t kwin-mcp-e2e .
docker run --rm kwin-mcp-e2e
```

To run the same suite on another distribution, pass `--distro fedora`, `--distro opensuse`, or `--distro archlinux`. These build `docker/e2e-fedora.Dockerfile` (Fedora 44), `docker/e2e-opensuse.Dockerfile` (openSUSE Tumbleweed), and `docker/e2e-arch.Dockerfile` (the official `archlinux:base` image). They install the same wheel; only the distro package layer differs. Use them when a change touches distro-sensitive behavior such as KWin, Qt, or AT-SPI2 versions:

```bash
scripts/run-e2e-docker.sh --distro fedora
scripts/run-e2e-docker.sh --distro opensuse
scripts/run-e2e-docker.sh --distro archlinux
```

The tests drive the installed program from outside. Together they prove:

- the behavior of every tool in isolated virtual KWin sessions, checked with oracles that do not use the program;
- the `kwin-mcp` command over real MCP stdio JSON-RPC, including the exact input and output schemas, structured results, resources, and live-consent elicitation of all 29 tools;
- GUI pixels, cursor capture, repaint changes, and frame bursts in version-aware visual fixtures: KWin 6.3 and 6.7 use nested Xvfb/KWin sessions with X11 capture, while KWin 6.8 and later use a private `kwin_wayland --virtual` session with `/dev/udmabuf`, ScreenShot2, and an independent Spectacle PNG observer;
- screenshot coordinate mapping at output scales 1.0 and 1.45: pixels read from a screenshot, offset by its reported origin, must click the intended widget;
- failing session starts, driven by a stub `kwin_wayland` on `PATH`: they must stay deadline-bounded, report the captured session output, and leave no process behind, even when a descendant ignores `SIGTERM`;
- exit cleanup of the server and the REPL: stdin EOF, `SIGTERM`, `SIGHUP`, and `SIGINT` must stop the session exactly as `session_stop` would (live-session KWin and pre-existing apps untouched), and neither a running tool nor a full output pipe may delay the exit;
- accessibility-bus startup: `org.a11y.Bus` must have an owner as soon as `session_start` returns, and a failed activation must reach the caller as a `Warning:` line.

They do not cover a real Plasma desktop session.

`tests/faults.py` checks broken compositors, killed processes, missing programs and parallel sessions. It counts and kills processes, so run it only in a container of its own:

```bash
docker run --rm kwin-mcp-e2e \
  /opt/kwin-mcp-venv/bin/python tests/faults.py /opt/kwin-mcp-venv/bin/agent-kwin
```

The image uses Mesa llvmpipe software rendering and needs no `--privileged`, physical GPU, or `/dev/dri` passthrough. The tests that mount FUSE filesystems need `/dev/fuse` and `SYS_ADMIN`, which the runner script passes when the host has the device. KWin 6.8 and later test containers need `/dev/udmabuf` with its matching host group for UID 1000. The host does not need an X server.

The runner always removes its named container, including after a failure or handled signal, and prints the retained artifact directory:

```text
E2E artifacts: .../artifacts/e2e/<timestamp>-<pid>
```

Inspect that directory before reporting a failure or claiming the full loop passed:

```bash
artifact_dir=artifacts/e2e/<timestamp>-<pid>
cat "$artifact_dir/environment.json"
cat "$artifact_dir/pytest.log"
find "$artifact_dir" -maxdepth 2 -type f -print
```

`environment.json` records allowlisted architecture, container, Python, KWin, distribution, and package provenance. `junit.xml` contains the machine-readable test result. Nested `visual-kwin-*` directories retain PNG oracles plus Xvfb, KWin, MCP server, and application logs. On failure, the runner also records Docker inspection, container log, and process-list diagnostics.

CI runs the same images natively. Debian, Fedora 44, and openSUSE Tumbleweed run on both `ubuntu-26.04` amd64 and `ubuntu-26.04-arm` arm64 runners; Arch Linux runs on amd64 only. Each of the seven distro-and-architecture rows has five test shards and one required check, which reads only that row's results. `.github/workflows/rust.yml` runs the format, lint and unit checks of the Rust code.

See `docker/README.md` for backend details, CI artifacts, and test-by-test coverage.

## Project Structure

```
crates/agent-kwin/               # The program: MCP server, one-shot commands, REPL
  +-- Cargo.toml, Cargo.lock
  +-- README.md                  # Requirements, configuration, CLI usage
  +-- src/
        +-- main.rs              # Entry point: dispatches to the CLI, the MCP server and the internal helper processes
        +-- bin/kwin-mcp.rs      # The kwin-mcp and kwin-mcp-cli commands of the PyPI package
        +-- tools.json           # The 29 tool definitions: source of the MCP listing, the CLI flags and the help texts
        +-- schema.rs            # Argument validation and the typed calls
        +-- models.rs            # Shared argument types and result models, with their text rendering
        +-- engine.rs            # The automation engine: one method per tool, independent of MCP and the CLI
        +-- mcp.rs               # MCP server over stdio: flags, consent, resources, exit cleanup
        +-- cli.rs               # One-shot commands (agent-kwin <group> <verb>) and argument shorthands
        +-- daemon.rs            # Background process that keeps a session between one-shot commands
        +-- repl.rs              # Interactive prompt and pipe mode
        +-- session.rs           # Virtual and live KWin sessions
        +-- supervisor.rs        # Leader of a virtual session: private D-Bus daemon, AT-SPI bus, sound and KWin
        +-- sound.rs             # Its PipeWire, WirePlumber and pipewire-pulse with a null sink
        +-- mounts.rs            # Unmounts what a session's portal and gvfs left
        +-- service_file.rs      # D-Bus service-file parser and exec helper for the direct AT-SPI start
        +-- process.rs           # Process groups, temp paths and accessibility switches the process owns
        +-- remove.rs            # Removal of temporary trees, never through a mount
        +-- deps.rs              # External programs and the packages that provide them
        +-- a11y.rs              # AT-SPI2 client: queries, waits, refs and actions
        +-- spoken_name.rs       # Unicode normalization and spoken accessible-name matching
        +-- input.rs             # Pointer, keyboard and touch gestures, and the held-input state (over eis.rs, keymap.rs, layout.rs)
        +-- clipboard.rs         # Native Wayland clipboard, paste helper and virtual keyboard
        +-- kwin.rs              # Windows, virtual desktops and outputs via KWin scripting
        +-- screenshot.rs        # ScreenShot2, Spectacle and X11 capture (over topology.rs, x11.rs)
        +-- dbus_call.rs         # The dbus_call tool (over dbus_args.rs)
        # Smaller modules omitted here: D-Bus client, Wayland globals, progress, text formatting
docker/
  +-- e2e.Dockerfile             # Reproducible installed-package E2E image (Debian trixie)
  +-- e2e-arch.Dockerfile        # Arch Linux (archlinux:base) variant of the same E2E image
  +-- e2e-fedora.Dockerfile      # Fedora 44 variant of the E2E image
  +-- e2e-opensuse.Dockerfile    # openSUSE Tumbleweed variant of the E2E image
  +-- e2e-entrypoint.sh          # Records environment evidence, then executes the test command
  +-- e2e-environment.py         # Writes allowlisted environment.json provenance
  +-- README.md                  # Container backends, coverage, test-file inventory, and limitations
scripts/
  +-- run-e2e-docker.sh          # Recommended local Docker E2E runner and artifact collector
  +-- check_e2e_shards.py        # Validates one row's five shard results and collection counts
  +-- check_docs_seo.py          # Documentation/SEO consistency checker (tool count, keywords, SKILL mirror)
  +-- check_wheel.py             # Built-wheel gate: file list, version, platform, and description
  +-- check_uvx_listing.py       # Runs a built wheel through uvx and checks its tool listing
  +-- render_tool_surface.py     # Generates before/after MCP tool-surface grid (HTML, Markdown, JSON)
  +-- sync_plugin_version.py     # Syncs project version and SKILL.md into integrations
  +-- update_e2e_durations.py    # Refreshes tests/e2e/durations.json used for E2E sharding
tests/
  +-- conftest.py                # Suite policy: markers (qa, slow, visual), strict skips, sharding
  +-- tool_surface.py            # The 29 tool names and the 28 removed names, written out independently of the server
  +-- faults.py                  # Failure and isolation checks; a script for a container of its own
  +-- driver/                    # The tests' client: the tools as Python methods over MCP stdio
  +-- unit/                      # KWin-free checks of the published listing, repository tooling, and docs gates
  +-- e2e/                       # Installed-package Docker tests: per-tool, cross-cutting, and MCP stdio
        +-- test_atspi_service_acquisition.py  # Service-file lookup and literal argv execution
        +-- test_session_atspi_direct_start.py # Explicit opt-in, activation denial, rollback, and XDG roots
        +-- transient_probe.py                  # GTK parent, child, and nested transient-window test fixture
        # Harnesses: mcp_harness.py, session_harness.py, visual_harness.py
        # Oracles: kwin_oracle.py, atspi_oracle.py; other test files omitted here
integrations/
  +-- claude-code/
  |     +-- .claude-plugin/plugin.json                   # Claude Code plugin manifest
  |     +-- .mcp.json                                    # MCP server config (uvx kwin-mcp)
  |     +-- skills/kwin-desktop-automation/SKILL.md      # source-of-truth skill
  +-- opencode/
        +-- opencode.json.example                        # OpenCode plugin config example
        +-- plugin/                                      # @isac322/agent-kwin-opencode npm package
              +-- package.json                           # npm manifest
              +-- src/index.ts                           # V2 Plugin.define/setup implementation
              +-- skill/kwin-desktop-automation/SKILL.md # generated skill mirror
.claude-plugin/
  +-- marketplace.json                                   # Claude Code marketplace catalog
```

There is no MCP tool that discovers sessions: each virtual KWin runs on a private D-Bus bus with no central registry, while a live KWin registers `org.kde.KWin` on `$DBUS_SESSION_BUS_ADDRESS`. That is why `session_start` and `session_connect` are separate tools. `agent-kwin session list` only knows the daemons of the one-shot commands, by their sockets.

Read the exit path before changing session teardown. When the server exits, `mcp.rs` runs `session_stop` on the engine thread. If a running tool still holds that thread after 2 seconds, the `Registry` in `process.rs` terminates the owned process groups and removes the temporary directories directly. Either way the registry then retries what could not be removed. `remove.rs` deletes these trees: it must never cross a mount or follow a symlink, because the files behind them are the user's. The registry signals a group only while its leader is still an unreaped child of the process, so a live session's KWin and pre-existing apps are never reached. The REPL and the session daemon use the same path.

## Pull Request Process

1. Fork the repository and create a feature branch
2. Make your changes following the code style guidelines above
3. Run the static checks and unit tests of [Code Style](#code-style) and [Unit Tests](#unit-tests-no-kwin)
4. For runtime changes, run `scripts/run-e2e-docker.sh` and inspect the printed artifact directory
5. Update `CHANGELOG.md` if your change is user-facing (new tools, bug fixes, behavior changes)
6. Update `README.md` if you add new tools or change existing tool behavior
7. **If you bumped `pyproject.toml [project].version`**: set the same version in `crates/agent-kwin/Cargo.toml`, and run `python3 scripts/sync_plugin_version.py` to update `.claude-plugin/marketplace.json`, `integrations/claude-code/.claude-plugin/plugin.json`, and `integrations/opencode/plugin/package.json`. Verify with `python3 scripts/sync_plugin_version.py --check` (CI runs the same check).
8. **If you added/renamed/removed an MCP tool** (`crates/agent-kwin/src/tools.json`): also update `integrations/claude-code/skills/kwin-desktop-automation/SKILL.md` (the source of truth) and run `python3 scripts/sync_plugin_version.py` to copy it into the OpenCode plugin.
9. **If you changed `pyproject.toml [project].keywords` or a plugin manifest's `keywords`**: run `python3 scripts/check_docs_seo.py` to verify keyword alignment across manifests.
10. Open a pull request with a clear description of the changes

## Reporting Issues

- **Bug reports**: Use the [bug report template](https://github.com/isac322/agent-kwin/issues/new?template=bug_report.md) and include your agent-kwin version, OS, KDE Plasma version, and steps to reproduce
- **Feature requests**: Use the [feature request template](https://github.com/isac322/agent-kwin/issues/new?template=feature_request.md) with a clear use case description

## License

By contributing to agent-kwin, you agree that your contributions will be licensed under the [MIT License](LICENSE).
