"""Direct AT-SPI startup, operator opt-in, isolation, and rollback regressions."""

from __future__ import annotations

import os
import shlex
import subprocess
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from test_session_processes import (
    _reap,
    _wait_until,
)

if TYPE_CHECKING:
    from collections.abc import Callable

    from driver.core import AutomationEngine
    from driver.models import SessionInfo

PROCESS_EXIT_TIMEOUT_SECONDS = 5.0
A11Y_BUS_NAME = "org.a11y.Bus"


def _wait_for_app_log(engine: AutomationEngine, pid: int, expected: str) -> str:
    deadline = time.monotonic() + PROCESS_EXIT_TIMEOUT_SECONDS
    output = ""
    while time.monotonic() < deadline:
        lines = engine.app_log(pid, last_n_lines=0).lines
        output = "\n".join(lines) + ("\n" if lines else "")
        if expected in output:
            return output
        time.sleep(0.05)
    pytest.fail(f"app {pid} did not log {expected!r}: {output}")


def _a11y_bus_has_owner(engine: AutomationEngine) -> str:
    reply = engine.dbus_call(
        service="org.freedesktop.DBus",
        path="/org/freedesktop/DBus",
        interface="org.freedesktop.DBus",
        method="NameHasOwner",
        args=[f"string:{A11Y_BUS_NAME}"],
    )
    assert isinstance(reply.reply, bool), reply
    return "true" if reply.reply else "false"


def _session_dbus_call(
    address: str,
    *,
    service: str,
    path: str,
    interface: str,
    method: str,
    args: list[str] | None = None,
) -> str:
    """Call D-Bus on a test session without the program under test."""
    completed = subprocess.run(
        [
            "dbus-send",
            f"--bus={address}",
            "--print-reply=literal",
            "--reply-timeout=1000",
            f"--dest={service}",
            path,
            f"{interface}.{method}",
            *(args or []),
        ],
        check=False,
        capture_output=True,
        text=True,
    )
    assert completed.returncode == 0, completed.stderr
    return completed.stdout


def _bus_name_owner_pid(address: str, name: str) -> int:
    """Return the live PID owning a well-known name on a session bus."""
    owner = _session_dbus_call(
        address,
        service="org.freedesktop.DBus",
        path="/org/freedesktop/DBus",
        interface="org.freedesktop.DBus",
        method="GetNameOwner",
        args=[f"string:{name}"],
    ).split()[-1]
    return int(
        _session_dbus_call(
            address,
            service="org.freedesktop.DBus",
            path="/org/freedesktop/DBus",
            interface="org.freedesktop.DBus",
            method="GetConnectionUnixProcessID",
            args=[f"string:{owner}"],
        ).split()[-1]
    )


def _bus_name_has_owner(address: str, name: str) -> bool:
    return _session_dbus_call(
        address,
        service="org.freedesktop.DBus",
        path="/org/freedesktop/DBus",
        interface="org.freedesktop.DBus",
        method="NameHasOwner",
        args=[f"string:{name}"],
    ).split()[-1:] == ["true"]


def _a11y_registry_address(session_bus: str) -> str:
    """Resolve the private AT-SPI bus address from the session bus."""
    return _session_dbus_call(
        session_bus,
        service=A11Y_BUS_NAME,
        path="/org/a11y/bus",
        interface="org.a11y.Bus",
        method="GetAddress",
    ).split()[-1]


def _process_identity(pid: int) -> tuple[int, int] | None:
    """Return ``(process-group, start-time)`` for a live PID."""
    try:
        fields = (Path("/proc") / str(pid) / "stat").read_text().rpartition(")")[2].split()
        # The suffix starts at field 3 (state), so field 22 (starttime) is index 19.
        if len(fields) <= 19 or fields[0] in ("Z", "X"):
            return None
        return int(fields[2]), int(fields[19])
    except (OSError, ValueError):
        return None


def _read_process_identity(path: Path) -> tuple[int, int, int]:
    """Read ``pid pgid start-time`` recorded by a test-owned launcher."""
    pid, pgid, start_time = (int(value) for value in path.read_text().split())
    return pid, pgid, start_time


def _assert_process_identity(path: Path) -> tuple[int, int, int]:
    pid, pgid, start_time = _read_process_identity(path)
    assert _process_identity(pid) == (pgid, start_time), (path, pid, pgid, start_time)
    return pid, pgid, start_time


def _assert_process_identity_exited(identity: tuple[int, int, int]) -> None:
    pid, pgid, start_time = identity

    def exited() -> bool:
        current = _process_identity(pid)
        return current is None or current != (pgid, start_time)

    assert _wait_until(exited, PROCESS_EXIT_TIMEOUT_SECONDS), identity


def _record_identity(path: Path) -> str:
    target = shlex.quote(str(path))
    partial = shlex.quote(f"{path}.partial")
    return (
        "read -r _stat < /proc/$$/stat\n"
        "_stat=${_stat##*)}\n"
        'read -r -a _stat_fields <<< "$_stat"\n'
        f'printf "%s %s %s\\n" "$$" "${{_stat_fields[2]}}" "${{_stat_fields[19]}}" > {partial}\n'
        f"mv {partial} {target}\n"
    )


@pytest.mark.parametrize("comm", ["bash", "space name", "bracket ) name", "(nested )"])
def test_process_identity_recording_handles_spaces_and_parentheses(
    comm: str, tmp_path: Path
) -> None:
    identity_path = tmp_path / "process-identity"
    process = subprocess.Popen(
        [
            "bash",
            "-c",
            f"printf '%s' {shlex.quote(comm)} > /proc/$$/comm\n"
            f"{_record_identity(identity_path)}"
            "read -r _hold\n",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    try:
        assert _wait_until(identity_path.is_file, PROCESS_EXIT_TIMEOUT_SECONDS)
        assert (Path("/proc") / str(process.pid) / "comm").read_text().strip() == comm
        identity = _assert_process_identity(identity_path)
        assert identity[:2] == (process.pid, process.pid)
    finally:
        _reap(process)
        if process.stdin is not None:
            process.stdin.close()
    _assert_process_identity_exited(identity)


def test_accessibility_bus_is_owned_when_session_start_returns(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    # Qt apps join the accessibility bus only when org.a11y.Bus already has an
    # owner; otherwise the first element_query() finds no apps. Asking the
    # bus daemon (no app, no AT-SPI2 query) cannot activate the name itself, so
    # this observes exactly what session_start left behind.
    output = start_session().render()
    assert "Warning:" not in output, output

    reply = _a11y_bus_has_owner(engine)
    assert reply.split()[-1:] == ["true"], reply


def _accessibility_daemons() -> int:
    """Running accessibility bus daemons (the launcher's dbus-daemon or broker)."""
    count = 0
    for cmdline in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            if b"at-spi2/accessibility.conf" in cmdline.read_bytes():
                count += 1
        except OSError:
            continue
    return count


def _real_service_file(service: str) -> str:
    """Text of the distro's dbus-1/<service> file."""
    for root in ("/usr/local/share", "/usr/share"):
        path = Path(root) / "dbus-1" / service
        if path.is_file():
            return path.read_text()
    pytest.fail(f"no {service} file")


def _service_data_dir(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, launcher_exec: str) -> Path:
    """A data dir first on XDG_DATA_DIRS whose org.a11y.Bus service runs launcher_exec.

    The caller writes the registry's service file into the returned dir.
    """
    data_dir = tmp_path / "share"
    (data_dir / "dbus-1/services").mkdir(parents=True)
    (data_dir / "dbus-1/accessibility-services").mkdir(parents=True)
    (data_dir / "dbus-1/services/org.a11y.Bus.service").write_text(
        f"[D-BUS Service]\nName=org.a11y.Bus\nExec={launcher_exec}\n"
    )
    monkeypatch.setenv(
        "XDG_DATA_DIRS",
        f"{data_dir}:{os.environ.get('XDG_DATA_DIRS', '/usr/local/share:/usr/share')}",
    )
    return data_dir
