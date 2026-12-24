"""The REPL's replies, the version, and sessions without KWin's EIS plugin."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import time
import tomllib
from contextlib import ExitStack
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from mcp_harness import REMOVED_TOOL_NAMES, TOOL_NAMES, running_mcp_server
from session_harness import live_kwin

from driver._binary import BINARY
from driver.core import NO_INPUT_TEXT
from driver.models import Point

if TYPE_CHECKING:
    from driver.core import AutomationEngine

CARGO_TOML = Path("/app/crates/agent-kwin/Cargo.toml")
KWIN_EXIT_TIMEOUT_SECONDS = 5.0


@pytest.fixture
def anyio_backend() -> str:
    return "asyncio"


def _repl(*lines: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        [BINARY, "repl"],
        input="".join(f"{line}\n" for line in lines),
        capture_output=True,
        check=False,
        env=env,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    return result


@pytest.mark.qa("QA-CLI-005")
@pytest.mark.parametrize(
    ("line", "error"),
    [
        ("clipboard_write notkeyvalue", "Invalid argument: 'notkeyvalue' (expected key=value)"),
        ("pointer_click target", "Invalid argument: 'target' (expected key=value)"),
        ("clipboard_write nope=1", "clipboard_write() got an unexpected keyword argument 'nope'"),
        (
            "pointer_click nosuchparam=1",
            "pointer_click() got an unexpected keyword argument 'nosuchparam'",
        ),
        ("screen_capture max_edge=abc", "invalid literal for int() with base 10: 'abc'"),
        ("keyboard_type text='unterminated", "No closing quotation"),
    ],
)
def test_a_mistyped_command_prints_one_error_line(line: str, error: str) -> None:
    result = _repl(line)

    assert result.stdout == ""
    assert result.stderr == f"Error: {error}\n"


@pytest.mark.qa("QA-CLI-005")
def test_a_failed_operation_prints_one_error_line() -> None:
    result = _repl("session_connect dbus_address=unix:path=/nonexistent wayland_display=none")

    assert result.stdout == ""
    assert result.stderr.startswith("Error: Cannot reach KWin on D-Bus (unix:path=/nonexistent): ")
    assert result.stderr.count("\n") == 1 and result.stderr.endswith("\n"), result.stderr


@pytest.mark.qa("QA-CLI-005")
@pytest.mark.parametrize(
    ("line", "count", "field"),
    [
        ("session_start screen_width=0", 1, "screen_width"),
        ("pointer_click target='{bad json'", 1, "target"),
        ("""pointer_click target='{"x":"a","y":1}'""", 4, "target.Point.x"),
    ],
)
def test_only_the_first_line_of_a_validation_error_has_the_prefix(
    line: str, count: int, field: str
) -> None:
    result = _repl(line)

    assert result.stdout == ""
    first, second, *rest = result.stderr.splitlines()
    assert re.match(rf"Error: {count} validation errors? for ", first), result.stderr
    assert second == field, result.stderr
    assert rest and not any(item.startswith("Error:") for item in rest), result.stderr
    assert "panicked" not in result.stderr


@pytest.mark.qa("QA-CLI-005")
def test_unknown_commands_are_answered_on_stdout() -> None:
    result = _repl("nosuchcommand")

    assert result.stdout == (
        "Unknown command: nosuchcommand. Type 'help' for available commands.\n"
    )
    assert result.stderr == ""


@pytest.mark.qa("QA-CLI-005")
def test_results_and_launch_errors_of_a_session() -> None:
    marker = "Clipboard set: 'hello'"
    result = _repl(
        "session_start enable_clipboard=true",
        "clipboard_write text=hello",
        "app_launch command=/nonexistent-app",
        "app_log pid=1",
        "session_stop",
    )

    assert result.stdout.splitlines()[-2:] == [marker, "Session stopped."], result.stdout
    assert result.stderr == (
        "Error: Failed to launch '/nonexistent-app': [Errno 2] No such file or directory: "
        "'/nonexistent-app'\n"
        "The session is still running; call session_stop to roll back.\n"
        "Error: No app with PID 1. Available PIDs: []\n"
    )


def test_a_mistyped_boolean_starts_no_session(tmp_path: Path) -> None:
    started = tmp_path / "started"
    for name in ("kwin_wayland", "dbus-daemon"):
        stub = tmp_path / name
        stub.write_text(f"#!/bin/sh\necho {name} >> {started}\nexit 1\n")
        stub.chmod(0o755)
    env = {**os.environ, "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}"}

    result = _repl("session_start enable_clipboard=banana", "session_info", env=env)

    assert result.stderr == (
        "Error: Invalid boolean literal 'banana'; use true/false, 1/0, yes/no.\n"
    )
    assert result.stdout.startswith("No session running."), result.stdout
    assert not started.exists()
    # The stubs do record a start: the same command without the mistake reaches them.
    assert _repl("session_start enable_clipboard=true", env=env).stderr.startswith("Error: ")
    assert started.exists()


@pytest.mark.qa("QA-CLI-006")
@pytest.mark.anyio
@pytest.mark.slow
async def test_help_shows_types_and_the_published_description() -> None:
    async with running_mcp_server() as client:
        [shipped] = [t.description for t in await client.list_tools() if t.name == "pointer_click"]
    assert shipped

    text = _repl("help pointer_click").stdout

    lines = [line.strip() for line in text.splitlines()]
    for expected in (
        "target: Target (required)",
        "button: Literal['left', 'right', 'middle'] = 'left'",
        "count: int = 1",
        "capture: Capture | None = None",
        shipped,
    ):
        assert expected in lines, text


@pytest.mark.qa("QA-CLI-001")
@pytest.mark.anyio
async def test_help_lists_29_commands_without_kwin_and_old_names_are_unknown(
    tmp_path: Path,
) -> None:
    async with running_mcp_server() as client:
        published = {tool.name: tool.description or "" for tool in await client.list_tools()}
    old_names = [*REMOVED_TOOL_NAMES, "screenshot_data", "accessibility_tree_data"]
    result = _repl("help", *old_names, "quit", env={**os.environ, "PATH": str(tmp_path)})

    assert result.stderr == ""
    assert "agent-kwin>" not in result.stdout
    title, commands, rest = result.stdout.split("\n\n")
    assert title == "Available commands:"
    listing = dict(line.split(maxsplit=1) for line in commands.splitlines())
    assert sorted(listing) == sorted(TOOL_NAMES)
    assert len(commands.splitlines()) == 29
    for name, summary in listing.items():
        assert published[name].startswith(summary.removesuffix("...")), (name, summary)
    assert [line.split()[0] for line in rest.splitlines()[:2]] == ["help", "quit"]
    *removed, first, second = rest.splitlines()[2:]
    for name, answer in zip(REMOVED_TOOL_NAMES, removed, strict=True):
        assert answer.startswith(f"Unknown tool: {name}. Removed in kwin-mcp 1.0; use "), answer
    assert [first, second] == [
        f"Unknown command: {name}. Type 'help' for available commands." for name in old_names[-2:]
    ]


@pytest.mark.qa("QA-CLI-001")
@pytest.mark.parametrize("word", ["quit", "exit", "EOF"])
def test_a_quit_word_ends_the_repl(word: str) -> None:
    result = _repl(word, "nosuchcommand")

    assert (result.stdout, result.stderr) == ("", "")


@pytest.mark.qa("QA-PKG-002")
@pytest.mark.anyio
async def test_the_version_is_the_same_everywhere() -> None:
    version = tomllib.loads(CARGO_TOML.read_text(encoding="utf-8"))["package"]["version"]
    printed = subprocess.run(
        [BINARY, "--version"], capture_output=True, check=True, text=True, timeout=10
    )

    async with running_mcp_server() as client:
        server_info = client.initialize_result.server_info
        listing = await client.session.list_tools()

    assert printed.stdout == f"agent-kwin {version}\n"
    assert (server_info.name, server_info.version) == ("agent-kwin", version)
    assert sorted(tool.name for tool in listing.tools) == sorted(TOOL_NAMES)


def _live_kwin_pids() -> set[int]:
    """kwin_wayland pids that still run; zombies left by the reaperless PID 1 do not count."""
    pids: set[int] = set()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            name = (entry / "comm").read_text().strip()
            state = (entry / "stat").read_text().rpartition(")")[2].split()[0]
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue
        if name == "kwin_wayland" and state not in ("Z", "X"):
            pids.add(int(entry.name))
    return pids


def _sockets(pid: int) -> set[str]:
    links = set()
    for entry in Path(f"/proc/{pid}/fd").iterdir():
        try:
            links.add(os.readlink(entry))
        except FileNotFoundError:
            continue
    return {link for link in links if link.startswith("socket:")}


@pytest.mark.qa("QA-INP-072")
@pytest.mark.qa("QA-GATE-002")
@pytest.mark.parametrize("kind", ["virtual", "live"])
def test_a_session_without_eis_names_the_remedy(
    engine: AutomationEngine, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, kind: str
) -> None:
    """KWin with its EIS plugin switched off: the session works, and input tools say why not."""
    (tmp_path / "kwinrc").write_text("[Plugins]\neisEnabled=false\n")
    wrapper = tmp_path / "bin" / "kwin_wayland"
    wrapper.parent.mkdir()
    wrapper.write_text(
        f'#!/bin/sh\nXDG_CONFIG_HOME={tmp_path} exec {shutil.which("kwin_wayland")} "$@"\n'
    )
    wrapper.chmod(0o755)
    monkeypatch.setenv("PATH", f"{wrapper.parent}{os.pathsep}{os.environ['PATH']}")
    baseline = _live_kwin_pids()
    # The first call starts the server.
    assert engine.session_info().session is None
    assert engine._server is not None
    server = engine._server.pid
    sockets = _sockets(server)
    with ExitStack() as stack:
        if kind == "virtual":
            info = engine.session_start(screen_width=1280, screen_height=800)
        else:
            live = stack.enter_context(live_kwin())
            info = engine.session_connect(
                dbus_address=live.dbus_address, wayland_display=live.wayland_display
            )
        assert _live_kwin_pids() - baseline
        assert info.kind == kind, info
        assert info.input_backend is None, info
        [warning] = [w for w in info.warnings if w.startswith("No input backend available (")]
        assert "KWin EIS interface unavailable" in warning, warning
        status = engine.session_info()
        assert status.session is not None, status
        assert status.session.input_backend is None, status
        assert warning in status.session.warnings, status
        assert f"Warning: {warning}" in info.render().splitlines(), info.render()
        assert "Input backend: none" in status.render().splitlines(), status.render()

        errors = []
        with pytest.raises(RuntimeError) as error:
            engine.pointer_click(target=Point(x=10, y=10))
        errors.append(str(error.value))
        with pytest.raises(RuntimeError) as error:
            engine.keyboard_hold("press", "a")
        errors.append(str(error.value))
        assert errors == [NO_INPUT_TEXT, NO_INPUT_TEXT]
        assert errors[0].splitlines()[0] == (
            "No input backend (KWin EIS unavailable); install kwin-common or reconnect."
        )

        stopped = engine.session_stop()
        assert stopped.stopped, stopped
        assert (stopped.released.buttons, stopped.released.keys) == ([], []), stopped
        texts = [info.render(), status.render(), stopped.render(), *errors]
        assert not [text for text in texts if "ydotool" in text.lower()]

    deadline = time.monotonic() + KWIN_EXIT_TIMEOUT_SECONDS
    while _live_kwin_pids() - baseline and time.monotonic() < deadline:
        time.sleep(0.05)
    assert not _live_kwin_pids() - baseline, "KWin outlived the session"
    assert not _sockets(server) - sockets, "sockets outlived the session"
