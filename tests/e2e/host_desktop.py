"""A stand-in for the desktop a virtual session runs on: same user, same runtime directory.

``HostDesktop`` is a second session bus that activates the distribution's portal services.
``HostSound`` is a PipeWire server with a null sink. Both use the default places, which is where a
session that is not isolated finds them.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import time
from pathlib import Path
from typing import TYPE_CHECKING

import dbus
import dbus.bus

if TYPE_CHECKING:
    from collections.abc import Callable

RUNTIME = Path(os.environ["XDG_RUNTIME_DIR"])
DOCUMENTS = ("org.freedesktop.portal.Documents", "/org/freedesktop/portal/documents")
PERMISSIONS = (
    "org.freedesktop.impl.portal.PermissionStore",
    "/org/freedesktop/impl/portal/PermissionStore",
)


def wait_until(condition: Callable[[], object], message: str, timeout: float = 20.0) -> None:
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, message
        time.sleep(0.05)


def is_gone(pid: int) -> bool:
    """Whether ``pid`` exited; in a container nobody may reap it."""
    try:
        return Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[0] == "Z"
    except (FileNotFoundError, ProcessLookupError):
        return True


def mount_type(path: Path) -> str:
    """The type of the topmost mount on ``path``, or "" when nothing is mounted there."""
    found = ""
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        fields, _, kind = line.partition(" - ")
        if fields.split()[4] == str(path):
            found = kind.split()[0]
    return found


def service_dir(wayland_socket: str) -> Path:
    """The runtime directory of the services of the session with this Wayland socket."""
    session_id = wayland_socket.removeprefix("wayland-agent-kwin-")
    return Path(os.environ["XDG_RUNTIME_DIR"]) / f"ak-{session_id}"


def connect(address: str) -> dbus.bus.BusConnection:
    return dbus.bus.BusConnection(address)


def interface(bus: dbus.bus.BusConnection, service: tuple[str, str]) -> dbus.Interface:
    return dbus.Interface(bus.get_object(*service, introspect=False), service[0])


def export_document(bus: dbus.bus.BusConnection, path: Path) -> str:
    """Share ``path`` through the document portal of ``bus``; return its document id."""
    with path.open("rb+") as file:
        fd = dbus.types.UnixFd(file.fileno())
        portal = interface(bus, DOCUMENTS)
        return str(portal.Add(fd, False, False, signature="hbb"))


def owner_pid(bus: dbus.bus.BusConnection, name: str) -> int | None:
    """The process that owns ``name``, without activating it."""
    daemon = interface(bus, ("org.freedesktop.DBus", "/org/freedesktop/DBus"))
    return int(daemon.GetConnectionUnixProcessID(name)) if bus.name_has_owner(name) else None


class HostDesktop:
    def __init__(self, data_home: Path) -> None:
        self.data_home = data_home
        self._daemon = subprocess.Popen(
            ["dbus-daemon", "--session", "--nofork", "--print-address=1"],
            stdout=subprocess.PIPE,
            text=True,
            env={**os.environ, "XDG_DATA_HOME": str(data_home)},
        )
        assert self._daemon.stdout is not None
        self.bus = connect(self._daemon.stdout.readline().strip())

    def portal_pid(self) -> int | None:
        return owner_pid(self.bus, DOCUMENTS[0])

    def close(self) -> None:
        self.bus.close()
        self._daemon.terminate()
        self._daemon.wait(10)
        doc = RUNTIME / "doc"
        if mount_type(doc):
            subprocess.run(["fusermount3", "-u", "-z", doc], check=False)


class HostSound:
    """``pactl`` and the saved state show what a session did to it."""

    def __init__(self, state: Path) -> None:
        self.state = state
        env = {**os.environ, "XDG_STATE_HOME": str(state)}
        # No bus: the servers must not activate anything of the test runner's.
        env["DBUS_SESSION_BUS_ADDRESS"] = "disabled:"
        self._processes: list[subprocess.Popen[bytes]] = []
        for program, socket in (
            ("pipewire", "pipewire-0-manager"),
            ("wireplumber", None),
            ("pipewire-pulse", "pulse/native"),
        ):
            self._processes.append(subprocess.Popen([program], env=env, stderr=subprocess.DEVNULL))
            if socket is not None:
                wait_until((RUNTIME / socket).exists, f"the host's {program} did not start")
        self.pactl("load-module", "module-null-sink", "sink_name=speakers")
        self.pactl("set-default-sink", "speakers")
        wait_until(lambda: self.pactl("get-default-sink") == "speakers", "no host sink")

    def pactl(self, *args: str) -> str:
        return pactl(f"unix:{RUNTIME}/pulse/native", *args)

    def streams(self) -> str:
        return self.pactl("list", "short", "sink-inputs")

    def saved(self) -> str:
        path = self.state / "wireplumber/stream-properties"
        return path.read_text() if path.exists() else ""

    def close(self) -> None:
        for process in reversed(self._processes):
            process.terminate()
        for process in self._processes:
            process.wait(10)
        for name in ("pipewire-0", "pipewire-0-manager", "pulse/native"):
            (RUNTIME / name).unlink(missing_ok=True)
        shutil.rmtree(self.state, ignore_errors=True)


def pactl(server: str, *args: str) -> str:
    done = subprocess.run(
        ["pactl", f"--server={server}", *args],
        capture_output=True,
        text=True,
        timeout=20,
        check=True,
    )
    return done.stdout.strip()
