"""A scripted KWin for input tests: its EIS D-Bus service, and a tiny Wayland compositor.

``fake_kwin()`` yields a ``FakeKWin`` on a private bus. It owns ``org.kde.KWin`` and hands out EIS
sockets served by the system's libeis (the library KWin uses), so the client under test speaks the
real protocol. Tests decide when devices come, go and pause, which KWin does not do on demand:

- ``run(action)``: run ``action`` on the server thread and wait; its messages are then in the
  client's socket.
- ``later(delay_s, action)``: run it after a delay.
- ``once(event, action)``: run it when the client's next ``event`` arrives.
- ``add`` / ``remove`` / ``pause`` / ``resume`` a device by role: ``pointer`` (absolute, also
  touch), ``keyboard`` or ``relative``. Replacements are labelled ``pointer2``, ``pointer3``, ...

``VirtualKeyboardCompositor`` offers ``zwp_virtual_keyboard_manager_v1``, which KWin does not, and
decodes what is typed through the keymap the client uploads.
"""

from __future__ import annotations

import contextlib
import ctypes
import itertools
import mmap
import os
import queue
import re
import select
import socket
import struct
import subprocess
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, ClassVar, Final

from gi.repository import Gio, GLib

if TYPE_CHECKING:
    from collections.abc import Callable, Generator

CAP_POINTER: Final = 1
CAP_POINTER_ABSOLUTE: Final = 2
CAP_KEYBOARD: Final = 4
CAP_TOUCH: Final = 8
CAP_SCROLL: Final = 16
CAP_BUTTON: Final = 32

CAPABILITIES: Final = {
    "pointer": (CAP_POINTER_ABSOLUTE, CAP_TOUCH, CAP_SCROLL, CAP_BUTTON),
    "keyboard": (CAP_KEYBOARD,),
    "relative": (CAP_POINTER, CAP_SCROLL, CAP_BUTTON),
}
_DEVICE_EVENTS: Final = {
    200: "start",
    201: "stop",
    400: "motion",
    500: "button",
    600: "scroll",
    601: "scroll_stop",
    603: "scroll_discrete",
    700: "key",
    800: "touch_down",
    801: "touch_up",
    802: "touch_motion",
}
_CLIENT_CONNECT: Final = 1
_CLIENT_DISCONNECT: Final = 2
_SEAT_BIND: Final = 3
_PONG: Final = 90

_BUS_CONFIG: Final = """\
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={path}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/>
  </policy>
</busconfig>
"""
_EIS_PATH: Final = "/org/kde/KWin/EIS/RemoteDesktop"
_EIS_XML: Final = """
<node><interface name="org.kde.KWin.EIS.RemoteDesktop">
  <method name="connectToEIS">
    <arg type="i" direction="in"/><arg type="h" direction="out"/><arg type="i" direction="out"/>
  </method>
  <method name="disconnect"><arg type="i" direction="in"/></method>
</interface></node>
"""


def _load_libeis() -> ctypes.CDLL:
    lib = ctypes.CDLL("libeis.so.1")
    ptr, u32, f64 = ctypes.c_void_p, ctypes.c_uint32, ctypes.c_double
    signatures: dict[str, tuple[Any, list[Any]]] = {
        "eis_new": (ptr, [ptr]),
        "eis_unref": (ptr, [ptr]),
        "eis_setup_backend_fd": (ctypes.c_int, [ptr]),
        "eis_backend_fd_add_client": (ctypes.c_int, [ptr]),
        "eis_get_fd": (ctypes.c_int, [ptr]),
        "eis_dispatch": (None, [ptr]),
        "eis_get_event": (ptr, [ptr]),
        "eis_event_unref": (ptr, [ptr]),
        "eis_event_get_type": (ctypes.c_int, [ptr]),
        "eis_event_get_client": (ptr, [ptr]),
        "eis_event_get_device": (ptr, [ptr]),
        "eis_event_get_time": (ctypes.c_uint64, [ptr]),
        "eis_event_button_get_button": (u32, [ptr]),
        "eis_event_button_get_is_press": (ctypes.c_bool, [ptr]),
        "eis_event_keyboard_get_key": (u32, [ptr]),
        "eis_event_keyboard_get_key_is_press": (ctypes.c_bool, [ptr]),
        "eis_event_pointer_get_absolute_x": (f64, [ptr]),
        "eis_event_pointer_get_absolute_y": (f64, [ptr]),
        "eis_event_touch_get_x": (f64, [ptr]),
        "eis_event_touch_get_y": (f64, [ptr]),
        "eis_client_ref": (ptr, [ptr]),
        "eis_client_connect": (None, [ptr]),
        "eis_client_disconnect": (None, [ptr]),
        "eis_client_new_seat": (ptr, [ptr, ctypes.c_char_p]),
        "eis_client_new_ping": (ptr, [ptr]),
        "eis_ping": (None, [ptr]),
        "eis_seat_configure_capability": (None, [ptr, ctypes.c_int]),
        "eis_seat_add": (None, [ptr]),
        "eis_seat_new_device": (ptr, [ptr]),
        "eis_device_configure_name": (None, [ptr, ctypes.c_char_p]),
        "eis_device_configure_capability": (None, [ptr, ctypes.c_int]),
        "eis_device_new_region": (ptr, [ptr]),
        "eis_region_set_size": (None, [ptr, u32, u32]),
        "eis_region_add": (None, [ptr]),
        "eis_device_new_keymap": (ptr, [ptr, ctypes.c_int, ctypes.c_int, ctypes.c_size_t]),
        "eis_keymap_add": (None, [ptr]),
        "eis_keymap_unref": (ptr, [ptr]),
        "eis_device_add": (None, [ptr]),
        "eis_device_remove": (None, [ptr]),
        "eis_device_pause": (None, [ptr]),
        "eis_device_resume": (None, [ptr]),
        "eis_device_keyboard_send_xkb_modifiers": (None, [ptr, u32, u32, u32, u32]),
    }
    for name, (result, arguments) in signatures.items():
        function = getattr(lib, name)
        function.restype, function.argtypes = result, arguments
    return lib


class _RuleNames(ctypes.Structure):
    _fields_: ClassVar = [
        (name, ctypes.c_char_p) for name in ("rules", "model", "layout", "variant", "options")
    ]


def xkb_keymap(layouts: str) -> bytes:
    """The keymap of an XKB layout list (``"us,ru"``), as KWin serializes it."""
    lib = ctypes.CDLL("libxkbcommon.so.0")
    ptr = ctypes.c_void_p
    signatures: dict[str, tuple[Any, list[Any]]] = {
        "xkb_context_new": (ptr, [ctypes.c_int]),
        "xkb_context_unref": (None, [ptr]),
        "xkb_keymap_new_from_names": (ptr, [ptr, ptr, ctypes.c_int]),
        "xkb_keymap_get_as_string": (ptr, [ptr, ctypes.c_int]),
        "xkb_keymap_unref": (None, [ptr]),
    }
    for name, (result, arguments) in signatures.items():
        function = getattr(lib, name)
        function.restype, function.argtypes = result, arguments
    context = lib.xkb_context_new(0)
    names = _RuleNames(b"evdev", b"pc105", layouts.encode(), b"", b"")
    keymap = lib.xkb_keymap_new_from_names(context, ctypes.byref(names), 0)
    assert keymap, f"no XKB keymap for {layouts!r}"
    text = lib.xkb_keymap_get_as_string(keymap, 1)
    try:
        return ctypes.string_at(text)
    finally:
        ctypes.CDLL(None).free(ptr(text))
        lib.xkb_keymap_unref(keymap)
        lib.xkb_context_unref(context)


@dataclass(frozen=True)
class Event:
    """One event: ``sent_us`` is the client's own frame timestamp, ``received_us`` the arrival."""

    name: str
    device: str
    value: tuple[float, ...]
    sent_us: int
    received_us: int


class FakeKWin:
    def __init__(self, dbus_address: str, wayland_display: str) -> None:
        self.dbus_address = dbus_address
        self.wayland_display = wayland_display
        self.capabilities = dict(CAPABILITIES)
        # The keymap of every keyboard added from now on; None sends none, which KWin never does.
        self.keymap: bytes | None = xkb_keymap("us")
        # What the client gets once it bound the seat; tests replace it to break the handshake.
        self.on_bind: Callable[[], None] = self.add_all
        # A descriptor handed out instead of an EIS socket.
        self.broken_fd: int | None = None
        self.cookies: list[int] = []
        self.dbus_disconnects: list[int] = []
        self.client_disconnects = 0
        self.pongs = 0
        self._events: list[Event] = []
        self._lib = _load_libeis()
        self._eis = self._lib.eis_new(None)
        assert self._eis and self._lib.eis_setup_backend_fd(self._eis) == 0
        self._client: int | None = None
        self._seat: int | None = None
        self._labels: dict[int, str] = {}
        self._current: dict[str, int] = {}
        self._made: dict[str, int] = {}
        self._hooks: dict[str, Callable[[], None]] = {}
        self._timers: list[tuple[float, Callable[[], None]]] = []
        self._calls: queue.SimpleQueue[Callable[[], None]] = queue.SimpleQueue()
        self._failure: BaseException | None = None
        self._stopping = threading.Event()
        self._ready = threading.Event()
        self._thread = threading.Thread(target=self._serve, name="fake-kwin", daemon=True)
        self._thread.start()
        assert self._ready.wait(10), "the fake KWin never got its bus name"
        self.check()

    # -- script (test thread) ----------------------------------------------

    def run(self, action: Callable[[], object]) -> None:
        done = threading.Event()

        def call() -> None:
            action()
            done.set()

        self._calls.put(call)
        finished = done.wait(5)
        self.check()
        assert finished, "the fake KWin did not run the action"

    def once(self, event: str, action: Callable[[], None]) -> None:
        self._hooks[event] = action

    def events(self, *names: str) -> list[Event]:
        """Events so far without the emulation markers, or only those called ``names``."""
        self.run(lambda: None)
        wanted = names or tuple(n for n in _DEVICE_EVENTS.values() if n not in {"start", "stop"})
        return [event for event in self._events if event.name in wanted]

    def forget(self) -> None:
        self.run(self._events.clear)

    def wait_for(self, predicate: Callable[[], bool], what: str, timeout_s: float = 5.0) -> None:
        deadline = time.monotonic() + timeout_s
        while not predicate():
            self.check()
            assert time.monotonic() < deadline, f"timed out waiting for {what}"
            time.sleep(0.01)

    def check(self) -> None:
        if self._failure is not None:
            raise self._failure

    def close(self) -> None:
        self._stopping.set()
        self._thread.join(10)
        assert not self._thread.is_alive()
        self._lib.eis_unref(self._eis)
        self.check()

    # -- actions (server thread) -------------------------------------------

    def later(self, delay_s: float, action: Callable[[], None]) -> None:
        self._timers.append((time.monotonic() + delay_s, action))

    def add(self, role: str) -> None:
        lib = self._lib
        device = lib.eis_seat_new_device(self._seat)
        lib.eis_device_configure_name(device, role.encode())
        for capability in self.capabilities[role]:
            lib.eis_device_configure_capability(device, capability)
        if role == "pointer":
            region = lib.eis_device_new_region(device)
            lib.eis_region_set_size(region, 1280, 800)
            lib.eis_region_add(region)
        if role == "keyboard" and self.keymap is not None:
            with tempfile.TemporaryFile() as file:
                file.write(self.keymap)
                file.flush()
                # 1 is the XKB keymap type. libeis duplicates the descriptor.
                keymap = lib.eis_device_new_keymap(device, 1, file.fileno(), len(self.keymap))
                lib.eis_keymap_add(keymap)
                lib.eis_keymap_unref(keymap)
        self._made[role] = self._made.get(role, 0) + 1
        self._labels[device] = role + (str(self._made[role]) if self._made[role] > 1 else "")
        self._current[role] = device
        lib.eis_device_add(device)
        lib.eis_device_resume(device)

    def add_all(self) -> None:
        for role in ("pointer", "keyboard", "relative"):
            self.add(role)

    def remove(self, role: str) -> None:
        self._lib.eis_device_remove(self._current.pop(role))

    def replace(self, role: str) -> None:
        self.remove(role)
        self.add(role)

    def pause(self, role: str) -> None:
        self._lib.eis_device_pause(self._current[role])

    def resume(self, role: str) -> None:
        self._lib.eis_device_resume(self._current[role])

    def send_modifiers(self) -> None:
        self._lib.eis_device_keyboard_send_xkb_modifiers(self._current["keyboard"], 1, 0, 2, 0)

    def ping(self) -> None:
        self._lib.eis_ping(self._lib.eis_client_new_ping(self._client))

    def disconnect(self) -> None:
        self._lib.eis_client_disconnect(self._client)

    # -- server thread -----------------------------------------------------

    def _serve(self) -> None:
        context = GLib.MainContext.new()
        context.push_thread_default()
        connection = None
        try:
            flags = Gio.DBusConnectionFlags
            connection = Gio.DBusConnection.new_for_address_sync(
                self.dbus_address,
                flags.AUTHENTICATION_CLIENT | flags.MESSAGE_BUS_CONNECTION,
                None,
                None,
            )
            interface = Gio.DBusNodeInfo.new_for_xml(_EIS_XML).interfaces[0]
            connection.register_object(_EIS_PATH, interface, self._on_dbus_call, None, None)
            connection.call_sync(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                GLib.Variant("(su)", ("org.kde.KWin", 0)),
                None,
                Gio.DBusCallFlags.NONE,
                5000,
                None,
            )
            self._ready.set()
            while not self._stopping.is_set():
                self._step(context)
        except BaseException as exc:
            self._failure = exc
            self._ready.set()
        finally:
            if connection is not None:
                connection.close_sync(None)
            context.pop_thread_default()

    def _step(self, context: GLib.MainContext) -> None:
        # Taken before the dispatch, so a call sees everything the client sent before it was made.
        calls = [self._calls.get() for _ in range(self._calls.qsize())]
        select.select([self._lib.eis_get_fd(self._eis)], [], [], 0.002)
        self._lib.eis_dispatch(self._eis)
        while event := self._lib.eis_get_event(self._eis):
            self._on_event(event)
            self._lib.eis_event_unref(event)
        while context.iteration(False):
            pass
        now = time.monotonic()
        due = [action for at, action in self._timers if at <= now]
        self._timers = [timer for timer in self._timers if timer[0] > now]
        for action in due:
            action()
        for call in calls:
            call()

    def _on_event(self, event: int) -> None:
        lib = self._lib
        kind = lib.eis_event_get_type(event)
        if kind == _CLIENT_CONNECT:
            self._client = lib.eis_client_ref(lib.eis_event_get_client(event))
            lib.eis_client_connect(self._client)
            self._seat = lib.eis_client_new_seat(self._client, b"seat")
            for capability in sorted({c for caps in CAPABILITIES.values() for c in caps}):
                lib.eis_seat_configure_capability(self._seat, capability)
            lib.eis_seat_add(self._seat)
        elif kind == _CLIENT_DISCONNECT:
            self.client_disconnects += 1
        elif kind == _SEAT_BIND:
            # An empty bind is the client letting go of the seat while it disconnects.
            if not self._made:
                self.on_bind()
        elif kind == _PONG:
            self.pongs += 1
        elif name := _DEVICE_EVENTS.get(kind):
            self._events.append(
                Event(
                    name,
                    self._labels[lib.eis_event_get_device(event)],
                    self._value(name, event),
                    lib.eis_event_get_time(event) if name not in {"start", "stop"} else 0,
                    time.monotonic_ns() // 1000,
                )
            )
            if hook := self._hooks.pop(name, None):
                hook()

    def _value(self, name: str, event: int) -> tuple[float, ...]:
        lib = self._lib
        if name == "key":
            press = lib.eis_event_keyboard_get_key_is_press(event)
            return lib.eis_event_keyboard_get_key(event), int(press)
        if name == "button":
            press = lib.eis_event_button_get_is_press(event)
            return lib.eis_event_button_get_button(event), int(press)
        if name == "motion":
            x = lib.eis_event_pointer_get_absolute_x(event)
            return x, lib.eis_event_pointer_get_absolute_y(event)
        if name in {"touch_down", "touch_motion"}:
            return lib.eis_event_touch_get_x(event), lib.eis_event_touch_get_y(event)
        return ()

    def _on_dbus_call(self, *arguments: Any) -> None:
        method, parameters, invocation = arguments[4:7]
        if method == "disconnect":
            self.dbus_disconnects.append(parameters.unpack()[0])
            invocation.return_value(None)
            return
        fd = self.broken_fd
        if fd is None:
            fd = self._lib.eis_backend_fd_add_client(self._eis)
        fds = Gio.UnixFDList.new()
        index = fds.append(fd)  # duplicates it
        os.close(fd)
        self.cookies.append(41 + len(self.cookies))
        reply = GLib.Variant("(hi)", (index, self.cookies[-1]))
        invocation.return_value_with_unix_fd_list(reply, fds)


@contextlib.contextmanager
def private_bus() -> Generator[str]:
    """A session bus that activates nothing, so only the fake answers."""
    with tempfile.TemporaryDirectory(prefix="fake-kwin-bus-") as directory:
        path = Path(directory) / "bus"
        config = Path(directory) / "bus.conf"
        config.write_text(_BUS_CONFIG.format(path=path), encoding="utf-8")
        daemon = subprocess.Popen(
            ["dbus-daemon", f"--config-file={config}", "--nofork", "--print-address=1"],
            stdout=subprocess.PIPE,
        )
        try:
            assert daemon.stdout is not None
            address = daemon.stdout.readline().decode().strip()
            assert address, "dbus-daemon did not start"
            yield address
        finally:
            daemon.terminate()
            daemon.wait(5)
            if daemon.stdout is not None:
                daemon.stdout.close()


@contextlib.contextmanager
def fake_kwin(wayland_display: str | None = None) -> Generator[FakeKWin]:
    """A ``FakeKWin``; without ``wayland_display``, a socket that only accepts connections."""
    with (
        tempfile.TemporaryDirectory(prefix="fake-kwin-") as directory,
        socket.socket(socket.AF_UNIX) as listener,
        private_bus() as address,
    ):
        if wayland_display is None:
            wayland_display = f"{directory}/wayland"
            listener.bind(wayland_display)
            listener.listen(16)
        kwin = FakeKWin(address, wayland_display)
        try:
            yield kwin
        finally:
            kwin.close()


_NAMED_SYMBOLS: Final = {"Return": "\n", "Tab": "\t", "Escape": "\x1b"}


class VirtualKeyboardCompositor:
    """Just enough Wayland for a virtual-keyboard client; ``typed`` is the decoded text."""

    _GLOBALS: Final = ("wl_seat", "zwp_virtual_keyboard_manager_v1")

    def __init__(self, path: Path) -> None:
        self.display = str(path)
        self.typed = ""
        self._pressed: set[int] = set()
        self._listener = socket.socket(socket.AF_UNIX)
        self._listener.bind(self.display)
        self._listener.listen(16)
        self._failures: list[BaseException] = []
        self._thread = threading.Thread(target=self._accept, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._listener.shutdown(socket.SHUT_RDWR)
        self._thread.join(10)
        self._listener.close()
        assert not self._thread.is_alive()
        assert not self._failures, self._failures
        assert not self._pressed, f"keys left pressed: {self._pressed}"

    def _accept(self) -> None:
        while True:
            try:
                peer, _ = self._listener.accept()
            except OSError:
                return
            with peer:
                try:
                    self._serve(peer)
                except ConnectionError:
                    continue
                except BaseException as exc:
                    self._failures.append(exc)

    def _serve(self, peer: socket.socket) -> None:
        objects = {1: "wl_display"}
        keymap: dict[int, str] = {}
        serial = itertools.count(1)
        data, fds = b"", []
        while True:
            chunk, received, _, _ = socket.recv_fds(peer, 65536, 8)
            if not chunk:
                return
            data += chunk
            fds += received
            while len(data) >= 8:
                target, header = struct.unpack_from("=II", data)
                size = header >> 16
                if len(data) < size:
                    break
                body, data = data[8:size], data[size:]
                words = struct.unpack(f"={len(body) // 4}I", body)
                match objects[target], header & 0xFFFF:
                    case "wl_display", 0:
                        peer.sendall(struct.pack("=III", words[0], 12 << 16, next(serial)))
                        peer.sendall(struct.pack("=III", 1, 12 << 16 | 1, words[0]))
                    case "wl_display", 1:
                        objects[words[0]] = "wl_registry"
                        for name, interface in enumerate(self._GLOBALS, 1):
                            text = interface.encode() + b"\0"
                            text += b"\0" * (-len(text) % 4)
                            length = len(interface) + 1
                            peer.sendall(
                                struct.pack("=IIII", words[0], (20 + len(text)) << 16, name, length)
                                + text
                                + struct.pack("=I", 1)
                            )
                    case "wl_registry", 0:
                        objects[words[-1]] = self._GLOBALS[words[0] - 1]
                    case "zwp_virtual_keyboard_manager_v1", 0:
                        objects[words[1]] = "zwp_virtual_keyboard_v1"
                    case "zwp_virtual_keyboard_v1", 0:
                        assert not self._pressed, "the keymap changed while a key was down"
                        keymap = self._read_keymap(fds.pop(0), words[-1])
                    case "zwp_virtual_keyboard_v1", 1:
                        _, key, state = words
                        if state:
                            self._pressed.add(key)
                            self.typed += keymap[key]
                        else:
                            self._pressed.remove(key)
                    case "zwp_virtual_keyboard_v1", (2 | 3):
                        pass
                    case request:
                        raise AssertionError(f"unexpected request {request}")

    @staticmethod
    def _read_keymap(fd: int, size: int) -> dict[int, str]:
        """Evdev key -> character, from the uploaded XKB keymap."""
        try:
            with mmap.mmap(fd, size, mmap.MAP_PRIVATE, mmap.PROT_READ) as mapped:
                text = mapped[:].rstrip(b"\0").decode()
        finally:
            os.close(fd)
        codes = {name: int(code) for name, code in re.findall(r"<(\w+)>\s*=\s*(\d+);", text)}
        symbols = re.findall(r"key\s*<(\w+)>\s*\{\s*\[\s*(\w+)\s*\]", text)
        return {
            codes[name] - 8: _NAMED_SYMBOLS.get(symbol) or chr(int(symbol.removeprefix("U"), 16))
            for name, symbol in symbols
        }
