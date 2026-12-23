# kwin-mcp Roadmap

## Purpose

This MCP server enables **AI agents to autonomously test and automate KDE Plasma 6 Wayland desktop GUIs** in two modes:
- **Virtual Session Mode (`session_start`)**: launches apps inside an isolated `dbus-run-session` + `kwin_wayland --virtual` compositor with no impact on the host desktop, enabling headless GUI testing and visual/functional feedback loops.
- **Live Session Mode (`session_connect`)**: attaches to a running KWin Wayland session (real desktop, container, or kiosk) to inspect the accessibility tree, capture screenshots, and inject input for collaborative live desktop automation.
---

## Architecture

```
Claude Code
  └── kwin-mcp (MCP server, 29 tools; kwin-mcp-cli exposes the same 29 commands)
        ├── Shared types and result models: models.py (one render() per result)
        ├── Environment management: dbus-run-session + kwin_wayland --virtual, or session_connect to a live KWin
        ├── Screen observation: KWin ScreenShot2 (Spectacle fallback) + AT-SPI2 with element refs
        ├── Window management: KWin scripting
        └── Input injection: KWin EIS D-Bus + libei
```

Triple isolation ensures no impact on the host desktop:
1. dbus-run-session → D-Bus session isolation
2. kwin_wayland --virtual → Display isolation
3. EIS (Emulated Input Server) → Input isolation (inside isolated session only)

---

## Milestones

### M0: Project Initialization ✅
- [x] Create uv-based project structure
- [x] pyproject.toml (dependencies, ruff, ty config)
- [x] ROADMAP.md, CLAUDE.md, README.md
- [x] Git initialization

### M1: Isolated Environment Management (`session.py`) ✅
- [x] Start/stop dbus-run-session + kwin_wayland --virtual
- [x] Auto-start AT-SPI daemon
- [x] Launch apps (auto-set env vars: QT_LINUX_ACCESSIBILITY_ALWAYS_ON, etc.)
- [x] Process tree cleanup
- **Done**: Verified kcalc running in isolated KWin

### M2: Screenshot Capture (`screenshot.py`) ✅
- [x] Screenshot capture from isolated session using spectacle CLI
- [x] PNG → base64 conversion
- [x] Return image via MCP tool
- **Done**: Verified capturing app screen from isolated session as 52KB+ PNG

### M3: AT-SPI2 Accessibility Tree (`accessibility.py`) ✅
- [x] Widget tree traversal via gi.repository.Atspi
- [x] Extract role, name, state, coordinates, size
- [x] Return as text format from MCP tool
- [x] Verify AT-SPI2 can access apps in isolated session
- **Done**: Fixed by running AT-SPI2 queries in subprocess with isolated session's D-Bus address

### M4: Input Injection (`input.py`) ✅
- [x] Obtain EIS fd via KWin's org.kde.KWin.EIS.RemoteDesktop D-Bus interface
- [x] EIS protocol handshake + device negotiation via libei (ctypes)
- [x] Absolute coordinate pointer: move, click (left/right/middle, single/double), scroll, drag
- [x] Keyboard: type text (US QWERTY evdev keycodes), key combos (Ctrl+C, etc.)
- **Done**: E2E tests confirmed keyboard input, mouse hover, right-click all produce visual changes
- **Technical history**: fake-input (removed in Plasma 6) → RemoteDesktop Portal (requires permission dialog) → KWin EIS direct connection (final)

### M5: MCP Server Integration (`server.py`) ✅
- [x] Register 10 tools and run MCP server
- [x] Register server in Claude Code settings (.mcp.json)
- [x] Full feedback loop test (launch → interact → observe semantics and pixels → verify cleanup)
- **Done**: MCP integration is covered through the installed server's real stdio transport and the reproducible Docker E2E suite

### M6: Extended Input Features for E2E Testing ✅
- [x] Fix `ei_device_start_emulating` argument count bug (2 → 3)
- [x] Modifier + Click (`mouse_click(modifiers=["ctrl"])`)
- [x] Long-Press (`mouse_click(hold_ms=1000)`)
- [x] Triple-Click (`mouse_click(triple=True)` or `click_count=3`)
- [x] Key Hold/Release separation (`keyboard_key_down`, `keyboard_key_up`)
- [x] Modifier + Drag (`mouse_drag(modifiers=["alt"])`)
- [x] Mouse Button Hold/Release separation (`mouse_button_down`, `mouse_button_up`)
- [x] Discrete Scroll (`mouse_scroll(discrete=True)`)
- [x] Smooth Scroll (`mouse_scroll(steps=5)`)
- [x] Drag waypoints (`mouse_drag(waypoints=[[x, y, dwell_ms], ...])`)
- [x] Drag button selection (`mouse_drag(button="right")`)
- [x] Clipboard read/write (`clipboard_get`, `clipboard_set` via wl-clipboard)
- [x] Wait-for-UI-State (`wait_for_element` — AT-SPI2 polling)
- [x] Touch basic input (`touch_tap`, `touch_swipe`)
- [x] Multi-touch gestures (`touch_pinch`, `touch_multi_swipe`)
- [x] IME / non-ASCII text input (`keyboard_type_unicode` via wtype/clipboard)
- [x] Window management (`launch_app`, `list_windows`, `focus_window`)
- [x] Generic D-Bus call (`dbus_call` via dbus-send)
- **Total tools**: 10 → 27

### M7: Session Enhancements for E2E Testing ✅
- [x] Expose restricted Wayland protocols (`KWIN_WAYLAND_NO_PERMISSION_CHECKS=1`)
- [x] App stdout/stderr capture (`AppInfo` + log file redirect + `read_app_log` tool)
- [x] Shell-aware command parsing (`shlex.split()` for proper quoting support)
- [x] Extra environment variables for `session_start` and `launch_app` (`env` parameter)
- [x] Wayland protocol diagnostics (`wayland_info` tool)
- **Total tools**: 27 → 29

### M8: Code Separation + AT-SPI2 Cleanup ✅
- [x] Extract `AutomationEngine` class from `server.py` into `core.py` (MCP-independent logic)
- [x] Slim down `server.py` to thin MCP wrappers delegating to `AutomationEngine`
- [x] Create `cli.py` — interactive REPL + pipe mode via `cmd.Cmd` for rapid testing
- [x] Add `kwin-mcp-cli` entry point to `pyproject.toml`
- [x] Verify and remove unnecessary `AT_SPI_BUS_ADDRESS` propagation chain (was not needed)
- [x] Confirm `ATSPI_DBUS_IMPLEMENTATION=dbus-daemon` is required (verified)
- [x] Reduce AT-SPI bus launcher sleep from 0.5s to 0.2s (verified)
- **Architecture**: `core.py` (AutomationEngine) ← `server.py` (MCP wrapper) + `cli.py` (CLI wrapper)

### M9: Home Directory Isolation ✅
- [x] Optional `isolate_home` parameter to create a temporary HOME with isolated XDG directories
- [x] `keep_home` parameter to preserve the isolated home after session stop
- [x] XDG Base Directory Specification compliance (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME`)
- [x] `XDG_RUNTIME_DIR` intentionally not isolated (Wayland socket resides there)
- [x] DRY `_xdg_isolation_env()` helper shared across `_build_env()`, `launch_app()`, and `_session_env()`
- **Goal**: Prevent apps in isolated sessions from reading/writing host user settings for reproducible and safe testing

### M10: AT-SPI2 Query Improvements + Stability ✅
- [x] `list_windows` shows per-window titles and `[active]`/`[focused]` state markers
- [x] `find_ui_elements` `states` parameter for AT-SPI2 state-based filtering (e.g. `["focused"]`)
- [x] `wait_for_element` `expected_states` parameter for waiting on state changes
- [x] `accessibility_tree` `role` parameter for role-based tree filtering (e.g. `"button"`)
- [x] `_run_atspi()` retry logic (1 retry with 0.5s delay) for transient AT-SPI2 bus failures
- **Goal**: Address feedback from E2E PoC testing — enable state-aware UI queries and improve AT-SPI2 reliability

### M11: Live Session Support (Real Desktop / Container Attachment) ✅
- [x] `SessionType` enum (`VIRTUAL` / `LIVE`) and `LiveSession` class in `session.py`
- [x] `session_connect` MCP tool and engine method for attaching to existing KWin sessions
- [x] Clipboard always enabled for live sessions (no `enable_clipboard` parameter needed)
- [x] `session_stop` disconnects without killing KWin or pre-existing apps on live sessions
- [x] `app_launch` supported on live sessions (subprocess with host env)
- [x] `--default-live-session` CLI/server flag to switch default session mode
- [x] Dynamic MCP tool descriptions based on session mode
- **Goal**: Support "share my screen" collaboration and container-based agent desktops ([#1](https://github.com/isac322/kwin-mcp/issues/1))

### M12: Pluggable CLI Backend (Auto-detect Alternatives)
- [ ] Research functionally equivalent alternatives for each external CLI (`wl-copy`/`wl-paste`, `wtype`, `spectacle`); `dbus_call` no longer needs `dbus-send`
- [ ] Implement auto-detection: discover available CLIs at runtime and select the best match
- [ ] Ensure all alternatives are functionally identical (no behavioral differences)
- [ ] Update `_INSTALL_HINTS` to suggest multiple options
- **Goal**: Users on non-KDE or minimal setups don't need to install KDE-specific tools if equivalent alternatives are already present
- **Note**: Applies to the Python package only. The Rust version (M15) speaks the clipboard, virtual-keyboard and D-Bus protocols itself and runs `spectacle` only as a screenshot fallback, so it has no CLI backends to choose between. The open items lapse if M15 retires the Python package.

### M13: Reproducible Installed MCP Docker E2E QA ✅
- [x] Add `scripts/run-e2e-docker.sh` as the supported local build, execution, cleanup, and artifact-collection path
- [x] Pin the Docker base-image digest and Debian package snapshot; build the project wheel and install locked MCP 1.x dependencies with hashes
- [x] Collect 99 tests across engine-level virtual sessions and installed-package MCP stdio sessions
- [x] Validate the exact schemas and wrappers for all 31 MCP tools over JSON-RPC stdio
- [x] Add test-owned nested Xvfb/KWin visual sessions with explicit X11 `scrot` capture and pixel-level oracles for cursor, repaint, state transition, and frame-burst behavior
- [x] Cover lifecycle ownership, errors, input-state reset, process and socket teardown, screenshot retention, and container cleanup
- [x] Retain `environment.json`, `junit.xml`, pytest output, PNG evidence, compositor/server/application logs, and failure diagnostics
- [x] Run native CI jobs on `ubuntu-26.04` amd64 and `ubuntu-26.04-arm` arm64 without privileged, GPU, or device flags
- [x] Keep the exact-virtual ScreenShot2 success case explicitly skipped because that backend does not return captures; verify its error path and prove screenshot success through nested X11 `scrot`
- **Done**: Code, MCP transport, GUI pixels, teardown, and retained provenance are exercised in one installed-package Docker run

### M14: 1.0 Tool Surface Redesign ✅
- [x] Replace the 0.11 tool set with 29 orthogonal tools, one per object and operation: `session_*`, `app_*`, `screen_capture`, `element_query`/`element_act`, `window_*`, `desktop_list`, `pointer_*`, `keyboard_*`, `touch_*`, `clipboard_*`, `dbus_call`, `wayland_list`
- [x] Shared argument types in `models.py` (`Target`, `Rect`, `Capture`, `Wait`, `Retention`, `KeyChord`, `Locator`, `ElementAddress`, `WindowSelector`), `outputSchema` + `structuredContent` on every tool, one text renderer shared by the server and `kwin-mcp-cli`
- [x] Element refs from `element_query`, usable as gesture targets and by `element_act`
- [x] Explicit held input (`pointer_hold`, `keyboard_hold`) reported on every result and released by `session_stop` and server exit
- [x] Live `window_close` with MCP form-elicitation consent and the `--live-consent {elicit,refuse}` flag
- [x] Removed tools and unknown arguments return errors that name the 1.0 replacement; CHANGELOG migration tables for every old tool and parameter
- [x] Version 1.0.0 with the `Development Status :: 5 - Production/Stable` classifier
- [x] Run the manual per-client schema smoke test (Claude Code, Codex, Gemini CLI and the other supported MCP clients) before tagging v1.0.0
- **Goal**: A stable, orthogonal tool API for AI agents; later incompatible tool changes need 2.0.0

### M15: Rust Rewrite (`agent-kwin`)
- [x] Port the 29 tools to `crates/agent-kwin` with the same names, arguments and results
- [x] Replace the helper programs and Python bindings with native D-Bus, Wayland, EIS, AT-SPI2 and X11 clients
- [x] One binary with an MCP server (`agent-kwin mcp`), a REPL (`agent-kwin repl`) and one-shot commands that share a session through a per-session daemon
- [x] Parity harness that runs the Python E2E suite against the binary and compares both servers' replies (`crates/agent-kwin/parity`)
- [x] The E2E suite runs against the binary in CI on every distribution and architecture
- [ ] Manual test by the owner on a real desktop
- [ ] Release under the new name
- [ ] Retire the Python package
- **Goal**: The same tools, for virtual and live sessions, without a Python environment or helper programs to install. Until the release, the Python package stays the published product
