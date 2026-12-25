"""AT-SPI service files and the opt-in direct start, provoked from outside the binary.

The service file tests run the hidden ``__service-exec`` role, the process that looks up, parses
and executes a service file. The session tests make D-Bus activation fail the way SELinux does on
Fedora: a ``dbus-daemon`` first on PATH runs the real one with a data root whose ``org.a11y.Bus``
program may not be executed. The binary itself keeps the data roots of the test.
"""

from __future__ import annotations

import dataclasses
import errno
import json
import os
import shlex
import shutil
import stat
import subprocess
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest
from _asserts import element_count
from test_session_atspi_direct_start import (
    A11Y_BUS_NAME,
    _a11y_registry_address,
    _accessibility_daemons,
    _assert_process_identity,
    _assert_process_identity_exited,
    _bus_name_has_owner,
    _bus_name_owner_pid,
    _process_identity,
    _read_process_identity,
    _real_service_file,
    _record_identity,
    _service_data_dir,
    _wait_for_app_log,
)
from test_session_processes import (
    STUB_START_BUDGET_SECONDS,
    _group_pids,
    _install_stub,
    _reap,
    _spawn_neighbor,
    _wait_until,
)

from driver import core
from driver._binary import BINARY
from driver.models import Point, SessionInfo

if TYPE_CHECKING:
    from collections.abc import Callable, Iterator

    from driver.core import AutomationEngine
    from driver.models import ElementList

DIRECT_START_ENV = "AGENT_KWIN_ATSPI_DIRECT_START"
REGISTRY_NAME = "org.a11y.atspi.Registry"
KWIN_NAME = "org.kde.KWin"
SERVICES = {
    "launcher": ("services", A11Y_BUS_NAME),
    "registry": ("accessibility-services", REGISTRY_NAME),
}
SERVICE_LIMIT = 128 * 1024
OVERSIZE = 32 * 1024 * 1024
DENIED = (
    "Error org.freedesktop.DBus.Error.Spawn.ExecFailed: "
    f"Failed to execute program {A11Y_BUS_NAME}: Permission denied"
)
STARTED_DIRECTLY = (
    f"AT-SPI bus activation failed ({DENIED}); "
    "started the accessibility bus and registry directly instead"
)
UNAVAILABLE = (
    "AT-SPI bus activation failed, accessibility tools may be unavailable in this session: "
)
# A service must not be able to answer in the name of the supervisor that started it.
SPOOF = (
    "printf 'READY\\nFAILED\\nWARN: injected\\nWarning: injected\\n"
    "DBUS_SESSION_BUS_ADDRESS=unix:path=/injected\\n'\n"
)
needs_permissions = pytest.mark.skipif(
    os.geteuid() == 0, reason="permission failure requires an unprivileged tester"
)
both_roles = pytest.mark.parametrize("role", ["launcher", "registry"])


# --- Service files, through the lookup process alone ---


def _service_path(root: Path, role: str) -> Path:
    subdir, name = SERVICES[role]
    return root / "dbus-1" / subdir / f"{name}.service"


def _write_service(root: Path, role: str, command: str) -> Path:
    path = _service_path(root, role)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"[D-BUS Service]\nName={SERVICES[role][1]}\nExec={command}\n")
    return path


def _write_echo(root: Path) -> Path:
    """A registry service that prints the name of its data root."""
    return _write_service(root, "registry", f"/bin/echo {root.name}")


def _roots(*roots: Path) -> dict[str, str]:
    return os.environ | {"XDG_DATA_DIRS": os.pathsep.join(map(str, roots))}


def _lookup(*roots: Path) -> str | None:
    """What the registry service found below the roots prints; None when it was refused."""
    result = subprocess.run(
        [BINARY, "__service-exec", "registry"],
        env=_roots(*roots),
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert result.stderr == ""
    return _executed(result)


def _executed(result: subprocess.CompletedProcess[str]) -> str | None:
    if result.returncode == 0:
        return result.stdout.strip()
    assert (result.returncode, result.stdout) == (1, ""), result.stderr
    return None


def _traced_lookup(
    tmp_path: Path, action: str, candidate: Path, *roots: Path
) -> tuple[str | None, dict[str, Any]]:
    report = tmp_path / "trace.json"
    tracer = [sys.executable, str(Path(__file__).with_name("_syscall_trace.py"))]
    result = subprocess.run(
        [
            *tracer,
            *(str(report), str(tmp_path), str(candidate), action),
            *(BINARY, "__service-exec", "registry"),
        ],
        env=_roots(*roots),
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    assert result.stderr == ""
    return _executed(result), json.loads(report.read_text())


@pytest.mark.parametrize("action", ["none", "grow"])
def test_oversized_service_file_is_rejected_after_a_bounded_read(
    tmp_path: Path, action: str
) -> None:
    """Whether the file is huge from the start or only after its size was examined."""
    root = tmp_path / "root"
    path = _write_echo(root)
    if action == "none":
        os.truncate(path, OVERSIZE)
    output, trace = _traced_lookup(tmp_path, action, path, root)
    assert path.stat().st_size == OVERSIZE
    assert trace["acted"] == (action == "grow")
    assert output is None
    assert 0 < trace["max_offset"] <= SERVICE_LIMIT + 1
    assert trace["memory_growth"] < 1024 * 1024


@pytest.mark.parametrize(("excess", "expected"), [(0, "root"), (1, None)])
def test_service_size_limit_is_exact(tmp_path: Path, excess: int, expected: str | None) -> None:
    path = _write_echo(tmp_path / "root")
    content = path.read_bytes()
    path.write_bytes(content + b"#" * (SERVICE_LIMIT + excess - len(content)))
    assert _lookup(tmp_path / "root") == expected


def test_service_symlink_is_followed(tmp_path: Path) -> None:
    path = _write_echo(tmp_path / "root")
    path.symlink_to(path.rename(tmp_path / "target.service"))
    assert _lookup(tmp_path / "root") == "root"


@pytest.mark.parametrize(
    "kind", ["missing", "not-directory", "dangling-symlink", "symlink-loop", "directory", "fifo"]
)
def test_nonregular_candidate_is_skipped_for_the_next_data_root(tmp_path: Path, kind: str) -> None:
    first, second = tmp_path / "first", tmp_path / "second"
    path = _service_path(first, "registry")
    path.parent.mkdir(parents=True)
    if kind == "not-directory":
        path.parent.rmdir()
        path.parent.write_text("not a directory")
    elif kind == "dangling-symlink":
        path.symlink_to(path.with_name("missing.service"))
    elif kind == "symlink-loop":
        path.symlink_to(path)
    elif kind == "directory":
        path.mkdir()
    elif kind == "fifo":
        os.mkfifo(path)
    _write_echo(second)
    assert _lookup(first, second) == "second"


def test_bad_descriptor_error_is_skipped_for_the_next_data_root(tmp_path: Path) -> None:
    first, second = tmp_path / "first", tmp_path / "second"
    path = _write_echo(first)
    _write_echo(second)
    assert _lookup(first, second) == "first"
    output, trace = _traced_lookup(tmp_path, "ebadf", path, first, second)
    assert trace["acted"]
    assert output == "second"


@needs_permissions
@pytest.mark.parametrize("kind", ["unreadable-service", "unsearchable-root"])
def test_denied_candidate_is_not_bypassed_for_the_next_data_root(tmp_path: Path, kind: str) -> None:
    first, second = tmp_path / "first", tmp_path / "second"
    path = _write_echo(first)
    _write_echo(second)
    with _denied(path if kind == "unreadable-service" else first, path):
        output = _lookup(first, second)
    assert output is None


@dataclasses.dataclass
class _denied:  # noqa: N801
    """Take all permissions from a path, which must make the file unreadable, then restore them."""

    path: Path
    file: Path

    def __enter__(self) -> None:
        self._mode = stat.S_IMODE(self.path.stat().st_mode)
        self.path.chmod(0)
        with pytest.raises(PermissionError) as denied:
            self.file.read_bytes()
        assert denied.value.errno == errno.EACCES

    def __exit__(self, *_: object) -> None:
        self.path.chmod(self._mode)


def test_fifo_that_replaces_the_file_before_it_is_opened_does_not_hang(tmp_path: Path) -> None:
    root = tmp_path / "root"
    path = _write_echo(root)
    os.mkfifo(f"{path}.fifo")
    output, trace = _traced_lookup(tmp_path, "fifo", path, root)
    assert trace["acted"] and trace["opened"]
    assert stat.S_ISFIFO(path.stat().st_mode)
    assert output is None


@pytest.mark.parametrize(
    ("kind", "expected"),
    [
        ("success", "first"),
        ("oversize", None),
        ("nonregular", "second"),
        ("parse-error", None),
    ],
)
def test_lookup_closes_its_descriptors(tmp_path: Path, kind: str, expected: str | None) -> None:
    """No service file is open when the lookup ends or executes the service."""
    first, second = tmp_path / "first", tmp_path / "second"
    path = _write_echo(first)
    _write_echo(second)
    if kind == "oversize":
        os.truncate(path, SERVICE_LIMIT + 1)
    elif kind == "nonregular":
        path.unlink()
        os.mkfifo(path)
    elif kind == "parse-error":
        path.write_text(path.read_text().replace("/bin/echo", "'/bin/echo"))
    output, trace = _traced_lookup(tmp_path, "none", path, first, second)
    assert output == expected
    assert trace["opened"]
    assert trace["leaked"] == []


# --- Whole sessions ---


@pytest.fixture
def neighbor() -> Iterator[subprocess.Popen[bytes]]:
    """A process of another program, which must survive everything a session does."""
    process = _spawn_neighbor("atspi-start-neighbor")
    before = _process_identity(process.pid)
    try:
        yield process
        assert before is not None
        assert _process_identity(process.pid) == before
    finally:
        _reap(process)


def _deny_activation(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    program = tmp_path / "denied-launcher"
    program.write_text("#!/bin/sh\n")
    program.chmod(0o644)
    root = tmp_path / "denied-share"
    _write_service(root, "launcher", str(program))
    _install_daemon(tmp_path, monkeypatch, f"{root}:/usr/local/share:/usr/share")


def _install_daemon(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, data_dirs: str) -> None:
    real = shutil.which("dbus-daemon")
    assert real is not None
    script = f'#!/bin/sh\nXDG_DATA_DIRS={shlex.quote(data_dirs)} exec {real} "$@"\n'
    _install_stub(tmp_path, monkeypatch, "dbus-daemon", script)


def _real_argv(role: str) -> list[str]:
    subdir, name = SERVICES[role]
    for line in _real_service_file(f"{subdir}/{name}.service").splitlines():
        if line.startswith("Exec="):
            return shlex.split(line.removeprefix("Exec="))
    raise AssertionError(f"no Exec in the service file of {name}")


class Recorder:
    """A service program that records its start and then behaves as told."""

    def __init__(self, tmp_path: Path, role: str) -> None:
        self.role = role
        self.program = tmp_path / f"{role}-recorder"
        self.identity = tmp_path / f"{role}-identity"
        self.argv = tmp_path / f"{role}-argv"
        self.descriptors = tmp_path / f"{role}-descriptors"
        self.modes = tmp_path / f"{role}-modes"

    def write(self, then: str = 'shift\nexec "$@"\n') -> str:
        """Create the program; return the Exec value that runs the real service through it."""
        self.program.write_text(
            "#!/bin/bash\n"
            f"printf '%s\\n' \"${{DBUS_STARTER_ADDRESS:+activated}}\" >> {self.modes}\n"
            f"for _fd in /proc/$$/fd/*; do readlink $_fd; done > {self.descriptors}\n"
            f"printf '%s\\0' \"$@\" > {self.argv}\n"
            f"{_record_identity(self.identity)}{then}"
        )
        self.program.chmod(0o755)
        return shlex.join([str(self.program), "--record", *_real_argv(self.role)])

    @property
    def executed(self) -> bool:
        return self.modes.exists()

    def assert_exited(self) -> None:
        _assert_process_identity_exited(_read_process_identity(self.identity))


@pytest.fixture
def recorders(tmp_path: Path) -> tuple[Recorder, Recorder]:
    return Recorder(tmp_path, "launcher"), Recorder(tmp_path, "registry")


def _install_services(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, launcher: str, registry: str
) -> Path:
    data_dir = _service_data_dir(tmp_path, monkeypatch, launcher_exec=launcher)
    _write_service(data_dir, "registry", registry)
    return data_dir


def _session_group(info: SessionInfo) -> int:
    identity = _process_identity(_bus_name_owner_pid(info.dbus_address, KWIN_NAME))
    assert identity is not None
    return identity[0]


def _assert_usable(engine: AutomationEngine, info: SessionInfo) -> None:
    """The compositor, its input and an app work, and nothing a service printed was believed."""
    assert info.input_backend == "eis", info.render()
    assert "injected" not in info.render()
    assert (Path(os.environ["XDG_RUNTIME_DIR"]) / info.wayland_socket).is_socket()
    engine.pointer_move(Point(x=13, y=17))
    pid = engine.app_launch(
        'sh -c \'printf "bus:%s\\nwayland:%s\\n" '
        '"$DBUS_SESSION_BUS_ADDRESS" "$WAYLAND_DISPLAY"; exec sleep 60\''
    ).pid
    output = _wait_for_app_log(engine, pid, "wayland:")
    assert output == f"bus:{info.dbus_address}\nwayland:{info.wayland_socket}\n"


def _assert_no_accessibility(info: SessionInfo, daemons_before: int) -> None:
    assert [warning.startswith(UNAVAILABLE) for warning in info.warnings] == [True], info.warnings
    assert not _bus_name_has_owner(info.dbus_address, A11Y_BUS_NAME)
    assert _wait_until(lambda: _accessibility_daemons() == daemons_before, 3)


def _assert_stops_completely(engine: AutomationEngine, info: SessionInfo) -> None:
    group = _session_group(info)
    assert engine.session_stop().stopped
    assert not _group_pids(group)


@needs_permissions
def test_unsearchable_data_root_does_not_prevent_activation(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
) -> None:
    root = tmp_path / "blocked"
    path = _write_service(root, "launcher", "/bin/true")
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    monkeypatch.setenv("XDG_DATA_DIRS", f"{root}:/usr/local/share:/usr/share")
    with _denied(root, path):
        info = start_session(home="isolated")
        assert info.warnings == []
        assert _bus_name_has_owner(info.dbus_address, A11Y_BUS_NAME)
        engine.session_stop()
    assert info.home_dir is not None
    assert not Path(info.home_dir).exists()
    assert not Path(info.artifacts_dir).exists()


@pytest.mark.parametrize("activation", ["healthy", "denied"])
def test_server_process_never_touches_the_data_roots(
    activation: str,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Only the bus daemon and the lookup process may depend on a data root that can hang."""
    launcher, registry = recorders
    data_dir = _install_services(tmp_path, monkeypatch, launcher.write(), registry.write())
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    if activation == "denied":
        _deny_activation(tmp_path, monkeypatch)
    # The server creates its artifacts here, which shows that the trace sees its file accesses.
    temporary = tmp_path / "server-tmp"
    temporary.mkdir()
    monkeypatch.setenv("TMPDIR", str(temporary))
    report = tmp_path / "server-trace.json"
    traced = tmp_path / "traced-server"
    tracer = Path(__file__).with_name("_syscall_trace.py")
    command = [sys.executable, str(tracer), str(report), str(tmp_path), "-", "none", BINARY]
    traced.write_text(f'#!/bin/sh\nexec {shlex.join(command)} "$@"\n')
    traced.chmod(0o755)
    monkeypatch.setattr(core, "BINARY", str(traced))

    info = start_session()
    assert info.warnings == ([] if activation == "healthy" else [STARTED_DIRECTLY])
    assert launcher.modes.read_text() == ("activated\n" if activation == "healthy" else "\n")
    assert _bus_name_has_owner(info.dbus_address, A11Y_BUS_NAME)
    _assert_usable(engine, info)
    engine.session_stop()
    engine.close()
    accesses = [Path(path) for path in json.loads(report.read_text())["accesses"]]
    assert Path(info.artifacts_dir) in accesses
    assert not [path for path in accesses if path.is_relative_to(data_dir)]


@pytest.mark.qa("QA-SES-026")
def test_denied_activation_starts_the_accessibility_bus_directly(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    wait_for_app: Callable[[str], ElementList],
    recorders: tuple[Recorder, Recorder],
    neighbor: subprocess.Popen[bytes],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher, registry = recorders
    then = f'{SPOOF}shift\nexec "$@"\n'
    data_dir = _install_services(tmp_path, monkeypatch, launcher.write(then), registry.write(then))
    data_dirs = os.environ["XDG_DATA_DIRS"]
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    monkeypatch.setenv("SHELLOPTS", "monitor")
    _deny_activation(tmp_path, monkeypatch)

    info = start_session()
    assert info.warnings == [STARTED_DIRECTLY]
    group = _session_group(info)
    registry_bus = _a11y_registry_address(info.dbus_address)
    for recorder, bus in ((launcher, info.dbus_address), (registry, registry_bus)):
        pid, pgid, _ = _assert_process_identity(recorder.identity)
        assert _bus_name_owner_pid(bus, SERVICES[recorder.role][1]) == pid
        assert pgid == group
        assert recorder.modes.read_text() == "\n", "activated by D-Bus"
        argv = [os.fsdecode(item) for item in recorder.argv.read_bytes().split(b"\0")[:-1]]
        assert argv == ["--record", *_real_argv(recorder.role)]
        descriptors = recorder.descriptors.read_text().splitlines()
        assert descriptors
        assert not [target for target in descriptors if target.startswith(str(data_dir))]
        environment = Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
        assert f"XDG_DATA_DIRS={data_dirs}".encode() in environment
        assert f"{DIRECT_START_ENV}=1".encode() in environment
    _assert_usable(engine, info)
    enabled = engine.dbus_call(
        service=A11Y_BUS_NAME,
        path="/org/a11y/bus",
        interface="org.freedesktop.DBus.Properties",
        method="Get",
        args=["string:org.a11y.Status", "string:IsEnabled"],
    )
    assert enabled.reply is True, enabled
    engine.app_launch("kcalc")
    assert element_count(wait_for_app("kcalc")) > 0

    _assert_stops_completely(engine, info)
    launcher.assert_exited()
    registry.assert_exited()
    assert not Path(info.artifacts_dir).exists()


@pytest.mark.qa("QA-SES-026")
@pytest.mark.parametrize("value", [None, "true", "0", "", " 1"])
def test_only_the_exact_server_opt_in_allows_a_direct_start(
    value: str | None,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher, registry = recorders
    _install_services(tmp_path, monkeypatch, launcher.write(), registry.write())
    if value is None:
        monkeypatch.delenv(DIRECT_START_ENV, raising=False)
    else:
        monkeypatch.setenv(DIRECT_START_ENV, value)
    _deny_activation(tmp_path, monkeypatch)
    daemons_before = _accessibility_daemons()

    info = start_session()
    assert info.warnings == [
        f"{UNAVAILABLE}{DENIED}; set {DIRECT_START_ENV}=1 to start it directly from its "
        "service files"
    ]
    # What a client may set reaches its app only.
    engine.app_launch("sleep 60", env={DIRECT_START_ENV: "1"})
    _assert_no_accessibility(info, daemons_before)
    assert not launcher.executed
    assert not registry.executed
    _assert_usable(engine, info)


@pytest.mark.qa("QA-SES-026")
def test_a_client_cannot_opt_in_through_session_start(
    engine: AutomationEngine,
    recorders: tuple[Recorder, Recorder],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher, registry = recorders
    _install_services(tmp_path, monkeypatch, launcher.write(), registry.write())
    monkeypatch.delenv(DIRECT_START_ENV, raising=False)
    _deny_activation(tmp_path, monkeypatch)
    for name in ("env", "extra_env"):
        with pytest.raises(RuntimeError, match=name):
            engine._call(SessionInfo, "session_start", **{name: {DIRECT_START_ENV: "1"}})
    assert engine.session_info().session is None
    assert not launcher.executed


@both_roles
@pytest.mark.parametrize("kind", ["missing", "invalid", "wrong-name"])
def test_direct_start_executes_nothing_unless_both_service_files_are_valid(
    role: str,
    kind: str,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher, registry = recorders
    data_dir = _install_services(tmp_path, monkeypatch, launcher.write(), registry.write())
    broken = _service_path(data_dir, role)
    if kind == "missing":
        broken.unlink()
    elif kind == "invalid":
        _write_service(data_dir, role, "/bin/x unclosed'")
    else:
        broken.write_text(broken.read_text().replace("Name=", "Name=not."))
    monkeypatch.setenv("XDG_DATA_DIRS", str(data_dir))
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    _deny_activation(tmp_path, monkeypatch)
    daemons_before = _accessibility_daemons()

    info = start_session()
    assert not launcher.executed
    assert not registry.executed
    _assert_no_accessibility(info, daemons_before)
    _assert_usable(engine, info)


@needs_permissions
@pytest.mark.parametrize("kind", ["unreadable-service", "unsearchable-root"])
def test_direct_start_does_not_bypass_a_denied_data_root(
    kind: str,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher, registry = recorders
    _install_services(tmp_path, monkeypatch, launcher.write(), registry.write())
    first = tmp_path / "first"
    path = _write_service(first, "launcher", "/bin/true")
    monkeypatch.setenv("XDG_DATA_DIRS", f"{first}:{os.environ['XDG_DATA_DIRS']}")
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    _deny_activation(tmp_path, monkeypatch)
    daemons_before = _accessibility_daemons()
    with _denied(path if kind == "unreadable-service" else first, path):
        info = start_session()
    assert not launcher.executed, "the denied root was bypassed"
    _assert_no_accessibility(info, daemons_before)
    _assert_usable(engine, info)


def test_registry_file_is_read_again_after_the_launcher_started(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher, registry = recorders
    path = _service_path(tmp_path / "share", "registry")
    invalid = f"[D-BUS Service]\nName={REGISTRY_NAME}\nExec=/bin/x unclosed'\n"
    launcher_exec = launcher.write(
        f"printf '%s' {shlex.quote(invalid)} > {path}\nshift\nexec \"$@\"\n"
    )
    _install_services(tmp_path, monkeypatch, launcher_exec, registry.write())
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    _deny_activation(tmp_path, monkeypatch)
    daemons_before = _accessibility_daemons()

    info = start_session()
    assert path.read_text() == invalid
    assert not registry.executed
    launcher.assert_exited()
    _assert_no_accessibility(info, daemons_before)
    _assert_usable(engine, info)


def _program(path: Path, marker: Path, role: str, *, shebang: bool = True) -> Path:
    path.write_text(
        ("#!/bin/sh\n" if shebang else "")
        + f"echo executed > {marker}\nexec {shlex.join(_real_argv(role))}\n"
    )
    path.chmod(0o755)
    return path


@pytest.mark.qa("QA-SES-028")
@both_roles
@pytest.mark.parametrize("kind", ["eval", "source", "cleanup", "path-only", "no-shebang"])
def test_direct_start_rejects_commands_only_a_shell_would_run(
    role: str,
    kind: str,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """No builtin or function, no PATH lookup, and no shell for a file without ``#!``."""
    marker = tmp_path / "marker"
    helpers = tmp_path / "helpers"
    helpers.mkdir()
    program = _program(helpers / "atspi-helper", marker, role, shebang=kind != "no-shebang")
    command = {
        "eval": f"eval {program}",
        "source": f"source {program}",
        "cleanup": "cleanup",
        "path-only": program.name,
        "no-shebang": str(program),
    }[kind]
    monkeypatch.setenv("PATH", f"{helpers}{os.pathsep}{os.environ['PATH']}")
    commands = {recorder.role: recorder.write() for recorder in recorders} | {role: command}
    _install_services(tmp_path, monkeypatch, commands["launcher"], commands["registry"])
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    _deny_activation(tmp_path, monkeypatch)
    daemons_before = _accessibility_daemons()
    # A cleanup function would signal the process this variable names.
    sentinel = _spawn_neighbor("atspi-start-sentinel")
    monkeypatch.setenv("KWIN_PID", str(sentinel.pid))
    try:
        info = start_session()
        assert sentinel.poll() is None
    finally:
        _reap(sentinel)
    assert not marker.exists()
    launcher, registry = recorders
    assert not registry.executed
    assert launcher.executed == (role == "registry")
    _assert_no_accessibility(info, daemons_before)
    _assert_usable(engine, info)
    _assert_stops_completely(engine, info)


@both_roles
@pytest.mark.parametrize("command", ["./eval", "eval", "source"])
def test_relative_and_bare_names_execute_a_program_of_the_working_directory(
    role: str,
    command: str,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.chdir(tmp_path)
    recorded = tmp_path / "argv"
    program = tmp_path / command
    program.write_text(f'#!/bin/sh\nprintf "%s\\n" "$@" > {recorded}\nshift\nexec "$@"\n')
    program.chmod(0o755)
    arguments = ["--label=two words", *_real_argv(role)]
    commands = {name: shlex.join(_real_argv(name)) for name in SERVICES}
    commands[role] = shlex.join([command, *arguments])
    _install_services(tmp_path, monkeypatch, commands["launcher"], commands["registry"])
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    if (role, command) == ("launcher", "./eval"):
        # dbus-daemon itself runs the same command the same way.
        info = start_session()
        assert info.warnings == []
        assert recorded.read_text().splitlines() == arguments
        recorded.unlink()
        engine.session_stop()
        engine.close()  # The next server gets the changed PATH.
    _deny_activation(tmp_path, monkeypatch)

    info = start_session()
    assert info.warnings == [STARTED_DIRECTLY]
    assert recorded.read_text().splitlines() == arguments
    registry_bus = _a11y_registry_address(info.dbus_address)
    assert _bus_name_has_owner(registry_bus, REGISTRY_NAME)
    _assert_stops_completely(engine, info)


def test_direct_start_passes_the_arguments_of_the_service_file_literally(
    start_session: Callable[..., SessionInfo], tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    directory = tmp_path / "dir with space"
    directory.mkdir()
    recorded, inert = tmp_path / "argv", tmp_path / "must-not-exist"
    literal = [
        "--label=two words",
        f"$(touch {inert})",
        f"`touch {inert}`",
        f"; touch {inert}",
        f"*{inert}",
        f'"{inert}"',
        "",
        "line1\nline2",
        f"back\\slash {inert}",
    ]
    launcher = directory / "a11y launcher"
    launcher.write_text(
        f'#!/bin/sh\nprintf \'%s\\0\' "$@" > {recorded}\nshift {len(literal)}\nexec "$@"\n'
    )
    launcher.chmod(0o755)
    argv = [*literal, *_real_argv("launcher")]
    # Quoted for the command, then escaped for the service file around it.
    command = shlex.join([str(launcher), *argv]).replace("\\", "\\\\").replace("\n", "\\n")
    _install_services(tmp_path, monkeypatch, command, shlex.join(_real_argv("registry")))
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    _deny_activation(tmp_path, monkeypatch)

    info = start_session()
    assert info.warnings == [STARTED_DIRECTLY]
    assert [os.fsdecode(item) for item in recorded.read_bytes().split(b"\0")[:-1]] == argv
    assert not inert.exists()
    assert _bus_name_has_owner(info.dbus_address, A11Y_BUS_NAME)


@pytest.mark.parametrize("opt_in", [True, False])
def test_healthy_activation_starts_nothing_directly(
    opt_in: bool,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    neighbor: subprocess.Popen[bytes],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher, registry = recorders
    _install_services(tmp_path, monkeypatch, launcher.write(), registry.write())
    monkeypatch.setenv("SHELLOPTS", "monitor")
    if opt_in:
        monkeypatch.setenv(DIRECT_START_ENV, "1")
    else:
        monkeypatch.delenv(DIRECT_START_ENV, raising=False)
    info = start_session()
    assert info.warnings == []
    assert launcher.modes.read_text() == "activated\n"
    assert _bus_name_has_owner(info.dbus_address, A11Y_BUS_NAME)
    _assert_usable(engine, info)
    _assert_stops_completely(engine, info)
    launcher.assert_exited()


@both_roles
@pytest.mark.parametrize("mode", ["exits", "honors-term", "ignores-term"])
def test_failed_direct_start_leaves_no_process_behind(
    role: str,
    mode: str,
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    neighbor: subprocess.Popen[bytes],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A service that exits or never takes its name is stopped before the session is reported."""
    then = {
        "exits": "exit 1\n",
        "honors-term": "exec /bin/sleep infinity\n",
        "ignores-term": "trap '' TERM\nexec /bin/sleep infinity\n",
    }[mode]
    commands = {
        recorder.role: recorder.write(SPOOF + then) if recorder.role == role else recorder.write()
        for recorder in recorders
    }
    _install_services(tmp_path, monkeypatch, commands["launcher"], commands["registry"])
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    monkeypatch.setenv("SHELLOPTS", "monitor")
    _deny_activation(tmp_path, monkeypatch)
    daemons_before = _accessibility_daemons()

    started = time.monotonic()
    info = start_session()
    assert time.monotonic() - started < STUB_START_BUDGET_SECONDS
    launcher, registry = recorders
    assert launcher.executed
    assert registry.executed == (role == "registry")
    for recorder in recorders:
        if recorder.executed:
            pid, pgid, start_time = _read_process_identity(recorder.identity)
            assert pgid == _session_group(info)
            assert _process_identity(pid) != (pgid, start_time), "still running"
    assert info.warnings == [f"{UNAVAILABLE}{DENIED}"]
    _assert_no_accessibility(info, daemons_before)
    _assert_usable(engine, info)
    _assert_stops_completely(engine, info)


# Owns org.a11y.Bus until it answered one call with an error of two lines.
_FAILING_BUS = f"""
import gi
from gi.repository import Gio, GLib

loop = GLib.MainLoop()
bus = Gio.bus_get_sync(Gio.BusType.SESSION)

def refuse(connection, message, incoming):
    if not incoming or message.get_member() != "GetAddress":
        return message
    # Give the name up first: the direct start must not take this process for its own.
    dbus = "org.freedesktop.DBus"
    release = Gio.DBusMessage.new_method_call(dbus, "/org/freedesktop/DBus", dbus, "ReleaseName")
    release.set_body(GLib.Variant("(s)", ("{A11Y_BUS_NAME}",)))
    release.set_flags(Gio.DBusMessageFlags.NO_REPLY_EXPECTED)
    connection.send_message(release, Gio.DBusSendMessageFlags.NONE)
    error = "org.freedesktop.DBus.Error.ServiceUnknown"
    reply = message.new_method_error_literal(error, "stub has no a11y bus\\nsecond line")
    connection.send_message(reply, Gio.DBusSendMessageFlags.NONE)
    GLib.idle_add(loop.quit)
    return None

bus.add_filter(refuse)
Gio.bus_own_name_on_connection(bus, "{A11Y_BUS_NAME}", 0, None, None)
loop.run()
bus.flush_sync()
"""


def test_failed_activation_is_one_warning_with_the_dbus_error(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    recorders: tuple[Recorder, Recorder],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Every GetAddress fails, so the direct start cannot complete either."""
    program = tmp_path / "failing-bus.py"
    program.write_text(_FAILING_BUS)
    launcher, registry = recorders
    launcher_exec = launcher.write(f"exec {sys.executable} {program}\n")
    _install_services(tmp_path, monkeypatch, launcher_exec, registry.write())
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    daemons_before = _accessibility_daemons()

    info = start_session()
    assert info.warnings == [
        f"{UNAVAILABLE}Error org.freedesktop.DBus.Error.ServiceUnknown: stub has no a11y bus"
    ]
    assert launcher.modes.read_text() == "activated\n\n", "activation, then the direct start"
    assert not registry.executed
    _assert_no_accessibility(info, daemons_before)
    _assert_usable(engine, info)
