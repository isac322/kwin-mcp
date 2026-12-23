"""The ``org.a11y.Status.IsEnabled`` switch of agent-kwin against a scripted ``org.a11y.Bus``.

The binary speaks D-Bus itself, so its accessibility bus is replaced instead of a helper program:
a process owns ``org.a11y.Bus`` on the session's bus, answers, refuses, stalls or delays each
call as told, and logs every call. The log is the oracle for what the binary asked for.
"""

from __future__ import annotations

import contextlib
import json
import os
import shlex
import signal
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from test_exit_cleanup_virtual import (
    SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS,
    _connect_live_session,
    _fire_overrun_tool,
    _initialize_server,
    _LineReader,
    _spawn_with_stderr,
    _stdin,
    _stdout,
    _wait_until,
)
from test_session_accessibility_switch import _kwin_without_a11y_bus

if TYPE_CHECKING:
    from collections.abc import Callable, Generator

    from session_harness import LiveKWin

    from driver.core import AutomationEngine
    from driver.models import SessionInfo

# The binary bounds one org.a11y.Bus exchange to 5 s. A connect makes one read and one write.
CALL_TIMEOUT_S = 5.0
# How long a "slow" call takes: past the 2 s exit drain, within the bound of one exchange.
SLOW_S = 4.0
DENIED = "Error org.freedesktop.DBus.Error.AccessDenied: stub refuses"

# argv: a JSON object of behaviours, then the log file.
# Behaviours: "enabled" is the initial value; "Get", "SetTrue" and "SetFalse" name what the call
# does: "answer" (default), "refuse", "stall" (never answers), "lose" (applies, never answers),
# "slow" ("slow_s" seconds if given), or for Get a malformed answer: "none", "string", "int",
# "bare".
_FAKE_A11Y_BUS = f"""
import json, sys, time
import dbus, dbus.lowlevel
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

behaviour = json.loads(sys.argv[1])
enabled = behaviour.get("enabled", False)
log = open(sys.argv[2], "a", buffering=1)
MALFORMED = {{
    "string": (dbus.String("yes"), "v"),
    "int": (dbus.Int32(1), "v"),
    "bare": (dbus.String("garbage"), "s"),
}}

def handle(bus, message):
    global enabled
    if message.get_type() != 1 or message.get_path() != "/org/a11y/bus":
        return dbus.lowlevel.HANDLER_RESULT_NOT_YET_HANDLED
    member, args = message.get_member(), message.get_args_list()
    reply = dbus.lowlevel.MethodReturnMessage(message)
    if member == "GetAddress":
        reply.append("unix:path=/nonexistent", signature="s")
        bus.send_message(reply)
        return dbus.lowlevel.HANDLER_RESULT_HANDLED
    if member not in ("Get", "Set") or args[1] != "IsEnabled":
        return dbus.lowlevel.HANDLER_RESULT_NOT_YET_HANDLED
    # KWin reads the switch as well, and a stalled KWin is not what is tested.
    if message.get_sender() == kwin:
        reply.append(dbus.Boolean(enabled), signature="v")
        bus.send_message(reply)
        return dbus.lowlevel.HANDLER_RESULT_HANDLED
    value = args[2] if member == "Set" else None
    kind = "" if value is None else f" {{type(value).__name__}} {{bool(value)}}"
    print(f"{{member}} {{message.get_signature()}} {{args[0]}}{{kind}}", file=log)
    does = behaviour.get(member if value is None else f"Set{{bool(value)}}", "answer")
    if does == "slow":
        time.sleep(behaviour.get("slow_s", {SLOW_S}))
    if does == "refuse":
        name = "org.freedesktop.DBus.Error.AccessDenied"
        bus.send_message(dbus.lowlevel.ErrorMessage(message, name, "stub refuses"))
        return dbus.lowlevel.HANDLER_RESULT_HANDLED
    if value is not None and does != "stall":
        enabled = bool(value)
        print(f"applied {{enabled}}", file=log)
    if does in ("stall", "lose"):
        return dbus.lowlevel.HANDLER_RESULT_HANDLED
    if does in MALFORMED:
        answer, signature = MALFORMED[does]
        reply.append(answer, signature=signature)
    elif value is None and does != "none":
        reply.append(dbus.Boolean(enabled), signature="v")
    bus.send_message(reply)
    if value is None:
        print("answered", file=log)
    return dbus.lowlevel.HANDLER_RESULT_HANDLED

bus = dbus.SessionBus(mainloop=DBusGMainLoop())
kwin = bus.get_name_owner("org.kde.KWin") if bus.name_has_owner("org.kde.KWin") else None
bus.add_message_filter(handle)
bus.request_name("org.a11y.Bus")
print("ready", flush=True)
GLib.MainLoop().run()
"""


@dataclass(frozen=True)
class _FakeBus:
    process: subprocess.Popen[str]
    log: Path

    def lines(self) -> list[str]:
        return self.log.read_text().splitlines()

    def sets(self) -> list[bool]:
        """The values the binary asked for, in order."""
        return [line.endswith("True") for line in self.lines() if line.startswith("Set ")]

    def applied(self) -> list[bool]:
        return [line.endswith("True") for line in self.lines() if line.startswith("applied ")]


@contextlib.contextmanager
def _fake_a11y_bus(live: LiveKWin, log: Path, **behaviour: object) -> Generator[_FakeBus]:
    """Own ``org.a11y.Bus`` on the bus of ``live`` with the given behaviour."""
    log.write_text("")
    process = subprocess.Popen(
        [sys.executable, "-c", _FAKE_A11Y_BUS, json.dumps(behaviour), str(log)],
        env={**os.environ, "DBUS_SESSION_BUS_ADDRESS": live.dbus_address},
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        assert process.stdout is not None
        assert process.stdout.readline() == "ready\n", "the fake org.a11y.Bus did not start"
        yield _FakeBus(process, log)
    finally:
        process.kill()
        process.wait()
        assert process.stdout is not None
        process.stdout.close()


def _connect(engine: AutomationEngine, live: LiveKWin, *, enable: bool) -> SessionInfo:
    return engine.session_connect(
        dbus_address=live.dbus_address,
        wayland_display=live.wayland_display,
        enable_accessibility=enable,
    )


def test_virtual_session_reports_a_switch_it_could_not_set(
    start_session: Callable[..., SessionInfo], tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The accessibility bus starts but refuses the switch: the session says so and still runs."""
    script, log, launcher = (tmp_path / name for name in ("fake.py", "log", "launcher"))
    script.write_text(_FAKE_A11Y_BUS)
    behaviour = json.dumps({"Get": "refuse", "SetTrue": "refuse"})
    launcher.write_text(
        "#!/bin/sh\nexec " + shlex.join([sys.executable, str(script), behaviour, str(log)]) + "\n"
    )
    launcher.chmod(0o755)
    services = tmp_path / "share/dbus-1/services"
    services.mkdir(parents=True)
    (services / "org.a11y.Bus.service").write_text(
        f"[D-BUS Service]\nName=org.a11y.Bus\nExec={launcher}\n"
    )
    data_dirs = os.environ.get("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
    monkeypatch.setenv("XDG_DATA_DIRS", f"{tmp_path / 'share'}:{data_dirs}")

    info = start_session()

    warnings = [
        "AT-SPI accessibility could not be switched on, apps that check it (such as Firefox) "
        f"may expose no accessibility tree: {DENIED}",
        f"org.a11y.Status unavailable (org.a11y.Bus call failed: {DENIED})",
    ]
    text = info.render()
    assert text.startswith("Session started. Wayland socket: "), text
    assert info.input_backend == "eis", text
    assert info.accessibility == "unavailable", text
    assert info.warnings == warnings, text
    lines = text.splitlines()
    assert [line for line in lines if line.startswith("Accessibility: ")] == [
        "Accessibility: org.a11y.Status unavailable"
    ]
    assert [line for line in lines if line.startswith("Warning: ")] == [
        f"Warning: {warning}" for warning in warnings
    ]
    assert "Set ssv org.a11y.Status Boolean True" in log.read_text().splitlines()


@pytest.mark.parametrize("enable", [False, True])
def test_connect_reports_a_switch_it_cannot_read(
    engine: AutomationEngine, tmp_path: Path, enable: bool
) -> None:
    """A refused or malformed read is "unavailable" with its reason, never a guessed value."""
    unreadable = "org.a11y.Bus replied with an unreadable IsEnabled value: "
    reasons = {
        "refuse": f"org.a11y.Bus call failed: {DENIED})",
        "none": unreadable,
        "string": unreadable,
        "int": unreadable,
        "bare": unreadable,
    }
    with _kwin_without_a11y_bus(tmp_path) as live:
        for get, reason in reasons.items():
            with _fake_a11y_bus(live, tmp_path / "log", Get=get) as fake:
                info = _connect(engine, live, enable=enable)
                assert info.accessibility == "unavailable", (get, info)
                assert len(info.warnings) == 1, (get, info)
                assert info.warnings[0].startswith(f"org.a11y.Status unavailable ({reason}"), (
                    get,
                    info,
                )
                assert engine.session_stop().stopped
                # What could not be read is not changed either.
                assert fake.sets() == [], get


def test_connect_reports_a_switch_it_cannot_set(engine: AutomationEngine, tmp_path: Path) -> None:
    """A refused ``Set`` is one warning with the bus error; the connection itself works."""
    with (
        _kwin_without_a11y_bus(tmp_path) as live,
        _fake_a11y_bus(live, tmp_path / "log", SetTrue="refuse") as fake,
    ):
        info = _connect(engine, live, enable=True)
        assert info.accessibility == "unavailable", info
        assert info.warnings == [
            f"org.a11y.Status unavailable (org.a11y.Bus call failed: {DENIED})"
        ]
        assert fake.sets() == [True]
        assert engine.session_stop().stopped


@pytest.mark.parametrize(
    ("enabled", "enable", "state", "sets"),
    [
        (True, False, "on", []),
        (True, True, "on", []),
        (False, False, "off", []),
        (False, True, "switched_on", [True, False]),
    ],
)
def test_connect_and_stop_ask_for_exactly_the_needed_switches(
    engine: AutomationEngine,
    tmp_path: Path,
    enabled: bool,
    enable: bool,
    state: str,
    sets: list[bool],
) -> None:
    """The switch is read as a boolean, set as a boolean variant, and restored only if changed."""
    with (
        _kwin_without_a11y_bus(tmp_path) as live,
        _fake_a11y_bus(live, tmp_path / "log", enabled=enabled) as fake,
    ):
        info = _connect(engine, live, enable=enable)
        assert info.accessibility == state, info
        assert "Get ss org.a11y.Status" in fake.lines()
        assert fake.sets() == sets[:1]

        assert engine.session_stop().render() == "Disconnected from live session."
        # The exit of the server repeats nothing.
        engine.close()
        assert fake.sets() == sets
        assert [line for line in fake.lines() if line.startswith("Set ")] == [
            f"Set ssv org.a11y.Status Boolean {value}" for value in sets
        ]


@pytest.mark.parametrize("stalled", ["Get", "SetTrue"])
def test_a_stalled_accessibility_bus_does_not_hold_the_connect(
    engine: AutomationEngine, tmp_path: Path, stalled: str
) -> None:
    """A bus that never answers costs one bounded exchange and is reported as timed out."""
    with (
        _kwin_without_a11y_bus(tmp_path) as live,
        _fake_a11y_bus(live, tmp_path / "log", **{stalled: "stall"}),
    ):
        started = time.monotonic()
        info = _connect(engine, live, enable=True)
        elapsed = time.monotonic() - started
        assert info.accessibility == "unavailable", info
        assert info.warnings == [
            "org.a11y.Status unavailable (org.a11y.Bus call timed out after 5 s)"
        ]
        # One exchange times out; the rest of the connect gets the other half.
        assert CALL_TIMEOUT_S - 1 < elapsed < 2 * CALL_TIMEOUT_S, elapsed


@pytest.mark.parametrize("path", ["stop", "exit"])
def test_a_switch_that_may_have_applied_is_restored(tmp_path: Path, path: str) -> None:
    """A ``Set`` whose reply never arrived still applied: the stop and the busy exit undo it."""
    with (
        _kwin_without_a11y_bus(tmp_path) as live,
        _fake_a11y_bus(live, tmp_path / "log", SetTrue="lose") as fake,
    ):
        server = _spawn_with_stderr(["kwin-mcp"])
        expected = "registry path" if path == "exit" else "serialized session_stop path"
        try:
            reader = _LineReader(_stdout(server))
            info = _connect_live_session(server, reader, live, enable_accessibility=True)
            assert info["accessibility"] == "unavailable", info
            assert fake.applied() == [True]
            if path == "exit":
                # A tool that outlasts the exit drain keeps the final session_stop from running.
                _fire_overrun_tool(server)
                time.sleep(1.0)
            stderr = _hang_up(server)
            assert expected in stderr, stderr
            assert fake.sets() == [True, False]
            assert fake.applied() == [True, False]
        finally:
            server.kill()
            server.wait()


def test_exit_stays_bounded_when_the_restore_stalls(tmp_path: Path) -> None:
    """The busy exit tries to restore the switch, but a dead-silent bus does not hold it."""
    with (
        _kwin_without_a11y_bus(tmp_path) as live,
        _fake_a11y_bus(live, tmp_path / "log", SetTrue="stall", SetFalse="stall") as fake,
    ):
        server = _spawn_with_stderr(["kwin-mcp"])
        try:
            reader = _LineReader(_stdout(server))
            info = _connect_live_session(server, reader, live, enable_accessibility=True)
            assert "timed out" in info["warnings"][0], info
            _fire_overrun_tool(server)
            time.sleep(1.0)
            stderr = _hang_up(server)
            assert "registry" in stderr, stderr
            assert fake.sets() == [True, False]
            assert live.process.poll() is None, "the live KWin was signalled"
        finally:
            server.kill()
            server.wait()


@pytest.mark.parametrize("fault", ["refused", "gone"])
def test_stop_survives_a_switch_it_cannot_restore(
    engine: AutomationEngine, tmp_path: Path, fault: str
) -> None:
    """The stop completes, and the failed restore is not repeated by the exit."""
    with (
        _kwin_without_a11y_bus(tmp_path) as live,
        _fake_a11y_bus(live, tmp_path / "log", SetFalse="refuse") as fake,
    ):
        info = _connect(engine, live, enable=True)
        assert info.accessibility == "switched_on", info
        artifacts = Path(info.artifacts_dir)
        assert artifacts.is_dir()
        if fault == "gone":
            os.killpg(live.process.pid, signal.SIGKILL)
            live.process.wait()

        stopped = engine.session_stop()

        assert stopped.stopped and stopped.kind == "live", stopped
        assert stopped.kept.model_dump() == {"artifacts_dir": None, "home_dir": None}
        assert not artifacts.exists()
        assert engine.session_info().session is None
        engine.close()
        assert fake.sets() == ([True, False] if fault == "refused" else [True])


def test_exit_waits_for_a_restore_in_progress(tmp_path: Path) -> None:
    """A signal that arrives while ``session_stop`` restores the switch does not cut it short."""
    with (
        _kwin_without_a11y_bus(tmp_path) as live,
        _fake_a11y_bus(live, tmp_path / "log", SetFalse="slow") as fake,
    ):
        server = _spawn_with_stderr(["kwin-mcp"])
        try:
            reader = _LineReader(_stdout(server))
            info = _connect_live_session(server, reader, live, enable_accessibility=True)
            assert info["accessibility"] == "switched_on", info
            _call(server, 50, "session_stop", {})
            assert _wait_until(lambda: fake.sets() == [True, False], 10), fake.lines()

            server.send_signal(signal.SIGTERM)
            exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

            # Read at once: an exit that did not wait leaves while the bus is still busy.
            assert fake.applied() == [True, False]
            assert exit_code == 128 + signal.SIGTERM
            assert fake.sets() == [True, False]
        finally:
            server.kill()
            server.wait()


@pytest.mark.skipif(os.geteuid() == 0, reason="root ignores directory permissions")
def test_a_connect_cannot_switch_once_the_exit_has_begun(tmp_path: Path) -> None:
    """A connect that learns during the exit that the switch is off does not turn it on.

    The exit cleans up 2 s after the signal. An artifacts dir it cannot delete takes it another
    0.6 s and a client that does not read stderr 1 s, so the slow read of the switch is answered
    in between.
    """
    temp_dir = tmp_path / "tmp"
    temp_dir.mkdir()
    with _kwin_without_a11y_bus(tmp_path) as live:
        server = _spawn_with_stderr(["kwin-mcp"], {**os.environ, "TMPDIR": str(temp_dir)})
        try:
            reader = _LineReader(_stdout(server))
            _initialize_server(server, reader)
            _fill_stderr(server)
            arguments: dict[str, object] = {
                "dbus_address": live.dbus_address,
                "wayland_display": live.wayland_display,
                "enable_accessibility": True,
            }
            with _fake_a11y_bus(live, tmp_path / "log", Get="slow", slow_s=2.8) as fake:
                _call(server, 50, "session_connect", arguments)
                assert _wait_until(lambda: "Get ss org.a11y.Status" in fake.lines(), 20)
                assert list(temp_dir.iterdir()), "the connect made no artifacts dir"
                temp_dir.chmod(0o555)

                server.send_signal(signal.SIGTERM)
                exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

                assert exit_code == 128 + signal.SIGTERM
                assert "answered" in fake.lines(), "the exit was over before the connect went on"
                assert fake.sets() == []
        finally:
            server.kill()
            server.wait()
            temp_dir.chmod(0o700)


def _fill_stderr(server: subprocess.Popen[str]) -> None:
    """Fill the stderr pipe, so that the server's next write to it blocks."""
    assert server.stderr is not None
    # An open file description of its own: the server's writes must still block.
    filler = os.open(f"/proc/self/fd/{server.stderr.fileno()}", os.O_WRONLY | os.O_NONBLOCK)
    try:
        with contextlib.suppress(BlockingIOError):
            while True:
                os.write(filler, b"x")
    finally:
        os.close(filler)


def _call(
    server: subprocess.Popen[str], request_id: int, tool: str, arguments: dict[str, object]
) -> None:
    """Send a tool call without waiting for its answer."""
    params = {"name": tool, "arguments": arguments}
    request = {"jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": params}
    _stdin(server).write(json.dumps(request) + "\n")
    _stdin(server).flush()


def _hang_up(server: subprocess.Popen[str]) -> str:
    """Close the server's stdin, require a bounded exit 0, and return its stderr."""
    _stdin(server).close()
    exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)
    assert server.stderr is not None
    stderr = server.stderr.read()
    assert exit_code == 0, stderr
    return stderr
