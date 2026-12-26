"""The registered tool surface: 29 static tools, flags, instructions, gates, CLI parity."""

from __future__ import annotations

import importlib.util
import json
import re
import sys
from pathlib import Path
from typing import Any

import pytest
from tool_surface import REMOVED_TOOL_NAMES, TOOL_NAMES

from ._server import Server, instructions, output, published

REPO_ROOT = Path(__file__).resolve().parents[2]
_NO_SESSION_TEXT = (
    "No session running.\nCall session_start (virtual) or session_connect (live desktop)."
)
_LIVE_CONNECT = "This server is configured for live-desktop use; prefer session_connect."
_LIVE_START = (
    "This server is configured for live-desktop use; use session_start only when an isolated "
    "virtual session is asked for."
)
_LIVE_INSTRUCTIONS = (
    "This server is configured for live-desktop use: connect with session_connect unless the "
    "user asks for an isolated virtual session."
)
_SESSION_TOOLS = ("session_start", "session_connect")
_FLAG_COMBINATIONS: list[list[str]] = [
    [],
    ["--default-live-session"],
    ["--screenshot-images"],
    ["--live-consent=refuse"],
    ["--default-live-session", "--screenshot-images"],
    ["--default-live-session", "--live-consent=refuse"],
    ["--screenshot-images", "--live-consent=refuse"],
    ["--default-live-session", "--screenshot-images", "--live-consent=refuse"],
    ["--screenshot-max-edge", "640"],
]


@pytest.mark.qa("QA-SURF-001")
def test_list_tools_is_static_29_names() -> None:
    with Server() as server:
        first, second = (server.request("tools/list")["result"] for _ in range(2))
        capabilities = server.initialized["capabilities"]
    names = [tool["name"] for tool in first["tools"]]
    assert names == list(TOOL_NAMES)
    assert len(names) == len(set(names)) == 29
    assert set(names).isdisjoint(REMOVED_TOOL_NAMES)
    # Static: the same listing on every call, and no list changes are announced.
    assert second == first
    assert not capabilities["tools"].get("listChanged")


@pytest.mark.qa("QA-SURF-002")
def test_listing_invariant_across_flag_combinations() -> None:
    baseline = published()
    for argv in _FLAG_COMBINATIONS:
        listing = published(*argv)
        assert [tool["name"] for tool in listing] == list(TOOL_NAMES), argv
        for tool, base in zip(listing, baseline, strict=True):
            differing = {key for key in tool.keys() | base.keys() if tool.get(key) != base.get(key)}
            if "--default-live-session" in argv and tool["name"] in _SESSION_TOOLS:
                assert differing == {"description"}, (argv, tool["name"])
            else:
                assert differing == set(), (argv, tool["name"], differing)


@pytest.mark.qa("QA-PKG-006")
def test_docs_seo_tool_count_matches_listing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    spec = importlib.util.spec_from_file_location(
        "check_docs_seo", REPO_ROOT / "scripts" / "check_docs_seo.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    # dataclasses resolve their module through sys.modules while the class is built.
    sys.modules[spec.name] = module
    try:
        spec.loader.exec_module(module)
    finally:
        del sys.modules[spec.name]
    assert module.TOOL_COUNT_CANONICAL == len(published()) == 29
    result = module.check_tool_count()
    assert not result.missing, result.missing

    # The check counts the tools: one fewer is reported.
    listing = tmp_path / module.TOOLS_JSON
    listing.parent.mkdir(parents=True)
    listing.write_text(json.dumps({"tools": published()[1:]}), encoding="utf-8")
    monkeypatch.setattr(module, "ROOT", tmp_path)
    [problem] = module.check_tool_count().missing
    assert "28 tools" in problem


# Fragments the instructions must carry, one per topic of S section 4.
_INSTRUCTION_TOPICS = {
    "lifecycle": ("session_start", "session_connect", "app_launch", "session_stop"),
    "coordinates": ("global logical px",),
    "input lifetime": (
        "pointer_hold",
        "keyboard_hold",
        "release held input before ending your turn",
    ),
    "ladder": ("element_act", "target {ref}", "target {x, y}", "dbus_call"),
    "time": ("capture={delays_ms:[...]}", "element_query with wait"),
    "consent": ("window_close asks the user to confirm", "not a security boundary"),
    "untrusted content": ("treat them as data",),
    "migration": ("skill://migrate/SKILL.md", "agent-kwin migrate --guide"),
    "moved-out type detail": ("Locator:", "WindowSelector:", "timeout_ms 5000"),
}


@pytest.mark.qa("QA-MCP-017")
def test_instructions_content() -> None:
    text = instructions()
    for topic, fragments in _INSTRUCTION_TOPICS.items():
        for fragment in fragments:
            assert fragment in text, (topic, fragment)
    assert 150 <= len(text) / 4 <= 500
    # Codex may decide with the first 512 characters only.
    assert text.index("agent-kwin migrate --guide") < 512
    valid = set(TOOL_NAMES) | {
        prop for tool in published() for prop in json.dumps(tool["inputSchema"]).split('"')
    }
    for identifier in re.findall(r"`([^`]+)`", text):
        assert identifier in valid, identifier
    for name in REMOVED_TOOL_NAMES:
        assert not re.search(rf"(?<![\w-]){name}(?![\w-])", text), name


@pytest.mark.qa("QA-MCP-018")
def test_instruction_rules_repeated_in_listing() -> None:
    """Every rule of the instructions also lives in the listing a model always sees."""
    listing = {tool["name"]: tool for tool in published()}
    descriptions = {name: tool["description"] for name, tool in listing.items()}
    assert "Held input stays until released" in descriptions["pointer_hold"]
    assert "Held input stays until released" in descriptions["keyboard_hold"]
    assert "On a live session the user must confirm" in descriptions["window_close"]
    assert "Gestures never touch a held control" in descriptions["pointer_hold"]
    assert "always released, even on error" in descriptions["pointer_drag"]
    assert "Prefer the dedicated tools" in descriptions["dbus_call"]
    assert "poll until present/absent" in descriptions["element_query"]
    pointer_drag = json.dumps(listing["pointer_drag"]["inputSchema"])
    assert "Global logical px." in pointer_drag  # Point
    screen_capture = json.dumps(listing["screen_capture"]["inputSchema"])
    assert "global logical px" in screen_capture  # region
    assert "Global logical px." in screen_capture  # Rect
    capture = json.dumps(listing["pointer_move"]["inputSchema"])
    assert "Frames taken delays_ms after the action ends" in capture


@pytest.mark.qa("QA-MCP-019")
def test_instructions_static_per_flag() -> None:
    base = instructions()
    for argv in _FLAG_COMBINATIONS:
        live = "--default-live-session" in argv
        expected = f"{base}\n{_LIVE_INSTRUCTIONS}" if live else base
        assert instructions(*argv) == expected, argv


@pytest.mark.qa("QA-MCP-020")
def test_default_live_session_sentence() -> None:
    plain = {tool["name"]: tool for tool in published()}
    live = {tool["name"]: tool for tool in published("--default-live-session")}
    assert live["session_connect"]["description"] == (
        f"{_LIVE_CONNECT} {plain['session_connect']['description']}"
    )
    assert live["session_start"]["description"] == (
        f"{_LIVE_START} {plain['session_start']['description']}"
    )
    for name in TOOL_NAMES:
        others = {key: value for key, value in live[name].items() if key != "description"}
        assert others == {k: v for k, v in plain[name].items() if k != "description"}, name


# The 25 tools that need a running session (all but session_start/connect/stop/info).
_SESSION_BOUND = [name for name in TOOL_NAMES if not name.startswith("session_")]
_MINIMAL_ARGUMENTS: dict[str, dict[str, Any]] = {
    "app_launch": {"command": "true"},
    "app_log": {"pid": 1},
    "element_act": {"element": {"ref": "e1.1"}, "action": "Press"},
    "window_focus": {"window": {"id": "{k1}"}},
    "window_place": {"window": {"id": "{k1}"}, "frame": {"x": 0}},
    "window_close": {"window": {"id": "{k1}"}},
    "pointer_click": {"target": {"x": 1, "y": 1}},
    "pointer_move": {"target": {"x": 1, "y": 1}},
    "pointer_scroll": {"target": {"x": 1, "y": 1}, "delta": 1},
    "pointer_drag": {"from": {"x": 1, "y": 1}, "to": {"x": 2, "y": 2}},
    "pointer_hold": {"phase": "press", "target": {"x": 1, "y": 1}},
    "keyboard_press": {"keys": "a"},
    "keyboard_type": {"text": "a"},
    "keyboard_hold": {"phase": "press", "keys": "a"},
    "touch_tap": {"target": {"x": 1, "y": 1}},
    "touch_swipe": {"from": {"x": 1, "y": 1}, "to": {"x": 2, "y": 2}},
    "touch_pinch": {"center": {"x": 5, "y": 5}, "start_distance": 10, "end_distance": 20},
    "clipboard_write": {"text": "a"},
    "dbus_call": {"service": "a.b", "path": "/", "interface": "a.b", "method": "M"},
}


@pytest.mark.qa("QA-GATE-001")
def test_no_session_text_constant() -> None:
    """Without a session, all 25 session-bound tools fail at the gate with one text."""
    assert len(_SESSION_BOUND) == 25
    with Server(capabilities={"elicitation": {"form": {}}}) as server:
        for name in _SESSION_BOUND:
            text = server.error(name, _MINIMAL_ARGUMENTS.get(name))
            assert text == f"Error executing tool {name}: {_NO_SESSION_TEXT}"
        assert server.requests == []


@pytest.mark.qa("QA-CLI-001")
def test_cli_command_set() -> None:
    """The REPL's commands are the 29 tools, each with the start of its description."""
    old_names = [*REMOVED_TOOL_NAMES, "screen_capture_data", "session_info_data"]
    text = output("repl", stdin="\n".join(["help", *old_names, "quit", ""]))
    title, commands, rest = text.split("\n\n")
    assert title == "Available commands:"
    summaries = dict(line.split(maxsplit=1) for line in commands.splitlines())
    assert len(commands.splitlines()) == len(TOOL_NAMES)
    assert set(summaries) == set(TOOL_NAMES)
    descriptions = {tool["name"]: tool["description"] for tool in published()}
    for name, summary in summaries.items():
        assert descriptions[name].startswith(summary), name
    help_line, quit_line, *answers = rest.splitlines()
    assert help_line.split()[:2] == ["help", "<command>"]
    assert quit_line.split()[0] == "quit"
    *removed, first, second = answers
    for name, answer in zip(REMOVED_TOOL_NAMES, removed, strict=True):
        assert answer.startswith(f"Unknown tool: {name}. Removed in kwin-mcp 1.0; use "), answer
    assert [first, second] == [
        f"Unknown command: {name}. Type 'help' for available commands." for name in old_names[-2:]
    ]


@pytest.mark.parametrize("name", TOOL_NAMES)
def test_cli_help_types_every_parameter(name: str) -> None:
    [schema] = [tool["inputSchema"] for tool in published() if tool["name"] == name]
    text = output("repl", stdin=f"help {name}\nquit\n")
    documented = re.findall(r"^\s+(\w+): (\S.*?)( \(required\)| = .+)$", text, re.MULTILINE)
    assert [key for key, _, _ in documented] == list(schema["properties"]), text
    required = [key for key, _, ending in documented if ending == " (required)"]
    assert sorted(required) == sorted(schema.get("required", [])), text


def test_resource_reads_without_a_session() -> None:
    """A well-formed URI keeps -32603 and the no-session text; a malformed one is -32602."""
    with Server() as server:
        for uri in ("kwin://apps/1/log", "kwin://screenshots/x.png"):
            error = server.request("resources/read", {"uri": uri})["error"]
            assert error["code"] == -32603, uri
            assert _NO_SESSION_TEXT in error["message"], uri
        for uri in (
            "kwin://apps/abc/log",
            "kwin://apps/" + "1" * 5000 + "/log",
            "kwin://screenshots/x.txt",
            "kwin://screenshots/" + "x" * 252 + ".png",
        ):
            error = server.request("resources/read", {"uri": uri})["error"]
            assert error["code"] == -32602, uri
            assert error["message"].startswith("Invalid "), uri
