"""The kwin-mcp server and CLI stop the session when the process itself exits.

This file covers virtual sessions and session-less exits; the live-session exits
are in ``test_exit_cleanup_live.py``, which reuses the stdio helpers defined here.

A client that closes stdin (stdio EOF), or a service manager that sends SIGTERM or
SIGHUP, must tear the session down exactly as ``session_stop`` would: for a
virtual session the KWin compositor, its supervisor and bus, and
every launched app terminate; for a live session the connection is dropped with
its launched apps stopped and pre-existing apps untouched.

The final ``session_stop`` always runs on the single tool thread (the engine is
not thread-safe), so the main thread never calls into the engine while a tool may
be running. When the tool thread is free the full ``session_stop`` runs. When a
tool still holds it, the queued stop is cancelled before it runs and the process
groups the server spawned (the virtual supervisor and each launched app, virtual or
live) are terminated directly: ``SIGTERM`` to every group, a shared grace wait,
``SIGKILL`` to the survivors, and a second shared grace wait. KWin of a live
session and any pre-existing app are never signalled.

Three further guarantees are covered here: a tool whose remaining work outlives
the exit drain (a long ``capture={delays_ms:[...]}`` burst) must not delay the exit; a live
session with several slow-exiting apps must lose every launched app while KWin
survives, both when the stop runs and when the busy registry path runs; and a
signal that arrives while the CLI is tearing the session down must not interrupt
the teardown and skip the launched apps.

The remaining coverage needs no session at all: a signal on an idle server must still
exit 128+signum with the cleanup outcome line on stderr.
"""

from __future__ import annotations

import contextlib
import fcntl
import json
import os
import queue
import re
import select
import shlex
import shutil
import signal
import struct
import subprocess
import tempfile
import termios
import threading
import time
from pathlib import Path
from typing import IO, TYPE_CHECKING

import pytest
from mcp_harness import LEGACY_PROTOCOL_VERSION
from session_harness import live_kwin

if TYPE_CHECKING:
    from session_harness import LiveKWin

# Bounds for the real (non-stub) session lifecycle.
SESSION_START_TIMEOUT_SECONDS = 90.0
SERVER_EXIT_TIMEOUT_SECONDS = 30.0
CLEANUP_SETTLE_SECONDS = 10.0
# Disconnecting while session_start is still executing: the stop waits for the in-flight
# tool (up to ~20s) plus its own bounded waits, so allow more than the plain signal path.
SERVER_EXIT_TIMEOUT_TOOL_INFLIGHT_SECONDS = 60.0
# Disconnecting while a tool's remaining work outlives the server's exit drain
# (2 s in the server): the queued stop is cancelled before it runs and the owned
# process groups are terminated directly, so the exit must not wait the tool out.
# The bound sits above drain + TERM grace + KILL grace + margin and below the tool's
# own 40 s duration.
SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS = 15.0
# No-session exits (idle signal, signal mid-submission): only the exit cleanup
# itself — the drain plus the registry sweep — can consume time.
SERVER_EXIT_TIMEOUT_IDLE_SECONDS = 15.0
# Pipe size the undrained-stdout check gives the server's stdout: one page, far
# below a tools/list response (tens of KB), so that one unread response blocks the
# transport writer.
_SMALL_PIPE_BYTES = 4096
# The element_query wait target that never appears, so the tool runs its full timeout.
_MISSING_ELEMENT_QUERY = "no-such-element-xyz"


# A distinctive app so its PID, parsed from the launch output, identifies it.
_APP_COMMAND = "sleep 600"
# The tool used to overrun the exit drain: a frame burst whose first (only) capture
# is 40 s out, one uninterrupted sleep, so the tool body is still running when the
# client disconnects.
_OVERRUN_TOOL_DELAY_MS = 40000
# First app of the CLI teardown regression: it traps SIGTERM and takes
# _SLOW_APP_TERM_DELAY_S to exit, so the stop's per-app wait blocks on it and the
# signal stream is guaranteed to land while the stop is still running (before the
# remaining apps are terminated).
_SLOW_APP_TERM_DELAY_S = 2.0
_SLOW_APP_COMMAND = (
    f'python3 -c "import signal,sys,time;'
    f"signal.signal(signal.SIGTERM,lambda s,f:"
    f"(time.sleep({_SLOW_APP_TERM_DELAY_S:g}),sys.exit(0)));"
    f'time.sleep(600)"'
)
# Instant apps after the slow one: they are the leak candidates a signal-interrupted
# stop leaves running.
_CLI_STOP_TEST_APP_COUNT = 5

if TYPE_CHECKING:
    from collections.abc import Callable


# ---------------------------------------------------------------------------
# /proc helpers (zombies excluded: the container runs pytest as PID 1 without an
# orphan reaper, so a leaked descendant would stay a zombie, not a survivor)
# ---------------------------------------------------------------------------


def _proc_stat(pid: str | int) -> tuple[str, int] | None:
    """Return (state, pgrp) from /proc/<pid>/stat, or None once it is gone."""
    try:
        stat = (Path("/proc") / str(pid) / "stat").read_text()
    except OSError:
        return None
    fields = stat.rpartition(")")[2].split()
    return fields[0], int(fields[2])


def _is_live(pid: str | int) -> bool:
    stat = _proc_stat(pid)
    return stat is not None and stat[0] not in ("Z", "X")


def _cmdline(pid: str | int) -> list[str]:
    try:
        raw = (Path("/proc") / str(pid) / "cmdline").read_bytes()
    except OSError:
        return []
    return [part.decode(errors="replace") for part in raw.split(b"\0") if part]


def _parent_pid(pid: str | int) -> int | None:
    try:
        stat = (Path("/proc") / str(pid) / "stat").read_text()
    except OSError:
        return None
    return int(stat.rpartition(")")[2].split()[1])


def _children(pid: int) -> list[int]:
    """Live pids whose parent is ``pid``."""
    result = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or not _is_live(entry.name):
            continue
        if _parent_pid(entry.name) == pid:
            result.append(int(entry.name))
    return result


def _session_pgid(server_pid: int) -> int | None:
    """The virtual session's process group id (the supervisor leads it)."""
    for child in _children(server_pid):
        argv = _cmdline(child)
        if argv and "__supervisor" in argv:
            return child
    return None


def _group_pids(pgid: int) -> set[int]:
    """Live pids in the process group ``pgid``."""
    result = set()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or not _is_live(entry.name):
            continue
        stat = _proc_stat(entry.name)
        if stat is not None and stat[1] == pgid:
            result.add(int(entry.name))
    return result


def _wait_until(predicate: Callable[[], object], timeout: float) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.1)
    return bool(predicate())


# ---------------------------------------------------------------------------
# Raw stdio client for the installed server and CLI (mirrors the leak check)
# ---------------------------------------------------------------------------


class _LineReader:
    """Read stdout lines on a background thread so the caller can time out.

    ``get`` returns the next line, ``None`` when no line arrives within the
    timeout, and raises ``EOFError`` once the stream is closed.
    """

    def __init__(self, stream: IO[str]) -> None:
        self._queue: queue.Queue = queue.Queue()
        threading.Thread(target=self._run, args=(stream,), daemon=True).start()

    def _run(self, stream: IO[str]) -> None:
        for line in stream:
            self._queue.put(line)
        self._queue.put(None)

    def get(self, timeout: float) -> str | None:
        try:
            item = self._queue.get(timeout=timeout)
        except queue.Empty:
            return None
        if item is None:
            raise EOFError("process closed stdout")
        return item


def _spawn(argv: list[str]) -> subprocess.Popen[str]:
    return subprocess.Popen(
        argv,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )


def _spawn_new_session(argv: list[str]) -> subprocess.Popen[str]:
    """Spawn in a new session (its own process group) so only the PID is signalled.

    The CLI and the apps it launches share a process group (launched apps are not yet
    in their own group upstream), so the teardown regression must signal the CLI PID
    only, never a process group. A new session keeps the CLI and its apps isolated from
    the test's group so the group is never the delivery vehicle.
    """
    return subprocess.Popen(
        argv,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        start_new_session=True,
    )


def _spawn_with_stderr(argv: list[str]) -> subprocess.Popen[str]:
    """Spawn the server with stderr piped, so the exit outcome line can be read.

    The server writes a single ``agent-kwin: exit cleanup: ...`` line to stderr before
    ``os._exit``; the pipe buffer is far larger than that, so reading it after the
    process has exited is safe.
    """
    return subprocess.Popen(
        argv,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def _stdin(process: subprocess.Popen[str]) -> IO[str]:
    assert process.stdin is not None
    return process.stdin


def _stdout(process: subprocess.Popen[str]) -> IO[str]:
    assert process.stdout is not None
    return process.stdout


def _rpc(
    reader: _LineReader,
    process: subprocess.Popen[str],
    request_id: int,
    method: str,
    params: dict[str, object],
) -> dict:
    request = {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}
    stdin = _stdin(process)
    stdin.write(json.dumps(request) + "\n")
    stdin.flush()
    deadline = time.monotonic() + SESSION_START_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        line = reader.get(timeout=min(deadline - time.monotonic(), 0.1))
        if line is None:
            continue
        message = json.loads(line)
        if message.get("id") == request_id:
            return message
    msg = f"no response to {method!r} within {SESSION_START_TIMEOUT_SECONDS:g}s"
    raise AssertionError(msg)


def _app_pid_from_response(response: dict) -> int:
    """The launched app's PID, from the ``app_launch`` result."""
    launched = _structured(response)
    text = _response_text(response)
    assert f"(PID={launched['pid']})" in text, f"text and pid disagree: {text[:200]}"
    return int(launched["pid"])


def _structured(response: dict) -> dict:
    """The ``structuredContent`` of a successful ``tools/call`` response."""
    result = response["result"]
    assert not result.get("isError"), f"tool call failed: {_response_text(response)[:300]}"
    structured = result.get("structuredContent")
    assert isinstance(structured, dict), f"no structuredContent in {result!r:.300}"
    return structured


def _start_server_session(
    process: subprocess.Popen[str],
    reader: _LineReader,
    arguments: dict[str, object] | None = None,
) -> dict:
    """Initialize the server and start a virtual session; return its ``SessionInfo``."""
    _initialize_server(process, reader)
    response = _rpc(
        reader,
        process,
        2,
        "tools/call",
        {"name": "session_start", "arguments": arguments or {}},
    )
    info = _structured(response)
    assert info["kind"] == "virtual", info
    return info


def _launch_server_app(
    process: subprocess.Popen[str], reader: _LineReader, request_id: int, command: str
) -> dict:
    """Launch ``command`` through ``app_launch``; return its ``AppLaunchResult``."""
    response = _rpc(
        reader,
        process,
        request_id,
        "tools/call",
        {"name": "app_launch", "arguments": {"command": command}},
    )
    return _structured(response)


def _start_server_session_with_app(process: subprocess.Popen[str], reader: _LineReader) -> int:
    """Initialize the server, start a virtual session, launch the tracked app.

    Returns the launched app's PID.
    """
    _start_server_session(process, reader)
    return _app_pid_from_response(
        _rpc(
            reader,
            process,
            3,
            "tools/call",
            {"name": "app_launch", "arguments": {"command": _APP_COMMAND}},
        )
    )


def _response_text(response: dict) -> str:
    """The concatenated text of a tools/call response."""
    content = response.get("result", {}).get("content", [])
    return "".join(block.get("text", "") for block in content if isinstance(block, dict))


def _connect_live_session(
    process: subprocess.Popen[str],
    reader: _LineReader,
    live: LiveKWin,
    *,
    enable_accessibility: bool = False,
) -> dict:
    """Initialize the server and connect it to the test-owned live KWin.

    Returns the ``session_connect`` result (``SessionInfo``).
    """
    _rpc(
        reader,
        process,
        1,
        "initialize",
        {
            "protocolVersion": LEGACY_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "exit-cleanup", "version": "0"},
        },
    )
    initialized = json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"})
    stdin = _stdin(process)
    stdin.write(initialized + "\n")
    stdin.flush()
    response = _rpc(
        reader,
        process,
        2,
        "tools/call",
        {
            "name": "session_connect",
            "arguments": {
                "dbus_address": live.dbus_address,
                "wayland_display": live.wayland_display,
                "enable_accessibility": enable_accessibility,
            },
        },
    )
    text = _response_text(response)
    assert "Connected to live KWin session" in text, (
        f"server did not connect to the live session: {text[:200]}"
    )
    info = _structured(response)
    assert info["kind"] == "live", info
    return info


def _wait_for_app_pid(reader: _LineReader, timeout: float) -> int | None:
    """Read the CLI's stdout until it reports a launched app's PID."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        line = reader.get(timeout=min(deadline - time.monotonic(), 0.1))
        if line is None:
            continue
        match = re.search(r"App launched:.*\(PID=(\d+)\)", line)
        if match:
            return int(match.group(1))
    return None


def _wait_for_pgid(server_pid: int, timeout: float) -> int | None:
    """Wait until the session's supervisor process group is up, then return its pgid."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        pgid = _session_pgid(server_pid)
        if pgid is not None:
            return pgid
        time.sleep(0.1)
    return None


def _fire_overrun_tool(server: subprocess.Popen[str], request_id: int = 99) -> None:
    """Fire the tool whose remaining work outlives the server's exit drain bound.

    ``pointer_move`` with a single frame captured ``_OVERRUN_TOOL_DELAY_MS`` out spends
    the whole time in one uninterrupted sleep before the frame capture, so its body
    is still running when the client disconnects. The response is never read.
    """
    request = {
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "tools/call",
        "params": {
            "name": "pointer_move",
            "arguments": {
                "target": {"x": 100, "y": 100},
                "capture": {"delays_ms": [_OVERRUN_TOOL_DELAY_MS]},
            },
        },
    }
    stdin = _stdin(server)
    stdin.write(json.dumps(request) + "\n")
    stdin.flush()


def _wait_for_line(reader: _LineReader, substring: str, timeout: float) -> bool:
    """Read the process's stdout until a line contains ``substring`` (or the timeout)."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        line = reader.get(timeout=min(deadline - time.monotonic(), 0.1))
        if line is None:
            continue
        if substring in line:
            return True
    return False


def _assert_session_gone(pgid: int | None, app_pid: int | None = None) -> None:
    """No live member of the session group (and no live app) survive the shutdown.

    Waits for disappearance within the grace period: teardown is not synchronous, so
    the killed processes take a moment to actually die after the server exits.
    """
    assert pgid is not None, "could not identify the session process group"
    assert _wait_until(lambda: not _group_pids(pgid), CLEANUP_SETTLE_SECONDS), (
        f"session process group {pgid} still has live members: {sorted(_group_pids(pgid))}"
    )
    if app_pid is not None:
        assert _wait_until(lambda: not _is_live(app_pid), CLEANUP_SETTLE_SECONDS), (
            f"launched app {app_pid} is still running"
        )


def _initialize_server(process: subprocess.Popen[str], reader: _LineReader) -> None:
    """Run the MCP initialize handshake without starting a session.

    The exit-behavior regressions below exercise servers with no session, so the
    handshake stops after ``notifications/initialized``; the caller drives the
    interesting request (or signal) itself.
    """
    _rpc(
        reader,
        process,
        1,
        "initialize",
        {
            "protocolVersion": LEGACY_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "exit-cleanup", "version": "0"},
        },
    )
    initialized = json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"})
    stdin = _stdin(process)
    stdin.write(initialized + "\n")
    stdin.flush()


# ---------------------------------------------------------------------------
# Tests
# ---------------------------------------------------------------------------


def test_stdio_eof_stops_the_virtual_session_and_app() -> None:
    """Closing the client's stdin stops the compositor, supervisor, and app."""
    server = _spawn(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        assert _is_live(app_pid), f"session_start launched {app_pid} but it is not running"

        # EOF: closing stdin ends the MCP stdio transport; the server must exit 0.
        _stdin(server).close()
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS)
        assert exit_code == 0, f"server did not exit 0 on stdin EOF, got {exit_code}"
        _assert_session_gone(pgid, app_pid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def test_server_sigterm_stops_the_virtual_session_and_app() -> None:
    """SIGTERM to the server stops the compositor, supervisor, and app (exit 143)."""
    server = _spawn(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        assert _is_live(app_pid), f"session_start launched {app_pid} but it is not running"

        os.kill(server.pid, signal.SIGTERM)
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS)
        assert exit_code == 143, f"expected exit 143 on SIGTERM, got {exit_code}"
        _assert_session_gone(pgid, app_pid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def test_cli_sigterm_stops_the_virtual_session_and_app() -> None:
    """SIGTERM to the CLI stops the compositor, supervisor, and app."""
    cli = _spawn(["kwin-mcp-cli"])
    reader = _LineReader(_stdout(cli))
    try:
        # Pipe mode: the CLI reads commands from stdin until EOF.
        stdin = _stdin(cli)
        stdin.write("session_start\n")
        stdin.write(f"app_launch command={shlex.quote(_APP_COMMAND)}\n")
        stdin.flush()
        app_pid = _wait_for_app_pid(reader, SESSION_START_TIMEOUT_SECONDS)
        assert app_pid is not None, "CLI did not report the launched app"
        pgid = _session_pgid(cli.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        assert _is_live(app_pid), f"session_start launched {app_pid} but it is not running"

        os.kill(cli.pid, signal.SIGTERM)
        cli.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS)
        _assert_session_gone(pgid, app_pid)
    finally:
        if cli.poll() is None:
            cli.kill()
            cli.wait()


def test_eof_while_session_start_running_stops_the_session() -> None:
    """Closing stdin while session_start is still executing stops the whole session.

    Contract: a client that disconnects mid-startup must not leak the compositor,
    supervisor, or app, whatever phase session_start is in.
    """
    server = _spawn(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        _rpc(
            reader,
            server,
            1,
            "initialize",
            {
                "protocolVersion": LEGACY_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "exit-cleanup", "version": "0"},
            },
        )
        initialized = json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"})
        stdin = _stdin(server)
        stdin.write(initialized + "\n")
        stdin.flush()
        # Fire session_start (a lifecycle tool) but do not wait for its response, so it
        # is still executing on the tool thread when the client disconnects.
        request = {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "session_start", "arguments": {}},
        }
        stdin.write(json.dumps(request) + "\n")
        stdin.flush()
        pgid = _wait_for_pgid(server.pid, SESSION_START_TIMEOUT_SECONDS)
        assert pgid is not None, "session_start did not bring up the supervisor process group"

        # Disconnect (EOF) while session_start is still executing; the server must stop
        # the session (waiting for the in-flight tool) and then exit 0.
        stdin.close()
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_INFLIGHT_SECONDS)
        assert exit_code == 0, f"server did not exit 0 on stdin EOF, got {exit_code}"
        _assert_session_gone(pgid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def _element_wait_request(
    request_id: int, *, progress_token: bool, timeout_ms: int = 15000
) -> dict[str, object]:
    """An ``element_query`` wait that runs its full timeout (the target never appears)."""
    params: dict[str, object] = {
        "name": "element_query",
        "arguments": {
            "locator": {"query": _MISSING_ELEMENT_QUERY},
            "wait": {"timeout_ms": timeout_ms},
        },
    }
    if progress_token:
        params["_meta"] = {"progressToken": f"busy-exit-{request_id}"}
    return {"jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": params}


def test_second_sigterm_during_cleanup_still_exits() -> None:
    """A second SIGTERM while the stop is running does not hang the shutdown.

    Stdin is left open (no EOF) so the only thing that can unblock the stop is the
    one-way signal transition.
    """
    server = _spawn(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        assert _is_live(app_pid), f"session_start launched {app_pid} but it is not running"

        # First SIGTERM: the server begins the bounded stop.
        os.kill(server.pid, signal.SIGTERM)
        # Re-signal every 50 ms while the server is still up: at least one of these
        # lands while the stop is running (the stop's bounded waits always outlast a
        # 50 ms tick), and a second signal must not throw through the cleanup.
        re_signal_deadline = time.monotonic() + 2.0
        while server.poll() is None and time.monotonic() < re_signal_deadline:
            time.sleep(0.05)
            if server.poll() is None:
                os.kill(server.pid, signal.SIGTERM)
        # The process must exit within the bound (not hang on the second signal).
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS)
        assert exit_code == 143, f"expected exit 143 on SIGTERM, got {exit_code}"
        _assert_session_gone(pgid, app_pid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def test_eof_while_overrunning_tool_running_exits_bounded_and_clean() -> None:
    """Closing stdin while a tool outlives the drain bound still exits bounded and clean.

    The in-flight tool holds the tool thread, so the queued session_stop cannot start
    within the exit drain: the server cancels it before it runs and terminates the owned
    process groups directly (the supervisor and the launched app), without touching the
    engine. The exit must not wait the 40 s tool out: it exits 0 within the bound
    with no member of the supervisor group or the app surviving.
    """
    server = _spawn(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        assert _is_live(app_pid), f"session_start launched {app_pid} but it is not running"

        # Occupy the tool thread with a burst whose remaining work (a 40 s frame wait)
        # outlives the server's exit drain bound; the response is not awaited.
        _fire_overrun_tool(server)
        # The tool is now running on the tool thread (in its long frame wait).
        time.sleep(1.0)
        assert _group_pids(pgid), "session group died before the client disconnected"

        # Disconnect (EOF) while the overrunning tool is still running: the server must
        # exit 0 within the bound (not wait the tool out) and tear the session down.
        _stdin(server).close()
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)
        assert exit_code == 0, f"server did not exit 0 on stdin EOF, got {exit_code}"
        _assert_session_gone(pgid, app_pid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def test_eof_with_closed_stderr_while_overrunning_tool_exits_bounded_and_clean() -> None:
    """A client that closes its stderr reader before disconnecting still gets a bounded exit.

    A disconnecting client (or a crashing one) closes every pipe it holds, so the
    server's exit outcome line hits a broken pipe. That write is diagnostic only: it
    must not delay the exit until the 40 s tool ends. The server
    must exit 0 within the bound with no member of the supervisor group or the app
    surviving.
    """
    server = _spawn_with_stderr(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        assert _is_live(app_pid), f"session_start launched {app_pid} but it is not running"

        _fire_overrun_tool(server)
        time.sleep(1.0)
        assert _group_pids(pgid), "session group died before the client disconnected"

        # Close the only stderr reader, then disconnect (EOF): the outcome write now
        # raises BrokenPipeError in the server.
        assert server.stderr is not None
        server.stderr.close()
        _stdin(server).close()
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)
        assert exit_code == 0, f"server did not exit 0 on stdin EOF, got {exit_code}"
        _assert_session_gone(pgid, app_pid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def test_sigterm_while_overrunning_tool_running_exits_bounded_and_clean() -> None:
    """SIGTERM while a tool outlives the drain bound still exits bounded and clean.

    The in-flight tool holds the tool thread, so the queued session_stop cannot start
    within the exit drain: the server cancels it before it runs and terminates the owned
    process groups directly (the supervisor and the launched app), without touching the
    engine. The exit must not wait the 40 s tool out: it exits 143 within the bound
    with no member of the supervisor group or the app surviving.
    """
    server = _spawn(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        assert _is_live(app_pid), f"session_start launched {app_pid} but it is not running"

        # Occupy the tool thread with a burst whose remaining work (a 40 s frame wait)
        # outlives the server's exit drain bound; the response is not awaited.
        _fire_overrun_tool(server)
        # The tool is now running on the tool thread (in its long frame wait).
        time.sleep(1.0)
        assert _group_pids(pgid), "session group died before the client disconnected"

        # SIGTERM while the overrunning tool is still running: the server must exit 143
        # within the bound and tear the
        # session down.
        os.kill(server.pid, signal.SIGTERM)
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)
        assert exit_code == 143, f"expected exit 143 on SIGTERM, got {exit_code}"
        _assert_session_gone(pgid, app_pid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


@pytest.mark.qa("QA-CLI-005")
def test_cli_sigterm_during_session_stop_still_stops_launched_apps() -> None:
    """A SIGTERM while the CLI is tearing down a live session cannot skip launched apps.

    Regression: the signal raised KeyboardInterrupt inside LiveSession.stop(), which
    clears its running flag before terminating the launched apps; the remaining apps
    were left running and the signal-path cleanup, seeing the session as not running,
    skipped them. Teardown now defers the signals until it completes, then the CLI
    exits through its normal path.

    The first launched app traps SIGTERM and takes ~_SLOW_APP_TERM_DELAY_S seconds to
    exit, so the stop's per-app wait blocks on it; the signal stream below is
    therefore guaranteed to land while the command-driven stop is still running,
    before the remaining (instant) apps are terminated.
    """
    with live_kwin() as live:
        cli = _spawn_new_session(["kwin-mcp-cli"])
        reader = _LineReader(_stdout(cli))
        app_pids: list[int] = []
        try:
            stdin = _stdin(cli)
            stdin.write(
                f"session_connect dbus_address={shlex.quote(live.dbus_address)} "
                f"wayland_display={shlex.quote(live.wayland_display)}\n"
            )
            stdin.flush()
            assert _wait_for_line(
                reader, "Connected to live KWin session", SESSION_START_TIMEOUT_SECONDS
            ), "CLI did not connect to the live session"

            # First app: traps SIGTERM and dies slowly, so the stop blocks on it.
            stdin.write(f"app_launch command={shlex.quote(_SLOW_APP_COMMAND)}\n")
            stdin.flush()
            app_pid = _wait_for_app_pid(reader, SESSION_START_TIMEOUT_SECONDS)
            assert app_pid is not None, "CLI did not report the slow app"
            app_pids.append(app_pid)

            for _ in range(_CLI_STOP_TEST_APP_COUNT):
                stdin.write(f"app_launch command={shlex.quote(_APP_COMMAND)}\n")
                stdin.flush()
                app_pid = _wait_for_app_pid(reader, SESSION_START_TIMEOUT_SECONDS)
                assert app_pid is not None, "CLI did not report the launched app"
                app_pids.append(app_pid)

            # Start the teardown, then signal the CLI while the stop is running. The
            # pause lets the CLI read the line and begin the stop (blocked on the slow
            # app), so the signals land mid-stop, not before it.
            stdin.write("session_stop\n")
            stdin.flush()
            time.sleep(1.0)
            re_signal_deadline = time.monotonic() + 3.0
            while cli.poll() is None and time.monotonic() < re_signal_deadline:
                time.sleep(0.02)
                if cli.poll() is None:
                    with contextlib.suppress(ProcessLookupError):
                        os.kill(cli.pid, signal.SIGTERM)
            # Close stdin so the CLI exits even if it is still blocked on input().
            with contextlib.suppress(BrokenPipeError, ValueError, OSError):
                stdin.close()
            exit_code = cli.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS)
            assert exit_code == 0, f"expected the CLI to exit 0, got {exit_code}"
            for app_pid in app_pids:
                assert _wait_until(lambda p=app_pid: not _is_live(p), CLEANUP_SETTLE_SECONDS), (
                    f"launched app {app_pid} survived a signal-interrupted session_stop"
                )
        finally:
            if cli.poll() is None:
                cli.kill()
                cli.wait()


def _busy_exit_virtual_isolated_home(retention: dict[str, bool]) -> tuple[Path, Path]:
    """Busy-exit a virtual isolated-home session; return (home dir, artifacts dir).

    Starts ``session_start`` with ``home='isolated'`` and ``retention``, launches an
    app, then fires an overrun tool and closes stdin so the registry path cleans up.
    The app's log file lives in the artifacts dir, so the dir has content without
    capturing a frame (capture is unavailable in some virtual-session environments).
    """
    server = _spawn_with_stderr(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        info = _start_server_session(server, reader, {"home": "isolated", "retention": retention})
        assert info["retention"] == {"artifacts": False, "home": False, **retention}, info
        assert info["home_dir"] is not None, info
        home_dir = Path(info["home_dir"])
        assert home_dir.is_dir(), f"isolated home does not exist: {home_dir}"
        screenshot_dir = Path(info["artifacts_dir"])
        launched = _launch_server_app(server, reader, 3, "sh -c 'echo started; exec sleep 600'")
        assert Path(launched["log_path"]).parent == screenshot_dir, launched
        assert screenshot_dir.is_dir(), f"artifacts dir does not exist: {screenshot_dir}"
        assert not screenshot_dir.is_relative_to(home_dir), (
            f"the artifacts dir is inside the isolated home: {screenshot_dir}"
        )

        # Occupy the tool thread so the busy (registry) path runs.
        _fire_overrun_tool(server)
        time.sleep(1.0)

        _stdin(server).close()
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)
        assert exit_code == 0, f"server did not exit 0 on stdin EOF, got {exit_code}"
        stderr = server.stderr.read() if server.stderr is not None else ""
        assert "registry" in stderr, (
            f"expected the stderr outcome line to name the registry path, got: {stderr!r}"
        )
        return home_dir, screenshot_dir
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def test_virtual_keep_home_busy_exit_removes_screen_capture_dir_keeps_home() -> None:
    """Busy exit with retention.home removes the artifacts dir; the home is kept (F7).

    The registry must remove exactly what ``session_stop`` would remove, and the two
    retention flags are independent: ``retention.home`` keeps the isolated home, the
    default ``retention.artifacts=false`` removes the separate artifacts dir.
    """
    home_dir, screenshot_dir = _busy_exit_virtual_isolated_home({"home": True})
    try:
        assert not screenshot_dir.exists(), (
            f"the screenshot dir survived the busy exit: {screenshot_dir}"
        )
        assert home_dir.is_dir(), f"the kept home was removed: {home_dir}"
    finally:
        shutil.rmtree(home_dir, ignore_errors=True)


def test_virtual_keep_screen_captures_busy_exit_keeps_screen_capture_dir_removes_home() -> None:
    """Busy exit with retention.artifacts keeps the artifacts dir only.

    The mirror of the retention.home case: ``retention.artifacts`` keeps the separate
    artifacts dir (captured frames and app logs), the default ``retention.home=false``
    removes the isolated home.
    """
    home_dir, screenshot_dir = _busy_exit_virtual_isolated_home({"artifacts": True})
    try:
        assert screenshot_dir.is_dir(), f"the kept screenshot dir was removed: {screenshot_dir}"
        assert any(screenshot_dir.iterdir()), f"the kept screenshot dir is empty: {screenshot_dir}"
        assert not home_dir.exists(), f"the isolated home survived the busy exit: {home_dir}"
    finally:
        shutil.rmtree(screenshot_dir, ignore_errors=True)


# The app locks a subdirectory of its isolated home, so the busy-exit registry path
# cannot remove that home: the removal error must not cost the bounded exit.
_LOCKING_APP_COMMAND = (
    'sh -c \'mkdir -p "$HOME/locked/inner" && chmod 0 "$HOME/locked" && exec sleep 600\''
)


@pytest.mark.skipif(os.geteuid() == 0, reason="root ignores directory permissions")
def test_busy_exit_with_undeletable_home_dir_still_exits_bounded() -> None:
    """A temp dir the registry cannot remove does not block the bounded busy exit.

    The launched app leaves an inaccessible subdirectory in the isolated home. On the
    busy-exit registry path the home's removal fails; the server must still terminate
    the owned groups and exit 0 within the bound.
    """
    server = _spawn_with_stderr(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    home_dir: Path | None = None
    try:
        info = _start_server_session(server, reader, {"home": "isolated"})
        assert info["home_dir"] is not None, info
        home_dir = Path(info["home_dir"])
        app_pid = _app_pid_from_response(
            _rpc(
                reader,
                server,
                3,
                "tools/call",
                {"name": "app_launch", "arguments": {"command": _LOCKING_APP_COMMAND}},
            )
        )
        pgid = _session_pgid(server.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        locked = home_dir / "locked"
        assert _wait_until(lambda: locked.exists() and not os.access(locked, os.R_OK), 10), (
            f"the app did not lock {locked}"
        )

        _fire_overrun_tool(server)
        time.sleep(1.0)

        _stdin(server).close()
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)
        assert exit_code == 0, f"server did not exit 0 on stdin EOF, got {exit_code}"
        stderr = server.stderr.read() if server.stderr is not None else ""
        assert "registry" in stderr, (
            f"expected the stderr outcome line to name the registry path, got: {stderr!r}"
        )
        _assert_session_gone(pgid, app_pid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()
        if home_dir is not None and (home_dir / "locked").exists():
            (home_dir / "locked").chmod(0o700)
            shutil.rmtree(home_dir, ignore_errors=True)


def test_sigint_idle_exits_130_with_stdin_open() -> None:
    """SIGINT on an idle, session-less server exits 130 while stdin stays open.

    The exit is the conventional 128+signum, with the exit cleanup still run. Stdin
    stays open so EOF cannot end the server first.
    """
    server = _spawn(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        _initialize_server(server, reader)

        os.kill(server.pid, signal.SIGINT)
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_IDLE_SECONDS)
        assert exit_code == 130, f"expected exit 130 on SIGINT, got {exit_code}"
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


def _unread_stdout_bytes(process: subprocess.Popen[str]) -> int:
    """Bytes the process wrote to its stdout pipe that the test has not read."""
    count = fcntl.ioctl(_stdout(process).fileno(), termios.FIONREAD, struct.pack("i", 0))
    return struct.unpack("i", count)[0]


def test_sigterm_with_undrained_stdout_exits_143() -> None:
    """A client that stops reading stdout cannot hold the signal exit.

    The server's stdout is shrunk to one page, then the client completes the
    handshake and sends one ``tools/list`` without reading the response, so the
    transport writer is blocked on the full pipe. The forced exit must not wait on
    that pipe: SIGTERM still exits 143 within the bound.
    """
    server = _spawn(["kwin-mcp"])
    try:
        stdin = _stdin(server)
        stdout = _stdout(server)
        fcntl.fcntl(stdout.fileno(), fcntl.F_SETPIPE_SZ, _SMALL_PIPE_BYTES)
        initialize = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": LEGACY_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "exit-cleanup", "version": "0"},
            },
        }
        stdin.write(json.dumps(initialize) + "\n")
        stdin.flush()
        ready, _, _ = select.select([stdout], [], [], SERVER_EXIT_TIMEOUT_IDLE_SECONDS)
        assert ready, "server did not answer initialize"
        assert json.loads(stdout.readline())["id"] == 1
        stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        stdin.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}) + "\n")
        stdin.flush()

        deadline = time.monotonic() + SERVER_EXIT_TIMEOUT_IDLE_SECONDS
        while _unread_stdout_bytes(server) == 0 and time.monotonic() < deadline:
            time.sleep(0.1)
        assert _unread_stdout_bytes(server) > 0, "the server never wrote the tools/list response"
        # The response is larger than the pipe, so the writer is now blocked on it.
        time.sleep(0.5)

        os.kill(server.pid, signal.SIGTERM)
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_IDLE_SECONDS)
        assert exit_code == 143, f"expected exit 143 on SIGTERM, got {exit_code}"
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()


@pytest.mark.parametrize(("ending", "expected"), [("sigterm", 143), ("eof", 0)])
def test_full_stderr_does_not_hold_the_exit(ending: str, expected: int) -> None:
    """A client that stops reading stderr cannot hold the exit.

    Regression: the forced exit printed its outcome line to stderr before
    ``os._exit``. With the stderr pipe full, that write blocked forever, so the
    process never exited and later signals were ignored. The server's stderr is a
    pipe the test never reads, filled to capacity after the handshake; SIGTERM and
    stdin EOF must still exit with their codes within the bound.
    """
    stderr_read, stderr_write = os.pipe()
    try:
        server = subprocess.Popen(
            ["kwin-mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr_write,
            text=True,
        )
    finally:
        os.close(stderr_write)
    reader = _LineReader(_stdout(server))
    try:
        _initialize_server(server, reader)
        # Fill the pipe through a separate open file description, so O_NONBLOCK
        # applies to the filler only and the server's writes still block.
        filler = os.open(f"/proc/self/fd/{stderr_read}", os.O_WRONLY | os.O_NONBLOCK)
        try:
            with contextlib.suppress(BlockingIOError):
                while True:
                    os.write(filler, b"x")
        finally:
            os.close(filler)

        if ending == "sigterm":
            os.kill(server.pid, signal.SIGTERM)
        else:
            _stdin(server).close()
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_IDLE_SECONDS)
        assert exit_code == expected, f"expected exit {expected} on {ending}, got {exit_code}"
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()
        os.close(stderr_read)


# ---------------------------------------------------------------------------
# 1.0 retention and signal coverage (QA list)
# ---------------------------------------------------------------------------

_REGISTRY_OUTCOME = (
    "agent-kwin: exit cleanup: owned-process registry path "
    "(stop cancelled before it ran; owned groups terminated)"
)
_SERIALIZED_OUTCOME = (
    "agent-kwin: exit cleanup: serialized session_stop path (completed on the tool thread)"
)
# A keyboard_press whose capture burst holds the tool thread past the exit drain.
_BUSY_CAPTURE_DELAY_MS = 10000


@pytest.mark.qa("QA-SES-021")
def test_virtual_keep_screenshots_busy_exit_keeps_screenshot_dir_removes_home() -> None:
    """The busy-exit registry path keeps exactly what retention keeps.

    With ``retention={artifacts:true}`` and an isolated home, a ``keyboard_press``
    whose 10 s capture burst still holds the tool thread when stdin closes makes the
    exit take the registry path: the stderr outcome line names it, the artifacts dir
    survives, the unretained home is removed and the session group is gone. With
    ``retention={}`` the same exit removes the artifacts dir too.
    """
    for artifacts in (True, False):
        server = _spawn_with_stderr(["kwin-mcp"])
        reader = _LineReader(_stdout(server))
        artifacts_dir: Path | None = None
        try:
            info = _start_server_session(
                server, reader, {"home": "isolated", "retention": {"artifacts": artifacts}}
            )
            artifacts_dir = Path(info["artifacts_dir"])
            assert info["home_dir"] is not None, info
            home_dir = Path(info["home_dir"])
            app_pid = _app_pid_from_response(
                _rpc(
                    reader,
                    server,
                    3,
                    "tools/call",
                    {"name": "app_launch", "arguments": {"command": _APP_COMMAND}},
                )
            )
            pgid = _session_pgid(server.pid)
            assert pgid is not None, (
                "session started but the supervisor process group was not found"
            )
            assert any(artifacts_dir.iterdir()), f"no app log in {artifacts_dir}"

            request = {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "keyboard_press",
                    "arguments": {
                        "keys": "a",
                        "capture": {"delays_ms": [_BUSY_CAPTURE_DELAY_MS]},
                    },
                },
            }
            stdin = _stdin(server)
            stdin.write(json.dumps(request) + "\n")
            stdin.flush()
            time.sleep(1.0)
            assert _group_pids(pgid), "session group died before the client disconnected"

            stdin.close()
            exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)
            assert exit_code == 0, f"server did not exit 0 on stdin EOF, got {exit_code}"
            stderr = server.stderr.read() if server.stderr is not None else ""
            assert _REGISTRY_OUTCOME in stderr, stderr
            _assert_session_gone(pgid, app_pid)
            assert artifacts_dir.exists() is artifacts, (artifacts, artifacts_dir)
            assert not home_dir.exists(), f"the unretained home survived: {home_dir}"
        finally:
            if server.poll() is None:
                server.kill()
                server.wait()
            if artifacts_dir is not None:
                shutil.rmtree(artifacts_dir, ignore_errors=True)


@pytest.mark.qa("QA-SES-022")
def test_sigkill_retained_artifacts_survive() -> None:
    """SIGKILL leaves the whole virtual session and its temporary dirs behind.

    SIGKILL runs no exit cleanup at all. A ``retention={artifacts:true}`` dir (with
    the app log in it) is the caller's and survives. Both artifact settings leave
    the session group, launched app, and per-session config dir alive (the documented
    known limit, README), and a later session never reuses the old directories.
    """
    leaked: list[Path] = []
    pgids: list[int] = []
    app_pgids: list[int] = []
    config_dirs_by_artifacts: dict[bool, Path] = {}
    try:
        dirs: dict[bool, Path] = {}
        for artifacts in (True, False):
            server = _spawn(["kwin-mcp"])
            reader = _LineReader(_stdout(server))
            try:
                config_before = set(Path(tempfile.gettempdir()).glob("agent-kwin-config-*"))
                info = _start_server_session(
                    server, reader, {"retention": {"artifacts": artifacts}}
                )
                artifacts_dir = Path(info["artifacts_dir"])
                leaked.append(artifacts_dir)
                launched = _launch_server_app(
                    server, reader, 3, "sh -c 'echo kept; exec sleep 600'"
                )
                app_pgids.append(launched["pid"])
                log_path = Path(launched["log_path"])
                config_dirs = (
                    set(Path(tempfile.gettempdir()).glob("agent-kwin-config-*")) - config_before
                )

                pgid = _session_pgid(server.pid)
                assert pgid is not None, "session started but the supervisor group was not found"
                pgids.append(pgid)
                leaked.extend(config_dirs)
                assert len(config_dirs) == 1, sorted(config_dirs)
                config_dir = config_dirs.pop()
                config_dirs_by_artifacts[artifacts] = config_dir
                assert log_path.parent == artifacts_dir, launched
                assert _wait_until(lambda p=log_path: p.read_text() == "kept\n", 5), log_path

                server.kill()
                assert server.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS) == -signal.SIGKILL
                assert artifacts_dir.is_dir(), f"{artifacts_dir} vanished after SIGKILL"
                assert config_dir.is_dir(), f"{config_dir} vanished after SIGKILL"
                assert log_path.read_text() == "kept\n", log_path
                assert _wait_until(lambda p=pgid: bool(_group_pids(p)), 5), (
                    f"session process group {pgid} was cleaned up after SIGKILL"
                )
                assert _is_live(launched["pid"]), f"launched app {launched['pid']} was cleaned up"
                dirs[artifacts] = artifacts_dir
            finally:
                if server.poll() is None:
                    server.kill()
                    server.wait()

        # The next session gets a fresh artifacts dir, never the leaked one.
        server = _spawn(["kwin-mcp"])
        reader = _LineReader(_stdout(server))
        try:
            info = _start_server_session(server, reader)
            fresh = Path(info["artifacts_dir"])
            leaked.append(fresh)
            assert fresh not in dirs.values(), (fresh, dirs)
            assert dirs[False].is_dir(), "the leaked dir was reused or removed"
            assert config_dirs_by_artifacts[False].is_dir(), (
                "the leaked config dir was reused or removed"
            )
            assert all(_group_pids(pgid) for pgid in pgids), "an old session group was cleaned up"
            assert all(_is_live(pid) for pid in app_pgids), "an old launched app was cleaned up"
            _stdin(server).close()
            assert server.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS) == 0
            assert not fresh.exists(), f"the fresh unretained dir survived a clean exit: {fresh}"
            assert dirs[False].is_dir(), "a later session's exit removed the leaked dir"
            assert config_dirs_by_artifacts[False].is_dir(), (
                "a later session's exit removed the leaked config dir"
            )
        finally:
            if server.poll() is None:
                server.kill()
                server.wait()
    finally:
        for pgid in pgids:
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(pgid, signal.SIGKILL)
        for pgid in app_pgids:
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(pgid, signal.SIGKILL)
        for path in leaked:
            shutil.rmtree(path, ignore_errors=True)


@pytest.mark.qa("QA-SES-023")
@pytest.mark.parametrize(
    ("signum", "second_sigterm"),
    [
        (signal.SIGTERM, False),
        (signal.SIGHUP, False),
        (signal.SIGINT, False),
        (signal.SIGTERM, True),
    ],
    ids=["sigterm-143", "sighup-129", "sigint-130", "second-sigterm-143"],
)
def test_signal_exit_codes_after_cleanup(signum: int, second_sigterm: bool) -> None:
    """Each shutdown signal exits 128+signum after the serialized session_stop ran.

    A virtual session with a launched app is up and the tool thread is free, so the
    signal runs the full stop on the tool thread: KWin's group and the app are gone,
    the stderr report names the serialized path, and the code is 143/129/130. A
    second SIGTERM while that cleanup runs must not change the outcome or the code.
    """
    server = _spawn_with_stderr(["kwin-mcp"])
    reader = _LineReader(_stdout(server))
    try:
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        assert pgid is not None, "session started but the supervisor process group was not found"
        assert _is_live(app_pid), f"app_launch started {app_pid} but it is not running"

        os.kill(server.pid, signum)
        if second_sigterm:
            re_signal_deadline = time.monotonic() + 2.0
            while server.poll() is None and time.monotonic() < re_signal_deadline:
                time.sleep(0.05)
                if server.poll() is None:
                    with contextlib.suppress(ProcessLookupError):
                        os.kill(server.pid, signal.SIGTERM)
        exit_code = server.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS)
        assert exit_code == 128 + signum, f"expected exit {128 + signum}, got {exit_code}"
        stderr = server.stderr.read() if server.stderr is not None else ""
        assert stderr.count("agent-kwin: exit cleanup:") == 1, stderr
        assert _SERIALIZED_OUTCOME in stderr, stderr
        assert "Traceback" not in stderr, stderr
        _assert_session_gone(pgid, app_pid)
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()
