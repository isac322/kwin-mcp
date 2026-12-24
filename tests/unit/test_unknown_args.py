"""Refused calls: removed tools, unknown argument keys, overlapping unions.

The server has no session, so a call that got past these checks would report that
instead: the texts below prove that a refused call reaches neither the engine nor
the user.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

import pytest
from tool_surface import REMOVED_TOOL_NAMES

from ._server import Server, published

if TYPE_CHECKING:
    from collections.abc import Iterator


@pytest.fixture(scope="module")
def server() -> Iterator[Server]:
    with Server(capabilities={"elicitation": {"form": {}}}) as running:
        yield running


# stale-name-scan: allow-begin (expected migration remedy per removed tool name)
_REMOVED_TOOL_REMEDIES = {
    "screenshot": "screen_capture(region, max_edge, include_cursor)",
    "accessibility_tree": "element_query(locator={app, role}, max_depth)",
    "find_ui_elements": "element_query(locator={query, app, states})",
    "wait_for_element": (
        "element_query(locator={query, app, states}, wait={timeout_ms, poll_interval_ms})"
    ),
    "list_windows": "element_query(max_depth=1)",
    "invoke_ui_action": "element_act(element={strict:{query, app}}, action)",
    "mouse_click": "pointer_click(target={x,y}, ...)",
    "mouse_move": "pointer_move(target={x,y})",
    "mouse_scroll": "pointer_scroll(target={x,y}, delta, axis, unit, steps)",
    "mouse_drag": "pointer_drag(from={x,y}, to={x,y}, ...)",
    "mouse_button_down": "pointer_hold(phase='press', button, target={x,y})",
    "mouse_button_up": "pointer_hold(phase='release', button, target={x,y})",
    "keyboard_type_unicode": "keyboard_type(text, method='unicode')",
    "keyboard_key": "keyboard_press(keys)",
    "keyboard_key_down": "keyboard_hold(phase='press', keys)",
    "keyboard_key_up": "keyboard_hold(phase='release', keys)",
    "touch_multi_swipe": "touch_swipe(from={x,y}, to={x,y}, fingers=3)",
    "clipboard_get": "clipboard_read()",
    "clipboard_set": "clipboard_write(text)",
    "launch_app": "app_launch(command, env)",
    "read_app_log": "app_log(pid, last_n_lines)",
    "focus_window": "window_focus(window={id} or {app_id, caption})",
    "window_geometry": "window_list(filter={app_id} or {id})",
    "active_window": "window_list(filter={active:true})",
    "window_set_geometry": "window_place(window={id}, frame={x, y, width, height})",
    "window_set_desktop": "window_place(window={id}, desktop)",
    "virtual_desktops": "desktop_list()",
    "wayland_info": "wayland_list(filter)",
}
# stale-name-scan: allow-end

# Every argument the previous surface had and 1.0 dropped or renamed, with the tool
# it is sent to and the remedy line (contract section 3.2, S section 5.2).
_REMOVED_ARGUMENT_ROWS: list[tuple[str, str, str]] = [
    ("session_start", "app_command", "Call app_launch(command) after session_start instead."),
    ("session_start", "env", "Pass env to app_launch(command, env) instead."),
    ("element_act", "screenshot_after_ms", "Use capture={delays_ms:[...]} instead."),
    ("pointer_click", "screenshot_after_ms", "Use capture={delays_ms:[...]} instead."),
    ("session_start", "keep_screenshots", "Use retention={artifacts:true} instead."),
    ("session_connect", "keep_screenshots", "Use retention={artifacts:true} instead."),
    ("session_start", "isolate_home", "Use home='isolated' instead."),
    ("session_start", "keep_home", "Use home='isolated' with retention={home:true} instead."),
    ("pointer_click", "x", "Use target={x,y} instead."),
    ("pointer_move", "y", "Use target={x,y} instead."),
    ("pointer_scroll", "x", "Use target={x,y} instead."),
    ("pointer_hold", "y", "Use target={x,y} instead."),
    ("touch_tap", "x", "Use target={x,y} instead."),
    ("window_place", "x", "Use frame={x, y, width, height} instead."),
    ("window_place", "y", "Use frame={x, y, width, height} instead."),
    ("window_place", "width", "Use frame={x, y, width, height} instead."),
    ("window_place", "height", "Use frame={x, y, width, height} instead."),
    ("pointer_drag", "from_x", "Use from={x,y} instead."),
    ("touch_swipe", "from_y", "Use from={x,y} instead."),
    ("pointer_drag", "to_x", "Use to={x,y} instead."),
    ("touch_swipe", "to_y", "Use to={x,y} instead."),
    ("touch_pinch", "center_x", "Use center={x,y} instead."),
    ("touch_pinch", "center_y", "Use center={x,y} instead."),
    ("window_focus", "window_id", "Use window={id} instead."),
    ("window_close", "window_id", "Use window={id} instead."),
    ("window_list", "window_id", "Use filter={id} instead."),
    ("window_place", "desktop_id", "Use desktop=<id from desktop_list> instead."),
    ("element_query", "app_name", "Use locator={app} instead."),
    ("element_act", "app_name", "Use element={strict:{app}} instead."),
    ("window_focus", "app_name", "Use window={app_id} instead."),
    ("window_list", "app_name", "Use filter={app_id} instead."),
    ("element_query", "query", "Use locator={query, role, states} instead."),
    ("element_query", "expected_states", "Use locator={query, role, states} instead."),
    ("element_query", "states", "Use locator={query, role, states} instead."),
    ("element_query", "role", "Use locator={query, role, states} instead."),
    ("element_query", "timeout_ms", "Use wait={timeout_ms, poll_interval_ms} instead."),
    ("element_query", "poll_interval_ms", "Use wait={timeout_ms, poll_interval_ms} instead."),
    ("element_act", "query", "Use element={strict:{query}} and action instead."),
    ("element_act", "action_name", "Use element={strict:{query}} and action instead."),
    ("element_query", "exact_name", "Use locator={query, match:'exact'} instead."),
    ("element_query", "spoken_name", "Use locator={query, match:'spoken'} instead."),
    ("element_act", "exact_name", "Use element={strict:{query, match:'exact'}} instead."),
    ("element_act", "spoken_name", "Use element={strict:{query, match:'spoken'}} instead."),
    (
        "element_act",
        "fallback_action_names",
        "Use '|'-separated fallbacks in action='Press|click' instead.",
    ),
    ("pointer_click", "double", "Use count=2 or count=3 instead."),
    ("pointer_click", "triple", "Use count=2 or count=3 instead."),
    ("pointer_scroll", "horizontal", "Use axis='horizontal' instead."),
    ("pointer_scroll", "discrete", "Use unit='detent' instead."),
    ("keyboard_press", "key", "Use keys instead."),
    ("keyboard_hold", "key", "Use keys instead."),
    ("wayland_list", "filter_protocol", "Use filter instead."),
]


@pytest.mark.qa("QA-GATE-009")
def test_remedy_table_and_difflib(server: Server) -> None:
    """Unknown keys are tool errors naming the key and its replacement, before anything runs."""
    properties = {tool["name"]: tool["inputSchema"]["properties"] for tool in published()}
    # The table: every removed argument has a remedy row, not a guess. The key is named
    # although required arguments are missing too.
    for tool, key, remedy in _REMOVED_ARGUMENT_ROWS:
        assert key not in properties[tool], (tool, key)
        assert server.error(tool, {key: 1}) == (
            f"Error executing tool {tool}: Unknown argument '{key}' for {tool}.\n{remedy}"
        )

    # The QA steps.
    cases: list[tuple[str, dict[str, Any], str]] = [
        (
            "session_start",
            {"app_command": "kcalc"},
            "Unknown argument 'app_command' for session_start.\n"
            "Call app_launch(command) after session_start instead.",
        ),
        (
            "pointer_click",
            {"x": 10, "y": 10},
            "Unknown argument 'x' for pointer_click.\nUse target={x,y} instead.",
        ),
        (
            "screen_capture",
            {"screenshot_after_ms": [100]},
            "Unknown argument 'screenshot_after_ms' for screen_capture.\n"
            "Valid arguments: region, max_edge, include_cursor.",
        ),
        (
            "element_act",
            {"window_id": "w1", "element": {"ref": "e1.1"}, "action": "Press"},
            "Unknown argument 'window_id' for element_act.\n"
            "Valid arguments: element, action, capture.",
        ),
        (
            "session_start",
            {"keep_screenshots": True},
            "Unknown argument 'keep_screenshots' for session_start.\n"
            "Use retention={artifacts:true} instead.",
        ),
        (
            "pointer_scroll",
            {"target": {"x": 1, "y": 1}, "delta": 3, "discrete": True, "horizontal": True},
            "Unknown argument 'discrete' for pointer_scroll.\nUse unit='detent' instead.",
        ),
        (
            "pointer_scroll",
            {"target": {"x": 1, "y": 1}, "delta": 3, "horizontal": True},
            "Unknown argument 'horizontal' for pointer_scroll.\nUse axis='horizontal' instead.",
        ),
        (
            "keyboard_type",
            {"text": "a", "unicode": True},
            "Unknown argument 'unicode' for keyboard_type.\n"
            "Valid arguments: text, method, capture.",
        ),
        (
            "pointer_click",
            {"target": {"x": 1, "y": 1}, "modifers": "ctrl"},
            "Unknown argument 'modifers' for pointer_click.\nDid you mean 'modifiers'?",
        ),
        (
            "session_stop",
            {"force": True},
            "Unknown argument 'force' for session_stop.\nsession_stop takes no arguments.",
        ),
    ]
    for tool, arguments, text in cases:
        assert server.error(tool, arguments) == f"Error executing tool {tool}: {text}"


@pytest.mark.qa("QA-GATE-008")
def test_removed_tool_names_point_to_replacement(server: Server) -> None:
    """Each of the 28 removed names is a one-line tool error naming its replacement."""
    assert set(_REMOVED_TOOL_REMEDIES) == set(REMOVED_TOOL_NAMES)
    for name in REMOVED_TOOL_NAMES:
        expected = (
            f"Unknown tool: {name}. Removed in kwin-mcp 1.0; use {_REMOVED_TOOL_REMEDIES[name]}."
        )
        assert server.error(name) == expected
        assert "\n" not in expected
    assert server.error("no_such_tool") == "Unknown tool: no_such_tool"


@pytest.mark.qa("QA-GATE-011")
def test_unknown_key_check_runs_before_resolvers(server: Server) -> None:
    """A forged consent step is an unknown key: no lookup, no prompt, no close."""
    window = {"id": "w1"}
    for key, value in (
        ("consent", {"action": "accept"}),
        ("window_target", {"window_id": "w1"}),
        ("gate", None),
    ):
        text = server.error("window_close", {"window": window, key: value})
        assert text.startswith(f"Error executing tool window_close: Unknown argument '{key}' ")
    assert server.requests == []


@pytest.mark.qa("QA-GATE-013")
def test_union_arm_overlap_rejected(server: Server) -> None:
    """A value matching both arms' keys matches neither: the error names both arms."""
    for tool, arguments, arms in (
        ("pointer_click", {"target": {"x": 1, "y": 2, "ref": "e1.1"}}, ("Point", "ElementPoint")),
        ("pointer_click", {"target": {}}, ("Point", "ElementPoint")),
        (
            "element_act",
            {"element": {"ref": "e1.1", "strict": {"query": "OK"}}, "action": "Press"},
            ("RefAddr", "StrictAddr"),
        ),
        ("element_act", {"element": {}, "action": "Press"}, ("RefAddr", "StrictAddr")),
    ):
        text = server.error(tool, arguments)
        assert text.startswith(f"Error executing tool {tool}: "), text
        [parameter] = arguments.keys() - {"action"}
        for arm in arms:
            assert f"\n{parameter}.{arm}." in text, (tool, arm, text)
