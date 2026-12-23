"""Session starts that fail, stops after damage, and the environment agent-kwin reads.

The compositor is replaced by a ``kwin_wayland`` stub on PATH, or processes of the session are
stopped or killed. A start has to fail by itself, within its bound, and leave nothing behind.
"""

from __future__ import annotations

import contextlib
import os
import shlex
import shutil
import signal
import tempfile
import threading
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from session_harness import live_kwin
from test_exit_cleanup_virtual import _parent_pid, _session_pgid
from test_session_connect import MISSING_DBUS_TEXT, MISSING_WAYLAND_TEXT, _assert_no_session
from test_session_processes import (
    STUB_START_BUDGET_SECONDS,
    STUB_STOP_BUDGET_SECONDS,
    STUB_TOPOLOGY_TIMEOUT_SECONDS,
    _bus_daemon_pid,
    _early_socket_stub,
    _group_pids,
    _install_stub,
    _leader_reaped,
    _live_kwin_pids,
    _read_pgid,
    _reap,
    _record_pgid,
    _spawn_neighbor,
    _tagged_pids,
    _wait_until,
)
from test_session_retention import _ENV_REPORT_COMMAND, KWALLETRC, _env_report, _environ
from test_session_start import A11Y_ACTIVATION_WARNING, _a11y_bus_has_owner

from driver.core import AutomationEngine

if TYPE_CHECKING:
    from collections.abc import Callable, Iterator

    from driver.models import AppLaunchResult, SessionInfo

# The binary's own bounds: the whole handshake, and KWin's bus name after its socket.
HANDSHAKE_DEADLINE_S = 60.0
BUS_NAME_DEADLINE_S = 30.0
TEMP_PREFIXES = ("agent-kwin-screenshots-", "agent-kwin-home-", "agent-kwin-config-")


def _leftovers() -> set[str]:
    """Session files in the temp and runtime directories."""
    names = [n for n in os.listdir(tempfile.gettempdir()) if n.startswith(TEMP_PREFIXES)]
    runtime_dir = os.listdir(os.environ["XDG_RUNTIME_DIR"])
    names += [name for name in runtime_dir if name.startswith("wayland-agent-kwin")]
    return set(names)


class _Start:
    """A ``session_start`` in the background, with a stubbed compositor."""

    def __init__(self, engine: AutomationEngine, tmp_path: Path, tag: str) -> None:
        self.tag = tag
        self.pgid_file = tmp_path / "session.pgid"
        self._engine = engine
        self._error: Exception | None = None
        self._elapsed = 0.0
        self._before = _leftovers()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def begin(self) -> None:
        self._thread.start()

    def _run(self) -> None:
        started = time.monotonic()
        try:
            self._engine.session_start()
        except Exception as exc:
            self._error = exc
        self._elapsed = time.monotonic() - started

    def leader(self, ready: Callable[[], object]) -> int:
        """The supervisor's pid, once ``ready`` holds and while the start is still running."""
        assert _wait_until(ready, STUB_TOPOLOGY_TIMEOUT_SECONDS), "the stub never got there"
        pgid = _read_pgid(self.pgid_file)
        assert pgid is not None
        assert self._thread.is_alive(), f"the start ended early: {self._error}"
        return pgid

    def tagged(self) -> set[int]:
        return _tagged_pids(self.tag)

    def failure(self) -> tuple[str, float]:
        """Require a clean failure; return its text and duration."""
        self._thread.join(STUB_START_BUDGET_SECONDS)
        # Looked at before anything else can clean up.
        pgid = _read_pgid(self.pgid_file)
        assert pgid is not None, "the stub never recorded its group"
        survivors = _group_pids(pgid) | self.tagged()
        assert not self._thread.is_alive(), "the start is still blocked"
        assert self._error is not None, "the start succeeded"
        assert not survivors, survivors
        assert _leader_reaped(pgid)
        assert _leftovers() == self._before
        assert self._engine.session_info().session is None
        return str(self._error), self._elapsed

    def recover(self) -> None:
        pgid = _read_pgid(self.pgid_file)
        if pgid is not None and _group_pids(pgid):
            with contextlib.suppress(ProcessLookupError):
                os.killpg(pgid, signal.SIGKILL)
        for pid in self.tagged():
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)
        self._thread.join(STUB_STOP_BUDGET_SECONDS)


@pytest.fixture
def start(engine: AutomationEngine, tmp_path: Path) -> Iterator[_Start]:
    """A start to fail; an unrelated process next to it has to survive."""
    neighbor = _spawn_neighbor(f"native-neighbor-{os.getpid()}")
    run = _Start(engine, tmp_path, f"native-start-{os.getpid()}")
    try:
        yield run
        assert neighbor.poll() is None, "an unrelated process was killed"
    finally:
        run.recover()
        _reap(neighbor)


@pytest.mark.parametrize("holder", [False, True], ids=["alone", "descendant-holds-pipes"])
def test_start_fails_at_once_when_kwin_exits(
    start: _Start, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, holder: bool
) -> None:
    """KWin's own last words reach the caller, also when a child keeps its output open."""
    background = f"(exec -a {start.tag} sleep infinity) &\ndisown\n" if holder else ""
    _install_stub(
        tmp_path,
        monkeypatch,
        "kwin_wayland",
        f"#!/bin/bash\n{_record_pgid(start.pgid_file)}{background}"
        "echo 'kwin-stub: last words' >&2\nexit 4\n",
    )
    start.begin()
    text, elapsed = start.failure()
    assert "kwin-stub: last words" in text
    assert elapsed < BUS_NAME_DEADLINE_S, elapsed


def test_start_fails_at_once_when_kwin_exits_before_owning_its_bus_name(
    start: _Start, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The socket alone is not a running KWin."""
    stub = _early_socket_stub(start.pgid_file, f"exec -a {start.tag} sleep infinity\n")
    _install_stub(tmp_path, monkeypatch, "kwin_wayland", stub)
    start.begin()
    # The tagged process exists only after the socket path was created.
    start.leader(start.tagged)
    for pid in start.tagged():
        os.kill(pid, signal.SIGKILL)
    text, elapsed = start.failure()
    assert "org.kde.KWin" in text
    assert elapsed < BUS_NAME_DEADLINE_S, elapsed


@pytest.mark.parametrize("bus", ["answers", "stalls"])
def test_start_gives_up_on_a_kwin_that_never_owns_its_bus_name(
    start: _Start, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, bus: str
) -> None:
    """The bound holds whether the bus denies the name or stops answering at all."""
    stub = _early_socket_stub(start.pgid_file, f"exec -a {start.tag} sleep infinity\n")
    _install_stub(tmp_path, monkeypatch, "kwin_wayland", stub)
    start.begin()
    leader = start.leader(start.tagged)
    if bus == "stalls":
        daemon = _bus_daemon_pid(leader)
        assert daemon is not None, "the session's dbus-daemon was not found"
        os.kill(daemon, signal.SIGSTOP)
    text, elapsed = start.failure()
    assert "did not receive READY signal" in text
    assert "org.kde.KWin" in text
    assert BUS_NAME_DEADLINE_S - 1 < elapsed < HANDSHAKE_DEADLINE_S, elapsed


def test_start_hits_its_deadline_when_the_supervisor_hangs(
    start: _Start, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A supervisor that lives but reports nothing is ended by the session's own deadline.

    A stopped process does not act on SIGTERM either, so this needs the SIGKILL step. A healthy
    compositor of somebody else keeps running.
    """
    with live_kwin() as live:
        stub = f"#!/bin/bash\n{_record_pgid(start.pgid_file)}exec -a {start.tag} sleep infinity\n"
        _install_stub(tmp_path, monkeypatch, "kwin_wayland", stub)
        start.begin()
        os.kill(start.leader(start.tagged), signal.SIGSTOP)
        text, elapsed = start.failure()
        assert text.startswith("KWin failed to start"), text
        assert elapsed >= HANDSHAKE_DEADLINE_S, elapsed
        assert live.process.poll() is None and live.socket_path.is_socket()


def test_start_fails_at_once_when_the_supervisor_is_killed(
    start: _Start, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The stub outlives the supervisor and is stopped with its group."""
    stub = f"#!/bin/bash\n{_record_pgid(start.pgid_file)}exec -a {start.tag} sleep infinity\n"
    _install_stub(tmp_path, monkeypatch, "kwin_wayland", stub)
    start.begin()
    os.kill(start.leader(start.tagged), signal.SIGKILL)
    text, elapsed = start.failure()
    assert text.startswith("KWin failed to start"), text
    assert elapsed < BUS_NAME_DEADLINE_S, elapsed


def _server_pid(engine: AutomationEngine) -> int:
    engine.session_info()  # Starts the server.
    assert engine._server is not None
    return engine._server.pid


@pytest.mark.parametrize("fault", ["supervisor-killed", "term-ignoring-descendant"])
def test_stop_ends_the_whole_group(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    fault: str,
) -> None:
    """Neither a dead leader nor a member that ignores SIGTERM keeps the group alive."""
    tag = f"native-stop-{os.getpid()}"
    if fault == "term-ignoring-descendant":
        real_kwin = shutil.which("kwin_wayland")
        assert real_kwin is not None
        _install_stub(
            tmp_path,
            monkeypatch,
            "kwin_wayland",
            f"#!/bin/bash\nbash -c 'trap \"\" TERM; exec -a {tag} sleep infinity' &\ndisown\n"
            f'exec {shlex.quote(real_kwin)} "$@"\n',
        )
    neighbor = _spawn_neighbor(f"native-neighbor-{os.getpid()}")
    other_kwins = _live_kwin_pids()
    pgid: int | None = None
    try:
        start_session()
        pgid = _session_pgid(_server_pid(engine))
        assert pgid is not None
        members = _group_pids(pgid)
        assert (_live_kwin_pids() - other_kwins) <= members
        assert _live_kwin_pids() - other_kwins, "the session has no KWin"
        if fault == "supervisor-killed":
            os.kill(pgid, signal.SIGKILL)
            assert _wait_until(lambda: pgid not in _group_pids(pgid), 5)
            assert _group_pids(pgid), "nothing outlived the supervisor"
        else:
            assert _wait_until(lambda: _tagged_pids(tag) & _group_pids(pgid), 5)

        started = time.monotonic()
        stopped = engine.session_stop()
        elapsed = time.monotonic() - started

        assert not _group_pids(pgid)
        assert not _tagged_pids(tag)
        assert _leader_reaped(pgid)
        assert not _live_kwin_pids() - other_kwins
        assert stopped.stopped and stopped.kind == "virtual", stopped
        assert stopped.render().startswith("Session stopped."), stopped.render()
        assert elapsed < STUB_STOP_BUDGET_SECONDS, elapsed
        assert neighbor.poll() is None, "an unrelated process was killed"
    finally:
        if pgid is not None and _group_pids(pgid):
            os.killpg(pgid, signal.SIGKILL)
        _reap(neighbor)


def test_start_replaces_stale_socket_and_lock_files(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    """Files that a crashed server with the same pid left behind do not stop the new session."""
    runtime_dir = Path(os.environ["XDG_RUNTIME_DIR"])
    pid, now = _server_pid(engine), int(time.time())
    names = [f"wayland-agent-kwin-{pid}-{second}" for second in range(now - 1, now + 10)]
    stale = [runtime_dir / f"{name}{suffix}" for name in names for suffix in ("", ".lock", ".bus")]
    for path in stale:
        path.write_text("stale")
    try:
        info = start_session()
        assert info.wayland_socket in names
        assert (runtime_dir / info.wayland_socket).is_socket()
        assert engine.session_stop().render() == "Session stopped."
        for suffix in ("", ".lock", ".bus", ".a11y"):
            assert not (runtime_dir / f"{info.wayland_socket}{suffix}").exists(), suffix
    finally:
        for path in stale:
            path.unlink(missing_ok=True)


@pytest.mark.qa("QA-SES-003")
def test_host_home_gives_only_kwin_a_temporary_config(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
) -> None:
    """KWin reads a wallet-disabling config; apps keep the host's HOME and config."""
    info = start_session()
    assert info.home_dir is None, info
    report = dict(line.split("=", 1) for line in _env_report(engine, launch(_ENV_REPORT_COMMAND)))
    assert report["HOME"] == os.environ["HOME"], report
    assert report["XDG_CONFIG_HOME"] == os.environ.get("XDG_CONFIG_HOME", ""), report

    pgid = _session_pgid(_server_pid(engine))
    assert pgid is not None
    (kwin_pid,) = _live_kwin_pids() & _group_pids(pgid)
    kwin_env = _environ(kwin_pid)
    assert kwin_env["HOME"] == os.environ["HOME"]
    config_home = Path(kwin_env["XDG_CONFIG_HOME"])
    assert config_home.name.startswith("agent-kwin-config-"), config_home
    assert not config_home.is_relative_to(os.environ["HOME"]), config_home
    assert (config_home / "kwalletrc").read_text() == KWALLETRC

    assert engine.session_stop().kept.home_dir is None
    assert not config_home.exists()


def test_start_reports_a_failed_accessibility_bus_activation(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Without an accessibility bus the session runs, and one warning carries the D-Bus error."""
    services = tmp_path / "share/dbus-1/services"
    services.mkdir(parents=True)
    (services / "org.a11y.Bus.service").write_text(
        f"[D-BUS Service]\nName=org.a11y.Bus\nExec={shutil.which('false')}\n"
    )
    data_dirs = os.environ.get("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
    monkeypatch.setenv("XDG_DATA_DIRS", f"{tmp_path / 'share'}:{data_dirs}")
    monkeypatch.delenv("AGENT_KWIN_ATSPI_DIRECT_START", raising=False)

    info = start_session()

    assert info.input_backend == "eis", info
    assert info.accessibility == "unavailable", info
    assert len(info.warnings) == 1, info.warnings
    (warning,) = info.warnings
    assert warning.startswith(
        f"{A11Y_ACTIVATION_WARNING}Error org.freedesktop.DBus.Error.Spawn.ChildExited: "
    ), warning
    assert warning.endswith(
        "; set AGENT_KWIN_ATSPI_DIRECT_START=1 to start it directly from its service files"
    ), warning
    lines = info.render().splitlines()
    assert [line for line in lines if line.startswith("Warning: ")] == [f"Warning: {warning}"]
    assert _a11y_bus_has_owner(engine) is False


def test_connect_names_each_missing_environment_variable(monkeypatch: pytest.MonkeyPatch) -> None:
    """The bus address is looked for first; a server sees the environment it was started with."""
    monkeypatch.delenv("DBUS_SESSION_BUS_ADDRESS", raising=False)
    monkeypatch.delenv("WAYLAND_DISPLAY", raising=False)
    for address, expected in ((None, MISSING_DBUS_TEXT), ("unix:path=/x", MISSING_WAYLAND_TEXT)):
        if address is not None:
            monkeypatch.setenv("DBUS_SESSION_BUS_ADDRESS", address)
        engine = AutomationEngine()
        try:
            with pytest.raises(RuntimeError) as error:
                engine.session_connect()
            assert str(error.value) == expected
            _assert_no_session(engine)
        finally:
            engine.close()


@pytest.mark.qa("QA-SES-024")
def test_session_info_reaps_exited_apps_and_keeps_running_ones(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
) -> None:
    """The list has launch order, exit codes and logs; an exited app is no zombie."""
    start_session()
    exit7, false, sleeper = (launch(c) for c in ("sh -c 'exit 7'", "false", "sleep 60"))

    def exited() -> bool:
        return [app.running for app in engine.session_info().apps] == [False, False, True]

    assert _wait_until(exited, 10), engine.session_info()
    status = engine.session_info()
    assert [(app.pid, app.exit_code, app.log_path) for app in status.apps] == [
        (exit7.pid, 7, exit7.log_path),
        (false.pid, 1, false.log_path),
        (sleeper.pid, None, sleeper.log_path),
    ]
    assert status.apps[0].command.startswith("sh -c ")
    assert [app.command for app in status.apps[1:]] == ["false", "sleep 60"]
    assert all(Path(app.log_path).is_file() for app in status.apps)
    assert not Path(f"/proc/{exit7.pid}").exists()
    assert not Path(f"/proc/{false.pid}").exists()
    assert _parent_pid(sleeper.pid) == _server_pid(engine)
    assert sleeper.pid in _group_pids(sleeper.pid)

    lines = status.render().splitlines()
    assert "Apps (3):" in lines, lines
    command = status.apps[0].command
    assert f"- PID {exit7.pid}: {command} (exited 7); log: {exit7.log_path}" in lines
    assert f"- PID {false.pid}: false (exited 1); log: {false.log_path}" in lines
    assert f"- PID {sleeper.pid}: sleep 60 (running); log: {sleeper.log_path}" in lines
