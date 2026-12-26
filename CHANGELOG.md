# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.0.2] - 2026-12-26

kwin-mcp is now called agent-kwin, after the program it has shipped since 1.0. Existing installations and client configurations need no change.

### Added

- The PyPI package `agent-kwin`, with only the `agent-kwin` command: `uvx agent-kwin mcp` runs the MCP server. The package `kwin-mcp` gets the same releases and keeps the commands `agent-kwin`, `kwin-mcp` and `kwin-mcp-cli`. Install only one of the two into an environment.
- The npm package `@isac322/agent-kwin-opencode`, the OpenCode plugin. It registers the server as `agent-kwin`. `@isac322/kwin-mcp-opencode` gets the same releases and still registers it as `kwin-mcp`.
- GitHub releases have the binary for x86_64 and aarch64 Linux with glibc 2.39 or later, and `SHA256SUMS`. It needs neither Python nor uv.

### Changed

- The repository moved to [isac322/agent-kwin](https://github.com/isac322/agent-kwin). Old links redirect.
- The documentation registers the server as `agent-kwin`. The name of the server is part of the tool names in some clients, such as `mcp__kwin-mcp__pointer_click`, so change it in an existing configuration only together with your permission lists.

## [1.0.1] - 2026-12-26

Help for skills, instruction files and permission lists that still name the tools of 0.12.

### Added

- `agent-kwin migrate` finds tool names and arguments of 0.12 in the skills, instruction files and settings of Claude Code, Codex, Antigravity and OpenCode, in the current directory and in the home directory, and prints what replaces them. It changes no file. `agent-kwin migrate PATH...` searches other places, `--json` prints structured results, and `--guide` prints the migration guide. Without an installation: `uvx --from kwin-mcp agent-kwin migrate`.
- The MCP server offers the `migrate` skill with the MCP Skills extension: clients that support it, such as Claude Code 2.1.332 and OpenCode 2.6, show it as `kwin-mcp:migrate`. It has the tool and argument tables and tells the agent to ask before it changes your files. Other clients can read it as the resource `skill://migrate/SKILL.md`.
- The server `instructions` tell the agent to translate old tool names with that guide and to offer the update of the file.

## [1.0.0] - 2026-12-26

kwin-mcp is now a native program. The package installs `agent-kwin`, a Rust binary that is an MCP server, a REPL and a command-line tool, and that needs no Python bindings, compilers or helper programs. Clients that run `uvx kwin-mcp` or `kwin-mcp` need no configuration change.

It also replaces the 37-tool surface of 0.12 with 29 orthogonal MCP tools: one tool per object and operation (session, app, screen, element, window, desktop, pointer, keyboard, touch, clipboard, D-Bus, Wayland), shared argument types, typed structured output on every tool, and the same lossless text as before. **This is a breaking release.** It is a clean cutover with no aliases: 9 tool names are kept (all with changed parameters or outputs), 28 are removed and 20 are new. Calling a removed tool returns an error that names its 1.0 replacement, and an argument that no longer exists returns an error that names the new argument. The [tool migration table](#tool-migration-table) and the [parameter migration table](#parameter-migration-table) below map every old call.

### Added

- New tools: `session_info` (the current session, its backends, every launched app and the held input), `app_launch`, `app_log`, `screen_capture`, `element_query`, `element_act`, `window_list`, `desktop_list`, `window_focus`, `window_place`, `pointer_click`, `pointer_move`, `pointer_scroll`, `pointer_drag`, `pointer_hold`, `keyboard_press`, `keyboard_hold`, `clipboard_read`, `clipboard_write` and `wayland_list`. Nineteen of them replace removed tools; `session_info` is new.
- `agent-kwin`, the program behind the package: `agent-kwin mcp` is the MCP server (also `kwin-mcp`), and `agent-kwin repl` the REPL (also `kwin-mcp-cli`). See its [README](crates/agent-kwin/README.md).
- One-shot shell commands for every tool, such as `agent-kwin session start` and `agent-kwin pointer click 100,200`. A background daemon holds the session between commands, `--session NAME` or `AGENT_KWIN_SESSION` selects one of several sessions, and `--json` prints structured results.
- `agent-kwin session list` shows the sessions of the one-shot commands, `agent-kwin session stop --all` ends them, and `--idle-timeout 30m` on `session start` or `session connect` ends a session that no command uses.
- Prebuilt wheels for x86_64 and aarch64 Linux with glibc 2.39 or later. Other platforms build the source distribution, which needs Rust 1.89 or later.
- `session_start(output_count=1)` creates any positive number of virtual KWin outputs. `screen_width` and `screen_height` apply to each output; with multiple outputs, `session.screen` reports the KWin workspace union instead of one output's size.
- Element refs: every element that `element_query` returns carries a `ref` such as `e3.17`. Pass it as `target={ref}` to any pointer or touch tool (the pointer goes to the centre of the element's live rectangle plus an optional `dx`/`dy` offset) or as `element={ref}` to `element_act`. A ref stays valid until the session stops or the connection to the accessibility bus is lost; a stale ref is an error that says to re-run `element_query`.
- Elements report `app`, `window_id` (the KWin window id, usable as `window={id}`) and `child_count`; windows report `kind` (`normal`, `dialog`, `utility`, `popup`, `shell` or `other`), `closeable`, `moveable`, `resizeable`, `desktops` and `on_all_desktops`.
- `element_query(wait={until:"absent"})` waits for elements to disappear; `wait={until:"present"}` (the default) waits for them to appear.
- `pointer_drag(dwell_ms)` pauses at the drop target before releasing, for drop targets that need hover.
- `capture={delays_ms:[...]}` frame bursts are available on all 15 tools that change what is on screen: the five `pointer_*` tools, the three `keyboard_*` tools, the three `touch_*` tools, `element_act`, `window_focus`, `window_place` and `window_close`. `pointer_scroll`, the hold tools, `element_act` and the window tools are new to it.
- `wayland_list` returns the parsed protocol globals (`interface`, `version`, `name`) next to the raw lines in the format of `wayland-info`.
- `window_close` works on a live desktop: kwin-mcp asks the user to confirm through MCP form elicitation first (`agent-kwin wants to close window <id> (<app>) on your desktop. Unsaved work in that window may be lost.`). The result reports the outcome in `consent` and `refusal`. A client without form elicitation gets a non-error refusal. Virtual sessions close without asking.
- `--live-consent {elicit,refuse}` server flag: `elicit` (the default) asks as above; `refuse` never asks and refuses every live `window_close`, for headless clients.
- Every tool declares an MCP `outputSchema` and returns `structuredContent`; the text content is the same rendering that `kwin-mcp-cli` prints.
- `--screenshot-images` attaches an MCP `image` block for every frame of every tool that returns frames: `screen_capture` and all 15 `capture` carriers.
- MCP resources: `kwin://session`, `kwin://windows`, `kwin://desktops`, `kwin://apps/{pid}/log` (with PID completion) and `kwin://screenshots/{name}` (the PNG named by a frame's `uri`).
- Server `instructions` describe the session lifecycle, the coordinate space, the preferred order of targeting (`element_act`, then a ref target, then `{x, y}`, then `dbus_call`), held-input rules and the live-desktop untrusted-content warning. The server also publishes an icon.
- `element_query` results say what the search could not see, in the structured result and before the listing in the text: `unanswered` lists applications that did not answer, `depth_limit` counts the subtrees below `max_depth` that were not searched, and `warnings` names the roles to use when only `locator.role` kept elements from matching (#141, #162, #166).
- `keyboard_press` and `keyboard_hold` accept the key name `plus` for `+`, as in `"ctrl+plus"`. (#159)

### Changed

- The 9 kept tools take new parameters or return new outputs:
  - `session_start` takes `screen_width`, `screen_height`, `enable_clipboard`, `home`, `retention` and `output_count`, and no longer launches an app.
  - `session_connect` takes `dbus_address`, `wayland_display`, `enable_accessibility` and `retention`.
  - `session_stop` returns `stopped`, `kind`, `kept` and the input it `released`.
  - `keyboard_type` takes `text`, `method` (`keys` or `unicode`) and `capture`.
  - `touch_tap` takes `target` instead of coordinates.
  - `touch_swipe` takes `from`, `to` and `fingers`, and replaces the multi-finger swipe tool.
  - `touch_pinch` takes `center` instead of coordinates.
  - `window_close` takes a `window` selector and returns structured `consent` and `refusal` fields.
  - `dbus_call` returns a structured `{reply, signature}`.
- Every coordinate in and out of the server is a global logical pixel. Points are `{x, y}` objects (`target`, `from`, `to`, `center`), rectangles are `{x, y, width, height}` objects (`region`, `frame`), and key combinations are one `"ctrl+shift+t"` string everywhere (`keys`, `modifiers`).
- Tool errors have two lines: what failed, then a remedy the agent can copy. The text still starts with `Error executing tool <name>: `.
- Tool annotations are set per tool, with no worst-case merging: 8 tools are read-only, `pointer_move` and `window_focus` are non-destructive and idempotent, and `session_start` is non-destructive.
- The package version is 1.0.0 and the PyPI classifier is `Development Status :: 5 - Production/Stable`. Later incompatible tool changes will need 2.0.0.
- The system packages to install are KWin with its EIS plugin, `dbus-daemon`, `at-spi2-core`, the Qt Wayland plugin for Qt apps, and optionally Spectacle. An error about a missing program names its package.
- The environment variables are `AGENT_KWIN_ATSPI_DIRECT_START` and `AGENT_KWIN_X11_SCREENSHOT`. The `kwin-mcp` and `kwin-mcp-cli` commands still accept `KWIN_MCP_ATSPI_DIRECT_START` and `KWIN_MCP_X11_SCREENSHOT`.
- Temporary directories are named `/tmp/agent-kwin-*`, the MCP server reports the name `agent-kwin`, and the REPL prompt is `agent-kwin>`.
- `keyboard_type(method="unicode")` uses a built-in virtual-keyboard client before it falls back to the clipboard paste. The result still calls that route `wtype`.
- Locator queries, waits and strict actions reject unknown AT-SPI state names, with a spelling suggestion when available, instead of treating a typo as an element that does not match.
- The OpenCode plugin uses the V2 `Plugin.define` and `plugins` configuration and keeps existing user entries. OpenCode V1 is no longer supported.
- `session_stop` names each temporary path it could not remove in `warnings`, with the reason and what to do. One such path no longer keeps the rest, and the exit of the MCP server, the REPL and the session daemon tries again.
- Sound of a virtual session (`session_start`) stays in the session. It runs its own PipeWire, WirePlumber and pipewire-pulse with a silent output named `agent-kwin`; apps started with `app_launch` that use PipeWire, PulseAudio or ALSA's library (libasound) no longer play on the host's speakers, change its saved volumes, or listen to it. A program that opens the devices in `/dev/snd` itself is not stopped. Without `pipewire`, `wireplumber` (0.5+) or `pipewire-pulse` the session starts with a warning and has no sound. Pass `PULSE_SERVER`, `PIPEWIRE_REMOTE` or `ALSA_CONFIG_PATH` in `app_launch`'s `env` to use another server ([#133](https://github.com/isac322/agent-kwin/issues/133)).
- `session_info` warns when the session's sound server stopped.
- `element_query` without `max_depth` now searches 64 levels deep when the locator has `query`, `role` or `states`, the same depth as `element_act`. An empty or app-only locator still lists 15 levels, and an explicit `max_depth` always wins (#166).
- `keyboard_press` and `keyboard_hold` press shift for a shifted symbol: `"?"` is `"shift+/"`, `"!"` is `"shift+1"`, and `"ctrl+?"` is `"ctrl+shift+/"`. They used to send the unshifted key while reporting the symbol as pressed. While `keyboard_hold` holds shift, `keyboard_press("?")` is refused like `keyboard_press("shift+/")`. Letters still ignore case: `"A"` is `"a"`. (#159)
- On a live desktop, `keyboard_type(method="keys")`, `keyboard_press` and `keyboard_hold` refuse a character that the active keyboard layout has no key for, before sending anything. A shortcut letter such as the `c` of `"ctrl+c"` may come from another configured layout. (#165)
- `dbus_call` prints the `(reply signature '…')` line before the reply instead of after it, so a string reply cannot imitate it.

#### Behavior changes

These changes are intentional. Each one keeps the capability; only the call shape or the edge behavior changes.

1. **Tool names: 37 become 29.** The 37 tools shipped in 0.12.0 include `virtual_desktops` and `window_set_desktop`: 9 kept, 28 removed, 20 new. There are no aliases. A removed tool returns `Unknown tool: <name>. Removed in kwin-mcp 1.0; use <replacement>.`
2. **`session_start` no longer launches an app.** Call `session_start`, then `app_launch(command, env)`. A failed `app_launch` leaves the session running, and its error says to call `session_stop` to roll back.
3. **One retention type.** `session_start` and `session_connect` take `retention={artifacts, home}` instead of `keep_screenshots`/`keep_home`, and `session_start(home="isolated")` replaces `isolate_home=true`. `retention.home` requires `home="isolated"`, and `session_connect` rejects it.
4. **One window pool.** `window_list`, `window_focus`, `window_place` and `window_close` select from every window KWin lists, shell surfaces, dialogs and popups included. A name lookup (`app_id`, `caption`) must match exactly one window instead of taking the first match, and an ambiguous match is an error listing the candidate ids with their `kind`. `window_list()` without a filter lists every window; `window_list(filter={kind:["normal"]})` gives the normal-window list.
5. **One element query.** `element_query(locator, max_depth, wait)` replaces the tree, search, wait and application-list tools. Every `locator` field (`app`, `query`, `role`, `states`) combines with every other, and the search depth is configurable. Applications without children are listed too (`child_count: 0`).
6. **Frame failures are warnings.** When a frame capture fails after the action already happened, the result lists it in `warnings` instead of failing the call.
7. **`capture` on more tools.** `pointer_scroll`, `pointer_hold`, `keyboard_hold`, `element_act` and the window tools accept `capture`.
8. **One typing tool.** `keyboard_type(text, method="unicode")` replaces the Unicode typing tool; `method="keys"` (the default) keeps US-QWERTY key events.
9. **Enum parameters instead of booleans.** `pointer_click(count=2|3)` replaces `double`/`triple`, `pointer_scroll(axis="horizontal")` replaces `horizontal`, `pointer_scroll(unit="detent")` replaces `discrete` (`unit="smooth_step"` is 15 px per unit), and modifier lists become one `modifiers="ctrl+shift"` string.
10. **Additions shipped with the cutover.** Element refs; `window_id`, `child_count` and `app` on elements; `kind`, `closeable` and `desktops` on windows; `wait.until="absent"`; `session_info`; parsed Wayland globals; `pointer_drag(dwell_ms)`; and the list of available actions in the `element_act` error when no element exposes the requested action.
11. **Window fields and close outcomes.** A window's application is `app_id` (it was `app`). `window_close` reports `consent` (`not_required`, `accepted`, `not_confirmed`, `declined`, `cancelled` or `unsupported`) and `refusal` (`no_window`, `not_closeable` or `no_consent`) next to the same texts as before. A `cancelled` prompt says the confirmation was dismissed or never shown and points to the app's own UI. Headless clients such as `claude -p` cancel every prompt, and in our runs the agent then declined to close the window another way; run them with `--live-consent refuse`, which returns the 0.11 refusal and its pointer to the app's own UI (the agent then closed the window with a shortcut in 4 of 4 runs).
12. **No ydotool banner.** `session_connect` no longer prints the ydotool fallback note; that fallback was never implemented.
13. **Held input is idempotent.** `pointer_hold(phase="press")` or `keyboard_hold(phase="press")` on a control that is already held sends no event. `release` always sends the release. A gesture that would press or release a held control is refused before it sends anything, and the error names the release call.
14. **Hold tools.** `pointer_hold(phase)` and `keyboard_hold(phase)` replace the separate mouse-button and key down/up tools.
15. **Element text format.** The element list text always uses the tree format (depth indentation, role, name, states, rectangle). A call with an empty locator keeps the `# Accessibility Tree (N elements)` header; a call with filters starts with `Found N elements matching <filters>:`. Search results therefore gain indentation and states.
16. **Structured outputs replace plain text.** `clipboard_read` returns `{text}`, `window_list(filter={active:true})` returns a typed window, and a desktop-list failure is a tool error instead of an `error` field.
17. **Bounds.** No numeric parameter gained a lower bound: `hold_ms`, `steps`, `duration_ms`, `timeout_ms`, `poll_interval_ms`, `dwell_ms` and the pinch distances accept the same values as before, and `max_depth <= 0` still means application nodes only.
18. **`pointer_move` refuses while a mouse button is held.** A manual drag is now `pointer_hold(phase="press")`, then `pointer_hold(phase="move")` for each point, then `pointer_hold(phase="release")`. The refusal says `use pointer_hold(phase='move', button, target) to move a held button`. In exchange, `pointer_move` is a pure hover that clients can auto-approve.
19. **Window selectors match every window kind by default.** Name lookups also see dialogs, utilities, popups and shell surfaces, so they can become ambiguous while an application shows a menu or a dialog. The ambiguity error lists every candidate with its id, `app_id`, caption and `kind`, and suggests `add kind:["normal"] or use id`.
20. **Renamed references in close texts.** The `window_close` texts that pointed to the old geometry tool now point to `window_list`. The consent behavior is unchanged.
21. **Unknown arguments are rejected.** 0.11 silently ignored an argument it did not know. 1.0 returns an error that names the replacement for a removed argument (for example `screenshot_after_ms` → `capture={delays_ms:[...]}`) or the closest valid argument, so an old call fails loudly instead of running with a different effect.
22. **One no-session text and one no-input text.** Every tool that needs a session says `No session running.` and `Call session_start (virtual) or session_connect (live desktop).`; every input tool without a working KWin EIS backend says `No input backend (KWin EIS unavailable); install kwin-common or reconnect.`
23. **`keyboard_type` refuses text that needs a held key.** For example, typing `A` while `keyboard_hold` holds `shift` is refused instead of releasing your `shift` in the middle of the text. Release the key with `keyboard_hold(phase="release")` first.
24. **Held input survives an EIS device replacement.** When KWin replaces its EIS pointer or keyboard device (an output or keyboard-layout change) while kwin-mcp holds a button or key, the app never receives a release for it, so it stays held and the next result warns `KWin replaced the EIS <role> device: held <controls> stays pressed`. A held button keeps dragging; for a held key KWin resets its modifier state, so the warning adds that new keys no longer see it as a modifier. Reporting sends no input, so `session_info` stays read-only. The release from `pointer_hold`/`keyboard_hold(phase="release")`, `session_stop` or server exit goes through the replacement device and reaches the app on KWin 6.3.6 and 6.7.5 alike.
25. **A window selector matches all its fields.** 0.12's `window_id` took precedence over `app_name`; `window={id, app_id}` selects a window only if both match.
26. **`|` separates action names.** `element_act(action="Press|click")` tries one name after the other, so an action whose own name contains `|` cannot be named. An empty `modifiers` text means none, and so does an empty field of a window selector.
27. **Small results changed.** A `dbus_call` without a reply value prints `(no reply)` instead of an empty text. `keyboard_type(method="unicode")` with an empty text succeeds and sends nothing instead of failing after Ctrl+V. `true` and `false` are no longer accepted as numbers. `pointer_scroll(delta=0)` still moves the pointer.
28. **Result texts.** Beyond the renamed tools, results say more: how `keyboard_type` sent the text (`Route: ...`), the resource of the app's log (`Log resource: ...`), a header line in `app_log`, `NOT SATISFIED: ...` for a wait that timed out, `Still held: ...` while input is held, and the button and duration of a gesture. `session_start` lists the screen, directories, retention, clipboard and D-Bus address, a capture has an `Image: ...` line, and a satisfied wait says `Wait satisfied (until=...) after N ms`.

### Fixed

- Element coordinates are withheld when AT-SPI does not report both `visible` and `showing`, or when the matched KWin window is on another virtual desktop or another activity (#204). Such elements keep their refs and actions.
- ScreenShot2 captures show the area outside every output as transparent instead of undefined pixels.
- `app_launch` refuses a NUL byte in the command or an env value, and an env name that is empty or contains `=` or NUL, with an error that names the field.
- The error of a failed `session_start` contains at most the last 4096 bytes of the session's stderr. It used to contain all of it, however long. (#182)
- Several virtual sessions of one user no longer replace each other's accessibility bus socket.
- `session_stop` and every exit no longer delete the user's files through a mount (such as `sshfs`, `bindfs` or a bind mount) that an app left in the isolated home. The home stays, and `session_stop` says in `warnings` what to unmount.
- `session_stop` and every exit now remove an isolated home in which an app left read-only or inaccessible directories, such as Go's module cache. Links out of the home keep their target untouched.
- `session_stop` and every exit now remove an isolated home in which an app left directories nested thousands of levels deep. ([#215](https://github.com/isac322/agent-kwin/issues/215))
- `session_stop` and every exit no longer wait 25 s for a KWin that hangs.
- A virtual session no longer takes over the host's Flatpak document portal, which kept Flatpak apps from starting, and no longer reads or overwrites the host's saved portal permissions. Services that the session's bus activates run with their own runtime directory and, with `home="host"`, their own data directory; portals and gvfs now also work inside the session ([#132](https://github.com/isac322/agent-kwin/issues/132)).
- An application whose main thread is busy no longer reads as gone. An `element_query` wait with `until="absent"` is not satisfied while an application in scope does not answer, a strict `element_act` is refused with "did not answer", and a ref into the application stays valid instead of being reported as stale. With `locator.app`, a silent application goes by its last known name, so one hung application does not block work on others (#162).
- `element_query` and strict `element_act` find an application again after the accessibility registry dropped it for not answering (seen with at-spi2-core 2.60 after about 40 s).
- A strict `element_act` is refused when a part of an application cannot be read. It used to take the unreadable part for empty and could act on one of several matches.
- `element_query` finds applications again after the desktop's accessibility bus restarted during a session.
- An `element_query` wait for a present element goes on for up to 1 s while the matches are showing but none of them has a size yet, as on a page that is still loading. The result then usually has a position to click. A wait that starts while the window is still opening can return a match without one. (#210)
- `element_act` refuses a strict locator that names no element (`{}` or only `app`), as 0.12 refused an empty query. (#197)
- `element_act` no longer loses a press on a button that still shows the last one. Qt buttons act 100 ms after `Press` and GTK 4 buttons 250 ms after `click`, and they ignore a press before that, so quick calls reported `Invoked` for presses that never ran. Another press on the same element now waits for that time. (#218)
- An application that stops answering costs an `element_query` one call timeout (0.8 s) instead of up to 30 s, and no longer invalidates every ref. A wait is not held up beyond its `timeout_ms` by an application that is silent from its start.
- `keyboard_type(method="keys")`, `keyboard_press` and `keyboard_hold` press the right keys on a live desktop (`session_connect`) whose keyboard layout is not US. They sent the keys of the US layout and reported success, so `/` arrived as `-` on a Spanish layout and `ctrl+a` as `ctrl+q` on a French one. The active layout is read at each call, and `keyboard_type` stops with an error that says how much was typed if the layout changes meanwhile. A client without `libxkbcommon` gets an error that names the package to install. (#165)
- `keyboard_hold(phase="release")` releases the keys that were pressed even if the keyboard layout changed since. (#165)
- Ctrl, Alt, Shift and Super are pressed on the key that the live desktop's keyboard options put them on, such as `ctrl:swapcaps`. `keyboard_press("ctrl+a")` used to press Caps Lock there and report success. A modifier that the layout has on no key is refused. (#202)
- Key combinations sent in quick succession, such as `ctrl+shift+g`, rarely lose a modifier any more while an input method such as Plasma Keyboard answers KWin late. Each modifier now waits up to 250 ms for KWin to report the previous one. (#208)
- `keyboard_type(method="unicode")` pastes with Shift+Insert when the keyboard layout has no usable V key, such as on a desktop with only a Russian layout. It used to fail there, and on Dvorak, where Ctrl+V now uses the right key. In terminals, which paste another selection on that chord, it fails with an error instead. (#165)
- `pointer_scroll` refuses a `delta` of more than 559240 units per step. KWin cannot take it, and scrolled the other way while the tool reported success. (#176)
- A target whose `dx` or `dy` is near the 64-bit limit is refused. The pointer went to the other end of the range. (#207)
- `touch_swipe` refuses more than 16 `fingers`. KWin takes no more and closed the input connection, and a huge number used up the memory. (#201)
- A button or key that a gesture such as `pointer_drag` presses is released in the app even if an output or keyboard layout changes during the gesture. The app used to get the release only with the next click. (#205)
- Apps of a session start when the server inherited `WAYLAND_SOCKET`. They got the variable too, and it wins over `WAYLAND_DISPLAY`. (#188)
- `session_start` works when `XDG_RUNTIME_DIR` is unset: the whole session uses `/run/user/UID`. If that does not exist either, the error says so. (#189)
- An `element_query` wait that the client cancels ends at once. It used to block the next call until its timeout. (#213)
- The wheel and the sdist contain the licence notices of the Rust crates in the program, in `THIRD-PARTY-LICENSES.txt`. (#212)
- When the server ends while `keyboard_type` types, it stops between two keys and releases them. The old server typed on and could leave Shift down or crash KWin. (#195)
- The hint for a removed argument names only arguments that the tool has. (#180)
- `session_stop` removes the `kwin-xwayland-eis-socket.PID` files that a crashed or killed KWin leaves in `XDG_RUNTIME_DIR`.
- Clients that use `keyboard_type(method="unicode")` on one desktop at the same time take turns. They pasted each other's texts or lost their own while reporting success, and the old clipboard did not come back. A call that waits for 30 s fails and types nothing. (#206)
- `session_stop` of a client that switched accessibility on (`session_connect(enable_accessibility=true)`) leaves it on while another client that asked for it is connected. The last one switches it off, also for a client that was killed. (#175)
- `app_log` reads only the end of the log for `last_n_lines`. With `last_n_lines=0`, a log over 10 MB is cut to its end, and the text says how many bytes are left out. It used to read all of it, and a large log could use up the memory. (#203)

### Security

- Names chosen by apps can no longer pass for the server's own output. `element_query`, `element_act`, `window_list`, `window_focus`, `window_place`, `window_close` and `desktop_list` used to print element names, roles, action names, application names, app ids, window captions, desktop names and AT-SPI error texts as they came, so a line break or a quote could fake another element, ref or window in the text. Quotes, backslashes, control characters, line separators and bidirectional controls in them are now escaped (`"Save \"draft\""`), and a role, action or app id that contains such a character or a delimiter is printed in quotes. The same applies to `dbus_call` errors and to the question `window_close` asks on a live desktop. Ordinary names look as before, and `structuredContent` is unchanged. App logs, clipboard text and `dbus_call` string replies stay verbatim.

### Removed

- 28 tool names, each replaced by a 1.0 call (see the table below): `screenshot`, `accessibility_tree`, `find_ui_elements`, `wait_for_element`, `list_windows`, `invoke_ui_action`, `mouse_click`, `mouse_move`, `mouse_scroll`, `mouse_drag`, `mouse_button_down`, `mouse_button_up`, `keyboard_type_unicode`, `keyboard_key`, `keyboard_key_down`, `keyboard_key_up`, `touch_multi_swipe`, `clipboard_get`, `clipboard_set`, `launch_app`, `read_app_log`, `focus_window`, `window_geometry`, `active_window`, `window_set_geometry`, `window_set_desktop`, `virtual_desktops` and `wayland_info`.
- The Python implementation. There is no `kwin_mcp` module any more, so `import kwin_mcp` and `python -m kwin_mcp` fail; run `kwin-mcp`, which is installed next to that `python`.
- The dependencies on `mcp`, PyGObject, dbus-python and Pillow, on `libei`, and on the programs `wl-clipboard`, `wtype`, `wayland-utils`, `dbus-send`, `scrot` and `xdotool`.

#### Tool migration table

Every tool name of 0.11 and 0.12, with the 1.0 call that does the same thing. `{x,y}` is a point in global logical pixels; any `target` also accepts `{ref, dx, dy}` from `element_query`.

**Capabilities carried forward from 0.12.0 and PR #111.** 0.12.0 shipped `virtual_desktops` and `window_set_desktop` (37 tools total), `invoke_ui_action(exact_name, spoken_name, fallback_action_names)`, and `KWIN_MCP_ATSPI_DIRECT_START=1`. The desktop tools become `desktop_list` and `window_place(window={id}, desktop)`. The direct AT-SPI startup opt-in for virtual sessions is now `AGENT_KWIN_ATSPI_DIRECT_START=1`; the `kwin-mcp` and `kwin-mcp-cli` commands accept both names.

Use `Locator(match="substring"|"exact"|"spoken")` in `element_query(locator=...)`, including its `wait`, or `element_act(element={strict: ...})`. `"substring"` preserves the default case-insensitive search over name, role, and description. `"exact"` replaces `exact_name=true`: names only, equal after case folding and whitespace collapsing, with punctuation significant. `"spoken"` replaces `spoken_name=true`: names only, NFC and case folding, normalized whitespace, and trailing `. , ! ? ; : …` ignored; a multi-word query can also match a joined label (`save as` matches `SaveAs`). Other punctuation remains significant, and this is not fuzzy matching. The enum makes exact and spoken matching mutually exclusive.

`element_act(action="Press|click")` replaces `action_name` plus `fallback_action_names`: `"|"`-separated fallback names prefer `Press`, then `click`. Each matching element counts once even if it exposes multiple requested actions; distinct matching elements remain ambiguous. The result's `action` names the action actually dispatched, and fallback selection never retries an already dispatched action.

PR #111, merged after 0.12.0, added typed `active_window` structured output. Use `window_list(filter={active:true})` for the same single-query observation, including dialogs and other window kinds; it returns a typed window list (empty when none is active), rather than the old `{window: object|null}` wrapper. A failed query or missing session remains a tool error.

| 0.11 / 0.12 tool | 1.0 call |
|---|---|
| `session_start` | `session_start(screen_width, screen_height, enable_clipboard, home, retention)`, then `app_launch(command, env)` |
| `session_connect` | `session_connect(dbus_address, wayland_display, enable_accessibility, retention)` |
| `session_stop` | `session_stop()` |
| `screenshot` | `screen_capture(region, max_edge, include_cursor)` |
| `accessibility_tree` | `element_query(locator={app, role}, max_depth)` |
| `find_ui_elements` | `element_query(locator={query, app, states})` |
| `wait_for_element` | `element_query(locator={query, app, states}, wait={timeout_ms, poll_interval_ms})` |
| `list_windows` | `element_query(max_depth=1)` |
| `invoke_ui_action` | `element_act(element={strict:{query, app, match}}, action)` |
| `mouse_click` | `pointer_click(target={x,y}, button, count, modifiers, hold_ms, capture)` |
| `mouse_move` | `pointer_move(target={x,y}, capture)` |
| `mouse_scroll` | `pointer_scroll(target={x,y}, delta, axis, unit, steps)` |
| `mouse_drag` | `pointer_drag(from={x,y}, to={x,y}, button, modifiers, waypoints, dwell_ms, capture)` |
| `mouse_button_down` | `pointer_hold(phase='press', button, target={x,y})` |
| `mouse_button_up` | `pointer_hold(phase='release', button, target={x,y})` |
| `keyboard_type` | `keyboard_type(text, method='keys', capture)` |
| `keyboard_type_unicode` | `keyboard_type(text, method='unicode', capture)` |
| `keyboard_key` | `keyboard_press(keys, capture)` |
| `keyboard_key_down` | `keyboard_hold(phase='press', keys)` |
| `keyboard_key_up` | `keyboard_hold(phase='release', keys)` |
| `touch_tap` | `touch_tap(target={x,y}, hold_ms, capture)` |
| `touch_swipe` | `touch_swipe(from={x,y}, to={x,y}, fingers=1, duration_ms, capture)` |
| `touch_pinch` | `touch_pinch(center={x,y}, start_distance, end_distance, duration_ms, capture)` |
| `touch_multi_swipe` | `touch_swipe(from={x,y}, to={x,y}, fingers=3, duration_ms, capture)` |
| `clipboard_get` | `clipboard_read()` |
| `clipboard_set` | `clipboard_write(text)` |
| `launch_app` | `app_launch(command, env)` |
| `read_app_log` | `app_log(pid, last_n_lines)` |
| `focus_window` | `window_focus(window={id} or {app_id, caption})` |
| `window_geometry` | `window_list(filter={app_id} or {id})` |
| `active_window` | `window_list(filter={active:true})` |
| `window_set_geometry` | `window_place(window={id}, frame={x, y, width, height})` |
| `window_close` | `window_close(window={id}, capture)` |
| `virtual_desktops` (PR #103) | `desktop_list()` |
| `window_set_desktop` (PR #103) | `window_place(window={id}, desktop)` |
| `dbus_call` | `dbus_call(service, path, interface, method, args)` |
| `wayland_info` | `wayland_list(filter)` |

#### Parameter migration table

Every 0.11 or 0.12 parameter that was removed or renamed. Parameters not listed keep their name and meaning.

| 0.11 / 0.12 tool | 0.11 / 0.12 parameter | 1.0 replacement |
|---|---|---|
| `session_start` | `app_command` | `app_launch(command)` after `session_start` |
| `session_start` | `env` | `app_launch(command, env)` |
| `session_start` | `keep_screenshots` | `retention={artifacts:true}` |
| `session_start` | `isolate_home` | `home='isolated'` |
| `session_start` | `keep_home` | `home='isolated'` with `retention={home:true}` |
| `session_connect` | `keep_screenshots` | `retention={artifacts:true}` |
| `screenshot` | `region` | `region={x, y, width, height}` (was a `[x, y, width, height]` list) |
| `accessibility_tree` | `app_name` | `locator={app}` |
| `accessibility_tree` | `role` | `locator={role}` |
| `find_ui_elements` | `query` | `locator={query}` |
| `find_ui_elements` | `app_name` | `locator={app}` |
| `find_ui_elements` | `states` | `locator={states}` |
| `wait_for_element` | `query` | `locator={query}` |
| `wait_for_element` | `app_name` | `locator={app}` |
| `wait_for_element` | `expected_states` | `locator={states}` |
| `wait_for_element` | `timeout_ms` | `wait={timeout_ms}` |
| `wait_for_element` | `poll_interval_ms` | `wait={poll_interval_ms}` |
| `invoke_ui_action` | `query` | `element={strict:{query}}` |
| `invoke_ui_action` | `app_name` | `element={strict:{app}}` |
| `invoke_ui_action` | `action_name` | `action` |
| `invoke_ui_action` | `exact_name` | `element={strict:{query, match:"exact"}}` |
| `invoke_ui_action` | `spoken_name` | `element={strict:{query, match:"spoken"}}` |
| `invoke_ui_action` | `fallback_action_names` | `action="Press\|click"` |
| `mouse_click` | `x`, `y` | `target={x,y}` |
| `mouse_click` | `double`, `triple` | `count=2` or `count=3` |
| `mouse_click` | `modifiers` | `modifiers='ctrl+shift'` (was a list) |
| `mouse_click` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `mouse_move` | `x`, `y` | `target={x,y}` |
| `mouse_move` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `mouse_scroll` | `x`, `y` | `target={x,y}` |
| `mouse_scroll` | `horizontal` | `axis='horizontal'` |
| `mouse_scroll` | `discrete` | `unit='detent'` (`false` is `unit='smooth_step'`) |
| `mouse_drag` | `from_x`, `from_y` | `from={x,y}` |
| `mouse_drag` | `to_x`, `to_y` | `to={x,y}` |
| `mouse_drag` | `modifiers` | `modifiers='ctrl'` (was a list) |
| `mouse_drag` | `waypoints` | `waypoints=[{x, y, dwell_ms}]` (was `[[x, y, dwell_ms]]`) |
| `mouse_drag` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `mouse_button_down` | `x`, `y` | `target={x,y}` |
| `mouse_button_up` | `x`, `y` | `target={x,y}` |
| `keyboard_type` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `keyboard_type_unicode` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `keyboard_key` | `key` | `keys` |
| `keyboard_key` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `keyboard_key_down` | `key` | `keys` |
| `keyboard_key_up` | `key` | `keys` |
| `touch_tap` | `x`, `y` | `target={x,y}` |
| `touch_tap` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `touch_swipe` | `from_x`, `from_y` | `from={x,y}` |
| `touch_swipe` | `to_x`, `to_y` | `to={x,y}` |
| `touch_swipe` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `touch_pinch` | `center_x`, `center_y` | `center={x,y}` |
| `touch_pinch` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `touch_multi_swipe` | `from_x`, `from_y` | `from={x,y}` |
| `touch_multi_swipe` | `to_x`, `to_y` | `to={x,y}` |
| `touch_multi_swipe` | `fingers` | `fingers` (the default is now 1; pass `fingers=3` for the old default) |
| `touch_multi_swipe` | `screenshot_after_ms` | `capture={delays_ms:[...]}` |
| `focus_window` | `window_id` | `window={id}` |
| `focus_window` | `app_name` | `window={app_id}` (or `window={caption}`) |
| `window_geometry` | `window_id` | `filter={id}` |
| `window_geometry` | `app_name` | `filter={app_id}` |
| `window_set_geometry` | `window_id` | `window={id}` |
| `window_set_geometry` | `x`, `y`, `width`, `height` | `frame={x, y, width, height}` (omitted fields keep their value) |
| `window_close` | `window_id` | `window={id}` |
| `window_set_desktop` | `window_id` | `window={id}` |
| `window_set_desktop` | `desktop_id` | `desktop=<id from desktop_list>` |
| `wayland_info` | `filter_protocol` | `filter` |

## [0.12.0] - 2026-10-15

### Added

- Added `virtual_desktops` and `window_set_desktop`, bringing the server to 37 tools. `virtual_desktops` (read-only) lists KWin's virtual desktops in order, each with its stable id, name, and whether it is the current desktop. `window_set_desktop` (destructive, idempotent) assigns a window, addressed by the exact KWin id from `window_geometry`, to only the desktop with the exact id from `virtual_desktops`; there is no app-name or position fallback. The operation does not explicitly select the current desktop or activate the window, and a window on all desktops ends up on only the requested one. Preflight refuses requests that would move related windows (transients or modal main windows) KWin scripting can enumerate at request time, and requests while an X11 group transient exists. Linked but unpainted or unlisted children may follow their parent, and KWin may switch the current desktop when they first appear. Both tools return structured content. `window_set_desktop` reports previous desktops (so they can be restored), membership observed by a separate KWin query, and `applied` verifying only the selected window's observed membership. The current desktop ids before and after are point-in-time observations, not future desktop or focus guarantees. Missing or unknown ids, a refused request, a failed `virtual_desktops` query, and a request whose result did not come back are tool errors; a readback that cannot observe the window is reported in `observation_error`, since the window may already have moved.
- `invoke_ui_action` gains two optional parameters. Omitting both keeps the existing behaviour exactly: the same substring matching, the same per-action-index candidate counting, the same request shape, and the same messages. `exact_name=true` matches the query against element names only, equal after case-folding and collapsing whitespace (punctuation still counts), instead of as a substring of the name, role, or description, so a query can no longer select a different control whose label merely contains it. `fallback_action_names` lists further action names an element may expose instead of `action_name`, for example `["click"]` for GTK buttons next to Qt's `Press`: `action_name` is preferred first, then `fallback_action_names` in order. When either option is used, each element counts as one candidate however many of these actions it exposes, and two distinct matching elements always count as two, so they stay ambiguous even when one exposes `Press` and the other `click`. Name matching, action choice, and invocation happen in one discovery walk with the existing fail-closed rules for ambiguity, unreadable nodes, and the depth limit. Blank queries or action names and invalid option values are tool errors raised before the session lookup, and an empty normalized `exact_name` query never matches unnamed elements.
- `KWIN_MCP_ATSPI_DIRECT_START=1` adds an opt-in direct AT-SPI2 startup path for virtual sessions when normal D-Bus activation fails, including the denial reported under Fedora's SELinux policy ([fedora-selinux/selinux-policy#3385](https://github.com/fedora-selinux/selinux-policy/issues/3385)). Only the exact value `1` in the server environment enables it; it is never enabled automatically or by an application's `env` argument.
  - Service-file lookup runs only after activation fails, in an owned private-session child, never in the server or on the healthy activation path. It finds the named services under operator-trusted `XDG_DATA_DIRS` roots (default `/usr/local/share:/usr/share`) and parses `Exec=` as dbus-daemon does; those roots need not mirror every D-Bus activation root.
  - Both commands are validated before the launcher executes. The registry revalidates its service file at its own startup, and a file that has become invalid triggers rollback. Acquisition retains the 128 KiB content limit and file-descriptor guards. Missing or nonregular candidates and existing invalid-path/link cases are skipped; malformed, unreadable, or oversized regular files and inaccessible metadata, paths, or roots stop direct startup.
  - Failure reports a `Warning:` and lets KWin continue. Launcher and registry rollback shares a 3-second TERM grace and a 2-second KILL grace, targeting the wrapper's owned Bash jobs. Child-only lookup bounds the caller's wait for stalled NFS/FUSE metadata or reads, not kernel process disappearance during uninterruptible I/O; descendants may remain in the session group until `session_stop`. Normal D-Bus activation and the 60-second session-start watchdog are unchanged.
  - The internal, standard-library-only helper runs the installed `dbus_service_file.py` with the server's existing `sys.executable -I -S`, then `os.execv`. It rejects implicit `PATH` lookup, shell builtins, function evaluation, and `ENOEXEC` shell fallback while preserving explicit interpreter commands such as `/bin/sh -c` and valid `#!` scripts. No installation step or MCP tool is added.
  - Direct processes retain the same user, private bus, session process group, environment, and inherited server working directory. They start from the server's SELinux domain rather than through D-Bus service activation, which can mean less confinement. The opt-in does not modify SELinux policy or sandbox programs that escape the session group; SELinux-enforcing Fedora behavior is not verified by simulated activation-denial tests.
- `invoke_ui_action` gains `spoken_name`, a deterministic accessible-name matching mode for spoken labels. It matches element names only (not role or description): it ignores case (Unicode NFC and case folding, no compatibility normalisation), normalises whitespace, and tolerates a trailing run of `. , ! ? ; : …`, while all other punctuation, including internal and leading punctuation, stays significant. The same normalised words match, and a multi-word query also matches the same words joined into one label (`save as` matches `SaveAs`), but a one-word query is never split to match a multi-word label. Every matching element that exposes a requested action is a candidate, so labels that differ only in case, whitespace, trailing punctuation, or joined spelling are refused as ambiguous instead of told apart. It is not fuzzy matching, cannot be combined with `exact_name`, and a query with no name left after normalisation (for example `...`) is refused before the session lookup. The candidate and action rules are those of `exact_name`, and omitting `spoken_name` leaves default and `exact_name` requests and behaviour unchanged.

### Fixed

- Direct AT-SPI service-file parsing rejects embedded NUL bytes anywhere in the file, including ignored comments and localized entries, matching dbus-daemon's rejection.
- Expanded the bounded CI budget for the full virtual KWin E2E suite to a 30-minute test deadline and a 40-minute job deadline to avoid premature cutoff.
- `window_set_desktop` no longer rejects an idempotent assignment because a related window is on another desktop, or a move whose propagation stops at a related window already on exactly the target desktop. Requests that would change enumerated related windows remain refused, as do requests while an unsupported X11 group transient exists.
- `kwin-mcp-cli` turned any unrecognized boolean `key=value` literal into false, so a mistyped `invoke_ui_action` `exact_name=banana` silently fell back to substring matching. Boolean arguments now accept only `true`/`false`, `yes`/`no`, and `1`/`0` (in any case); any other value is a one-line `Error:` before the session is looked up or the tool runs.

## [0.11.0] - 2026-10-12

### Added

- Added `window_set_geometry`, which moves and/or resizes exactly one window using the stable KWin id returned by `window_geometry`. Callers may change any subset of x, y, width, and height; at least one field is required, each field must be an integer within the full signed 32-bit range (-2147483648 to 2147483647), and width/height must be positive and at most the KWin workspace width/height, so the KWin script refuses an oversized request without changing the window (start the session with a larger screen for bigger windows); the current frame of an already larger window is never checked. The result's `before:` line is the frame KWin reported immediately before the request. The tool re-queries KWin after the request and reports the compositor-observed frame geometry, naming any field the client has not applied yet, or `observed: window no longer exists (it closed or its client exited)` when the window went away before the readback. Invalid arguments, an unknown window id, and a failed KWin request are MCP tool errors.
- Added `invoke_ui_action`, which invokes a native AT-SPI action without pointer coordinates. The element query matches name, role, or description case-insensitively, with an optional application filter, and the requested action name is matched exactly apart from case. The action runs only when exactly one eligible element is found; ambiguous matches fail closed, and state-changing actions are not automatically retried. When discovery is incomplete (an unreadable element or subtree, or a tree deeper than 64 levels), the refusal names the application and, without `app_name`, suggests setting `app_name` to search only the target application. When the application does not confirm a dispatched action, the result says the action was sent but not confirmed and may have run, so check the UI before retrying; when the request times out or the AT-SPI worker fails, the tool error warns that the action may still have run. A request that never reached the AT-SPI worker is a plain tool error without that warning, because nothing ran. A missing `query` or `action_name`, no match, an ambiguous match, incomplete discovery, and a failed request are MCP tool errors.
- MCP tool annotations on all 35 tools, published in `tools/list` so clients can decide which calls need confirmation. Observation tools such as `accessibility_tree`, `screenshot`, `find_ui_elements`, `wait_for_element`, and `list_windows` are read-only. `window_close`, `window_set_geometry`, `invoke_ui_action`, `clipboard_set`, `session_stop`, and `dbus_call` are destructive (`clipboard_set` replaces the current selection), and so are the input tools (`mouse_click`, `mouse_drag`, `keyboard_type`, `keyboard_key`, `touch_tap`, and the others; `mouse_move` excepted) because injected input can trigger any action in the focused app; `session_start` and `launch_app` are destructive as well because they run arbitrary caller commands. `session_start`, `session_connect`, `launch_app`, and `dbus_call` are marked open-world. Input schemas, output schemas, and result text are unchanged.
- MCP progress notifications from long-running tools when the client sends a `progressToken`: `session_start` and `session_connect` startup steps, `wait_for_element` polling, `screenshot_after_ms` frame bursts, long `mouse_click` and `touch_tap` holds, touch gestures (`touch_swipe`, `touch_pinch`, `touch_multi_swipe`), `mouse_drag`, and `keyboard_type`. `wait_for_element` progress never exceeds its total and always increases, and `keyboard_type` always ends with its final `Typed N/N characters` report. Without a token no notifications are sent; the CLI (`kwin-mcp-cli`) is unaffected. A server exit (stdin EOF or a signal) while a tool runs no longer prints `RuntimeWarning: coroutine ... was never awaited`.
- `--screenshot-images` server flag. When set, every tool call that captured screenshots (`screenshot` and the 10 action tools with `screenshot_after_ms`) also returns each captured PNG as MCP `image` content in capture order, after the unchanged text block, so the agent sees the frames without reading files. There is no cap on the number of attached frames. It is off by default because every frame costs model context tokens, and in live sessions it sends real-desktop pixels to the model provider. Without the flag, tool results are unchanged.
- `screenshot` gains `region` (`[x, y, width, height]` in global logical coordinates) to crop the capture, and `max_edge` to downscale it so its longer side is at most that many pixels. The `--screenshot-max-edge N` server flag sets the default `max_edge` for `screenshot` and for every `screenshot_after_ms` frame of the action tools. `N` must be ASCII digits (`0` means no limit), and the flag may be given only once; any other value, or a repeated flag, is a usage error that prints the usage and the error to stderr and exits with status 2 before the server starts. A cropped image reports the crop's origin and size in its `Coordinate space` line; a downscaled image keeps the logical origin and size and adds its pixel size and the pixel-to-logical formula, which maps each image pixel to the logical point at its source pixel's center, for example `image 2576x483 downscaled: pixel (px, py) shows (0 + (px + 0.5) * 7680 / 2576 - 0.5, 0 + (py + 0.5) * 1440 / 483 - 0.5)`. Pixels outside the captured regions of a partial-coverage capture stay transparent through cropping and downscaling. A region outside the captured workspace is an error. Without these options, screenshots and their result text are unchanged.

- `session_connect` gains `enable_accessibility`. When set, the desktop's `org.a11y.Status.IsEnabled` switch is turned on until `session_stop`, so Firefox and other apps that check it expose their accessibility tree to `accessibility_tree`, `find_ui_elements`, and `wait_for_element`. `session_stop` switches it back off unless it was already on, and so does the server's exit, including when a tool still holds the tool thread and the exit cleans up through the owned-process registry. The `session_connect` result gains an `Accessibility:` line that reports the switch. Every switch read and write is bounded to a few seconds, so a stalled desktop bus cannot hold `session_stop` or the exit; the restore turns the switch off whenever the connection turned it on, overwriting a change made while connected, and a switch enabled before connecting stays on. Launch Chromium with `--force-renderer-accessibility` to expose web page content; Chromium 154 showed none with the switch alone.
- `focus_window` gains a `window_id` parameter: it activates the window with that exact KWin id from `window_geometry`, so one specific window can be focused when several windows belong to the same application. `window_id` takes precedence when both selectors are supplied. Both `window_id` and `app_name` reach KWin only as JSON string literals, so neither can run as KWin script.
- `kwin-mcp --help` and `kwin-mcp -h` (and `python -m kwin_mcp --help`) print usage to stdout and exit 0 (#99), whatever other arguments are present. Before, the server ignored them and started its MCP stdio server, which exited silently with status 0 when stdin closed and waited on an open stdin. The usage lists `--default-live-session`, `--screenshot-images`, and `--screenshot-max-edge N`, says the server is meant to be launched by an MCP client such as Claude Code, points to `kwin-mcp-cli` for the interactive REPL, and links the documentation.

### Changed

- Virtual sessions (`session_start`) switch `org.a11y.Status.IsEnabled` on before any app starts, so Firefox launched in them exposes an accessibility tree. The switch lives on the session's private bus and does not affect the host desktop. A failure to switch it on is reported as a `Warning:` line in the `session_start` result.
- `window_geometry`, `find_ui_elements`, `list_windows`, and `accessibility_tree` now publish a typed MCP `outputSchema` and return matching `structuredContent`, so MCP clients that read structured tool output (spec 2025-06-18 and later) get the data without parsing text. `window_geometry` returns `windows` (each with KWin `id`, `app`, `caption`, `active` flag, and `frame` and `client` rectangles as `{x, y, width, height}` in global screen coordinates); a failed KWin query is an MCP tool error (`Window geometry unavailable: ...`), not a field of the result. `find_ui_elements` returns the `query`, the `states` filter, and `elements`; `accessibility_tree` returns `elements` in pre-order with a `depth` for nesting. Each element carries `role`, `name`, `description`, `states`, `depth`, `rect` (global screen rectangle, or `null` with the reason in `unavailable`), `actions`, `text`, `value`, and `value_max`. `list_windows` returns `applications`, each with `name`, `window_count`, and `windows` (`title`, `active`, `focused`); a window `title` is the raw AT-SPI name, which may be empty (`(untitled)`) or differ from the KWin caption that `window_geometry` reports. The text content of these tools and the `kwin-mcp-cli` output are unchanged, and all other tools keep their `{"result": string}` output schema. Clients that ignore `structuredContent` see no change; clients that parsed the previous `{"result": "<text>"}` `structuredContent` of these four tools now receive the typed object instead and should read the text content or the new fields.

- Documentation now states the scope of virtual-session isolation: `session_start` separates the session bus, display, and input from the host desktop, but launched apps keep the user's filesystem permissions and network access. The `isolate_home` description no longer claims apps cannot reach host settings; it redirects XDG settings paths and is not a sandbox.
- Tools now report a call that did not do what was asked as an MCP tool error (`isError: true`, `Error executing tool <name>: <message>`) instead of a normal result, with the message text unchanged: invalid arguments, refusals and unmet preconditions, missing or ambiguous targets, and failed mechanisms (a KWin query, `wl-copy`/`wl-paste`, `wayland-info`, D-Bus, or a missing helper binary). This affects `session_start` and `session_connect` (session already running; `session_connect` without a D-Bus address or Wayland display, or unable to reach KWin or the Wayland display), `focus_window` (no selector, no matching window, failed activation), `window_set_geometry`, `window_close` (missing id, live-session refusal, unknown or uncloseable window, failed request), `window_geometry` and `active_window` (KWin query failed), `invoke_ui_action`, `clipboard_get` and `clipboard_set` (clipboard not enabled, `wl-clipboard` missing, read or write failed, including an empty clipboard for `clipboard_get`), `keyboard_type_unicode` (`Failed to type unicode: ...`), `dbus_call` (malformed or mismatched arguments, no session D-Bus address, and a D-Bus error reply), and `wayland_info` (`wayland-info` missing or failed). Answers stay normal results: an empty query (`No windows found`, `No window with id ...` from `window_geometry`, `No active window.`, `No elements found`, an empty tree, `(no log output yet)`, `No protocols matching ...`), a `wait_for_element` timeout (`Timeout after Nms: ...`), `session_stop` with no session (`No session running.`), dispatched actions whose outcome is unconfirmed (`window_set_geometry` `not yet applied:`/`window no longer exists`, `window_close` `Close requested`, an unconfirmed `invoke_ui_action`), and the `Warning:`, `No input backend available`, and `Accessibility:` lines of a successful `session_start`/`session_connect`. Clients that parsed failure text out of normal results now receive it as a tool error.
- `focus_window` without `window_id` and with an empty `app_name` (or no arguments at all) is a tool error, `focus_window needs app_name or window_id (see window_geometry).`, decided before the session is looked up, instead of focusing the first window.
- `kwin-mcp` accepts only `--default-live-session`, `--screenshot-images`, `--screenshot-max-edge N`, and `-h`/`--help`. An unknown option, an abbreviation such as `--default`, or a positional argument is now a usage error: the usage and `kwin-mcp: error: ...` go to stderr and the process exits with status 2 without starting the stdio server. Before, such arguments were ignored. MCP client configs that pass extra arguments must drop them.
- `keyboard_type` rejects text containing characters the US QWERTY key map cannot type (anything other than letters, digits, ASCII punctuation, space, tab, and newline; for example `\r`, other control characters, or non-ASCII) before typing anything, naming each unsupported character: `keyboard_type cannot type 'é', '€'; use keyboard_type_unicode`. Before, those characters were skipped silently.
- `kwin-mcp-cli` prints a tool error (invalid input, a refusal, a failed operation, or a mistyped `key=value` argument) as one `Error: <message>` line on stderr instead of a Python traceback; other exceptions keep their traceback.
- `clipboard_set`, `keyboard_type`, and `keyboard_type_unicode` echo the caller's text in their results (`Clipboard set: ...`, `Typed: ...`, `Typed unicode: ...`, and `Failed to type unicode: ...`) only up to 200 characters; longer text is reported as `<N characters>`, so a large payload does not come back into the model's context.
- `keep_screenshots` keeps a separate `/tmp/kwin-mcp-screenshots-*` directory that holds both screenshots and launched apps' logs, also when `isolate_home=true`. The directory is never inside the isolated home, so `keep_screenshots` alone decides whether it survives `session_stop`, and `keep_home` alone decides whether the isolated home survives.

### Fixed

- `session_stop` left behind the descendants of every application kwin-mcp launched. `launch_app` started each app in the server's own process group, so the virtual `Session.stop` signalled only the direct child and the live `LiveSession.stop` signalled only the direct child with a 3 s wait and no `SIGKILL` escalation at all. A launched app's descendants — a shell script's background jobs, a browser's zygote and crashpad helpers — therefore survived `session_stop`: in a virtual session they kept writing into the isolated home and defeated its removal, and in a live session nothing else ever cleaned them up. `launch_app` now starts each app in its own process group, and both `session_stop` (virtual and live) stop all launched apps together: `SIGTERM` to every group, one bounded wait for the groups to exit, `SIGKILL` to every group that still has live members, and one more bounded wait — the ~5 s grace (3 s after `SIGTERM`, 2 s after `SIGKILL`) is shared across all launched apps instead of being paid per app. Each app's leader is kept unreaped (a zombie) until after the last group signal, so its pid — which is the app's process-group id — stays reserved and a `killpg` on that group cannot reach a pid recycled into an unrelated group; KWin and any apps that predate a live `session_connect` are never touched. A descendant that leaves the launched group — via `setsid()` into its own session, or shell job control such as `bash -m -c 'cmd &'` — still escapes group cleanup; that is a known limit, not chased with process-tree scanning.
- The MCP server left its active session running when the process exited. A client that closed stdin (stdio EOF), a supervisor sending `SIGTERM`/`SIGHUP`, or a `SIGINT` (Ctrl-C) terminated the server without stopping the session, so the virtual KWin compositor, its `dbus-run-session` wrapper bus, and every app launched through `session_start` or `launch_app` kept running after the server was gone. The server now stops the session when the process ends — on stdio EOF and on `SIGTERM`, `SIGHUP`, and `SIGINT`. A signal arriving while a tool is running no longer hangs the exit until the client closes stdin: the handler only records the first signal and wakes a daemon watcher thread that runs the shutdown, and once shutdown begins further `SIGTERM`/`SIGHUP`/`SIGINT` are ignored, so the conventional exit code is guaranteed even if a supervisor re-sends the signal. The final `session_stop` always runs on the same single tool thread as tool calls (serialized with any in-flight tool), so the exit path never calls into the not-thread-safe engine while the tool thread may be using it. When the tool thread is free the full `session_stop` runs: the bounded, idempotent teardown, so an explicit `session_stop` before exit is a no-op. When a tool still holds the thread after a 2 s drain, the queued stop is cancelled before it runs and an owned-process registry terminates the resources the server spawned directly instead: a process group is signalled only while its leader is still an unreaped child of the server — the registry holds the owned `Popen`, and every reap (the wrapper's `poll`/`wait`, the app teardown's final reap) unregisters it — so `SIGTERM`, a shared grace wait, `SIGKILL` to the survivors, and a second shared grace wait reach only groups the server still owns, never a recycled pgid or a pre-existing app. The owned temp dirs are then removed, exactly mirroring what `session_stop` would remove for the session's retention settings (the isolated home unless `keep_home` is set; the per-session config dir; and the screenshot directory of a virtual or live session unless `keep_screenshots` is set); KWin of a live session is never signalled. The one case the registry cannot cover: if a leader had already been reaped while its descendants still held the group, that group is left unsignalled, because ownership can no longer be proven — the same floor the launched-app teardown accepts. A tool queued after shutdown began does not run. A clean stdio EOF exits 0, an unexpected server failure exits 1 with its traceback, and a signal exits with the conventional 128+signum code (143 for `SIGTERM`, 129 for `SIGHUP`, 130 for `SIGINT`) instead of being killed silently. The exit never waits on a client pipe: stdout is not flushed on the way out, and the stderr report (the cleanup outcome, plus the traceback on a server failure) is given at most 1 s, so a client that stopped draining stdout or stderr cannot hold the exit. A `SIGKILL` still cannot run cleanup.
- `kwin-mcp-cli` stopped the session only on `quit`, EOF, and Ctrl-C; `SIGTERM` and `SIGHUP` killed the process before the session was stopped. The CLI now stops the session on `SIGTERM` and `SIGHUP`, following the same path as Ctrl-C. A `SIGTERM`, `SIGHUP`, or `SIGINT` arriving while the session is being torn down is deferred until the teardown finishes (so it cannot interrupt the app-kill loop and skip launched apps), then raised as `KeyboardInterrupt` so the CLI still exits through its normal path. On every exit path the CLI also sweeps the owned-process registry: any process group it spawned that is not attached to a session — for example a `launch_app` interrupted between spawn and registration — is terminated. KWin of a live session is never registered, so the sweep never touches it.
- The E2E quality step failed under `ty` 0.0.85, which the E2E images resolve fresh: it reports `@contextmanager` and `@asynccontextmanager` functions annotated `-> Iterator[...]` or `-> AsyncIterator[...]` as deprecated. `call_scope` and the E2E harness context managers are now annotated `-> Generator[...]` and `-> AsyncGenerator[...]`; behavior is unchanged, and the locked `ty` passes as before.
- Two `screenshot` calls in the same second no longer share one file: the later capture used to overwrite the earlier PNG. Captures now go to a private temp file and are published under a unique name, so the second file gets a `_1` suffix. A `screenshot` that fails after its backend saved the image, for example when the topology check after a Spectacle capture fails, no longer leaves that PNG behind, and the failed capture never removes a file it did not write.
- `kwin-mcp-cli` passed key=value arguments for optional parameters (`screenshot_after_ms`, `env`, `modifiers`, `waypoints`, `states`, `expected_states`, `args`, and the new `region`/`max_edge`) as strings on Python 3.12 and 3.13, so those calls failed; they are now converted to the annotated type.
- `accessibility_tree`, `find_ui_elements`, and `wait_for_element` now return screen coordinates for Chromium and for Flatpak apps such as Betterbird, which reported `unavailable (no-kwin-window)` for every element. A Chromium window is matched through KWin's buffer geometry, because its AT-SPI frame includes the client-side decoration shadow. A top-level that no KWin window matches, such as Chromium's hidden omnibox popups, is unmapped alone instead of unmapping its whole app. A Flatpak app's AT-SPI pid is its sandbox's `xdg-dbus-proxy`; its windows are found through the instance's `app-flatpak-*.scope` cgroup. Caption and size checks are unchanged.
- `mouse_drag` accepted malformed `waypoints`: a waypoint shorter than `[x, y, dwell_ms]` failed with a raw `IndexError`, and a longer one was used with its extra values ignored. Every waypoint must now be exactly `[x, y, dwell_ms]`; anything else is a tool error such as `waypoints[0] must be [x, y, dwell_ms], got [10, 20]`, raised before any input is sent. A negative dwell still behaves like 0.
- `mouse_click` and `mouse_drag` silently ignored an unknown or empty name in `modifiers`. It is now a tool error, `Unknown modifier: 'hyper'`, raised before any input is sent; names stay case-insensitive.
- `touch_multi_swipe` accepted `fingers` below 1 and reported a swipe that touched nothing. `fingers` must now be at least 1 (`touch_multi_swipe fingers must be at least 1, got 0`), and the schema publishes the bound; there is no upper limit, and the description no longer claims a 2-5 finger range.
- `clipboard_set` failed for text of 128 KiB or more (the text was a `wl-copy` argument and hit the kernel's argument size limit) and for text containing NUL. `wl-copy` now reads the text from stdin, so text of any size, including NUL characters, round-trips through `clipboard_get`.
- `keyboard_type_unicode` text containing NUL failed with a raw `embedded null byte` error. It is now rejected up front, before any input or clipboard change, with `text must not contain NUL characters`.
- A `session_start` that failed after its arguments were validated (for example an `app_command` that does not exist) left the partly started KWin session, its apps, the AT-SPI worker, and temp directories behind, and the engine still held the session, so a later `session_stop` reported `Session stopped.` Startup is now atomic: the partly started session is stopped with the usual retention rules, the original error is the tool error, and the next `session_start` succeeds.
- `session_start` accepted a zero, negative, or non-integer `screen_width`/`screen_height` and passed it to KWin. Both must now be positive integers (`screen_width must be a positive integer, got 0`), checked before anything starts; the schema publishes the bound.
- `session_start` with a whitespace-only `app_command` and `launch_app` with an empty or whitespace-only `command` reached the session with nothing to run, and an unbalanced quote surfaced as a raw `shlex` error. They are now tool errors raised before the session is used: `command must contain a command to launch` (or `app_command ...`) and `Invalid command: No closing quotation`.
- `read_app_log` accepted a negative or non-integer `last_n_lines`. It must now be `0` (the whole log) or a positive integer (`last_n_lines must be 0 (all) or a positive integer, got -1`), checked before the session is used; the schema publishes the bound.
- `screenshot_after_ms` frame bursts named their files only by the second and frame index, so a later burst in the same second overwrote an earlier burst's PNGs. Each burst now captures into a private temporary directory and publishes every frame under a name unique in the screenshot directory, so earlier frames keep their pixels; a burst that fails part-way publishes nothing.
- The AT-SPI worker ran in the caller's process group, so Ctrl-C in a `kwin-mcp-cli` terminal also killed it, and when a live-session server exited on `SIGTERM` or stdin EOF while a tool was waiting on the worker, the `python -m kwin_mcp.accessibility --serve` process survived and a `BrokenPipeError` traceback reached stderr. The worker now runs in its own session and is owned by the process registry, so every exit path terminates it and a terminal Ctrl-C no longer reaches it.
- `session_stop` and the `session_connect` detach printed a libei `failed to send message` warning (Broken pipe), because KWin's EIS connection was disconnected before the libei context was released. The context is now released first.
- `wait_for_element` returned at once when every match was reported `@ unavailable (windows-changed)`, which usually means its window was still opening. Such matches are now re-polled for up to 1 s (within `timeout_ms`) so the caller gets screen coordinates; matches unavailable for a permanent reason still return on the first poll.
- `wait_for_element` with a `timeout_ms` above about 30 s hit the AT-SPI worker's fixed 30 s request bound: the worker was killed and the call failed instead of returning `Timeout after Nms: no elements matching ...`. The worker request bound now covers the requested timeout plus the normal 30 s.
- An EIS setup failure after KWin handed out the connection (`connectToEIS`), such as a libei context that could not be created or a failed handshake, leaked the socket descriptor, the libei context, and the KWin-side connection. Every such failure now releases what was acquired and disconnects the KWin-side connection before the error propagates.

## [0.10.0] - 2026-09-27

### Changed

- kwin-mcp now runs on the MCP Python SDK 2.x: the runtime dependency is `mcp>=2.2.0,<3` (previously `mcp>=1.0.0,<2`), and the server is built on `MCPServer` instead of `FastMCP`. Behavior is unchanged for clients. All 33 tools, such as `session_start`, `mouse_click`, and `accessibility_tree`, keep their names, parameters, and input schemas, and tool errors keep the text `Error executing tool <name>: <message>`, which SDK 2.1+ would otherwise hide behind a generic message. Tool calls still run one at a time on a single dedicated thread; SDK 2 would otherwise run `def` tools concurrently on worker threads, which `AutomationEngine` does not support. Clients speaking any MCP revision from 2024-11-05 to 2025-11-25 keep working through the `initialize` handshake, and 2026-07-28 clients are served natively. The one visible difference: `serverInfo.version` now reports the kwin-mcp version instead of the `mcp` SDK version.
- The `mcp` 2.x upgrade changes the transitive dependencies: `httpx2`, `mcp-types`, `opentelemetry-api`, and `truststore` replace `httpx`, `httpx-sse`, `pydantic-settings`, `python-dotenv`, and `certifi`.
- Upgraded the development, CI, and E2E toolchain to the latest releases without changing kwin-mcp behavior. `uv.lock` resolves PyGObject 3.58.0, pydantic 2.13.5, starlette 1.7.0, uvicorn 0.54.0, and their other transitives at their newest versions. The dev group now requires `ruff>=0.16.9`, `ty>=0.0.84`, and `pytest>=9.1.1`, the build backend requires `uv_build>=0.12.19,<0.13.0`, and `.python-version` selects Python 3.14. The runtime dependency floors other than `mcp` and `requires-python>=3.12` are unchanged.
- CI and E2E workflows run on `ubuntu-26.04` and `ubuntu-26.04-arm` runners and use `astral-sh/setup-uv@v10.2.0`. The E2E images use the `ghcr.io/astral-sh/uv:0.12.19` build helper, the newest `debian:trixie-slim` and `opensuse/tumbleweed` digests, Debian snapshot `20260926T000000Z`, and Arch Linux Archive date `2026/09/26`. The OpenCode plugin builds with `@opencode-ai/plugin` 1.18.32, `@swc/core` 1.16.2, `@types/node` 26.6.3, and the latest `@typescript/native-preview`, and type-checks against ES2025; its emitted JavaScript is unchanged.
- Documented `screenshot`'s window-capture limits in the README Limitations section (#34): it captures the current virtual desktop's whole workspace only, no kwin-mcp tool captures a single window by id, `dbus_call` cannot reach ScreenShot2's `CaptureWindow` because it cannot pass the required unix file descriptor, live-session callers need KWin's `X-KDE-DBUS-Restricted-Interfaces` whitelist, and a window on an inactive desktop yields only its last visible frame.

## [0.9.1] - 2026-09-27

### Fixed

- `session_start` sometimes returned `No input backend available (KWin EIS interface unavailable: ... The name org.kde.KWin was not provided by any .service files)`, leaving `mouse_click`, `keyboard_type`, and the other input tools unusable for the whole session (#74). The startup treated the Wayland socket file as "KWin is ready", then slept 0.8 s in total and asked KWin for an EIS connection once. KWin creates its socket early and takes the `org.kde.KWin` D-Bus name only after its workspace is built, which took over 2 s on a loaded host. The session wrapper now waits for `org.kde.KWin` to get an owner (a bounded `dbus-send` `NameHasOwner` loop inside `dbus-run-session`, the same tool the AT-SPI activation already requires) before it prints `READY`; it gives up as soon as KWin exits or after 30 s and reports `FAILED`, which `Session.start()` turns into its normal startup error and teardown. A session bus that stalls entirely still fails at the startup handshake deadline. The fixed sleeps are gone, so a normal `session_start` is also faster (about 0.25 s instead of 1 s in the Debian E2E image). `session_connect` already requires `org.kde.KWin` to have an owner and no longer sleeps 0.3 s before setting up EIS.
- Input tools (`keyboard_type`, `keyboard_key`, `mouse_click`, `mouse_drag`, `mouse_scroll`, `touch_tap`, `touch_swipe`, and the others) silently stopped working after KWin replaced one of its EIS devices, while still reporting success (#76). KWin removes and re-adds the EIS keyboard on every keyboard layout reconfigure, and the absolute pointer/touch device on every output change (for example a new output scale). kwin-mcp read libei events only during the initial handshake, so it kept sending input to the removed device, which KWin discards. Every input call now first handles pending libei events, switches to the replacement device, and waits at most 1 s for it after a removal (KWin sends the replacement within milliseconds). This applies to both `session_start` and `session_connect` sessions. Input tools now return an error instead of reporting success when no usable device exists: the replacement did not arrive within 1 s, or KWin closed the EIS connection. Known limits: a key or button held across a replacement is released through the replacement device, which not every KWin version applies to the app; a touch still down during a replacement cannot be ended, and its next move or release fails with an error.

## [0.9.0] - 2026-09-27

### Added

- `dbus_call` accepts typed-JSON arguments (`{"type": "int32", "value": 42}`) alongside dbus-send strings (`"int32:42"`), mixed freely in one `args` list. Supported shapes: basic types, `array` of a basic type, `dict` with a basic key and a basic or `variant` value (so `a{sv}` is expressible as `{"type": "dict", "key_type": "string", "value_type": "variant", "value": {"k": {"type": "string", "value": "v"}}}`), and `variant` of a basic type. The tool schema's `args` items widen from `string` to `string | object`.
- `window_close` asks exactly one window to close, addressed by its KWin id, through the same KWin scripting path as `focus_window`. Other windows of the same app stay open. The id reaches KWin only as a JSON string literal, so an id containing a quote is treated as data and never runs as KWin script. Closing is refused in live sessions (`session_connect`), where it could discard unsaved work on the real desktop.
- `active_window` reports the window KWin currently treats as active, with its id, frame, and client rectangles, for example to confirm `focus_window`.
- Tool count increased from 31 to 33.
- Arch Linux end-to-end image `docker/e2e-arch.Dockerfile`. It runs the same `tests/e2e` suite as the Debian image, including every MCP tool such as `mouse_click`, `keyboard_type`, and `accessibility_tree`, against Arch's much newer KWin, libei, Qt, and Mesa, with the same venv, user, entrypoint, and artifacts. The base image digest is pinned and pacman reads a dated Arch Linux Archive snapshot. The E2E workflow gains an `archlinux-amd64` job that fails the workflow on any test failure, like the Debian jobs. There is no arm64 job because no current Arch-family arm64 base image exists. `scripts/run-e2e-docker.sh --distro archlinux` runs it locally.
- E2E images for Fedora 44 (`docker/e2e-fedora.Dockerfile`) and openSUSE Tumbleweed (`docker/e2e-opensuse.Dockerfile`), with digest-pinned bases, run the same `tests/e2e` suite as Debian. The `E2E` workflow gains `fedora-amd64`, `fedora-arm64`, `opensuse-amd64`, and `opensuse-arm64` jobs, and a failure in any of them fails the workflow, like the Debian and Arch Linux jobs. Fedora and Tumbleweed packages resolve from the live repositories at build time, so their versions can change between builds; `environment.json` records them. `scripts/run-e2e-docker.sh --distro fedora` and `--distro opensuse` run them locally.

### Changed

- `window_geometry` now lists each window's KWin id (stable while the window exists) and marks the active window with `[active]`. The new optional `window_id` parameter selects one window by exact id; `app_name` keeps its behavior.
- `accessibility_tree`, `find_ui_elements`, `wait_for_element` and `list_windows` reuse one long-lived AT-SPI2 worker per session bus (`python -m kwin_mcp.accessibility --serve`, newline-delimited JSON over stdin/stdout) instead of starting a fresh interpreter and importing PyGObject/Atspi on every call. In the E2E image (KWin 6.3.6, 2 CPUs, kcalc open, 231-element tree), three interleaved rounds measured warm medians (main vs new): `accessibility_tree` 376–455 → 255–376 ms, `find_ui_elements` 374–479 → 281–566 ms (the high outlier tracks a host-load spike; the other rounds were 281–290 ms), and `list_windows` 60–66 → 1.5–2.6 ms; the first call on a new worker costs about as much as one call did before. The worker records the session-bus and a11y-bus identities it was started with and is replaced when either changes — covering `session_start`, `session_connect`, a changed environment, and an AT-SPI bus restart on an unchanged session bus — or when it has exited, so stale answers are never served. A timeout, worker exit or worker-side exception discards the worker and retries once on a fresh one, as before; `session_stop` stops it (killing it after 2 seconds if it does not exit on EOF). It uses `subprocess`, not `multiprocessing`, so it starts no `multiprocessing.resource_tracker` helper and never re-imports the caller's `__main__` module.
- `environment.json` from the E2E images is now distro-neutral: `debian_packages` is renamed `system_packages` and `container.debian_snapshot` is renamed `container.snapshot`. Each image lists its distro packages once in `KWIN_MCP_SYSTEM_PACKAGES`; its package-manager step installs that list, and the recorder reports each package's version through `dpkg-query`, `pacman`, or `rpm`.
- `docker/e2e.Dockerfile` no longer exports hashed requirements from `uv.lock`. The built wheel is installed with standard `Requires-Dist` resolution: all Python dependencies resolve fresh from the package index within the declared ranges, so their versions can vary between image builds. PyGObject, pycairo, and dbus-python compile from source in a builder-only stage, and the runtime image adds only the `libgirepository-2.0-0` shared library. The dev dependency group is installed separately from `pyproject.toml`. The Debian base-image digest and dated APT snapshot remain pinned, and `uv.lock` continues to pin development environments outside the container.
- `keyboard_type_unicode` no longer uses `wl-clipboard`. It still tries `wtype` first; when `wtype` is unavailable or unsupported by the session, the text is pasted through a private clipboard helper (`python -m kwin_mcp.clipboard`). The helper uses the Wayland data-control protocol through `libwayland-client`, which KWin already depends on; no new package is required (#45).
- `screenshot` and `screenshot_after_ms` frame bursts on ScreenShot2 now capture the whole workspace across all outputs (`CaptureWorkspace`) instead of only the active screen, matching the Spectacle and X11/scrot backends. The ScreenShot2 path also decodes the RGBX8888 raw format (QImage format 16) that current KWin emits for workspace captures, alongside the integer RGB32/ARGB32 formats.
- `docker/e2e.Dockerfile` installs `libkscreen-bin` so visual E2E tests can set nested KWin output scales with `kscreen-doctor`; `environment.json` records its package version. It is a test-environment dependency, not a runtime requirement.
- **Breaking for clients that parse `dbus_call` text:** `dbus_call` now calls D-Bus in-process through dbus-python instead of running `dbus-send --print-reply`, and its reply text changes. A void reply is an empty string instead of a `method return time=...` header, a single basic value is returned bare (`GetNameOwner` returns `:1.2` instead of `method return ...` followed by `string ":1.2"`), and containers or multiple values are JSON. Bus and remote errors read `D-Bus error: <error-name>: <message>`; argument errors read `D-Bus call failed: <reason>`. Numbers still arrive with their D-Bus type (`int32:42` is sent as `Int32`), and a top-level `variant:` argument stays a variant on the wire (`v`). `dbus_call` no longer needs the `dbus-send` binary. `unixfd` arguments remain unsupported, as in dbus-send.
- `docker/e2e.Dockerfile` installs `konsole` so the E2E suite can exercise `keyboard_type_unicode` in a terminal. It is a test-environment dependency, not a runtime requirement.

### Fixed

- `launch_app` and `session_start` with `app_command` passed the MCP server's `DISPLAY` to apps launched into a virtual session, so an X11 app (for example `xmessage`) opened on the host's X server, on the user's real desktop, instead of failing inside the isolated session. Virtual-session apps no longer inherit the host `DISPLAY`; a `DISPLAY` passed explicitly through the `env` parameter is still applied. `launch_app` after `session_connect` keeps the inherited `DISPLAY` unchanged. Reported and first fixed by @VibeProgramm in #50.
- `dbus_call` sent a different number than the one written and reported success when an integer argument was malformed: `int32:12x3` was sent as `12`, `int32:2147483648` as `-2147483648`, and `int32:notanumber` or `int32:` as `0`. `dbus-send` parses numbers with `strtol`/`strtoul` without checking the end pointer or the range, and `dbus_call` passed arguments to it unchecked. Every numeric literal must now parse completely (optional sign plus decimal, or `0x` hexadecimal, the literal forms dbus-send accepts except leading-zero octal such as `010` for 8, which is rejected rather than reinterpreted) and fit its type, or the call fails with `D-Bus call failed: dbus-send arg: ...` and nothing is sent.
- `dbus_call` now checks the arguments against the method's declared input signatures and marshals with the matching signature, so surplus or missing arguments fail with `D-Bus call failed: <interface>.<method> takes '<signature>'[/'<signature>'...], got signature '<args>'` before anything is sent. An argument whose written type differs from the declared one fails the same way instead of being silently coerced (`int32:5` for an `x` parameter, or `boolean:true` for `i`, which dbus-python would otherwise send as `1`), and only a declared variant (`v`) accepts a differently typed value. Qt exports overloaded slots and slots with default arguments as several signatures under one method name, such as KWin `org.kde.kwin.Scripting` `loadScript` with `s` and `ss`; both arities work. When the object does not describe the method, each argument is sent with its own signature and an explicit `variant:` argument still marshals as `v`, as dbus-send sends it. dbus-send's dict grammar keeps working, including variant values: dbus-send's dict grammar keeps working, including variant values: `dict:string:string:FOO,bar,BAZ,qux` and `dict:string:variant:name,string:x,n,int32:3` (an `a{sv}`).
- `keyboard_type` and `keyboard_key` in a virtual session typed the host keyboard layout's characters instead of the requested text, for example `hello` became `руддщ` on a host with `ru,us` layouts (#52). kwin-mcp sends evdev keycodes computed from a US QWERTY table, and KWin translates them through its own keymap, which it built from the host's `kxkbrc` (through the inherited `XDG_CONFIG_HOME`) or from the host's `XKB_DEFAULT_*` variables, also with `isolate_home=True`. `session_start` now pins the compositor keymap to plain US: it sets `KWIN_XKB_DEFAULT_KEYMAP=1`, which makes KWin ignore `kxkbrc` and locale1, sets `XKB_DEFAULT_LAYOUT=us`, and drops the host's other `XKB_DEFAULT_*` values. The compositor also no longer reads the host's config directory; its config dir is seeded with a disabled `kwalletrc`, so a wallet-enabled host config cannot open a kwallet popup that takes focus from the app under automation. Python API callers can still set `XKB_DEFAULT_*` values through `SessionConfig.extra_env`, which is applied last, but cannot restore `kxkbrc` or locale1; the MCP tools and the CLI do not pass `extra_env` to the compositor.
- `accessibility_tree`, `find_ui_elements`, and every element-addressed tool reported all KWrite 26.08 elements as `@ unavailable (no-kwin-window)` on Fedora 44, openSUSE Tumbleweed, and Arch Linux (KWin 6.7.5). KWrite 26.08 names its AT-SPI frame `kwin-mcp-scroll.txt  — KWrite`, with two spaces before the dash, while KWin shows the caption `kwin-mcp-scroll.txt — KWrite` with one, so the frame-to-window caption check rejected the only candidate window. The check now collapses whitespace runs on both sides before comparing. A different document or a different application still does not match, and a bare prefix is still rejected.
- `mouse_click` could report `Clicked left at (x, y)` without activating the target when a window had appeared or moved beneath a parked cursor, most visibly on the first click after `session_stop` and `session_connect` to the same KWin with a new window placed under the previous click position (#66). In KWin 6.3.6, no `wl_pointer.motion` is sent when a surface maps or moves under a stationary cursor, and `SeatInterface::notifyPointerMotion` (`seat.cpp`) returns early for an absolute motion to the cursor's current position, so the client kept the surface-local position from when it mapped and GTK dispatched the button there. The EIS reconnect was not a factor: the same failure occurs on one connection when a new window replaces the old one. When no button is held, `mouse_move` (and so `mouse_click`, `mouse_button_down`, `mouse_scroll`, and the start of `mouse_drag`) now first moves to the adjacent pixel, then to `(x, y)`, so the final move changes the cursor position and the focused client receives a current enter/motion before the button or scroll. This restores coordinate sync only when KWin accepts the adjacent point; output clamping, edge barriers, or pointer confinement can pin it back onto the target, and the stale position can then remain. While a button pressed by `mouse_button_down` is held, `mouse_move` and `mouse_button_up` move straight to the target, so a stationary down/up pair reports no drag motion. Hover-sensitive widgets can see one extra motion event 1 px beside the target.
- `screenshot` and `screenshot_after_ms` frames killed a Spectacle fallback capture after a fixed 10 seconds, even when the capture was healthy but slow (#65). Profiling under QEMU software emulation showed where the time goes. Spectacle 6.3 takes about 3 seconds to start, waits up to 4 seconds for KWin to answer each output's `CaptureScreen` call (the calls run in parallel), then composites the outputs and PNG-encodes the result, and that last part grows with the image size. On a mixed-scale layout, Spectacle upscales every output to the next whole scale above the largest, so a 1.45 + 1.0 layout of 3245x1080 logical pixels becomes a 6490x2160 image, about 6.8 times a single 1080p output. Those captures took 9.9 to 11.3 seconds, so the fixed bound killed them. The deadline is now computed from the output layout kwin-mcp observes just before each capture: 15 seconds plus 1 second per megapixel of Spectacle's image, capped at 120 seconds. That is 18 seconds for one 1920x1080 output and 30 seconds for the 6490x2160 layout. A capture that never finishes still fails with `spectacle timed out after <N>s`, where `<N>` is the deadline that was applied. The X11/scrot backend keeps its 10-second bound. Spectacle's own 4-second wait is separate and fixed inside Spectacle: when KWin misses it, Spectacle prints the reason and exits successfully without writing a file. The `spectacle produced no output` error now includes that reason (for example `KWin screenshot request failed: Did not receive a reply`) instead of dropping it.
- E2E test helpers now declare explicit type annotations — tuple return types, fixture keyword arguments, and startup stderr handles — so the suite type-checks under the current `ty` release; test behavior and count are unchanged.
- `screenshot` and `screenshot_after_ms` frames used whatever pixel space the capture backend produced, while `mouse_click`, `mouse_move`, `mouse_drag`, and touch tools take KWin global logical coordinates. On fractionally scaled outputs, a coordinate read from a Spectacle or X11/scrot screenshot was off by the scale factor, and the click could activate a different widget while the tool reported success (#44). Saved PNGs with a proven mapping are now normalized to the logical workspace, and each result adds a line such as `Coordinate space: logical; origin (0, 0); size 1920x1080; backend screenshot2; coverage full; topology observed stable before/after capture`. `origin` is signed: image pixel `(px, py)` is logical point `(origin_x + px, origin_y + py)`. Spectacle clips outputs at negative logical positions when it composites several screens; kwin-mcp leaves those regions transparent and reports `coverage partial` with the captured regions instead of reconstructing them. When the output topology cannot be matched to the captured image, `screenshot` fails with `coordinate mapping cannot be proven` and a burst frame reports `Coordinate space: unavailable (reason)` — its PNG is kept but holds the backend's raw unnormalized pixels — rather than returning guessed coordinates.
- `find_ui_elements`, `accessibility_tree` and `wait_for_element` reported window-local AT-SPI2 coordinates, so clicking a reported rectangle landed on whatever occupied that screen position instead of the element — and on GTK4 (which reports every element at `(0,0)`) even the documented `window_geometry` offset workaround missed. Element rectangles are now translated to global screen coordinates (`@ screen (x, y, wxh)`) by matching each AT-SPI2 top-level to exactly one KWin window by process id, caption, and client size. When no unique match exists — a masked process id, identical windows of one process, a window set that changed mid-query, or a failed KWin query — the element reports `@ unavailable (reason)` with no coordinates rather than a position that could click the wrong window.
- `window_geometry` now rounds KWin's fractional geometry values to integers instead of failing with `ValueError`. A fractional window no longer prevents queries for other windows selected with `app_name` (#60).
- `session_start` could still hang, or fail with a bare `subprocess.TimeoutExpired`, when the compositor failed to start while a descendant held the wrapper's output open (#48). The startup handshake used an unbounded `readline()`, so a killed `dbus-run-session` wrapper whose children kept stdout open, or a newline-free partial write, blocked forever. Startup output is now read with a hard deadline, a partial line counts as diagnostics, and session stderr goes to a file so no descendant can block on a full stderr pipe before or after `READY`. A failed handshake always raises `RuntimeError` with the captured stderr and stray stdout (chaining the causal exception when teardown itself times out), and session teardown runs in `finally` so it is not skipped when diagnostics collection fails. If `Popen` itself fails before a session exists, the isolated home is released before the original exception propagates.
- `session_stop` and the `session_start` failure path left compositor, D-Bus, and AT-SPI2 processes running once the session leader had been reaped: the process-group signal looked up the group through the dead leader (`getpgid` → `ESRCH`) and silently sent nothing. The group is now signalled by the leader pid, which `start_new_session` makes the group id, and `session_stop` checks whether the group is actually empty after the leader exits, escalating to `SIGKILL` for descendants that ignore `SIGTERM`. The group id is used only within the session's own start/stop lifecycle; like any pid, it can be recycled by the kernel once every member has exited, so it is not signalled after `session_stop` returns.
- `keyboard_type_unicode` left the typed text on the clipboard, so a later paste could insert it again (a problem for passwords) and the previous clipboard content was lost. It also treated a `wl-copy` still running after 100 ms as success, so a slow or failing copy pasted stale clipboard content while reporting `Typed unicode` (#45). The helper now snapshots every format of the previous selection before it changes anything, offers the text marked with `x-kde-passwordManagerHint` so Klipper and other clipboard managers that honor the hint keep it out of their history, and sends Ctrl+V only after the compositor confirms it owns the selection. After the paste it puts the previous selection back, in every format, and keeps serving it until another copy replaces it, with no time limit; this includes after `session_stop` disconnects a live session. The call reports failure when the snapshot or selection change fails or times out (nothing is pasted then), when no client reads the text within 4 seconds of Ctrl+V, or when restoring the previous selection fails or times out. Text over 1 MiB of UTF-8 is rejected before the clipboard is touched.
- `clipboard_set` waited a fixed 100 ms and reported success even if `wl-copy` had not set the selection yet or failed afterwards. It now waits for `wl-copy` to confirm the selection, up to 5 seconds, and reports `Failed to set clipboard` when it exits with an error or does not finish in time. As before, the text it sets stays on the clipboard after the call until something replaces it.
- The private clipboard helper behind `keyboard_type_unicode` checked the `COPY` length only after connecting to the compositor. While a slow compositor held up the connect roundtrips, the helper kept draining stdin and accepted about 1 MiB of payload before the generic input bound rejected an oversized `COPY` header, so a parent still writing never got `EPIPE` (#69). Command headers are now validated as soon as a complete line arrives, even during connect: an oversized, malformed or unknown header, or an overlong command line, is rejected with a single `ERR protocol <why>` after at most one read chunk past the header, and the previous clipboard is left untouched. A framing failure recorded at header time now stays terminal in every later path too — it prints exactly one `ERR` and exits 2 even when a subsequent `QUIT` or signal completes its bounded restore.
- `screenshot` and `screenshot_after_ms` frame bursts started the Spectacle fallback on mixed-scale layouts where a screen lies outside Spectacle's canvas, such as a screen at a negative position next to a fractionally scaled one. Spectacle releases before 6.7.90 compose mixed scales through OpenCV and aborted there: on Debian's Spectacle 6.3.5 with OpenCV 4.10, the off-canvas screen became a zero-width ROI and `cv::resize` failed `inv_scale_x > 0`. The error was `spectacle failed (exit -6)` plus an OpenCV trace, after several seconds and a crashed Spectacle process (#67). A partly off-canvas screen was squeezed into the clipped region instead. kwin-mcp now recognizes this layout from the KWin topology observed before the capture and does not start Spectacle. On a Spectacle older than 6.7.90 (every Gear-numbered release such as 24.12.3 counts as older), or one whose version cannot be read, the capture fails with an error naming the screens Spectacle cannot place. The version is read with `spectacle --version` only for such a layout, once per screenshot or frame burst. Uniform-scale layouts, mixed-scale layouts inside the canvas, and Spectacle 6.7.90 or later are captured as before.
- `accessibility_tree`, `find_ui_elements`, and `list_windows` returned `(no accessible applications found)` on the first call after `session_start` on distros whose AT-SPI bus launcher lies outside the paths kwin-mcp knew about, such as openSUSE Tumbleweed (`/usr/libexec/at-spi2/at-spi-bus-launcher`). The wrapper looked the launcher up in a fixed list of paths and ran it in the background, so on an unlisted layout nothing owned `org.a11y.Bus` when the app started, Qt apps did not join the accessibility bus, and the user's first query was what finally started it. The session now activates `org.a11y.Bus` synchronously over D-Bus with `dbus-send` before KWin starts, so `dbus-daemon` runs the launcher named by the distro's own service file, and no new dependency is needed. If activation fails, `session_start` reports it as a `Warning:` line instead of hiding it. Thanks to @davidselassie for reporting the launcher path problem in [#8](https://github.com/isac322/agent-kwin/pull/8).
- The `Docs & SEO Review` workflow failed on pull requests from forks even when every check passed: the step that posts the findings as a PR comment got `403 Resource not accessible by integration`, because fork pull requests receive a read-only `GITHUB_TOKEN`. The comment step now runs only for pull requests from branches of this repository; on fork pull requests the findings still appear in the job log.
- Importing `kwin_mcp` failed on systems without libei installed even when no EIS input functionality was used: the shared library was loaded eagerly at import time. It is now loaded lazily on first use, so the server, CLI, and linting, type-checking and packaging environments work without the native library. When `session_start` or `session_connect` reaches for the missing library, the load failure now surfaces through the existing optional-backend path, before any EIS connection is requested from KWin, so `session_start` reports `No input backend available` with an install hint instead of raising an `OSError` that left the started KWin session running. The README Debian/Ubuntu install commands now include `libei1`.
- `keyboard_type_unicode` pasted with Ctrl+V into every app, including terminals (#53). Konsole pastes on Ctrl+Shift+V and passes an unbound Ctrl+V to the program as `^V` (VLNEXT, or a shell's quoted-insert), so the call reported failure and left a `^V` behind that changed the next key: in Konsole running `cat`, the following Return arrived as a literal CR, and in zsh a later bracketed paste ran with its escape sequence quoted. No key sent afterwards can cancel that state without being inserted itself, so the chord is now chosen before anything is pressed, from KWin's active window: Ctrl+Shift+V for terminals known to paste on it (Konsole, Yakuake, GNOME Terminal, GNOME Console, kitty, Alacritty, WezTerm, foot, Ghostty, st, Xfce Terminal, Tilix, Terminator), Ctrl+V for other apps. Recognized terminals with no clipboard paste chord (xterm and urxvt, whose Shift+Insert pastes the primary selection) and windows KWin cannot identify now get a failure result without the clipboard being touched or any key pressed; a terminal whose window class is not recognized still gets Ctrl+V. Typing into Konsole now delivers the text exactly, and a failed call leaves the next key unaltered.
- `session_start` reported `No input backend available` on some libei builds, even though KWin exposed EIS, so every mouse, keyboard, and touch tool was unusable. Reproduced on Fedora 44 and openSUSE Tumbleweed aarch64 (KWin 6.7.5, libei 1.6.0). libei declares `void ei_dispatch(struct ei *ei)`, but kwin-mcp bound it with an `int` return type and stopped the EIS handshake whenever that "value" was negative. A void function leaves whatever the return register held; on those builds it was negative on every call, so the handshake ended before any device was added. `ei_dispatch` is now bound as void and its result ignored; a server disconnect is still reported through `EI_EVENT_DISCONNECT`.
- Processes started by `session_start` and `launch_app` inherited the server's stdin, which over MCP stdio is the JSON-RPC request stream. A launched program that reads stdin, such as a shell script or `cat`, consumed request lines, and those tool calls never got a response. The compositor wrapper and every `launch_app` process, in virtual and live sessions, now get `/dev/null` as stdin.

## [0.8.0] - 2026-09-24

### Added

- Containerized installed-package E2E suite (`docker/e2e.Dockerfile`, `tests/e2e`) collecting 99 tests: engine-level virtual-session coverage plus the installed `kwin-mcp` console entry point over real MCP stdio. Protocol tests verify the exact JSON schemas and wrapper behavior of all 31 tools, including lifecycle and error propagation.
- Nested visual QA that starts Xvfb and a nested KWin Wayland compositor, connects through `session_connect`, and selects the explicit X11/scrot capture backend with `KWIN_MCP_X11_SCREENSHOT=1`. Pixel oracles verify rendered CJK text, `screenshot(include_cursor=...)` cursor localization, material repaint transitions, and `screenshot_after_ms` action-frame sequences.
- `scripts/run-e2e-docker.sh` for reproducible local runs on Docker's native architecture, with retained `environment.json`, `junit.xml`, `pytest.log`, screenshots, and nested Xvfb, KWin, MCP server, and application logs under `artifacts/e2e/`.
- `window_geometry` tool reporting window frame and client rectangles in global screen coordinates via KWin scripting. Accessibility rectangles are surface-local, so until now nothing in the public API could turn a located element into clickable coordinates — the core "find an element, then click it" loop was not expressible with the tools alone. Tool count increased from 30 to 31.
- Element text content in `find_ui_elements`, `wait_for_element` and `accessibility_tree` output (`text='...'`, capped at 200 characters). Editors and entries keep their content in the AT-SPI2 Text interface rather than in the element name, so until now the tools could locate a text widget but never read what it contained.
- Scrollbar and slider positions in element output (`value=current/max`), read from the AT-SPI2 Value interface. Without it a caller could see that a scrollbar exists but not where it sits, which is the only way to observe scrolling.

### Changed

- `docker/e2e.Dockerfile` now builds the project wheel and installs it into `/opt/kwin-mcp-venv` with hash-checked dependencies exported from `uv.lock`, including MCP 1.26.0. The uv builder and Debian trixie base are pinned by digest, and APT resolves against a dated Debian snapshot.
- The `E2E` GitHub Actions workflow now runs Docker natively on `ubuntu-24.04` amd64 and `ubuntu-24.04-arm` arm64. Neither CI nor the local runner requires privileged mode, added capabilities, GPU/DRM device access, or host display access.
- Screenshot success coverage now uses the explicit nested X11/scrot visual mode. One legacy exact-virtual KWin ScreenShot2 success test remains intentionally skipped because KWin's virtual backend does not answer capture requests; its MCP error path remains covered.

### Fixed

- The published package metadata now declares `mcp>=1.0.0,<2`. The 0.7.0 release on PyPI left `mcp` unbounded, so a fresh install could resolve `mcp` 2.x and the server failed at startup with `ModuleNotFoundError: No module named 'mcp.server.fastmcp'`; the constraint already present in the source tree now ships in the released distribution.
- `session_connect` now validates explicit D-Bus and Wayland endpoints, including the requested `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY` socket, before attaching to a live KWin session.
- `list_windows` now filters AT-SPI2 applications with zero top-level windows instead of reporting empty application entries.
- `keyboard_key`, `keyboard_key_down`, and `keyboard_key_up` now return explicit MCP tool errors for unknown key names without terminating the stdio server; invalid mouse button names receive the same error treatment.
- Held EIS state no longer leaks between clients: KWin clears emulated modifiers and pointer buttons when the EIS connection disconnects, as proved by reconnecting to the same nested session and observing lowercase text and an unmodified single click. `mouse_drag` also releases its own pressed button and modifiers in `finally` when an exception interrupts the drag.
- Segfault on Python 3.14 caused by missing `argtypes` on variadic `ei_seat_bind_capabilities` ctypes call
- KWin crashed on startup in minimal environments (containers, CI) because `KDE_FULL_SESSION` / `KDE_SESSION_VERSION` pushed it onto the full Plasma session path; both are now stripped from the compositor's environment only, so launched apps still see them
- `session_start` could hang forever when KWin died during startup: the wrapper script waited on the Wayland socket in an unbounded loop, so the `READY` handshake never returned. The wait is now bounded, reports `FAILED`, and the resulting error includes KWin's stderr
- `accessibility_tree` and `find_ui_elements` failed with `TypeError: 'type' object is not iterable` on newer PyGObject releases; element states now come from `state_set.get_states()` instead of iterating the `Atspi.StateType` enum
- `session_start` aborted with a `dbus.DBusException` instead of degrading gracefully when KWin exposes no EIS interface; the input backend is now reported as unavailable, as intended
- `screenshot` shelled out to spectacle unconditionally; it now uses the KWin ScreenShot2 D-Bus interface first (as documented) and falls back to spectacle, reporting the original D-Bus error when the fallback is unusable
- KWin ScreenShot2 capture read the pixel pipe only after the D-Bus call returned, so a frame larger than the pipe buffer could stall the call; the pipe is now drained concurrently while the call is in flight
- ScreenShot2 calls that never reply now have an explicit capture timeout; failed captures stop and join the pipe reader and close both pipe file descriptors, preventing thread and descriptor accumulation across retries.
- `window_geometry` and `focus_window` now use a bounded KWin geometry helper query and report a clear timeout instead of hanging when KWin does not answer.
- With `KWIN_MCP_X11_SCREENSHOT=1`, absolute EIS pointer moves are mirrored to X11 with `xdotool`, keeping the cursor captured by `scrot` synchronized with the automated Wayland pointer and surfacing mirror failures or timeouts.
- E2E artifacts are now readable across container, host, and CI UID boundaries: the runner creates a container-writable artifact root, environment evidence uses mode `0644`, and CI grants recursive read and directory traversal access before upload.
- EIS input injection started emulating before the compositor had resumed the devices, which libei rejects (`ei_device_keyboard_key: device is not emulating`) and which silently dropped every injected event; `_negotiate_devices` now waits for `EI_EVENT_DEVICE_RESUMED` on the pointer and keyboard before calling `ei_device_start_emulating`, falling back to the previous unconditional start if a device does not resume within the handshake budget
- `focus_window` reported success while doing nothing on Wayland: it asked AT-SPI2 to grab focus, which neither raises nor activates a window there. It now activates through KWin scripting, and the `[active]` marker in `list_windows` follows it
- `mouse_scroll(discrete=True)` was silently dropped: libei counts discrete scrolling in 120ths of a wheel detent, so a click count was rejected as a suspicious fraction. Detents are now scaled and split correctly, including for negative deltas with `steps`
- `keyboard_type_unicode` gave up when `wtype` failed instead of falling back to the documented wl-copy + Ctrl+V path. KWin does not implement the virtual-keyboard Wayland protocol, so `wtype` always fails there and non-ASCII input never worked on Plasma
- `session_stop` left applications started by `launch_app` running: they are children of the caller, not of the session's process group, so the group signal never reached them. A surviving app also kept writing into an isolated home and defeated its removal, which surfaced as a leaked directory on slower machines. Apps are now terminated and reaped first, and the home removal retries instead of ignoring errors
- Installation docs omitted the native build prerequisites needed when installing kwin-mcp builds `pygobject` and `dbus-python` from source, as happens in the isolated environments created by `uv tool install kwin-mcp`, `uvx kwin-mcp`, and `uv sync`. The README now lists these build dependencies alongside the runtime system dependencies, including the Debian 13 runtime package `kde-spectacle`; CONTRIBUTING.md links to that list instead of duplicating it, and the AI agent integration guide separates `uvx: command not found` from native build failures

## [0.7.0] - 2026-03-29

### Added

- `session_connect` tool for attaching to an existing KWin session (real desktop or container) instead of creating an isolated virtual one. Defaults to `$DBUS_SESSION_BUS_ADDRESS` and `$WAYLAND_DISPLAY` from the environment. Clipboard is always enabled for live sessions.
- `--default-live-session` flag for both MCP server (`kwin-mcp`) and CLI (`kwin-mcp-cli`) to switch the default session mode from virtual to live. When active, `session_connect` becomes the recommended tool and `session_start` requires explicit invocation.
- `LiveSession` class in `session.py` for managing connections to existing KWin compositors without lifecycle management
- `SessionType` enum (`VIRTUAL` / `LIVE`) and `session_type` field on `SessionInfo` for distinguishing session types

### Changed

- `session_stop` now only disconnects (without killing KWin or pre-existing apps) when used with live sessions
- Error messages for missing sessions now mention both `session_start` and `session_connect`
- Clipboard error messages now mention `session_connect` as an alternative (clipboard is always enabled for live sessions)
- Tool count increased from 29 to 30

## [0.6.0] - 2026-02-25

### Added

- `isolate_home` option in `session_start` to create a temporary HOME directory with isolated XDG directories (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME`), preventing apps from reading/writing host user settings
- `keep_home` option in `session_start` to preserve the isolated home directory after `session_stop`, useful for inspecting app-generated config/data files
- `list_windows` now shows per-window titles and `[active]`/`[focused]` state markers using AT-SPI2 `ACTIVE`/`FOCUSED` states
- `states` parameter for `find_ui_elements` to filter elements by AT-SPI2 states (e.g. `["focused"]`, `["active", "visible"]`). Query can be empty when filtering by states only.
- `expected_states` parameter for `wait_for_element` to wait until elements have specific AT-SPI2 states (e.g. wait for a window to become `["active"]`)
- `role` parameter for `accessibility_tree` to filter the tree to specific element types (e.g. `"button"`, `"check box"`). Non-matching elements are hidden but their children are still traversed.

### Changed

- AT-SPI2 subprocess queries (`_run_atspi`) now retry once on failure with a 0.5s delay, improving resilience against transient AT-SPI2 bus instability
- `find_ui_elements` and `wait_for_element` result messages now include a descriptive search summary with all filter criteria (query, states)

## [0.5.1] - 2026-02-23

### Fixed

- `session_start` `screen_width`/`screen_height` parameters were being ignored — now correctly passed as `--width`/`--height` flags to `kwin_wayland`

### Added

- `keep_screenshots` option in `session_start` to preserve screenshot files after `session_stop`, useful for debugging and CI artifact collection
- SEO documentation guidelines in `CLAUDE.md`, `docs-seo` custom agent, `release-notes` skill, GitHub issue/PR templates, and `CONTRIBUTING.md`

## [0.5.0] - 2026-02-23

### Added

- **`AutomationEngine` (`core.py`)**: MCP-independent automation logic extracted from `server.py` into a standalone reusable class covering session, input, screenshot, and accessibility operations
- **Interactive CLI (`kwin-mcp-cli`)**: New entry point with REPL and pipe mode for testing all 29 tools without an MCP client

### Changed

- `server.py` simplified to thin MCP wrappers delegating to `AutomationEngine`
- Improved AT-SPI2 bus address propagation and reduced launcher sleep time

## [0.4.2] - 2026-02-22

### Changed

- Added JSON Schema `description` fields to all parameters across all 29 MCP tools for improved discoverability and client-side documentation
- Rewrote `README.md` with complete tool reference tables, architecture diagram, and SEO-optimized metadata

## [0.4.1] - 2026-02-22

### Fixed

- Explicitly pass `KWIN_WAYLAND_NO_PERMISSION_CHECKS` and `KWIN_SCREENSHOT_NO_PERMISSION_CHECKS` env vars directly to the KWin process in the wrapper script — environment inheritance through `dbus-run-session` was unreliable, causing restricted Wayland protocols (e.g. `org_kde_plasma_window_management`) and `X-KDE-Wayland-Interfaces` desktop file declarations to not take effect

## [0.4.0] - 2026-02-22

### Added

- **Restricted Wayland protocol access**: Set `KWIN_WAYLAND_NO_PERMISSION_CHECKS=1` in isolated sessions, enabling clients to bind `org_kde_plasma_window_management` and other KWin-restricted protocols — critical for testing apps that use Plasma's TasksModel / window management APIs
- **App stdout/stderr capture**: `launch_app` and `session_start` now redirect app output to per-app log files, with a new `read_app_log` MCP tool to retrieve logs by PID
- **Wayland protocol diagnostics**: New `wayland_info` MCP tool runs `wayland-info` inside the session to enumerate exposed Wayland globals (useful for verifying protocol availability)
- **Environment variable passthrough**: `session_start` and `launch_app` now accept an `env` parameter for passing extra environment variables to launched apps
- **Shell-aware command parsing**: Commands are now parsed with `shlex.split()` instead of `str.split()`, correctly handling quoted arguments (e.g. `bash -c 'echo hello world'`)

### Changed

- `Session.launch_app()` now returns `AppInfo` (with pid, command, log_path) instead of a bare `int` PID
- `SessionInfo` now tracks all launched apps via an `apps` dict keyed by PID

## [0.3.0] - 2026-02-22

### Added

- M5.1 E2E input features: touch input (tap, swipe, pinch, multi-finger swipe), clipboard (get/set), Unicode text input (wtype/wl-copy fallback), window management (launch_app, list_windows, focus_window), `dbus_call`, and `wait_for_element` — 17 new MCP tools total

### Fixed

- External binary missing errors now return helpful install instructions instead of raw `FileNotFoundError` (affects `wl-clipboard`, `wtype`, `dbus-send`, `spectacle`)

## [0.2.0] - 2026-02-20

### Added

- **Composite frame capture**: Action tools (`mouse_click`, `mouse_move`, `mouse_drag`, `keyboard_type`, `keyboard_key`) now accept an optional `screenshot_after_ms` parameter to capture screenshots at specified delays (in milliseconds) after the action completes
- Fast D-Bus screenshot capture via KWin ScreenShot2 interface (~30-70ms per frame vs ~200-300ms with spectacle CLI)
- Optimized burst capture with two-phase pipeline: raw frame capture with accurate timing, then deferred PNG encoding
- `KWIN_SCREENSHOT_NO_PERMISSION_CHECKS=1` environment variable automatically set for isolated sessions to enable direct D-Bus screenshot access

## [0.1.0] - 2026-02-20

### Added

- Isolated KWin Wayland session management (`session_start`, `session_stop`)
- Screenshot capture via KWin's ScreenShot2 D-Bus interface
- Accessibility tree inspection using AT-SPI2
- UI element search by name, role, or description
- Mouse input: click, move, scroll, drag via KWin EIS (Emulated Input Server)
- Keyboard input: text typing and key combinations via KWin EIS
- FastMCP-based MCP server with stdio transport

[Unreleased]: https://github.com/isac322/agent-kwin/compare/v1.0.2...HEAD
[1.0.2]: https://github.com/isac322/agent-kwin/compare/v1.0.1...v1.0.2
[1.0.1]: https://github.com/isac322/agent-kwin/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/isac322/agent-kwin/compare/v0.12.0...v1.0.0
[0.12.0]: https://github.com/isac322/agent-kwin/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/isac322/agent-kwin/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/isac322/agent-kwin/compare/v0.9.1...v0.10.0
[0.9.1]: https://github.com/isac322/agent-kwin/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/isac322/agent-kwin/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/isac322/agent-kwin/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/isac322/agent-kwin/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/isac322/agent-kwin/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/isac322/agent-kwin/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/isac322/agent-kwin/compare/v0.4.2...v0.5.0
[0.4.2]: https://github.com/isac322/agent-kwin/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/isac322/agent-kwin/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/isac322/agent-kwin/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/isac322/agent-kwin/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/isac322/agent-kwin/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/isac322/agent-kwin/releases/tag/v0.1.0
