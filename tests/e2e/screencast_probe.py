"""A screencast through the real xdg-desktop-portal, without a dialog.

``backend`` stands in for the desktop's portal backend: instead of asking the user it has KWin
stream the first output (zkde_screencast_unstable_v1) and hands out the PipeWire node. ``client``
is an app: it asks the portal and receives one frame through the connection the portal opens.
"""

from __future__ import annotations

import os
import socket
import struct
import subprocess
import sys
from pathlib import Path

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import Gio, GLib

BACKEND = "org.freedesktop.impl.portal.desktop.probe"
PORTAL = "org.freedesktop.portal.Desktop"
OBJECT = "/org/freedesktop/portal/desktop"
IMPL = "org.freedesktop.impl.portal.ScreenCast"
SCREENCAST = "org.freedesktop.portal.ScreenCast"
# KWin 6.3 and 6.7.
NO_OPENGL = ("OpenGL compositing is required for screencasting", "Unsupported compositing type")
PORTAL_FILE = f"[portal]\nDBusName={BACKEND}\nInterfaces={IMPL};\nUseIn=KDE\n"


class Compositor:
    """The few Wayland messages that start a screencast."""

    def __init__(self) -> None:
        self._socket = socket.socket(socket.AF_UNIX)
        runtime = Path(os.environ["XDG_RUNTIME_DIR"])
        self._socket.connect(str(runtime / os.environ["WAYLAND_DISPLAY"]))

    def _send(self, target: int, opcode: int, body: bytes) -> None:
        self._socket.sendall(struct.pack("=IHH", target, opcode, len(body) + 8) + body)

    def _event(self) -> tuple[int, int, bytes]:
        target, opcode, size = struct.unpack("=IHH", self._socket.recv(8, socket.MSG_WAITALL))
        return target, opcode, self._socket.recv(size - 8, socket.MSG_WAITALL) if size > 8 else b""

    def _bind(self, name: int, interface: str, version: int, new_id: int) -> None:
        text = interface.encode() + b"\0"
        text += b"\0" * (-len(text) % 4)
        head = struct.pack("=II", name, len(interface) + 1)
        self._send(2, 0, head + text + struct.pack("=II", version, new_id))

    def stream_output(self) -> int:
        """The PipeWire node of a new stream; it lasts as long as this connection."""
        self._send(1, 1, struct.pack("=I", 2))  # get_registry
        self._send(1, 0, struct.pack("=I", 3))  # sync
        names: dict[str, int] = {}
        while (event := self._event())[0] != 3:
            if event[:2] == (2, 0):
                name, length = struct.unpack_from("=II", event[2])
                names.setdefault(event[2][8 : 8 + length - 1].decode(), name)
        self._bind(names["wl_output"], "wl_output", 1, 4)
        self._bind(names["zkde_screencast_unstable_v1"], "zkde_screencast_unstable_v1", 1, 5)
        self._send(5, 0, struct.pack("=III", 6, 4, 1))  # stream_output, pointer hidden
        while True:
            target, opcode, body = self._event()
            assert target != 1 or opcode != 0, f"protocol error: {body!r}"
            if target == 6:
                assert opcode == 1, f"KWin refused the stream: {body!r}"
                return struct.unpack("=I", body[:4])[0]


class Backend(dbus.service.Object):
    @dbus.service.method(IMPL, "oosa{sv}", "ua{sv}")
    def CreateSession(self, _handle, _session, _app, _options):  # noqa: N802
        return 0, {}

    @dbus.service.method(IMPL, "oosa{sv}", "ua{sv}")
    def SelectSources(self, _handle, _session, _app, _options):  # noqa: N802
        return 0, {}

    @dbus.service.method(IMPL, "oossa{sv}", "ua{sv}")
    def Start(self, _handle, _session, _app, _parent, _options):  # noqa: N802
        self.compositor = Compositor()
        try:
            node = dbus.UInt32(self.compositor.stream_output())
        except AssertionError as error:
            print(error, flush=True)
            raise
        stream = dbus.Struct((node, dbus.Dictionary({}, "sv")), signature="ua{sv}")
        return 0, {"streams": dbus.Array([stream], "(ua{sv})")}

    @dbus.service.method("org.freedesktop.DBus.Properties", "ss", "v")
    def Get(self, _interface, name):  # noqa: N802
        return self.GetAll(_interface)[name]

    @dbus.service.method("org.freedesktop.DBus.Properties", "s", "a{sv}")
    def GetAll(self, _interface):  # noqa: N802
        values = {"AvailableSourceTypes": 1, "AvailableCursorModes": 1, "version": 1}
        return {name: dbus.UInt32(value) for name, value in values.items()}


def backend() -> None:
    DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    Backend(bus, OBJECT)
    bus.request_name(BACKEND)
    print("backend ready", flush=True)
    GLib.MainLoop().run()


class Client:
    def __init__(self) -> None:
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.loop = GLib.MainLoop()
        self.tokens = 0

    def request(self, method: str, build) -> dict:
        """Call a method that answers through a Request object."""
        self.tokens += 1
        token = f"probe{self.tokens}"
        sender = self.bus.get_unique_name()[1:].replace(".", "_")
        answers = []

        def answered(*args) -> None:
            answers.append(args[5].unpack())
            self.loop.quit()

        subscription = self.bus.signal_subscribe(
            PORTAL,
            "org.freedesktop.portal.Request",
            "Response",
            f"{OBJECT}/request/{sender}/{token}",
            None,
            Gio.DBusSignalFlags.NONE,
            answered,
        )
        arguments = build(GLib.Variant("s", token))
        self.bus.call_sync(PORTAL, OBJECT, SCREENCAST, method, arguments, None, 0, 20000)
        GLib.timeout_add_seconds(20, self.loop.quit)
        self.loop.run()
        self.bus.signal_unsubscribe(subscription)
        assert answers, f"{method} got no response"
        code, results = answers[0]
        assert code == 0, f"{method} was refused: {code}"
        return results

    def run(self) -> None:
        name = GLib.Variant("s", "probe")
        session = self.request(
            "CreateSession",
            lambda t: GLib.Variant("(a{sv})", ({"handle_token": t, "session_handle_token": name},)),
        )["session_handle"]
        self.request(
            "SelectSources",
            lambda t: GLib.Variant("(oa{sv})", (session, {"handle_token": t})),
        )
        streams = self.request(
            "Start", lambda t: GLib.Variant("(osa{sv})", (session, "", {"handle_token": t}))
        )["streams"]
        arguments = GLib.Variant("(oa{sv})", (session, {}))
        _, fds = self.bus.call_with_unix_fd_list_sync(
            PORTAL, OBJECT, SCREENCAST, "OpenPipeWireRemote", arguments, None, 0, 20000, None
        )
        fd = fds.get(0)
        source = ["pipewiresrc", f"fd={fd}", f"path={streams[0][0]}", "num-buffers=1"]
        received = subprocess.run(
            ["gst-launch-1.0", "-e", *source, "!", "videoconvert", "!", "fakesink"],
            pass_fds=[fd],
            timeout=20,
            capture_output=True,
            text=True,
            check=False,
        )
        assert received.returncode == 0, received.stdout + received.stderr
        print("frame received", flush=True)


if __name__ == "__main__":
    backend() if sys.argv[1] == "backend" else Client().run()
