---
name: migrate
description: Update skills, instruction files, prompts and permission lists that were written for kwin-mcp 0.11 or 0.12 to the tools of kwin-mcp 1.0. Use it when a file names an old tool such as mouse_click or accessibility_tree, when a call fails with "Removed in kwin-mcp 1.0", or when the user asks to migrate or upgrade kwin-mcp.
---

# Migrate from kwin-mcp 0.11 or 0.12 to 1.0

kwin-mcp 1.0 replaced its 37 tools with 29. There are no aliases: files that name the old tools or arguments mislead the agent that reads them.

If you only need to act on an old text now, translate it with the tables below and go on. Offer the migration of the file afterwards.

## Procedure

1. **Find the files.** Run `agent-kwin migrate`, or `uvx --from kwin-mcp agent-kwin migrate` when kwin-mcp is not installed as a command. It changes nothing. It searches the skills, instruction files and settings of Claude Code, Codex, Antigravity and OpenCode in the current project and in the home directory, and prints each old name with its file, line and replacement. It skips files that do not mention kwin and instruction files in subdirectories of the project: name such files or directories as arguments, or search the whole project with `agent-kwin migrate .`. Without a shell, search these places for the names in the tables.
2. **Read each file as a whole** before you change it. The search finds names, not meaning: it misses arguments with ordinary names (`x`, `query`, `key`), and a match can belong to another tool.
3. **Show the user** which files you want to change and how, and wait for agreement. These are the user's own files.
4. **Edit** with the tables and rules below. Keep the wording, the language and everything that does not concern kwin-mcp.
5. **Check:** run the search again, and compare every changed call with the input schema of the tool.

Do not edit files of installed plugins or packages (such as `~/.claude/plugins`): update the plugin instead. Do not change history such as changelogs.

## Rules

- **Calls, not only names.** Coordinates are objects: `mouse_click(x=10, y=20)` becomes `pointer_click(target={x: 10, y: 20})`.
- **Tool prefixes stay.** `mcp__kwin-mcp__mouse_click` becomes `mcp__kwin-mcp__pointer_click`.
- **Permission lists: keep the meaning.** One old name can become a tool that does more. `window_place` moves, resizes and assigns a desktop, and `pointer_hold` presses, moves and releases. Tell the user when an allowed tool can do more than the old one. `window_close` still asks on a live desktop.
- **Starting an app is a second call.** `session_start(app_command=...)` becomes `session_start()` and then `app_launch(command=...)`.
- **Prefer refs.** Where an old text searches an element and then clicks its coordinates, `element_query` followed by `pointer_click(target={ref: ...})` is the better replacement.
- **Key combinations are one string:** `modifiers=["ctrl", "shift"]` becomes `modifiers="ctrl+shift"`.
- **Unknown arguments are errors now.** They used to be ignored.
- **Python module:** `python -m kwin_mcp` becomes `kwin-mcp`. There is nothing to import any more.
- **Registration stays:** `uvx kwin-mcp` and `kwin-mcp` need no change. A pinned version such as `kwin-mcp==0.12.0` keeps the old tools until the pin is removed.
- **Variables:** `KWIN_MCP_ATSPI_DIRECT_START` and `KWIN_MCP_X11_SCREENSHOT` are now `AGENT_KWIN_ATSPI_DIRECT_START` and `AGENT_KWIN_X11_SCREENSHOT`. The `kwin-mcp` command accepts both.

## Tools

`{x,y}` is a point in global logical pixels. Every `target` also accepts `{ref, dx, dy}` with a ref from `element_query`.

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

## Arguments

Arguments that are not listed keep their name and meaning.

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
