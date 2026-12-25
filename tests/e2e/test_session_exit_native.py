"""Exits of agent-kwin at awkward moments: no survivors, no leftovers, a bounded and quiet exit."""

from __future__ import annotations

import contextlib
import json
import os
import shlex
import signal
import subprocess
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from session_harness import live_kwin
from test_exit_cleanup_virtual import (
    CLEANUP_SETTLE_SECONDS,
    SERVER_EXIT_TIMEOUT_IDLE_SECONDS,
    SERVER_EXIT_TIMEOUT_SECONDS,
    SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS,
    SESSION_START_TIMEOUT_SECONDS,
    _assert_session_gone,
    _cmdline,
    _connect_live_session,
    _element_wait_request,
    _fire_overrun_tool,
    _group_pids,
    _initialize_server,
    _is_live,
    _launch_server_app,
    _LineReader,
    _rpc,
    _session_pgid,
    _spawn_with_stderr,
    _start_server_session,
    _start_server_session_with_app,
    _stdin,
    _stdout,
    _structured,
    _wait_for_pgid,
    _wait_until,
)
from test_session_accessibility_switch import (
    _oracle_is_enabled,
    _switch_restored_off,
)
from test_session_processes import (
    _install_stub,
    _reap,
    _spawn_neighbor,
    _tagged_pids,
)

if TYPE_CHECKING:
    from collections.abc import Callable, Generator

EXIT_CODES = {"eof": 0, "sigterm": 128 + signal.SIGTERM}


@contextlib.contextmanager
def _server(
    *command: str, env: dict[str, str] | None = None
) -> Generator[tuple[subprocess.Popen[str], _LineReader]]:
    server = _spawn_with_stderr([*(command or ("kwin-mcp",))], env)
    try:
        yield server, _LineReader(_stdout(server))
    finally:
        # SIGTERM first: a killed server cannot stop what it started.
        if server.poll() is None:
            server.terminate()
            with contextlib.suppress(subprocess.TimeoutExpired):
                server.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS)
        server.kill()
        server.wait()


def _send(server: subprocess.Popen[str], *requests: dict[str, object]) -> None:
    _stdin(server).write("".join(json.dumps(request) + "\n" for request in requests))
    _stdin(server).flush()


def _request(request_id: int, tool: str, arguments: dict[str, object]) -> dict[str, object]:
    params = {"name": tool, "arguments": arguments}
    return {"jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": params}


def _leave(server: subprocess.Popen[str], exit_mode: str, timeout: float) -> str:
    """End the server, check its exit code and return its whole stderr."""
    if exit_mode == "eof":
        _stdin(server).close()
    else:
        # Stdin stays open, so only the signal can end the server.
        server.send_signal(signal.SIGTERM)
    exit_code = server.wait(timeout=timeout)
    assert server.stderr is not None
    # Ends only once every process that inherited the pipe is gone.
    stderr = server.stderr.read()
    assert exit_code == EXIT_CODES[exit_mode], stderr
    assert "agent-kwin: exit cleanup: " in stderr, stderr
    assert "panicked" not in stderr, stderr
    return stderr


def _descendants(pid: int) -> set[int]:
    found: set[int] = set()
    pending = [pid]
    while pending:
        parent = pending.pop()
        for entry in Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            with contextlib.suppress(OSError):
                fields = (entry / "stat").read_text().rpartition(")")[2].split()
                if int(fields[1]) == parent and int(entry.name) not in found:
                    found.add(int(entry.name))
                    pending.append(int(entry.name))
    return found


@pytest.mark.parametrize("progress_token", [False, True], ids=["no-token", "progress-token"])
def test_eof_during_an_element_wait_is_bounded_and_clean(progress_token: bool) -> None:
    """A client that leaves during a long accessibility wait leaves no session behind."""
    with _server() as (server, reader):
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        _send(server, _element_wait_request(4, progress_token=progress_token, timeout_ms=40000))
        time.sleep(1.0)
        assert pgid is not None and _group_pids(pgid), "the session died before the exit"

        _leave(server, "eof", SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

        _assert_session_gone(pgid, app_pid)


def test_eof_during_an_element_wait_is_bounded_when_kwin_hangs() -> None:
    """A KWin that answers nothing is killed; the exit does not wait for its replies."""
    with _server() as (server, reader):
        app_pid = _start_server_session_with_app(server, reader)
        pgid = _session_pgid(server.pid)
        assert pgid is not None
        (kwin,) = (pid for pid in _group_pids(pgid) if _cmdline(pid)[0].endswith("kwin_wayland"))
        _send(server, _element_wait_request(4, progress_token=False, timeout_ms=40000))
        time.sleep(1.0)
        os.kill(kwin, signal.SIGSTOP)
        stderr = _leave(server, "eof", SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)
        assert "serialized session_stop path (completed" in stderr, stderr
        _assert_session_gone(pgid, app_pid)
        runtime = Path(os.environ["XDG_RUNTIME_DIR"])
        assert list(runtime.glob(f"kwin-xwayland-eis-socket.{kwin}*")) == []


@pytest.mark.parametrize("exit_mode", ["eof", "sigterm"])
def test_exit_during_a_live_element_wait_leaves_no_child(exit_mode: str) -> None:
    """On a live desktop the same exit ends every process of the server, but not the KWin."""
    with live_kwin() as live, _server() as (server, reader):
        _connect_live_session(server, reader, live)
        app = _launch_server_app(server, reader, 3, "sleep 600")
        _send(server, _element_wait_request(4, progress_token=False, timeout_ms=40000))
        time.sleep(1.0)
        children = _descendants(server.pid)
        assert app["pid"] in children

        _leave(server, exit_mode, SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

        assert _wait_until(lambda: not any(map(_is_live, children)), CLEANUP_SETTLE_SECONDS)
        assert live.process.poll() is None, "the live KWin was signalled"


def test_busy_exit_turns_the_desktop_accessibility_switch_back_off() -> None:
    """The exit that cannot run ``session_stop`` restores the real at-spi switch as well."""
    with live_kwin() as live, _switch_restored_off(live), _server() as (server, reader):
        assert not _oracle_is_enabled(live.dbus_address)
        info = _connect_live_session(server, reader, live, enable_accessibility=True)
        assert info["accessibility"] == "switched_on", info
        assert _oracle_is_enabled(live.dbus_address)
        _fire_overrun_tool(server)
        time.sleep(1.0)

        stderr = _leave(server, "eof", SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

        assert "registry" in stderr, stderr
        assert not _oracle_is_enabled(live.dbus_address)
        assert live.process.poll() is None, "the live KWin was signalled"


@pytest.mark.parametrize("exit_mode", ["eof", "sigterm"])
def test_exit_amid_a_burst_of_launches_leaves_no_app(exit_mode: str) -> None:
    """Every app is either never started or stopped, wherever in the burst the exit falls."""
    tag = f"native-burst-{exit_mode}-{os.getpid()}"
    command = f"bash -c 'exec -a {tag} sleep 600'"
    with _server() as (server, reader):
        _start_server_session(server, reader)
        _send(server, *(_request(n, "app_launch", {"command": command}) for n in range(10, 210)))
        assert _wait_until(lambda: _tagged_pids(tag), CLEANUP_SETTLE_SECONDS)

        _leave(server, exit_mode, SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

        assert _wait_until(lambda: not _tagged_pids(tag), CLEANUP_SETTLE_SECONDS)


@pytest.mark.skipif(os.geteuid() == 0, reason="root ignores directory permissions")
def test_a_failed_removal_is_reported_and_does_not_stop_the_cleanup(tmp_path: Path) -> None:
    """Directories that cannot be removed cost neither the others nor the bounded exit."""
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    try:
        with _server(env={**os.environ, "TMPDIR": str(tmp_path)}) as (server, reader):
            info = _start_server_session(server, reader, {"home": "isolated"})
            home, artifacts = Path(info["home_dir"]), Path(info["artifacts_dir"])
            app = _launch_server_app(server, reader, 3, "sleep 600")
            pgid = _session_pgid(server.pid)
            assert list(runtime.glob(f"{info['wayland_socket']}*"))
            # Nothing can be deleted from a read-only directory, which is not the session's.
            tmp_path.chmod(0o555)

            _fire_overrun_tool(server)
            time.sleep(1.0)
            stderr = _leave(server, "eof", SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

            assert "registry" in stderr, stderr
            for stuck in (home, artifacts):
                assert f"agent-kwin: Cannot remove all of {stuck}: " in stderr, stderr
                assert not list(stuck.iterdir())
            # Registered after the home, so their removal comes after the failure.
            assert not list(runtime.glob(f"{info['wayland_socket']}*"))
            _assert_session_gone(pgid, app["pid"])
    finally:
        tmp_path.chmod(0o700)


def test_sigterm_amid_tool_calls_exits_143() -> None:
    """A signal that lands while calls are being submitted still decides the exit code."""
    for delay_ms in (0, 0, 1, 2, 4, 8):
        with _server() as (server, reader):
            _initialize_server(server, reader)
            _send(server, *(_request(n, "session_stop", {}) for n in range(10, 210)))
            time.sleep(delay_ms / 1000)
            _leave(server, "sigterm", SERVER_EXIT_TIMEOUT_IDLE_SECONDS)


def _term_ignoring_kwin(tag: str, then: str) -> str:
    """A ``kwin_wayland`` that leaves a SIGTERM-ignoring child in the group and runs ``then``."""
    holder = shlex.quote(f"trap '' TERM; exec -a {tag} sleep infinity")
    return f"#!/bin/bash\nbash -c {holder} &\n{then}\n"


def test_exit_during_a_start_kills_a_term_ignoring_member(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The supervisor exits on SIGTERM during a start; the member that does not is killed."""
    tag = f"native-escalation-{os.getpid()}"
    _install_stub(tmp_path, monkeypatch, "kwin_wayland", _term_ignoring_kwin(tag, "sleep 600"))
    neighbor = _spawn_neighbor(f"native-neighbor-{os.getpid()}")
    try:
        with _server() as (server, reader):
            _initialize_server(server, reader)
            _send(server, _request(2, "session_start", {}))
            pgid = _wait_for_pgid(server.pid, SESSION_START_TIMEOUT_SECONDS)
            assert pgid is not None
            assert _wait_until(lambda: _tagged_pids(tag), SESSION_START_TIMEOUT_SECONDS)
            assert _tagged_pids(tag) <= _group_pids(pgid)

            stderr = _leave(server, "sigterm", SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

            assert "registry" in stderr, stderr
            assert _wait_until(lambda: not _group_pids(pgid), CLEANUP_SETTLE_SECONDS)
            assert not _tagged_pids(tag)
            assert neighbor.poll() is None, "an unrelated process was killed"
    finally:
        _reap(neighbor)


def test_exit_kills_a_term_ignoring_member_of_a_polled_leader() -> None:
    """Asking for the state of an exited app must not give up its group.

    A poll that reaped the leader would make the group unsignallable, and the busy exit would
    leave the member that ignores SIGTERM running.
    """
    tag = f"native-polled-{os.getpid()}"
    holder = f'trap "" TERM; exec -a {tag} sleep infinity'
    command = f"bash -c {shlex.quote(f'({holder}) & exit 0')}"
    try:
        with _server() as (server, reader):
            _start_server_session(server, reader)
            pid = _launch_server_app(server, reader, 3, command)["pid"]
            assert _wait_until(lambda: _tagged_pids(tag), CLEANUP_SETTLE_SECONDS)
            assert _wait_until(lambda: not _is_live(pid), CLEANUP_SETTLE_SECONDS)
            for request_id in (4, 5):
                info = _rpc(
                    reader,
                    server,
                    request_id,
                    "tools/call",
                    {"name": "session_info", "arguments": {}},
                )
                (app,) = _structured(info)["apps"]
                assert (app["running"], app["exit_code"]) == (False, 0), app
            assert _tagged_pids(tag) <= _group_pids(pid)
            _fire_overrun_tool(server)
            time.sleep(1.0)

            stderr = _leave(server, "eof", SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

            assert "registry" in stderr, stderr
            assert _wait_until(lambda: not _tagged_pids(tag), CLEANUP_SETTLE_SECONDS)
    finally:
        for member in _tagged_pids(tag):
            os.kill(member, signal.SIGKILL)


@pytest.mark.parametrize("exit_mode", ["eof", "sigterm"])
def test_repl_exit_stops_a_start_that_has_no_session_yet(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, exit_mode: str
) -> None:
    """The REPL ends with 0 and leaves no process of a session that never came to be."""
    tag = f"native-repl-{exit_mode}-{os.getpid()}"
    # EOF is read once the command is over, so that start fails by itself after a moment.
    then = "sleep 600" if exit_mode == "sigterm" else "sleep 3; exit 3"
    _install_stub(tmp_path, monkeypatch, "kwin_wayland", _term_ignoring_kwin(tag, then))
    with _server("kwin-mcp-cli") as (repl, _):
        _stdin(repl).write("session_start\n")
        _stdin(repl).flush()
        assert _wait_until(lambda: _tagged_pids(tag), SESSION_START_TIMEOUT_SECONDS)
        pgid = _session_pgid(repl.pid)
        assert pgid is not None

        if exit_mode == "eof":
            _stdin(repl).close()
        else:
            repl.send_signal(signal.SIGTERM)
        assert repl.wait(timeout=SERVER_EXIT_TIMEOUT_SECONDS) == 0

        assert _wait_until(lambda: not _group_pids(pgid), CLEANUP_SETTLE_SECONDS)
        assert not _tagged_pids(tag)


def _service_exec(service: str) -> str:
    """The ``Exec=`` value of the distribution's service file."""
    for root in ("/usr/local/share", "/usr/share"):
        path = Path(root) / "dbus-1" / service
        if path.is_file():
            for line in path.read_text().splitlines():
                if line.startswith("Exec="):
                    return line.removeprefix("Exec=")
    pytest.fail(f"no {service} file")


@pytest.mark.qa("QA-SES-028")
@pytest.mark.parametrize("shell_options", ["unset", "monitor"])
@pytest.mark.parametrize("role", ["launcher", "registry"])
def test_sigterm_during_a_stalled_direct_accessibility_start(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, role: str, shell_options: str
) -> None:
    """An accessibility child that never gets ready and ignores SIGTERM ends with the server."""
    monkeypatch.delenv("SHELLOPTS", raising=False)
    if shell_options == "monitor":
        monkeypatch.setenv("SHELLOPTS", "monitor")
    tag = f"native-stalled-{role}-{shell_options}-{os.getpid()}"
    denied = tmp_path / "activation-denied"
    stall = f"trap '' TERM\nexec -a {tag} sleep infinity\n"
    launcher_command = f"exec {_service_exec('services/org.a11y.Bus.service')}\n"
    scripts: dict[str, str] = {
        # The first run is the bus daemon's activation, which has to fail for the direct start.
        "launcher": f"[ -e {denied} ] || {{ : > {denied}; exit 1; }}\n"
        + (stall if role == "launcher" else launcher_command),
        "registry": stall,
    }
    files = {
        "launcher": ("services", "org.a11y.Bus"),
        "registry": ("accessibility-services", "org.a11y.atspi.Registry"),
    }
    for name, (directory, bus_name) in files.items():
        script = tmp_path / name
        script.write_text(f"#!/bin/bash\n{scripts[name]}")
        script.chmod(0o755)
        service = tmp_path / "share/dbus-1" / directory / f"{bus_name}.service"
        service.parent.mkdir(parents=True)
        service.write_text(f"[D-BUS Service]\nName={bus_name}\nExec={script}\n")
    data_dirs = os.environ.get("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
    monkeypatch.setenv("XDG_DATA_DIRS", f"{tmp_path / 'share'}:{data_dirs}")
    monkeypatch.setenv("AGENT_KWIN_ATSPI_DIRECT_START", "1")
    neighbor = _spawn_neighbor(f"native-neighbor-{os.getpid()}")
    try:
        with _server() as (server, reader):
            _initialize_server(server, reader)
            _send(server, _request(2, "session_start", {}))
            pgid = _wait_for_pgid(server.pid, SESSION_START_TIMEOUT_SECONDS)
            assert pgid is not None
            stalled: Callable[[], set[int]] = lambda: _tagged_pids(tag)  # noqa: E731
            assert _wait_until(stalled, SESSION_START_TIMEOUT_SECONDS), f"no stalled {role}"
            assert denied.exists()
            assert stalled() <= _group_pids(pgid), "the child is outside the session's group"

            _leave(server, "sigterm", SERVER_EXIT_TIMEOUT_TOOL_OVERRUN_SECONDS)

            assert _wait_until(lambda: not _group_pids(pgid), CLEANUP_SETTLE_SECONDS)
            assert not stalled()
            assert neighbor.poll() is None, "an unrelated process was killed"
    finally:
        _reap(neighbor)


@pytest.mark.parametrize("kind", ["virtual", "live"])
def test_children_get_no_descriptor_of_the_client(kind: str, tmp_path: Path) -> None:
    """A client that waits for the end of a pipe it left open must not wait for the children."""
    pipe = tmp_path / "left-open"
    os.mkfifo(pipe)
    program = tmp_path / "server"
    program.write_text(f'#!/bin/sh\nexec 9<>{shlex.quote(str(pipe))}\nexec kwin-mcp "$@"\n')
    program.chmod(0o755)

    def holders() -> dict[int, str]:
        found = {}
        for entry in Path("/proc").iterdir():
            with contextlib.suppress(OSError):
                if any(os.readlink(fd) == str(pipe) for fd in (entry / "fd").iterdir()):
                    found[int(entry.name)] = (entry / "comm").read_text().strip()
        return found

    with live_kwin() if kind == "live" else contextlib.nullcontext() as live:
        with _server(str(program)) as (server, reader):
            if live is not None:
                _connect_live_session(server, reader, live)
            else:
                _start_server_session(server, reader, {"enable_clipboard": True})
            _launch_server_app(server, reader, 3, "sleep 600")
            call: dict[str, object] = {"name": "clipboard_write", "arguments": {"text": "kept"}}
            _structured(_rpc(reader, server, 4, "tools/call", call))
            assert holders() == {server.pid: "agent-kwin"}
            _leave(server, "eof", SERVER_EXIT_TIMEOUT_SECONDS)
        assert holders() == {}
