"""Capture failures, layouts and timing, provoked from outside the binary.

``KWinProxy`` puts a second session bus between the binary and a real KWin. It forwards input,
accessibility and every script to that KWin, but answers ScreenShot2 itself and can report any
output layout. So a capture can fail, or the layout change, at an exact point of a burst.
"""

from __future__ import annotations

import json
import os
import re
import signal
import stat
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest
from _asserts import frame_png, has_kcalc_binary
from gi.repository import Gio, GLib
from mcp_harness import ScriptedUser, running_mcp_server
from PIL import Image
from probe_session import PROBE_APP, PROBE_COMMAND, probe_env
from session_harness import live_kwin
from visual_harness import nested_visual_kwin, unrelated_x_display

from driver.models import Capture, Locator, Point, StrictAddr, Wait, WindowCloseResult

if TYPE_CHECKING:
    from collections.abc import Callable, Iterator

    from session_harness import LiveKWin

    from driver.core import AutomationEngine
    from driver.models import Frame, SessionInfo

type Layout = tuple[tuple[tuple[str, float, float, float, float, float], ...], tuple[int, ...]]

# name, x, y, width, height, scale of each output; then the workspace rectangle.
# Layouts as KWin 6.3.6 reported them in the native QEMU QA.
NEGATIVE_MIXED: Layout = (
    (
        ("Virtual-0", 0.0, 0.0, 1324.0, 745.0, 1.45),
        ("Virtual-1", -1920.0, 0.0, 1920.0, 1080.0, 1.0),
    ),
    (-1920, 0, 3244, 1080),
)
NEGATIVE_UNIFORM: Layout = (
    (
        ("Virtual-0", 0.0, 0.0, 1920.0, 1080.0, 1.0),
        ("Virtual-1", -1920.0, 0.0, 1920.0, 1080.0, 1.0),
    ),
    (-1920, 0, 3840, 1080),
)
MIXED_NONNEGATIVE: Layout = (
    (("Virtual-0", 0.0, 0.0, 1324.0, 745.0, 1.45), ("Virtual-1", 1325.0, 0.0, 1920.0, 1080.0, 1.0)),
    (0, 0, 3245, 1080),
)
SINGLE: Layout = ((("Virtual-0", 0.0, 0.0, 1920.0, 1080.0, 1.0),), (0, 0, 1920, 1080))
SMALL: Layout = ((("Virtual-0", 0.0, 0.0, 64.0, 64.0, 1.0),), (0, 0, 64, 64))
UNEVEN: Layout = (
    (("Virtual-0", 0.0, 0.0, 100.0, 80.0, 1.0), ("Virtual-1", 100.0, 0.0, 100.0, 56.0, 1.0)),
    (0, 0, 200, 80),
)
SESSION: Layout = ((("Virtual-0", 0.0, 0.0, 1280.0, 800.0, 1.0),), (0, 0, 1280, 800))
RESCALED: Layout = ((("Virtual-0", 0.0, 0.0, 1024.0, 640.0, 1.25),), (0, 0, 1024, 640))

BURST_TARGET = Point(x=10, y=10)
WARNING_PREFIX = "frame capture failed after the action: "
QT_ACCESSIBILITY_ENV = {"QT_ACCESSIBILITY": "1", "QT_LINUX_ACCESSIBILITY_ALWAYS_ON": "1"}

_INTERFACES = """<node>
<interface name="org.kde.kwin.Scripting">
  <method name="loadScript"><arg type="s" direction="in"/><arg type="i" direction="out"/></method>
  <method name="start"/>
  <method name="unloadScript"><arg type="s" direction="in"/><arg type="b" direction="out"/></method>
</interface>
<interface name="org.kde.KWin.EIS.RemoteDesktop">
  <method name="connectToEIS"><arg type="i" direction="in"/>
    <arg type="h" direction="out"/><arg type="i" direction="out"/></method>
  <method name="disconnect"><arg type="i" direction="in"/></method>
</interface>
<interface name="org.kde.KWin.ScreenShot2">
  <method name="CaptureWorkspace"><arg type="a{sv}" direction="in"/><arg type="h" direction="in"/>
    <arg type="a{sv}" direction="out"/></method>
</interface>
<interface name="org.a11y.Bus">
  <method name="GetAddress"><arg type="s" direction="out"/></method>
</interface>
<interface name="org.freedesktop.DBus.Properties">
  <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/>
    <arg type="v" direction="out"/></method>
  <method name="Set"><arg type="s" direction="in"/><arg type="s" direction="in"/>
    <arg type="v" direction="in"/></method>
</interface>
</node>"""
_PATHS = {
    "/Scripting": ("org.kde.KWin", ("org.kde.kwin.Scripting",)),
    "/org/kde/KWin/EIS/RemoteDesktop": ("org.kde.KWin", ("org.kde.KWin.EIS.RemoteDesktop",)),
    "/org/kde/KWin/ScreenShot2": ("org.kde.KWin", ("org.kde.KWin.ScreenShot2",)),
    "/org/a11y/bus": ("org.a11y.Bus", ("org.a11y.Bus", "org.freedesktop.DBus.Properties")),
}
_CALL_TIMEOUT_MS = 10_000


class KWinProxy:
    """A bus whose ``org.kde.KWin`` is this object, backed by the KWin on ``upstream``."""

    def __init__(self, upstream: str) -> None:
        self._upstream = upstream
        self._context = GLib.MainContext()
        self._loop = GLib.MainLoop.new(self._context, False)
        self._ready = threading.Event()
        self._error: Exception | None = None
        self._script = ""
        self._held: list[int] = []
        self._reset()
        self._daemon = subprocess.Popen(
            ["dbus-daemon", "--session", "--nofork", "--nopidfile", "--print-address"],
            stdout=subprocess.PIPE,
            text=True,
        )
        assert self._daemon.stdout is not None
        self.address = self._daemon.stdout.readline().strip()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()
        assert self._ready.wait(15), "the proxy did not start"
        if self._error is not None:
            self.close()
            raise self._error

    def _reset(self) -> None:
        # None forwards the layout query to the real KWin as well.
        self.layout: Layout | None = None
        # Called with the number of the request, from 1; an exception becomes the D-Bus error.
        self.on_capture: Callable[[int], None] = _screenshot2_unavailable
        self.on_layout: Callable[[int], None] = lambda _number: None
        # Keep a copy of each capture's pipe open, as a process that inherited it would.
        self.hold_pipe = False
        for descriptor in self._held:
            os.close(descriptor)
        self._held.clear()
        self.captures: list[float] = []
        self.layout_reads = 0

    def _run(self) -> None:
        self._context.push_thread_default()
        try:
            self._real = self._connect(self._upstream)
            self._bus = self._connect(self.address)
            interfaces = {i.name: i for i in Gio.DBusNodeInfo.new_for_xml(_INTERFACES).interfaces}
            for path, (_, names) in _PATHS.items():
                for name in names:
                    self._bus.register_object(path, interfaces[name], self._on_call, None, None)
            for name in ("org.kde.KWin", "org.a11y.Bus"):
                self._own(self._bus, name)
        except Exception as error:
            self._error = error
        self._ready.set()
        if self._error is None:
            self._loop.run()

    @staticmethod
    def _connect(address: str) -> Gio.DBusConnection:
        flags = (
            Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
            | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION
        )
        return Gio.DBusConnection.new_for_address_sync(address, flags, None, None)

    @staticmethod
    def _own(bus: Gio.DBusConnection, name: str) -> None:
        arguments = GLib.Variant("(su)", (name, 4))
        reply = bus.call_sync(
            *("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus"),
            *("RequestName", arguments, None, Gio.DBusCallFlags.NONE, _CALL_TIMEOUT_MS, None),
        )
        assert reply.unpack() == (1,), name

    def _on_call(self, *call: Any) -> None:
        _, _, path, interface, method, arguments, invocation = call
        try:
            if method == "CaptureWorkspace":
                self._capture(invocation)
            elif method == "loadScript":
                invocation.return_value(self._load(path, interface, arguments))
            elif method == "start" and self._script:
                self._report_layout()
                invocation.return_value(None)
            elif method == "unloadScript" and self._script:
                self._script = ""
                invocation.return_value(GLib.Variant("(b)", (True,)))
            else:
                self._forward(invocation, path, interface, method, arguments)
        except Exception as error:
            message = error.message if isinstance(error, GLib.Error) else str(error)
            invocation.return_dbus_error("org.kde.KWin.ProxyError", message)

    def _forward(self, invocation: Any, *call: Any) -> None:
        path, interface, method, arguments = call
        reply, descriptors = self._real.call_with_unix_fd_list_sync(
            *(_PATHS[path][0], path, interface, method, arguments, None),
            *(Gio.DBusCallFlags.NONE, _CALL_TIMEOUT_MS, None, None),
        )
        invocation.return_value_with_unix_fd_list(reply, descriptors)

    def _load(self, path: str, interface: str, arguments: Any) -> Any:
        source = Path(arguments.unpack()[0]).read_text(encoding="utf-8")
        found = re.search(r'callDBus\("([^"]+)", "([^"]+)"', source)
        assert found is not None, source
        sink, sink_path = found.groups()
        if "workspace.screens" in source and self.layout is not None:
            self._script = source
            self._sink = (sink, sink_path)
            return GLib.Variant("(i)", (0,))
        # The script reports on the real bus: be its sink there and pass the report on.
        self._own(self._real, sink)
        xml = (
            f'<node><interface name="{sink}"><method name="Report">'
            '<arg type="s" direction="in"/></method></interface></node>'
        )

        def relay(*report: Any) -> None:
            self._report(sink, sink_path, report[5].unpack()[0])
            report[6].return_value(None)

        sink_interface = Gio.DBusNodeInfo.new_for_xml(xml).interfaces[0]
        self._real.register_object(sink_path, sink_interface, relay, None, None)
        return self._real.call_sync(
            *("org.kde.KWin", path, interface, "loadScript", arguments, None),
            *(Gio.DBusCallFlags.NONE, _CALL_TIMEOUT_MS, None),
        )

    def _report(self, sink: str, path: str, payload: str) -> None:
        self._bus.call(
            *(sink, path, sink, "Report", GLib.Variant("(s)", (payload,)), None),
            *(Gio.DBusCallFlags.NONE, _CALL_TIMEOUT_MS, None, None),
        )

    def _report_layout(self) -> None:
        self.layout_reads += 1
        self.on_layout(self.layout_reads)
        assert self.layout is not None
        outputs, virtual = self.layout
        screens = [
            {"name": name, "scale": scale, "geometry": geometry}
            for name, *geometry, scale in outputs
        ]
        self._report(*self._sink, json.dumps({"screens": screens, "virtual": virtual}))

    def _capture(self, invocation: Any) -> None:
        self.captures.append(time.monotonic())
        self.on_capture(len(self.captures))
        _, (_, _, width, height) = self.layout or SESSION
        descriptor = invocation.get_message().get_unix_fd_list().get(0)
        if self.hold_pipe:
            self._held.append(os.dup(descriptor))
        with os.fdopen(descriptor, "wb") as pipe:
            pipe.write(b"\x9f\x5f\x1f\xff" * (width * height))
        fields = {"width": width, "height": height, "stride": width * 4, "format": 4}
        values = {key: GLib.Variant("u", value) for key, value in fields.items()}
        values["scale"] = GLib.Variant("d", 1.0)
        invocation.return_value(GLib.Variant("(a{sv})", (values,)))

    def close(self) -> None:
        self._loop.quit()
        self._thread.join(10)
        self._daemon.kill()
        self._daemon.wait()
        assert self._daemon.stdout is not None
        self._daemon.stdout.close()


def _screenshot2_unavailable(_number: int) -> None:
    msg = "ScreenShot2 unavailable in this test"
    raise RuntimeError(msg)


@pytest.fixture(scope="module")
def compositor() -> Iterator[LiveKWin]:
    with live_kwin() as live:
        yield live


@pytest.fixture(scope="module")
def shared_proxy(compositor: LiveKWin) -> Iterator[KWinProxy]:
    proxy = KWinProxy(compositor.dbus_address)
    yield proxy
    proxy.close()


@pytest.fixture
def proxy(shared_proxy: KWinProxy) -> Iterator[KWinProxy]:
    yield shared_proxy
    shared_proxy._reset()


# Stand-in for the spectacle binary. ``--version`` prints the configured version; a capture
# either aborts like Spectacle 6.3.5 did on the negative mixed layout, or writes a canvas of the
# configured device size whose listed device rectangles are painted (the rest stays transparent,
# as Spectacle leaves clipped screens).
_FAKE_SPECTACLE = """\
import json, os, sys
from pathlib import Path
here = Path(__file__).parent
with open(here / "calls.jsonl", "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\\n")
config = json.loads((here / "config.json").read_text())
if sys.argv[1:] == ["--version"]:
    print("spectacle " + config["version"])
    sys.exit(0)
if config["canvas"] is None:
    sys.stderr.write("terminate called after throwing an instance of 'cv::Exception'\\n")
    sys.stderr.flush()
    os.abort()
from PIL import Image, ImageDraw
image = Image.new("RGBA", tuple(config["canvas"]), (0, 0, 0, 0))
draw = ImageDraw.Draw(image)
for x, y, w, h in config["drawn"]:
    draw.rectangle((x, y, x + w - 1, y + h - 1), fill=(31, 95, 159, 255))
image.save(sys.argv[sys.argv.index("-o") + 1], "PNG")
"""


class Spectacle:
    """Recording stand-in ``spectacle``, first on ``PATH``."""

    def __init__(self, directory: Path) -> None:
        self._directory = directory
        directory.mkdir()
        executable = directory / "spectacle"
        executable.write_text(f"#!{sys.executable}\n{_FAKE_SPECTACLE}")
        executable.chmod(executable.stat().st_mode | stat.S_IXUSR)
        (directory / "calls.jsonl").touch()
        self.configure("6.3.5", canvas=None)

    def configure(
        self,
        version: str,
        canvas: tuple[int, int] | None,
        drawn: tuple[tuple[int, int, int, int], ...] = (),
    ) -> None:
        config = {"version": version, "canvas": canvas, "drawn": drawn}
        (self._directory / "config.json").write_text(json.dumps(config))

    def _calls(self) -> list[list[str]]:
        return [json.loads(line) for line in (self._directory / "calls.jsonl").open()]

    def captures(self) -> list[list[str]]:
        return [argv for argv in self._calls() if argv != ["--version"]]

    def version_probes(self) -> int:
        return self._calls().count(["--version"])


@pytest.fixture
def spectacle(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Spectacle:
    stand_in = Spectacle(tmp_path / "bin")
    monkeypatch.setenv("PATH", f"{tmp_path / 'bin'}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.delenv("AGENT_KWIN_X11_SCREENSHOT", raising=False)
    return stand_in


@pytest.fixture
def session(
    engine: AutomationEngine, compositor: LiveKWin, proxy: KWinProxy, spectacle: Spectacle
) -> SessionInfo:
    """A session on the proxy, with the stand-in Spectacle on ``PATH``."""
    del spectacle
    info = engine.session_connect(
        dbus_address=proxy.address, wayland_display=compositor.wayland_display
    )
    assert info.input_backend == "eis", info
    return info


def _pngs(session: SessionInfo) -> list[Path]:
    """Every PNG in the session's directory, private attempts included."""
    return sorted(Path(session.artifacts_dir).rglob("*.png"))


def _capture(engine: AutomationEngine, kind: str) -> Frame:
    if kind == "screenshot":
        return engine.screen_capture(max_edge=0)
    result = engine.pointer_move(BURST_TARGET, capture=Capture(delays_ms=[0], max_edge=0))
    assert result.warnings == [], result
    [frame] = result.frames
    assert frame.delay_ms == 0, frame
    return frame


def _capture_failure(engine: AutomationEngine, kind: str) -> str:
    if kind == "screenshot":
        with pytest.raises(RuntimeError) as failure:
            engine.screen_capture(max_edge=0)
        return str(failure.value)
    # The action committed, so a capture failure is a warning, not an error.
    result = engine.pointer_move(BURST_TARGET, capture=Capture(delays_ms=[0], max_edge=0))
    assert result.at == BURST_TARGET, result
    assert result.frames == [], result
    [warning] = result.warnings
    assert warning.startswith(WARNING_PREFIX), warning
    return warning


def _assert_spectacle_frame(
    frame: Frame,
    virtual: tuple[int, ...],
    coverage: str,
    captured: tuple[tuple[int, int, int, int], ...] = (),
) -> None:
    """The frame is Spectacle's, mapped 1:1 onto ``virtual`` with ``coverage``."""
    x, y, width, height = virtual
    space = frame.coordinate_space
    assert space.startswith(
        f"Coordinate space: logical; origin ({x}, {y}); size {width}x{height}; backend spectacle"
    ), space
    assert f"; coverage {coverage}" in space, space
    assert frame.coverage == coverage, frame
    assert frame.mapping is not None, frame
    assert (frame.mapping.origin.x, frame.mapping.origin.y) == (x, y), frame
    assert frame.mapping.scale == 1.0, frame
    assert (frame.width, frame.height) == (width, height), frame
    if coverage == "partial":
        regions = ", ".join(f"({x}, {y}, {w}x{h})" for x, y, w, h in captured)
        assert f"(captured {regions}; other pixels are transparent)" in space, space
    with Image.open(frame_png(frame)) as image:
        assert image.size == (width, height), image.size


KINDS = pytest.mark.parametrize("kind", ["screenshot", "burst"])


@pytest.mark.skipif(os.geteuid() == 0, reason="root ignores directory permissions")
def test_a_frame_that_cannot_be_written_ends_the_burst(
    engine: AutomationEngine, session: SessionInfo, proxy: KWinProxy, spectacle: Spectacle
) -> None:
    """Spectacle could not write its image either, and may take minutes to say so."""
    locked: list[Path] = []

    def lock(number: int) -> None:
        if number == 2:
            locked.extend(path.parent for path in _pngs(session))
            locked[0].chmod(0o500)

    proxy.layout = SMALL
    proxy.on_capture = lock
    try:
        capture = Capture(delays_ms=[0, 10], max_edge=0)
        result = engine.pointer_move(BURST_TARGET, capture=capture)
    finally:
        for directory in locked:
            directory.chmod(0o700)

    assert result.frames == [], result
    [warning] = result.warnings
    assert warning.startswith(f"{WARNING_PREFIX}[Errno 13] Permission denied: "), warning
    assert spectacle.captures() == []


def test_a_frame_is_used_although_its_pipe_stays_open(
    engine: AutomationEngine, session: SessionInfo, proxy: KWinProxy, spectacle: Spectacle
) -> None:
    proxy.layout = SMALL
    proxy.on_capture = lambda _number: None
    proxy.hold_pipe = True

    with Image.open(_capture(engine, "screenshot").path) as image:
        assert image.convert("RGB").getpixel((5, 5)) == (31, 95, 159)

    assert spectacle.captures() == []
    assert len(_pngs(session)) == 1


@pytest.mark.qa("QA-CAP-007")
@pytest.mark.qa("QA-CAP-005")
@KINDS
# 24.x are Gear-numbered releases (Spectacle moved to Plasma numbering with 6.3); they all
# predate the QPainter compositor even though 24 > 6.
@pytest.mark.parametrize(
    "version", ["6.3.5", "6.4.3", "6.7.5", "24.08.3", "24.12.3", "not-a-version"]
)
def test_a_layout_spectacle_cannot_compose_is_refused(
    engine: AutomationEngine,
    session: SessionInfo,
    proxy: KWinProxy,
    spectacle: Spectacle,
    kind: str,
    version: str,
) -> None:
    """Spectacle before 6.7.90 aborts on this layout, so it never starts a capture."""
    proxy.layout = NEGATIVE_MIXED
    spectacle.configure(version, canvas=None)

    message = _capture_failure(engine, kind)

    assert spectacle.captures() == []
    assert spectacle.version_probes() == 1
    for part in ("ScreenShot2", "Spectacle", "Virtual-1"):
        assert part in message, message
    assert _pngs(session) == []


@pytest.mark.qa("QA-CAP-005")
@KINDS
@pytest.mark.parametrize(
    ("version", "layout", "canvas", "drawn", "coverage", "captured"),
    [
        # From 6.7.90 Spectacle clips such screens cleanly.
        # canvas = round(3244) * ceil(1.45); Virtual-0 is drawn at its logical origin * 2.
        pytest.param(
            *("6.7.90", NEGATIVE_MIXED, (6488, 2160), ((0, 0, 2648, 1490),)),
            *("partial", ((0, 0, 1324, 745),)),
            id="qpainter-negative-mixed",
        ),
        pytest.param(
            *("6.3.5", MIXED_NONNEGATIVE, (6490, 2160)),
            *(((0, 0, 2648, 1490), (2650, 0, 3840, 2160)), "full", ()),
            id="mixed-nonnegative",
        ),
        pytest.param(
            *("6.3.5", NEGATIVE_UNIFORM, (3840, 1080), ((0, 0, 1920, 1080),)),
            *("partial", ((0, 0, 1920, 1080),)),
            id="negative-uniform",
        ),
        pytest.param(
            *("6.3.5", SINGLE, (1920, 1080), ((0, 0, 1920, 1080),), "full", ()),
            id="single-output",
        ),
    ],
)
def test_layouts_spectacle_composes_are_captured(
    engine: AutomationEngine,
    session: SessionInfo,
    proxy: KWinProxy,
    spectacle: Spectacle,
    kind: str,
    version: str,
    layout: Layout,
    canvas: tuple[int, int],
    drawn: tuple[tuple[int, int, int, int], ...],
    coverage: str,
    captured: tuple[tuple[int, int, int, int], ...],
) -> None:
    del session
    proxy.layout = layout
    spectacle.configure(version, canvas, drawn)

    frame = _capture(engine, kind)

    assert len(spectacle.captures()) == 1
    _assert_spectacle_frame(frame, layout[1], coverage, captured)


@pytest.mark.qa("QA-CAP-005")
def test_a_burst_reads_the_spectacle_version_once(
    engine: AutomationEngine, session: SessionInfo, proxy: KWinProxy, spectacle: Spectacle
) -> None:
    del session
    proxy.layout = NEGATIVE_MIXED
    spectacle.configure("6.7.90", (6488, 2160), ((0, 0, 2648, 1490),))

    result = engine.pointer_move(BURST_TARGET, capture=Capture(delays_ms=[0, 10, 20], max_edge=0))

    assert result.warnings == [], result
    assert [frame.delay_ms for frame in result.frames] == [0, 10, 20], result
    assert len(spectacle.captures()) == 3
    assert spectacle.version_probes() == 1


@KINDS
def test_the_gap_beside_a_shorter_output_is_transparent(
    engine: AutomationEngine, session: SessionInfo, proxy: KWinProxy, kind: str
) -> None:
    """ScreenShot2 fills the whole workspace; only pixels of an output may stay opaque."""
    del session
    proxy.layout = UNEVEN
    proxy.on_capture = lambda _number: None

    frame = _capture(engine, kind)

    assert (frame.width, frame.height) == (200, 80), frame
    assert frame.mapping is not None and frame.mapping.origin == Point(x=0, y=0), frame
    # Every output was captured whole, so the gap does not make the coverage partial.
    assert frame.coverage == "full", frame
    with Image.open(frame_png(frame)) as image:
        assert image.mode == "RGBA"
        alpha = image.getchannel("A")
    expected = Image.new("L", (200, 80), 255)
    expected.paste(0, (100, 56, 200, 80))
    assert alpha.tobytes() == expected.tobytes()


@pytest.mark.qa("QA-CAP-005")
def test_spectacle_replaces_a_failing_screenshot2(
    engine: AutomationEngine, session: SessionInfo, proxy: KWinProxy, spectacle: Spectacle
) -> None:
    """On the layout the real KWin reports, a refused ScreenShot2 request starts Spectacle."""
    assert proxy.layout is None
    spectacle.configure("6.3.5", (1280, 800), ((0, 0, 1280, 800),))

    frame = engine.screen_capture(max_edge=0)

    assert len(proxy.captures) == 1
    [argv] = spectacle.captures()
    assert argv[:4] == ["-b", "-f", "-n", "-o"], argv
    # Spectacle writes into a private directory inside the session's screenshot directory;
    # only the finished capture is published.
    assert Path(argv[4]).parent.parent == Path(session.artifacts_dir), argv
    assert _pngs(session) == [Path(frame.path)]
    _assert_spectacle_frame(frame, (0, 0, 1280, 800), "full")
    lines = frame.render().splitlines()
    assert lines[0] == f"Screenshot saved: {frame.path} ({frame.size_kb:.1f} KB)", lines


@pytest.fixture
def kcalc(engine: AutomationEngine, session: SessionInfo) -> AutomationEngine:
    del session
    engine.app_launch("kcalc", env=QT_ACCESSIBILITY_ENV)
    ready = engine.element_query(
        Locator(app="kcalc", query="Seven", role="button"), wait=Wait(timeout_ms=15_000)
    )
    assert ready.wait is not None and ready.wait.satisfied, ready.render()
    _wait_binary(engine, "0")
    return engine


def _wait_binary(engine: AutomationEngine, expected: str) -> None:
    deadline = time.monotonic() + 10
    found = engine.element_query(Locator(app="kcalc", role="label"))
    while not has_kcalc_binary(found, expected):
        assert time.monotonic() < deadline, f"KCalc never showed {expected}:\n{found.render()}"
        time.sleep(0.2)
        found = engine.element_query(Locator(app="kcalc", role="label"))


def _fail_after_first(number: int) -> None:
    if number > 1:
        msg = "ScreenShot2 failed after the first frame"
        raise RuntimeError(msg)


@pytest.mark.qa("QA-CAP-014")
def test_a_capture_failure_after_the_action_is_a_warning(
    session: SessionInfo, proxy: KWinProxy, kcalc: AutomationEngine
) -> None:
    """The second frame fails: the action counts once, and no frame of the burst is published."""
    proxy.on_capture = _fail_after_first

    pressed = kcalc.keyboard_press("7", capture=Capture(delays_ms=[0, 200]))

    assert len(proxy.captures) == 2
    assert pressed.frames == [], pressed
    [warning] = pressed.warnings
    assert warning.startswith(f"{WARNING_PREFIX}Frame burst capture failed: ScreenShot2 ("), warning
    assert "ScreenShot2 failed after the first frame" in warning, warning
    assert f"\nWarning: {warning}" in pressed.render(), pressed.render()
    # The press committed exactly once: KCalc shows 7 (binary 111), not 77.
    _wait_binary(kcalc, "111")

    proxy.captures.clear()
    acted = kcalc.element_act(
        StrictAddr(strict=Locator(app="kcalc", query="Seven", role="button")),
        "Press",
        capture=Capture(delays_ms=[0, 200]),
    )

    assert len(proxy.captures) == 2
    assert acted.dispatch in {"confirmed", "sent_unconfirmed"}, acted
    assert acted.frames == [], acted
    [warning] = acted.warnings
    assert "ScreenShot2 failed after the first frame" in warning, warning
    # One activation: 77 = binary 1001101.
    _wait_binary(kcalc, "1001101")
    assert _pngs(session) == []


def _use_x11(monkeypatch: pytest.MonkeyPatch, display: str) -> None:
    monkeypatch.setenv("AGENT_KWIN_X11_SCREENSHOT", "1")
    monkeypatch.setenv("DISPLAY", display)


def _child_named(name: str) -> int:
    children = []
    for stat_file in Path("/proc").glob("[0-9]*/stat"):
        try:
            head, _, tail = stat_file.read_text().rpartition(")")
        except (FileNotFoundError, ProcessLookupError):
            continue
        pid, _, comm = head.partition(" (")
        state, parent = tail.split()[:2]
        if comm == name and state != "Z" and int(parent) == os.getpid():
            children.append(int(pid))
    [child] = children
    return child


@pytest.mark.qa("QA-CAP-014")
def test_an_x11_capture_failure_after_the_action_is_a_warning(
    engine: AutomationEngine,
    compositor: LiveKWin,
    proxy: KWinProxy,
    spectacle: Spectacle,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The X server dies after the first frame, and no other backend can take over."""
    del spectacle
    with unrelated_x_display(tmp_path, screen_size=(1280, 800)) as display:
        _use_x11(monkeypatch, display)
        info = engine.session_connect(
            dbus_address=proxy.address, wayland_display=compositor.wayland_display
        )
        server = _child_named("Xvfb")
        killed: list[int] = []

        def end_first_frame(number: int) -> None:
            # Each frame reads the layout before and after its pixels.
            if number == 2:
                os.kill(server, signal.SIGKILL)
                killed.append(server)

        proxy.layout = SESSION
        proxy.layout_reads = 0
        proxy.on_layout = end_first_frame
        pressed = engine.keyboard_press("shift", capture=Capture(delays_ms=[0, 200]))

    assert killed, "the X11 backend took no first frame"
    assert pressed.frames == [], pressed
    [warning] = pressed.warnings
    assert re.match(
        rf"{WARNING_PREFIX}Frame burst capture failed: X11/scrot \([^)]+.*\); ScreenShot2 \(",
        warning,
    ), warning
    assert f"\nWarning: {warning}" in pressed.render(), pressed.render()
    assert _pngs(info) == []


@pytest.mark.qa("QA-CAP-016")
@pytest.mark.qa("QA-CAP-006")
@pytest.mark.parametrize("backend", ["screenshot2", "x11-scrot"])
def test_a_layout_change_during_a_burst_withdraws_the_mapping(
    engine: AutomationEngine,
    compositor: LiveKWin,
    proxy: KWinProxy,
    spectacle: Spectacle,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    backend: str,
) -> None:
    """The output scale changes while the second frame is captured."""
    reads: list[float] = []

    def rescale_during_second_frame(number: int) -> None:
        reads.append(time.monotonic())
        # Reads 3 and 4 enclose the second frame.
        if number == 4:
            proxy.layout = RESCALED

    with unrelated_x_display(tmp_path, screen_size=(1280, 800)) as display:
        if backend == "x11-scrot":
            _use_x11(monkeypatch, display)
        engine.session_connect(
            dbus_address=proxy.address, wayland_display=compositor.wayland_display
        )
        proxy.layout = SESSION
        proxy.layout_reads = 0
        proxy.on_capture = lambda _number: None
        proxy.on_layout = rescale_during_second_frame
        result = engine.keyboard_press("shift", capture=Capture(delays_ms=[0, 500]))

    assert result.warnings == [], result
    first, second = result.frames
    assert (first.delay_ms, second.delay_ms) == (0, 500), result
    assert len(proxy.captures) == (2 if backend == "screenshot2" else 0)
    assert len(reads) == 4, "a burst frame is never captured again"
    assert reads[2] - reads[0] >= 0.45, reads
    for frame in (first, second):
        with Image.open(frame_png(frame)) as image:
            image.load()
    assert first.mapping is not None, first
    assert second.mapping is None, second
    changed = "output topology" + (" or windows" if backend == "x11-scrot" else "")
    assert second.coordinate_space == (
        f"Coordinate space: unavailable ({changed} changed while this frame was captured); "
        f"backend {backend}"
    )
    assert spectacle.captures() == []
    text = result.render()
    assert f"    {second.coordinate_space}" in text.splitlines(), text
    assert "scale unavailable" in text, text


@pytest.mark.qa("QA-CAP-010")
def test_burst_delays_run_from_the_burst_start(
    engine: AutomationEngine, session: SessionInfo, proxy: KWinProxy
) -> None:
    """Delays are offsets from the start of the burst, not gaps between frames.

    Capturing takes no time here. Restarting the clock at each frame would put
    [0, 300, 300, 1200] at 0/300/600/1800 ms.
    """
    del session
    proxy.layout = SMALL
    proxy.on_capture = lambda _number: None
    delays = [0, 300, 300, 1200]

    started = time.time()
    result = engine.pointer_move(BURST_TARGET, capture=Capture(delays_ms=delays))

    assert result.warnings == [], result
    assert [frame.delay_ms for frame in result.frames] == delays
    assert all("; backend screenshot2" in f.coordinate_space for f in result.frames), result
    mtimes = [Path(frame.path).stat().st_mtime for frame in result.frames]
    for delay, mtime in zip(delays, mtimes, strict=True):
        assert mtime - started >= delay / 1000 - 0.02, (started, delays, mtimes)
    # The two equal delays ran back to back.
    assert mtimes[2] - mtimes[1] <= 0.2, mtimes
    assert mtimes[3] - mtimes[0] <= 1.5, mtimes


@pytest.mark.anyio
@pytest.mark.parametrize("anyio_backend", ["asyncio"])
async def test_a_confirmed_window_close_takes_capture_frames(
    anyio_backend: str, tmp_path: Path
) -> None:
    """window_close takes ``capture`` too; a live session needs the user's confirmation."""
    del anyio_backend
    user = ScriptedUser("confirm")
    with nested_visual_kwin() as visual:
        async with running_mcp_server(env=visual.capture_env, elicitation_callback=user) as client:
            await client.call_structured(
                "session_connect",
                {
                    "dbus_address": visual.dbus_address,
                    "wayland_display": visual.wayland_display,
                },
            )
            try:
                await client.call_structured(
                    "app_launch",
                    {"command": PROBE_COMMAND, "env": probe_env(tmp_path / "events.jsonl")},
                )
                found, text = await client.call_structured(
                    "element_query",
                    {"locator": {"app": PROBE_APP}, "wait": {"timeout_ms": 15_000}},
                )
                assert found["wait"]["satisfied"], text
                listing, text = await client.call_structured("window_list")
                [window] = [w for w in listing["windows"] if PROBE_APP in w["app_id"]]

                closed, text = await client.call_structured(
                    "window_close",
                    {"window": {"id": window["id"]}, "capture": {"delays_ms": [0]}},
                )

                result = WindowCloseResult.model_validate(closed)
                assert len(user.requests) == 1
                assert result.requested, text
                assert result.window_id == window["id"], text
                assert result.warnings == [], text
                [frame] = result.frames
                assert frame.delay_ms == 0, frame
                assert frame.mapping is not None, frame
                assert frame.coverage == "full", frame
                with Image.open(frame_png(frame)) as image:
                    assert image.size == (1280, 800)
            finally:
                await client.call_structured("session_stop")
