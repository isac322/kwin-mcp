"""What a session's end removes: homes that applications locked, but nothing behind a mount."""

from __future__ import annotations

import contextlib
import json
import os
import shlex
import shutil
import signal
import subprocess
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from _suite_policy import require_or_skip
from test_exit_cleanup_virtual import (
    SERVER_EXIT_TIMEOUT_SECONDS,
    _is_live,
    _launch_server_app,
    _LineReader,
    _rpc,
    _start_server_session,
    _structured,
    _wait_until,
)
from test_session_exit_native import _leave, _server

if TYPE_CHECKING:
    from collections.abc import Generator

EXITS = ("eof", "sigterm")
AS_ROOT_OF_A_NAMESPACE = ("unshare", "--user", "--map-root-user", "--mount")
not_as_root = pytest.mark.skipif(os.geteuid() == 0, reason="root ignores directory permissions")


@pytest.fixture
def outside(tmp_path: Path) -> Generator[Path]:
    """A read-only directory of the user that no session owns."""
    path = tmp_path / "outside dir"
    (path / "sub").mkdir(parents=True)
    (path / "sub" / "file").write_text("keep")
    path.chmod(0o555)
    yield path
    path.chmod(0o755)


def _assert_untouched(outside: Path) -> None:
    assert outside.stat().st_mode & 0o7777 == 0o555
    assert (outside / "sub" / "file").read_text() == "keep"


def _locking_app(outside: Path) -> str:
    """An app that leaves directories like Go's module cache, and a link out of the home."""
    script = f"""
        mkdir -p "$HOME/go/mod/x" "$HOME/locked/inner" "$HOME/plain"
        touch "$HOME/go/mod/x/f" "$HOME/locked/inner/f" "$HOME/plain/f"
        ln -s {shlex.quote(str(outside))} "$HOME/go/mod/x/link"
        chmod 555 "$HOME/go/mod/x" "$HOME/go/mod"
        chmod 0 "$HOME/locked"
        touch "$HOME/ready"
        exec sleep 600
    """
    return f"sh -c {shlex.quote(script)}"


def _stop(server: subprocess.Popen[str], reader: _LineReader) -> dict:
    params: dict[str, object] = {"name": "session_stop", "arguments": {}}
    result = _structured(_rpc(reader, server, 90, "tools/call", params))
    assert result["stopped"], result
    return result


@not_as_root
@pytest.mark.parametrize("ending", ["stop", *EXITS])
def test_a_home_with_locked_directories_is_removed(ending: str, outside: Path) -> None:
    with _server() as (server, reader):
        info = _start_server_session(server, reader, {"home": "isolated"})
        home, artifacts = Path(info["home_dir"]), Path(info["artifacts_dir"])
        _launch_server_app(server, reader, 3, _locking_app(outside))
        assert _wait_until((home / "ready").exists, 10)

        if ending == "stop":
            assert _stop(server, reader)["warnings"] == []
        else:
            assert "Cannot remove" not in _leave(server, ending, SERVER_EXIT_TIMEOUT_SECONDS)

        assert not home.exists()
        assert not artifacts.exists()
    _assert_untouched(outside)


def _cli(*args: str) -> dict:
    command = ["agent-kwin", *args, "--json"]
    done = subprocess.run(command, capture_output=True, text=True, timeout=90, check=False)
    assert done.returncode == 0, done.stderr
    return json.loads(done.stdout)


@not_as_root
@pytest.mark.parametrize("ending", ["stop", "sigterm"])
def test_the_session_daemon_removes_a_locked_home(ending: str, outside: Path) -> None:
    info = _cli("session", "start", "--home", "isolated")
    try:
        home = Path(info["home_dir"])
        _cli("app", "launch", _locking_app(outside))
        assert _wait_until((home / "ready").exists, 10)
        if ending == "stop":
            assert _cli("session", "stop")["warnings"] == []
        else:
            daemon = _daemon_pid()
            os.kill(daemon, signal.SIGTERM)
            assert _wait_until(lambda: not _is_live(daemon), SERVER_EXIT_TIMEOUT_SECONDS)
        assert not home.exists()
    finally:
        _cli("session", "stop")
    _assert_untouched(outside)


def test_a_start_replaces_a_session_whose_compositor_crashed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("CALLER", "first")
    first = _cli("session", "start")
    daemon = _daemon_pid()
    supervisor = next(pid for pid in _children(daemon) if b"__supervisor" in _argv(pid))
    kwin = next(pid for pid in _children(supervisor) if b"kwin_wayland" in _argv(pid)[0])
    # Stopped, the supervisor cannot end: the state right after a crash, for as long as needed.
    os.kill(supervisor, signal.SIGSTOP)
    try:
        monkeypatch.setenv("CALLER", "second")
        # No wait: the socket of the killed compositor still takes connections for a moment.
        os.kill(kwin, signal.SIGKILL)
        second = _cli("session", "start")
        assert second["wayland_socket"] != first["wayland_socket"]
        caller = tmp_path / "caller"
        _cli("app", "launch", f"sh -c 'echo $CALLER > {caller}'")
        assert _wait_until(lambda: caller.exists() and caller.read_text() == "second\n", 10)
        # The end of the first daemon does not take the second one's socket along.
        assert _wait_until(lambda: not _is_live(daemon), SERVER_EXIT_TIMEOUT_SECONDS)
        session = _cli("session", "info")["session"]
        assert session["wayland_socket"] == second["wayland_socket"]
    finally:
        with contextlib.suppress(ProcessLookupError):
            os.kill(supervisor, signal.SIGCONT)
        _cli("session", "stop")


def test_a_failed_connect_leaves_a_crashed_session_to_stop() -> None:
    with _server() as (server, reader):
        _start_server_session(server, reader)
        supervisor = next(pid for pid in _children(server.pid) if b"__supervisor" in _argv(pid))
        kwin = next(pid for pid in _children(supervisor) if b"kwin_wayland" in _argv(pid)[0])
        os.kill(kwin, signal.SIGKILL)
        assert _wait_until(lambda: not _is_live(supervisor), SERVER_EXIT_TIMEOUT_SECONDS)
        arguments = {"dbus_address": "unix:path=/nope", "wayland_display": "wayland-unused"}
        call: dict[str, object] = {"name": "session_connect", "arguments": arguments}
        assert _rpc(reader, server, 81, "tools/call", call)["result"]["isError"]
        assert _call(server, reader, "session_stop", {})["stopped"] is True


def _children(parent: int) -> list[int]:
    listing = Path(f"/proc/{parent}/task").glob("*/children")
    return [int(pid) for path in listing for pid in path.read_text().split()]


def _argv(pid: int) -> list[bytes]:
    return Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")


def _daemon_pid() -> int:
    for entry in Path("/proc").iterdir():
        if entry.name.isdigit() and _is_live(entry.name):
            argv = (entry / "cmdline").read_bytes().split(b"\0")
            if b"__daemon" in argv[1:2]:
                return int(entry.name)
    raise AssertionError("no session daemon")


@not_as_root
@pytest.mark.parametrize("ending", EXITS)
def test_a_leftover_is_named_and_the_exit_tries_again(ending: str, tmp_path: Path) -> None:
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    temp_dir = tmp_path / "tmp"
    temp_dir.mkdir()
    try:
        with _server(env={**os.environ, "TMPDIR": str(temp_dir)}) as (server, reader):
            info = _start_server_session(server, reader, {"home": "isolated"})
            stuck = [info["home_dir"], info["artifacts_dir"]]
            # Nothing can be deleted from a read-only directory, which is not the session's.
            temp_dir.chmod(0o555)

            warnings = _stop(server, reader)["warnings"]

            assert len(warnings) == 2, warnings
            for path in stuck:
                assert any(f"Cannot remove all of {path}: " in text for text in warnings), warnings
                assert not list(Path(path).iterdir())
            assert not list(runtime.glob(f"{info['wayland_socket']}*"))
            assert temp_dir.stat().st_mode & 0o7777 == 0o555

            temp_dir.chmod(0o755)
            assert "Cannot remove" not in _leave(server, ending, SERVER_EXIT_TIMEOUT_SECONDS)
            assert not list(temp_dir.iterdir())
    finally:
        temp_dir.chmod(0o755)


@pytest.fixture
def mounts() -> None:
    """The server can run where its applications may mount."""
    probe = [*AS_ROOT_OF_A_NAMESPACE, "mount", "-t", "tmpfs", "none", "/mnt"]
    done = subprocess.run(probe, capture_output=True, text=True, check=False)
    if done.returncode:
        reason = f"container limit: no mount namespace ({done.stderr.strip()})"
        require_or_skip("mount-namespace", reason, os.environ)


def _mount_outside(
    server: subprocess.Popen[str], reader: _LineReader, outside: Path
) -> tuple[dict, Path]:
    """Start a session whose application binds ``outside`` into its home."""
    info = _start_server_session(server, reader, {"home": "isolated"})
    home = Path(info["home_dir"])
    # /tmp is one filesystem, so the device number does not give the mount away.
    assert home.stat().st_dev == outside.stat().st_dev
    # The blank in the name is escaped in the mount table.
    script = f"""
        mkdir "$HOME/a mount" && mount --bind {shlex.quote(str(outside))} "$HOME/a mount" &&
        touch "$HOME/ready"
        exec sleep 600
    """
    _launch_server_app(server, reader, 3, f"sh -c {shlex.quote(script)}")
    assert _wait_until((home / "ready").exists, 10), "the app could not mount"
    return info, home


@pytest.mark.usefixtures("mounts")
def test_session_stop_keeps_the_files_behind_a_mount(outside: Path) -> None:
    home: Path | None = None
    try:
        with _server(*AS_ROOT_OF_A_NAMESPACE, "kwin-mcp") as (server, reader):
            info, home = _mount_outside(server, reader, outside)
            mount = home / "a mount"

            warnings = _stop(server, reader)["warnings"]

            _assert_untouched(outside)
            assert len(warnings) == 1, warnings
            assert str(home) in warnings[0]
            assert f"'{mount}' is a mount point" in warnings[0]
            assert "Unmount it" in warnings[0]
            assert not Path(info["artifacts_dir"]).exists()

            enter = [
                "nsenter",
                f"--target={server.pid}",
                "--user",
                "--mount",
                "--preserve-credentials",
            ]
            subprocess.run([*enter, "umount", str(mount)], check=True)
            _leave(server, "eof", SERVER_EXIT_TIMEOUT_SECONDS)
            assert not home.exists()
        _assert_untouched(outside)
    finally:
        if home is not None:
            shutil.rmtree(home, ignore_errors=True)


@pytest.mark.usefixtures("mounts")
@pytest.mark.parametrize("ending", EXITS)
def test_an_exit_keeps_the_files_behind_a_mount(ending: str, outside: Path) -> None:
    home: Path | None = None
    try:
        with _server(*AS_ROOT_OF_A_NAMESPACE, "kwin-mcp") as (server, reader):
            info, home = _mount_outside(server, reader, outside)

            stderr = _leave(server, ending, SERVER_EXIT_TIMEOUT_SECONDS)

            _assert_untouched(outside)
            assert f"agent-kwin: Cannot remove {home}: '{home}/a mount' is a mount" in stderr
            assert not Path(info["artifacts_dir"]).exists()
    finally:
        # The mount went with the namespace.
        if home is not None:
            shutil.rmtree(home, ignore_errors=True)


@not_as_root
@pytest.mark.parametrize("value", ["", "missing", "file", "locked"])
def test_an_unusable_temporary_directory_is_passed_over(
    value: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The order is that of Python's tempfile: TMPDIR, TEMP, TMP, /tmp."""
    (tmp_path / "file").touch()
    (tmp_path / "locked").mkdir(mode=0o500)
    (tmp_path / "temp").mkdir()
    (tmp_path / "work").mkdir()
    monkeypatch.chdir(tmp_path / "work")
    variables = {"TMPDIR": value and str(tmp_path / value), "TEMP": "../temp"}
    with _server(env={**os.environ, **variables}) as (server, reader):
        info = _start_server_session(server, reader, {"home": "isolated"})
        for path in (info["home_dir"], info["artifacts_dir"]):
            assert Path(path).parent.samefile(tmp_path / "temp")
        windows: dict[str, object] = {"name": "window_list", "arguments": {}}
        _structured(_rpc(reader, server, 89, "tools/call", windows))
        _stop(server, reader)
    assert not list((tmp_path / "work").iterdir())
    assert not list((tmp_path / "temp").iterdir())


def _call(
    server: subprocess.Popen[str], reader: _LineReader, tool: str, arguments: dict[str, object]
) -> dict:
    params: dict[str, object] = {"name": tool, "arguments": arguments}
    return _structured(_rpc(reader, server, 80, "tools/call", params))


@pytest.mark.usefixtures("mounts")
def test_windows_are_listed_after_the_temporary_directory_filled_up(tmp_path: Path) -> None:
    temp_dir = tmp_path / "tmp"
    temp_dir.mkdir()
    quoted = shlex.quote(str(temp_dir))
    script = f"mount -t tmpfs -o size=4m none {quoted} && TMPDIR={quoted} exec kwin-mcp"
    with _server(*AS_ROOT_OF_A_NAMESPACE, "sh", "-c", script) as (server, reader):
        _start_server_session(server, reader)
        filled = tmp_path / "filled"
        fill = f'cat /dev/zero >"$TMPDIR/fill"; touch {shlex.quote(str(filled))}'
        _launch_server_app(server, reader, 3, f"sh -c {shlex.quote(fill)}")
        assert _wait_until(filled.exists, 10), "the app could not fill the directory"

        _call(server, reader, "window_list", {})
        assert _call(server, reader, "desktop_list", {})["desktops"]


@pytest.mark.usefixtures("mounts")
def test_a_session_starts_without_a_configured_runtime_directory() -> None:
    script = "mount -t tmpfs none /run && mkdir -p -m 700 /run/user/0 && exec kwin-mcp"
    without = ("env", "--unset=XDG_RUNTIME_DIR")
    with _server(*AS_ROOT_OF_A_NAMESPACE, *without, "sh", "-c", script) as (server, reader):
        _start_server_session(server, reader)
        _launch_server_app(server, reader, 3, "kcalc")
        query: dict[str, object] = {"locator": {"app": "kcalc"}, "wait": {"timeout_ms": 15000}}
        assert _call(server, reader, "element_query", query)["wait"]["satisfied"]
        assert _call(server, reader, "wayland_list", {})["globals"]
        assert _stop(server, reader)["warnings"] == []
