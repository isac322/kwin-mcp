"""The EIS client against a scripted KWin (``input_fakes.FakeKWin``), driven through the tools.

KWin replaces its EIS keyboard on every layout change and its absolute pointer on every output
change, and can close the connection at any time. Real KWin does this too fast and too orderly to
test the races, so here a libeis server on a private bus does it on command, and records which
device every event reached. ``test_eis_device_replacement.py`` covers real KWin.
"""

from __future__ import annotations

import itertools
import os
import time
from typing import TYPE_CHECKING

import pytest
from input_fakes import CAP_TOUCH, CAPABILITIES, FakeKWin, fake_kwin, xkb_keymap

from driver.core import AutomationEngine
from driver.models import HeldInput, Point

if TYPE_CHECKING:
    from collections.abc import Callable, Generator

    from driver.models import SessionInfo

EIS_CLOSED = "KWin closed the EIS connection; input is unavailable"
# A missing replacement fails the first call within the client's bounded wait of 1 s; the bound
# leaves room for a slow machine without accepting a stall. Later calls must not wait again.
FIRST_FAILURE_SECONDS = 3.0
REPEAT_FAILURE_SECONDS = 0.2
UNAFFECTED_ROLE_SECONDS = 0.5
REPLACEMENT_GAP_SECONDS = 0.3
HANDSHAKE_SECONDS = 5.0

A = Point(x=100, y=200)
B = Point(x=400, y=200)
LEFT, KEY_T, CTRL, SHIFT = 0x110, 20, 29, 42

type Tool = Callable[[AutomationEngine], object]
# Tools that between them use every kind of EIS request, with the role they need and the events
# one call sends.
TOOLS: dict[str, tuple[Tool, str, list[str]]] = {
    "pointer_move": (lambda e: e.pointer_move(A), "pointer", ["motion"] * 2),
    "pointer_click": (lambda e: e.pointer_click(A), "pointer", ["motion"] * 2 + ["button"] * 2),
    "pointer_scroll": (
        lambda e: e.pointer_scroll(A, 1),
        "pointer",
        ["motion", "motion", "scroll", "scroll_stop"],
    ),
    "pointer_scroll_detent": (
        lambda e: e.pointer_scroll(A, 1, unit="detent"),
        "pointer",
        ["motion", "motion", "scroll_discrete", "scroll_stop"],
    ),
    "keyboard_press": (lambda e: e.keyboard_press("a"), "keyboard", ["key"] * 2),
    "touch_tap": (lambda e: e.touch_tap(A), "pointer", ["touch_down", "touch_up"]),
}


def _connect(engine: AutomationEngine, kwin: FakeKWin) -> SessionInfo:
    return engine.session_connect(
        dbus_address=kwin.dbus_address, wayland_display=kwin.wayland_display
    )


@pytest.fixture
def scripted() -> Generator[FakeKWin]:
    with fake_kwin() as kwin:
        yield kwin


@pytest.fixture
def kwin(engine: AutomationEngine, scripted: FakeKWin) -> FakeKWin:
    """A scripted KWin the engine is connected to."""
    info = _connect(engine, scripted)
    assert info.input_backend == "eis", info.render()
    return scripted


def _reached(kwin: FakeKWin) -> list[tuple[str, str]]:
    return [(event.name, event.device) for event in kwin.events()]


def _starts(kwin: FakeKWin) -> list[str]:
    return [event.device for event in kwin.events("start")]


def _fails(tool: Callable[[], object], match: str, within_s: float) -> None:
    started = time.monotonic()
    with pytest.raises(RuntimeError, match=match):
        tool()
    elapsed = time.monotonic() - started
    assert elapsed < within_s, elapsed


def _lost(role: str) -> str:
    return f"KWin removed the EIS {role} device and no usable replacement arrived within 1 s"


# -- handshake ---------------------------------------------------------------


def test_handshake_starts_only_the_devices_it_uses(
    engine: AutomationEngine, kwin: FakeKWin
) -> None:
    """Devices are started before use; the relative pointer is left alone. Stop is clean."""
    for name, (call, role, expected) in TOOLS.items():
        kwin.forget()
        call(engine)
        assert _reached(kwin) == [(event, role) for event in expected], name
    stopped = engine.session_stop()
    assert stopped.stopped and stopped.warnings == [], stopped.render()
    kwin.wait_for(lambda: kwin.dbus_disconnects == kwin.cookies, "the D-Bus disconnect")
    assert len(kwin.cookies) == 1
    assert kwin.client_disconnects == 1


def test_handshake_start_events(engine: AutomationEngine, kwin: FakeKWin) -> None:
    assert sorted(_starts(kwin)) == ["keyboard", "pointer"]
    engine.session_stop()
    assert sorted(event.device for event in kwin.events("stop")) == ["keyboard", "pointer"]


def test_devices_replaced_during_the_handshake(
    engine: AutomationEngine, scripted: FakeKWin
) -> None:
    def replace_keyboard_at_once() -> None:
        scripted.add_all()
        scripted.replace("keyboard")

    scripted.on_bind = replace_keyboard_at_once
    info = _connect(engine, scripted)
    assert info.input_backend == "eis", info.render()
    engine.keyboard_press("a")
    assert _reached(scripted) == [("key", "keyboard2")] * 2


def test_devices_arriving_one_by_one(engine: AutomationEngine, scripted: FakeKWin) -> None:
    """The handshake goes on reading until pointer and keyboard are both usable."""

    def add_slowly() -> None:
        scripted.later(0.4, lambda: scripted.add("pointer"))
        scripted.later(0.8, lambda: scripted.add("keyboard"))

    scripted.on_bind = add_slowly
    info = _connect(engine, scripted)
    assert info.input_backend == "eis", info.render()
    engine.pointer_move(A)
    engine.keyboard_press("a")
    assert _reached(scripted) == [("motion", "pointer")] * 2 + [("key", "keyboard")] * 2


def _not_a_socket(kwin: FakeKWin) -> None:
    kwin.broken_fd = os.open("/dev/null", os.O_RDWR)


@pytest.mark.qa("QA-INP-072")
@pytest.mark.parametrize(
    ("break_it", "why", "at_least_s"),
    [
        (
            lambda kwin: setattr(kwin, "on_bind", kwin.disconnect),
            "EIS server disconnected during handshake",
            0.0,
        ),
        (_not_a_socket, "", 0.0),
        (
            lambda kwin: setattr(kwin, "on_bind", lambda: None),
            "No pointer device available from EIS",
            HANDSHAKE_SECONDS,
        ),
        (
            lambda kwin: setattr(kwin, "on_bind", lambda: kwin.add("pointer")),
            "No keyboard device available from EIS",
            HANDSHAKE_SECONDS,
        ),
    ],
    ids=["disconnect", "not-a-socket", "no-devices", "no-keyboard"],
)
def test_failed_handshake_is_reported_and_disconnected(
    engine: AutomationEngine,
    scripted: FakeKWin,
    break_it: Callable[[FakeKWin], None],
    why: str,
    at_least_s: float,
) -> None:
    """The session works without input, says why, and leaves no EIS client in KWin."""
    break_it(scripted)
    started = time.monotonic()
    info = _connect(engine, scripted)
    elapsed = time.monotonic() - started
    assert info.input_backend is None, info.render()
    reasons = [w for w in info.warnings if w.startswith("No input backend available (")]
    assert len(reasons) == 1 and why in reasons[0], info.warnings
    assert at_least_s * 0.9 <= elapsed < HANDSHAKE_SECONDS + 3, elapsed
    assert len(scripted.cookies) == 1
    scripted.wait_for(lambda: scripted.dbus_disconnects == scripted.cookies, "the disconnect")
    with pytest.raises(RuntimeError, match="No input backend"):
        engine.pointer_move(A)
    assert scripted.events() == [] and _starts(scripted) in ([], ["pointer"])


# -- replacement -------------------------------------------------------------


@pytest.mark.parametrize("name", TOOLS)
def test_split_replacement_uses_the_new_device(
    engine: AutomationEngine, kwin: FakeKWin, name: str
) -> None:
    """The removal is already delivered, the replacement comes while the tool waits for it."""
    call, role, expected = TOOLS[name]

    def split() -> None:
        kwin.remove(role)
        kwin.later(REPLACEMENT_GAP_SECONDS, lambda: kwin.add(role))

    kwin.run(split)
    call(engine)
    assert _reached(kwin) == [(event, f"{role}2") for event in expected]
    assert _starts(kwin).count(f"{role}2") == 1


@pytest.mark.parametrize("name", TOOLS)
def test_missing_replacement_fails_once_slowly_then_fast(
    engine: AutomationEngine, kwin: FakeKWin, name: str
) -> None:
    call, role, _ = TOOLS[name]
    slot = "touch" if name == "touch_tap" else role
    kwin.run(lambda: kwin.remove(role))
    _fails(lambda: call(engine), _lost(slot), FIRST_FAILURE_SECONDS)
    _fails(lambda: call(engine), _lost(slot), REPEAT_FAILURE_SECONDS)
    assert kwin.events() == []
    assert kwin.client_disconnects == 0


@pytest.mark.parametrize(
    ("trigger", "call", "last"),
    [
        ("motion", lambda e: e.pointer_drag(A, B), "button"),
        ("scroll", lambda e: e.pointer_scroll(A, 10, steps=10), "scroll_stop"),
        ("scroll_discrete", lambda e: e.pointer_scroll(A, 10, unit="detent", steps=10), None),
        ("key", lambda e: e.keyboard_type("aaaaaaaa"), "key"),
    ],
    ids=["button", "scroll-stop", "scroll-discrete", "key"],
)
def test_replacement_in_the_middle_of_a_gesture(
    engine: AutomationEngine,
    kwin: FakeKWin,
    trigger: str,
    call: Tool,
    last: str | None,
) -> None:
    """KWin replaces the device as soon as the gesture's first event reaches it."""
    role = "keyboard" if trigger == "key" else "pointer"
    kwin.once(trigger, lambda: kwin.replace(role))
    call(engine)
    # Events already under way when the removal went out may still name the old device.
    events = kwin.events(last or trigger)
    assert events[-1].device == f"{role}2", events
    if trigger == "motion":
        assert [event.value for event in events] == [(LEFT, 1), (LEFT, 0)]
        assert {event.device for event in events} == {"pointer2"}


def test_roles_are_tracked_independently(engine: AutomationEngine, kwin: FakeKWin) -> None:
    """An output change replaces the pointer while the keyboard stays removed."""

    def change() -> None:
        kwin.remove("keyboard")
        kwin.replace("pointer")

    kwin.run(change)
    _fails(lambda: engine.keyboard_press("a"), _lost("keyboard"), FIRST_FAILURE_SECONDS)
    engine.pointer_move(A)
    assert _reached(kwin) == [("motion", "pointer2")] * 2


def test_pending_keyboard_does_not_delay_the_pointer(
    engine: AutomationEngine, kwin: FakeKWin
) -> None:
    kwin.run(lambda: kwin.remove("keyboard"))
    started = time.monotonic()
    engine.pointer_move(A)
    elapsed = time.monotonic() - started
    assert elapsed < UNAFFECTED_ROLE_SECONDS, elapsed
    assert _reached(kwin) == [("motion", "pointer")] * 2


def test_repeated_replacements_end_in_a_clean_stop(
    engine: AutomationEngine, kwin: FakeKWin
) -> None:
    for number in range(2, 5):
        kwin.run(lambda: [kwin.replace(role) for role in ("pointer", "keyboard")])
        kwin.forget()
        engine.pointer_move(A)
        engine.keyboard_press("a")
        assert _reached(kwin) == (
            [("motion", f"pointer{number}")] * 2 + [("key", f"keyboard{number}")] * 2
        )
    stopped = engine.session_stop()
    assert stopped.stopped and stopped.warnings == [], stopped.render()
    # Only devices that still exist are stopped; naming a removed one is a protocol error.
    assert sorted(e.device for e in kwin.events("stop")) == ["keyboard4", "pointer4"]
    assert not any(device.startswith("relative") for device in _starts(kwin))


def test_touch_on_a_removed_device_is_abandoned(engine: AutomationEngine, kwin: FakeKWin) -> None:
    kwin.once("touch_down", lambda: kwin.replace("pointer"))
    with pytest.raises(RuntimeError, match="KWin removed the EIS touch device while touch 0 was"):
        engine.touch_tap(A, hold_ms=300)
    assert _reached(kwin) == [("touch_down", "pointer")]
    kwin.forget()
    engine.touch_tap(B)
    assert _reached(kwin) == [("touch_down", "pointer2"), ("touch_up", "pointer2")]
    assert kwin.client_disconnects == 0


def test_paused_device_is_started_again_before_use(
    engine: AutomationEngine, kwin: FakeKWin
) -> None:
    """The start sent for the first resume crosses the pause, so libeis does not count it.

    Keys then only arrive when the client noticed the pause and starts again after the resume.
    """

    def replace_paused() -> None:
        kwin.replace("keyboard")
        kwin.pause("keyboard")
        kwin.later(REPLACEMENT_GAP_SECONDS, lambda: kwin.resume("keyboard"))

    kwin.run(replace_paused)
    started = time.monotonic()
    engine.keyboard_press("a")
    assert time.monotonic() - started >= REPLACEMENT_GAP_SECONDS * 0.5
    assert _starts(kwin).count("keyboard2") == 1
    assert _reached(kwin) == [("key", "keyboard2")] * 2


def test_unrelated_events_are_ignored(engine: AutomationEngine, kwin: FakeKWin) -> None:
    def chatter() -> None:
        kwin.send_modifiers()
        kwin.ping()
        kwin.remove("relative")

    kwin.run(chatter)
    engine.keyboard_press("a")
    assert _reached(kwin) == [("key", "keyboard")] * 2
    kwin.wait_for(lambda: kwin.pongs == 1, "the answer to the ping")
    assert engine.session_info().warnings == []


# -- disconnect --------------------------------------------------------------


def test_disconnect_fails_every_tool_fast_and_stop_is_quiet(
    engine: AutomationEngine, kwin: FakeKWin
) -> None:
    engine.keyboard_hold("press", "shift")
    kwin.run(kwin.disconnect)
    kwin.forget()
    for call, _, _ in TOOLS.values():
        _fails(lambda call=call: call(engine), EIS_CLOSED, REPEAT_FAILURE_SECONDS)
    assert engine.session_info().held == HeldInput()
    stopped = engine.session_stop()
    assert stopped.stopped and stopped.released == HeldInput(), stopped.render()
    assert kwin.events() == []


def test_disconnect_in_the_middle_of_a_gesture(engine: AutomationEngine, kwin: FakeKWin) -> None:
    kwin.once("button", kwin.disconnect)
    _fails(lambda: engine.pointer_drag(A, B), EIS_CLOSED, 1.0)
    kwin.forget()
    _fails(lambda: engine.pointer_move(A), EIS_CLOSED, REPEAT_FAILURE_SECONDS)
    assert kwin.events() == []


def test_keyboard_lost_during_a_pointer_gesture(engine: AutomationEngine, kwin: FakeKWin) -> None:
    kwin.once("motion", lambda: kwin.remove("keyboard"))
    engine.pointer_click(A)
    kwin.forget()
    _fails(lambda: engine.keyboard_press("a"), _lost("keyboard"), FIRST_FAILURE_SECONDS)
    assert kwin.events() == []


# -- capabilities, clean-up and timing ---------------------------------------


@pytest.mark.qa("QA-INP-072")
def test_no_touch_capability(engine: AutomationEngine, scripted: FakeKWin) -> None:
    """Without a touch device a tap goes to the absolute pointer, which cannot take it."""
    scripted.capabilities["pointer"] = tuple(c for c in CAPABILITIES["pointer"] if c != CAP_TOUCH)
    assert _connect(engine, scripted).input_backend == "eis"
    with pytest.raises(RuntimeError):
        engine.touch_tap(A)
    assert scripted.events("touch_down") == []
    engine.pointer_move(A)
    assert _reached(scripted) == [("motion", "pointer")] * 2


@pytest.mark.qa("QA-INP-024")
def test_failed_drag_releases_what_it_pressed(engine: AutomationEngine, kwin: FakeKWin) -> None:
    """The pointer goes away mid-drag; the modifier on the keyboard still comes up."""
    kwin.once("button", lambda: kwin.remove("pointer"))
    _fails(
        lambda: engine.pointer_drag(A, B, modifiers="ctrl+shift"),
        _lost("pointer"),
        FIRST_FAILURE_SECONDS,
    )
    assert [e.value for e in kwin.events("key")] == [(CTRL, 1), (SHIFT, 1), (SHIFT, 0), (CTRL, 0)]
    assert [e.value for e in kwin.events("button")] == [(LEFT, 1)]
    assert engine.session_info().held == HeldInput()


def test_steps_are_spaced(engine: AutomationEngine, kwin: FakeKWin) -> None:
    """Each key is stamped and delivered on its own, 10 ms after the one before it."""
    for _ in range(5):
        kwin.forget()
        engine.keyboard_press("ctrl+shift+t")
        keys = kwin.events("key")
        assert [e.value for e in keys] == [
            (CTRL, 1),
            (SHIFT, 1),
            (KEY_T, 1),
            (KEY_T, 0),
            (SHIFT, 0),
            (CTRL, 0),
        ]
        sent = [(b.sent_us - a.sent_us) / 1000 for a, b in itertools.pairwise(keys)]
        assert all(gap >= 9 for gap in sent), sent
        # Medians, since one descheduled sleep on a busy machine proves nothing.
        assert sorted(sent)[len(sent) // 2] <= 30, sent
        received = [(b.received_us - a.received_us) / 1000 for a, b in itertools.pairwise(keys)]
        assert sorted(received)[len(received) // 2] >= 7, received


PRESS, GAP, STEP, SETTLE = 25, 60, 10, 20
# Every gesture whose timing matters: the events it sends and the least time in ms before each.
PACED: dict[str, tuple[Tool, list[tuple[str, int]]]] = {
    "click": (
        lambda e: e.pointer_click(A),
        [("motion", 0), ("motion", 0), ("button", SETTLE), ("button", PRESS)],
    ),
    "double_click": (
        lambda e: e.pointer_click(A, count=2),
        [
            ("motion", 0),
            ("motion", 0),
            ("button", SETTLE),
            ("button", PRESS),
            ("button", GAP),
            ("button", PRESS),
        ],
    ),
    "long_click": (
        lambda e: e.pointer_click(A, hold_ms=300),
        [("motion", 0), ("motion", 0), ("button", SETTLE), ("button", 300)],
    ),
    "drag": (
        lambda e: e.pointer_drag(A, Point(x=200, y=200)),
        [
            ("motion", 0),
            ("motion", 0),
            ("button", 2 * SETTLE),
            ("motion", SETTLE),
            *[("motion", STEP)] * 9,
            ("button", STEP),
        ],
    ),
    "scroll_detents": (
        lambda e: e.pointer_scroll(A, 2, unit="detent"),
        [("motion", 0), ("motion", 0), ("scroll_discrete", SETTLE)],
    ),
    "scroll_steps": (
        lambda e: e.pointer_scroll(A, 3, steps=3),
        [("motion", 0), ("motion", 0), ("scroll", SETTLE), ("scroll", STEP), ("scroll", STEP)],
    ),
    "type": (lambda e: e.keyboard_type("abc"), [("key", 0), *[("key", 1)] * 5]),
}


@pytest.mark.parametrize("name", PACED)
def test_gestures_keep_their_pace(engine: AutomationEngine, kwin: FakeKWin, name: str) -> None:
    """The waits inside each gesture, on the client's own clock.

    The probe application of the suite sees the same gestures only after KWin, which delivers
    events together when it was busy drawing.
    """
    tool, expected = PACED[name]
    tool(engine)
    events = [e for e in kwin.events() if e.name != "scroll_stop"]
    gaps = [(b.sent_us - a.sent_us) / 1000 for a, b in itertools.pairwise(events)]
    assert [e.name for e in events[: len(expected)]] == [kind for kind, _ in expected], events
    for gap, (_, least) in zip(gaps, expected[1:], strict=False):
        assert gap >= 0.9 * least, (gaps, expected)
    assert sum(gaps) <= 3 * sum(least for _, least in expected) + 200, gaps


# -- keyboard layout ---------------------------------------------------------


@pytest.mark.qa("QA-INP-075")
@pytest.mark.parametrize(
    ("layouts", "reason"),
    [
        (None, "Cannot read the desktop's keyboard layout: KWin sent no keymap"),
        # The scripted KWin does not answer which of several layouts is active.
        ("us,ru", "Cannot tell which of the desktop's 2 keyboard layouts is active: "),
    ],
    ids=["no-keymap", "unknown-group"],
)
def test_characters_are_refused_when_the_layout_is_unknown(
    engine: AutomationEngine, scripted: FakeKWin, layouts: str | None, reason: str
) -> None:
    scripted.keymap = None if layouts is None else xkb_keymap(layouts)
    _connect(engine, scripted)
    refused: list[Tool] = [
        lambda e: e.keyboard_type("a"),
        lambda e: e.keyboard_press("ctrl+c"),
        lambda e: e.keyboard_hold("press", "/"),
    ]
    for tool in refused:
        with pytest.raises(RuntimeError) as excinfo:
            tool(engine)
        assert str(excinfo.value).startswith(reason), excinfo.value
    assert scripted.events("key") == []

    # The same keys on every layout.
    engine.keyboard_press("ctrl+Return")
    engine.keyboard_type(" \n")
    assert [event.value[0] for event in scripted.events("key")] == [29, 28, 28, 29, 57, 57, 28, 28]
