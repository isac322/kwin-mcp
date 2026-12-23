"""The services of a virtual session leave the host's portals, permissions and settings alone.

A document portal mounts a FUSE filesystem at ``$XDG_RUNTIME_DIR/doc``, and a permission store
keeps a database below ``$XDG_DATA_HOME``. A second instance next to the host's takes the mount
over or fails, and overwrites the database.
"""

from __future__ import annotations

import json
import os
import shlex
import signal
import subprocess
import sys
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import service_probe
from _suite_policy import HOST_FUSE_SKIP_PREFIX, require_or_skip
from host_desktop import (
    DOCUMENTS,
    PERMISSIONS,
    RUNTIME,
    HostDesktop,
    connect,
    export_document,
    interface,
    is_gone,
    mount_type,
    owner_pid,
    service_dir,
    wait_until,
)
from test_exit_cleanup_virtual import _session_pgid
from test_session_processes import _group_pids

from driver.core import AutomationEngine

if TYPE_CHECKING:
    from collections.abc import Callable, Iterator

    from driver.models import AppLaunchResult, HomeMode, SessionInfo


@pytest.fixture
def data_home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    path = tmp_path / "share"
    path.mkdir()
    monkeypatch.setenv("XDG_DATA_HOME", str(path))
    return path


@pytest.fixture
def host(data_home: Path) -> Iterator[HostDesktop]:
    desktop = HostDesktop(data_home)
    try:
        yield desktop
    finally:
        desktop.close()


@pytest.fixture
def host_portal(host: HostDesktop) -> HostDesktop:
    if not os.access("/dev/fuse", os.R_OK | os.W_OK):
        require_or_skip("fuse", f"{HOST_FUSE_SKIP_PREFIX}: no /dev/fuse", os.environ)
    interface(host.bus, DOCUMENTS).GetMountPoint()
    assert mount_type(RUNTIME / "doc") == "fuse.portal"
    return host


def _session_mount(info: SessionInfo) -> Path:
    """What an app of the session gets for the document portal, which this starts."""
    portal = interface(connect(info.dbus_address), DOCUMENTS)
    return Path(bytes(portal.GetMountPoint()).rstrip(b"\0").decode())


@pytest.mark.parametrize("home", ["host", "isolated"])
def test_document_portals_of_host_and_session_coexist(
    host_portal: HostDesktop,
    start_session: Callable[..., SessionInfo],
    engine: AutomationEngine,
    tmp_path: Path,
    home: HomeMode,
) -> None:
    ours, theirs = tmp_path / "session.txt", tmp_path / "host.txt"
    ours.write_text("session document")
    theirs.write_text("host document")
    exported = RUNTIME / "doc" / export_document(host_portal.bus, theirs) / theirs.name
    portal = host_portal.portal_pid()

    info = start_session(home=home)
    mount = _session_mount(info)
    assert mount == service_dir(info.wayland_socket) / "doc"
    assert mount_type(mount) == "fuse.portal"
    document = export_document(connect(info.dbus_address), ours)
    assert (mount / document / ours.name).read_text() == "session document"
    assert host_portal.portal_pid() == portal
    assert exported.read_text() == "host document"

    assert engine.session_stop().warnings == []
    assert host_portal.portal_pid() == portal
    assert exported.read_text() == "host document"
    assert ours.read_text() == "session document", "the stop deleted a document of the user"
    assert not service_dir(info.wayland_socket).exists()


def test_stop_unmounts_what_a_killed_portal_left(
    host_portal: HostDesktop, start_session: Callable[..., SessionInfo], engine: AutomationEngine
) -> None:
    info = start_session()
    mount = _session_mount(info)
    portal = owner_pid(connect(info.dbus_address), DOCUMENTS[0])
    assert portal is not None
    # Its fusermount3, the child of one of its threads, unmounts when the portal dies.
    children = [
        int(pid)
        for thread in Path(f"/proc/{portal}/task").iterdir()
        for pid in (thread / "children").read_text().split()
    ]
    assert children
    for pid in (*children, portal):
        os.kill(pid, signal.SIGKILL)
    wait_until(lambda: is_gone(portal), "the portal survived")
    assert mount_type(mount) == "fuse.portal", "nothing is left to unmount"

    assert engine.session_stop().warnings == []
    assert mount_type(mount) == ""
    assert not service_dir(info.wayland_socket).exists()
    assert mount_type(RUNTIME / "doc") == "fuse.portal"


def test_stop_does_not_follow_a_replaced_service_directory(
    host_portal: HostDesktop,
    start_session: Callable[..., SessionInfo],
    engine: AutomationEngine,
    tmp_path: Path,
) -> None:
    portal = host_portal.portal_pid()
    services = service_dir(start_session().wayland_socket)
    # Killed, because the session's own portal would unmount through the symlink as it exits.
    server = engine._server
    assert server is not None
    leader = _session_pgid(server.pid)
    assert leader is not None
    os.killpg(leader, signal.SIGKILL)
    wait_until(lambda: not _group_pids(leader), "the session survived")
    if mount_type(services / "doc"):
        subprocess.run(["fusermount3", "-u", "-z", services / "doc"], check=True)
    services.rename(tmp_path / "moved")
    services.symlink_to(RUNTIME)
    engine.session_stop()
    assert mount_type(RUNTIME / "doc") == "fuse.portal", "the stop unmounted the host's portal"
    assert host_portal.portal_pid() == portal
    assert not services.is_symlink()


def test_permissions_of_the_host_are_neither_read_nor_overwritten(
    host: HostDesktop, start_session: Callable[..., SessionInfo], engine: AutomationEngine
) -> None:
    def grant(store: object, entry: str) -> None:
        args = ("kwin-mcp-e2e", True, entry, "app.x", ["yes"])
        store.SetPermission(*args, signature="sbssas")  # ty: ignore[unresolved-attribute]

    store = interface(host.bus, PERMISSIONS)
    grant(store, "host-1")
    database = host.data_home / "flatpak/db/kwin-mcp-e2e"
    wait_until(database.exists, "the host's store did not save")

    info = start_session()
    session_store = interface(connect(info.dbus_address), PERMISSIONS)
    grant(session_store, "session-1")
    assert list(session_store.List("kwin-mcp-e2e")) == ["session-1"]
    engine.session_stop()

    saved = database.read_bytes()
    assert b"host-1" in saved
    assert b"session-1" not in saved


def _activated_report(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, start: Callable[[], SessionInfo]
) -> tuple[SessionInfo, dict]:
    """Have the session's bus activate service_probe.py; return what it saw."""
    out = tmp_path / "service.json"
    services = tmp_path / "data/dbus-1/services"
    services.mkdir(parents=True)
    command = shlex.join([sys.executable, service_probe.__file__, str(out)])
    (services / f"{service_probe.NAME}.service").write_text(
        f"[D-BUS Service]\nName={service_probe.NAME}\nExec={command}\n"
    )
    data_dirs = os.environ.get("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
    monkeypatch.setenv("XDG_DATA_DIRS", f"{tmp_path / 'data'}:{data_dirs}")
    info = start()
    connect(info.dbus_address).start_service_by_name(service_probe.NAME)
    wait_until(out.exists, "the activated service did not report")
    return info, json.loads(out.read_text())


@pytest.mark.parametrize("home", ["host", "isolated"])
def test_only_activated_services_get_private_directories(
    data_home: Path,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    home: HomeMode,
) -> None:
    info, service = _activated_report(tmp_path, monkeypatch, lambda: start_session(home=home))
    private = service_dir(info.wayland_socket)
    env = service["env"]
    assert env["XDG_RUNTIME_DIR"] == str(private)
    assert private.stat().st_mode & 0o777 == 0o700
    assert env["WAYLAND_DISPLAY"] == str(RUNTIME / info.wayland_socket)
    assert service["wayland"] == 0, "an activated service cannot reach the compositor"

    out = tmp_path / "app.env"
    launch(f"sh -c 'env > {out}.tmp; mv {out}.tmp {out}'")
    wait_until(out.exists, "the app did not report")
    app = dict(line.split("=", 1) for line in out.read_text().splitlines() if "=" in line)
    assert app["XDG_RUNTIME_DIR"] == str(RUNTIME)
    if home == "host":
        assert env["XDG_DATA_HOME"] == str(private / "data")
        assert app["XDG_DATA_HOME"] == str(data_home)
    else:
        assert env["XDG_DATA_HOME"] == app["XDG_DATA_HOME"] == f"{info.home_dir}/.local/share"
    # One sound server for all of them.
    for name in ("PIPEWIRE_REMOTE", "PULSE_SERVER"):
        assert str(private) in env[name]
        assert app[name] == env[name]


DCONF_READER = """
import sys
from gi.repository import Gio, GLib
settings = Gio.Settings.new("org.gtk.Settings.FileChooser")
assert "DConf" in type(settings.props.backend).__name__
print(settings.get_boolean("show-hidden"), flush=True)
# No main loop runs, so the change signal cannot help: only the flag shows the new value.
sys.stdin = open(sys.argv[1])
sys.stdin.readline()
print(settings.get_boolean("show-hidden"), flush=True)
"""
DCONF_WRITER = """
from gi.repository import Gio
Gio.Settings.new("org.gtk.Settings.FileChooser").set_boolean("show-hidden", True)
Gio.Settings.sync()
"""


def test_apps_see_settings_that_another_app_changed(
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tmp_path: Path,
) -> None:
    reader, writer, fifo = tmp_path / "reader.py", tmp_path / "writer.py", tmp_path / "go"
    reader.write_text(DCONF_READER)
    writer.write_text(DCONF_WRITER)
    os.mkfifo(fifo)
    start_session(home="isolated")
    app = launch(shlex.join([sys.executable, str(reader), str(fifo)]))

    def lines() -> list[str]:
        return [x for x in engine.app_log(app.pid).lines if x in ("True", "False")]

    wait_until(lambda: lines() == ["False"], "the reader did not start")
    pid = launch(shlex.join([sys.executable, str(writer)])).pid
    wait_until(
        lambda: not next(a for a in engine.session_info().apps if a.pid == pid).running,
        "the writer did not finish",
    )
    fifo.write_text("\n")
    wait_until(lambda: len(lines()) == 2, "the reader did not answer")
    assert lines() == ["False", "True"]


def test_two_sessions_do_not_share_services(
    host_portal: HostDesktop, start_session: Callable[..., SessionInfo], engine: AutomationEngine
) -> None:
    first = start_session()
    other = AutomationEngine()
    try:
        second = other.session_start()
        mounts = [_session_mount(info) for info in (first, second)]
        assert len({*mounts, RUNTIME / "doc"}) == 3
        other.session_stop()
        assert mount_type(mounts[0]) == "fuse.portal"
        assert mount_type(mounts[1]) == ""
        assert mount_type(RUNTIME / "doc") == "fuse.portal"
    finally:
        other.close()


def test_server_exit_after_a_killed_session_unmounts(
    host_portal: HostDesktop, start_session: Callable[..., SessionInfo], engine: AutomationEngine
) -> None:
    info = start_session()
    mount = _session_mount(info)
    server = engine._server
    assert server is not None
    leader = _session_pgid(server.pid)
    assert leader is not None
    os.kill(leader, signal.SIGKILL)
    server.send_signal(signal.SIGTERM)
    assert server.wait(30) == 128 + signal.SIGTERM
    engine._server = None
    assert mount_type(mount) == ""
    assert not service_dir(info.wayland_socket).exists()
    assert mount_type(RUNTIME / "doc") == "fuse.portal"
