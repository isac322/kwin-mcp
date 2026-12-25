"""Session processes: sockets, process groups, reaping, and bounded startup failures.

``session_stop`` removes the Wayland socket, stops every launched app's whole
process group (SIGTERM, a shared grace, then SIGKILL) while unrelated processes and
a live session's KWin survive, and keeps an app leader unreaped until the last
group signal. ``session_start`` returns only once KWin owns its bus
name.
"""

from __future__ import annotations

import contextlib
import os
import shlex
import shutil
import signal
import subprocess
import threading
import time
from pathlib import Path
from typing import TYPE_CHECKING

from session_harness import live_kwin

if TYPE_CHECKING:
    from collections.abc import Callable

    import pytest

    from driver.core import AutomationEngine
    from driver.models import SessionInfo, SessionStopResult

PROCESS_EXIT_TIMEOUT_SECONDS = 5.0


def _wait_for_process_exit(pid: int) -> None:
    process_path = Path("/proc") / str(pid)
    deadline = time.monotonic() + PROCESS_EXIT_TIMEOUT_SECONDS
    while process_path.exists() and time.monotonic() < deadline:
        time.sleep(0.05)
    assert not process_path.exists(), f"process {pid} was not reaped"


def _kwin_pids() -> set[int]:
    pids: set[int] = set()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            if (entry / "comm").read_text().strip() == "kwin_wayland":
                pids.add(int(entry.name))
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue
    return pids


def test_session_stop_removes_the_wayland_socket(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    info = start_session()
    socket_name = info.wayland_socket
    socket_path = Path(os.environ["XDG_RUNTIME_DIR"]) / socket_name
    assert socket_path.is_socket()

    assert engine.session_stop().render() == "Session stopped."
    assert not socket_path.exists()


def test_session_stop_terminates_and_reaps_launched_process(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    start_session()
    pid = engine.app_launch("sleep 300").pid
    assert (Path("/proc") / str(pid)).exists()

    try:
        assert engine.session_stop().render() == "Session stopped."
        _wait_for_process_exit(pid)
    finally:
        engine.session_stop()


def test_live_session_disconnect_terminates_and_reaps_launched_process(
    engine: AutomationEngine,
) -> None:
    with live_kwin() as live:
        info = engine.session_connect(
            dbus_address=live.dbus_address,
            wayland_display=live.wayland_display,
        )
        assert info.kind == "live", info

        pid = engine.app_launch("sleep 300").pid
        assert (Path("/proc") / str(pid)).exists()

        try:
            assert engine.session_stop().render() == "Disconnected from live session."
            _wait_for_process_exit(pid)
            assert live.process.poll() is None
            assert live.socket_path.is_socket()
        finally:
            engine.session_stop()


# ---------------------------------------------------------------------------
# Launched-app process-group teardown
#
# app_launch puts every app in its own process group so session_stop stops the
# whole tree, not just the direct child. These launch an app that forks a
# background descendant which ignores SIGTERM, then prove the descendant is
# gone after session_stop while an unrelated process group - and, in live mode, the
# connected compositor — survive.
#
# The descendant deliberately ignores SIGTERM: a well-behaved one could also end
# through a signal to its parent alone, but only the group-wide SIGKILL removes this one.
# ---------------------------------------------------------------------------

# How long session_stop waits between SIGTERM and SIGKILL for a launched app's group,
# and after the SIGKILL. The two-phase escalation shares these across all apps.
APP_TERM_GRACE_SECONDS = 3.0
APP_KILL_GRACE_SECONDS = 2.0


def _term_holder(tmp_path: Path, tag: str) -> str:
    """A bash helper that ignores SIGTERM and then execs a tagged sleeper."""
    holder = tmp_path / "term-holder.sh"
    holder.write_text(f"#!/bin/bash\ntrap '' TERM\nexec -a {tag} sleep infinity\n")
    holder.chmod(0o755)
    return str(holder)


def _descendant_command(holder: str) -> str:
    """An app whose backgrounded descendant is the TERM-ignoring helper."""
    return f"bash -c '{shlex.quote(holder)} & sleep infinity'"


def test_session_stop_stops_launched_app_descendants(
    tmp_path: Path, engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    """A launched app's SIGTERM-ignoring background descendant must not survive
    session_stop, and only via the group's SIGKILL escalation.

    The descendant ignores SIGTERM, so the TERM grace is fully used up before
    the SIGKILL escalation reaches it; a direct-child-only teardown would leave
    it running and return long before that.
    """
    tag = f"appgroup-desc-{os.getpid()}"
    holder = _term_holder(tmp_path, tag)
    neighbor = _spawn_neighbor(f"neighbor-desc-{os.getpid()}")
    try:
        start_session()
        engine.app_launch(_descendant_command(holder))
        assert _wait_until(lambda: bool(_tagged_pids(tag)), PROCESS_EXIT_TIMEOUT_SECONDS), (
            "background descendant never started"
        )

        started = time.monotonic()
        assert engine.session_stop().render() == "Session stopped."
        elapsed = time.monotonic() - started

        gone = _wait_until(lambda: not _tagged_pids(tag), PROCESS_EXIT_TIMEOUT_SECONDS)
        assert gone, f"app descendant survived session_stop: {_tagged_pids(tag)}"
        assert elapsed >= APP_TERM_GRACE_SECONDS - 0.5, elapsed
        assert neighbor.poll() is None, "unrelated neighbor process was killed"
    finally:
        engine.session_stop()
        _reap(neighbor)


def test_live_session_stop_terminates_launched_app_descendants(
    tmp_path: Path,
    engine: AutomationEngine,
) -> None:
    """In a live session a launched app's descendant must not outlive stop()."""
    tag = f"appgroup-live-{os.getpid()}"
    holder = _term_holder(tmp_path, tag)
    neighbor = _spawn_neighbor(f"neighbor-live-{os.getpid()}")
    with live_kwin() as live:
        try:
            info = engine.session_connect(
                dbus_address=live.dbus_address,
                wayland_display=live.wayland_display,
            )
            assert info.kind == "live", info
            engine.app_launch(_descendant_command(holder))
            assert _wait_until(lambda: bool(_tagged_pids(tag)), PROCESS_EXIT_TIMEOUT_SECONDS), (
                "background descendant never started"
            )

            assert engine.session_stop().render() == "Disconnected from live session."

            gone = _wait_until(lambda: not _tagged_pids(tag), PROCESS_EXIT_TIMEOUT_SECONDS)
            assert gone, f"app descendant survived live stop(): {_tagged_pids(tag)}"
            assert live.process.poll() is None, "connected compositor was killed"
            assert live.socket_path.is_socket()
            assert neighbor.poll() is None, "unrelated neighbor process was killed"
        finally:
            engine.session_stop()
    _reap(neighbor)


def test_session_stop_keeps_app_leader_unreaped_until_last_signal(
    tmp_path: Path, engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    """The launched app's leader stays unreaped (a zombie) until the last group
    signal, so its pid (== its process-group id) is reserved and a killpg on
    that group cannot reach a pid recycled into an unrelated group.

    The leader exits immediately while a SIGTERM-ignoring descendant lingers;
    the descendant must be killed by the group escalation and the leader must
    remain a zombie (unreaped) through the whole escalation, not just be
    reaped early while the group is still being signalled.
    """
    tag = f"appgroup-leader-{os.getpid()}"
    holder = _term_holder(tmp_path, tag)
    neighbor = _spawn_neighbor(f"neighbor-leader-{os.getpid()}")
    try:
        start_session()
        # The leader (bash) exits right after forking the backgrounded,
        # SIGTERM-ignoring descendant, which lingers in the leader's group.
        leader_pid = engine.app_launch(f"bash -c '{shlex.quote(holder)} & exit 0'").pid
        assert _wait_until(lambda: bool(_tagged_pids(tag)), PROCESS_EXIT_TIMEOUT_SECONDS), (
            "background descendant never started"
        )
        # The leader has exited and, being unreaped, is a zombie before stop().
        assert _wait_until(
            lambda: _is_zombie(leader_pid),
            PROCESS_EXIT_TIMEOUT_SECONDS,
        ), "leader did not become a zombie before session_stop"

        # Run session_stop on a worker and poll the leader's state through the
        # escalation; it must stay a zombie (unreaped) until the final reaping.
        stop_result: list[SessionStopResult] = []
        stop_error: list[BaseException] = []

        def _stop() -> None:
            try:
                stop_result.append(engine.session_stop())
            except BaseException as exc:
                stop_error.append(exc)

        worker = threading.Thread(target=_stop)
        stop_started = time.monotonic()
        worker.start()
        observations = 0
        zombie_observations = 0
        stop_budget = APP_TERM_GRACE_SECONDS + APP_KILL_GRACE_SECONDS
        while worker.is_alive() and time.monotonic() - stop_started < stop_budget + 5:
            observations += 1
            if _is_zombie(leader_pid):
                zombie_observations += 1
            time.sleep(0.05)
        worker.join(timeout=5)
        assert not worker.is_alive(), "session_stop did not complete in time"
        if stop_error:
            raise stop_error[0]

        assert stop_result and stop_result[0].render() == "Session stopped."
        gone = _wait_until(lambda: not _tagged_pids(tag), PROCESS_EXIT_TIMEOUT_SECONDS)
        assert gone, f"app descendant survived session_stop: {_tagged_pids(tag)}"
        assert zombie_observations >= observations // 2, (
            f"leader was not held unreaped through the escalation "
            f"(zombie {zombie_observations}/{observations} polls)"
        )
        assert neighbor.poll() is None, "unrelated neighbor process was killed"
    finally:
        engine.session_stop()
        _reap(neighbor)


# How long a session_start and a session_stop against a stub kwin_wayland may take.
STUB_START_BUDGET_SECONDS = 90.0
STUB_STOP_BUDGET_SECONDS = 30.0
# How long a stub may take to build the process topology a test waits for.
STUB_TOPOLOGY_TIMEOUT_SECONDS = 15.0


def _proc_stat(pid: int | str) -> tuple[str, int] | None:
    """Return (state, pgrp) of pid from /proc/<pid>/stat, or None once it is gone."""
    try:
        stat = (Path("/proc") / str(pid) / "stat").read_text()
    except (FileNotFoundError, PermissionError, ProcessLookupError):
        return None
    # Fields after the parenthesised comm are: state ppid pgrp ...
    fields = stat.rpartition(")")[2].split()
    return fields[0], int(fields[2])


def _is_live(pid: int | str) -> bool:
    """Whether pid still runs; zombie (Z) and dead (X) entries do not count.

    The E2E container runs pytest as PID 1 without an orphan reaper, so
    orphaned session descendants stay zombies forever. Only live processes are
    survivors.
    """
    stat = _proc_stat(pid)
    return stat is not None and stat[0] not in ("Z", "X")


def _tagged_pids(tag: str) -> set[int]:
    """Live pids whose argv contains tag (stubs mark themselves with exec -a)."""
    pids: set[int] = set()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            cmdline = (entry / "cmdline").read_bytes()
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue
        if tag.encode() in cmdline and _is_live(entry.name):
            pids.add(int(entry.name))
    return pids


def _group_pids(pgid: int) -> set[int]:
    """Live pids belonging to the process group pgid (zombies excluded, see _is_live)."""
    pids: set[int] = set()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        stat = _proc_stat(entry.name)
        if stat is not None and stat[1] == pgid and stat[0] not in ("Z", "X"):
            pids.add(int(entry.name))
    return pids


def _live_kwin_pids() -> set[int]:
    return {pid for pid in _kwin_pids() if _is_live(pid)}


def _leader_reaped(pid: int) -> bool:
    """A directly owned leader must be gone from /proc, not left as a zombie."""
    return not (Path("/proc") / str(pid)).exists()


def _is_zombie(pid: int) -> bool:
    """Whether pid is currently an unreaped zombie (state Z) in /proc."""
    stat = _proc_stat(pid)
    return stat is not None and stat[0] == "Z"


def _wait_until(predicate: Callable[[], object], timeout: float) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.05)
    return bool(predicate())


def _record_pgid(path: Path) -> str:
    """Bash lines that atomically write the script's process group id to path."""
    target = shlex.quote(str(path))
    partial = shlex.quote(f"{path}.partial")
    return (
        "read -r -a _stat < /proc/$$/stat\n"
        f'printf "%s\\n" "${{_stat[4]}}" > {partial}\n'
        f"mv {partial} {target}\n"
    )


def _read_pgid(path: Path) -> int | None:
    try:
        return int(path.read_text())
    except (FileNotFoundError, ValueError):
        return None


def _install_stub(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, name: str, script: str) -> None:
    """Put an executable stub for name first on PATH; monkeypatch restores PATH."""
    stub_dir = tmp_path / "stub-bin"
    stub_dir.mkdir(exist_ok=True)
    stub = stub_dir / name
    stub.write_text(script)
    stub.chmod(0o755)
    monkeypatch.setenv("PATH", f"{stub_dir}{os.pathsep}{os.environ['PATH']}")


def _spawn_neighbor(tag: str) -> subprocess.Popen[bytes]:
    """An unrelated process in its own group that the session must not kill."""
    return subprocess.Popen(
        ["bash", "-c", f"exec -a {tag} sleep infinity"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )


def _reap(process: subprocess.Popen[bytes]) -> None:
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(process.pid, signal.SIGKILL)
    with contextlib.suppress(subprocess.TimeoutExpired, ProcessLookupError):
        process.wait(timeout=3)


# ---------------------------------------------------------------------------
# KWin bus-name readiness (issue #74)
#
# KWin creates its Wayland socket before it owns org.kde.KWin on the session
# bus, and the EIS input interface lives under that name. These kwin_wayland
# stubs widen the gap at the PATH boundary: they create the socket path first
# and start the real compositor late, or never.
# ---------------------------------------------------------------------------

# How long session_start must keep waiting while KWin is held back. The old
# startup asked for EIS about 1 s after the socket appeared.
KWIN_NAME_HOLD_SECONDS = 5.0


def _early_socket_stub(pgid_file: Path, then: str) -> str:
    """kwin_wayland stub that creates its socket path at once, then runs `then`."""
    return (
        "#!/bin/bash\n"
        f"{_record_pgid(pgid_file)}"
        'args=("$@")\n'
        "for ((i = 0; i < ${#args[@]}; i++)); do\n"
        '    [ "${args[i]}" = --socket ] && socket=${args[i + 1]}\n'
        "done\n"
        ': > "$XDG_RUNTIME_DIR/$socket"\n'
        f"{then}"
    )


def test_session_start_waits_for_kwin_bus_name_before_input_setup(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, engine: AutomationEngine
) -> None:
    """session_start must not request EIS before KWin owns org.kde.KWin."""
    real_kwin = shutil.which("kwin_wayland")
    assert real_kwin is not None, "kwin_wayland not found in PATH"
    gate = tmp_path / "release-kwin"
    pgid_file = tmp_path / "session.pgid"
    _install_stub(
        tmp_path,
        monkeypatch,
        "kwin_wayland",
        _early_socket_stub(
            pgid_file,
            f"until [ -e {shlex.quote(str(gate))} ]; do sleep 0.05; done\n"
            'rm -f "$XDG_RUNTIME_DIR/$socket"\n'
            f'exec {shlex.quote(real_kwin)} "$@"\n',
        ),
    )
    outcome: list[SessionInfo | BaseException] = []

    def run() -> None:
        try:
            outcome.append(engine.session_start())
        except BaseException as exc:
            outcome.append(exc)

    worker = threading.Thread(target=run, name="session-start-kwin-name", daemon=True)
    worker.start()
    try:
        stub_ran = _wait_until(
            lambda: _read_pgid(pgid_file) is not None, STUB_TOPOLOGY_TIMEOUT_SECONDS
        )
        worker.join(timeout=KWIN_NAME_HOLD_SECONDS)
        returned_while_held = not worker.is_alive()
    finally:
        gate.touch()
        worker.join(timeout=STUB_START_BUDGET_SECONDS)

    assert stub_ran, "kwin_wayland stub never ran"
    assert not worker.is_alive(), "session_start still blocked after KWin was released"
    assert not returned_while_held, f"returned before KWin owned org.kde.KWin: {outcome}"
    assert len(outcome) == 1, outcome
    assert not isinstance(outcome[0], BaseException), outcome
    assert outcome[0].input_backend == "eis", outcome[0]


def _bus_daemon_pid(leader_pid: int) -> int | None:
    """PID of the dbus-daemon that is a child of ``leader_pid``, or None."""
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            if (entry / "comm").read_text().strip() != "dbus-daemon":
                continue
            stat = (entry / "stat").read_text()
        except OSError:
            continue
        # Fields after the comm's ")" are: state ppid pgrp ...
        fields = stat.rpartition(")")[2].split()
        if len(fields) > 2 and int(fields[1]) == leader_pid:
            return int(entry.name)
    return None
