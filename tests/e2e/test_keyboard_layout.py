"""Keyboard input on a live desktop whose layout is not US (issue #165).

KWin reads key events with the desktop's own keymap, so the keys that type a text
depend on the active layout. Every test attaches to a test-owned KWin configured
through ``kxkbrc`` like a desktop, and reads the result back from the interaction
probe (a GTK entry and its raw key events) or from KWrite over AT-SPI.
"""

from __future__ import annotations

import shlex
import threading
import time
from contextlib import contextmanager
from typing import TYPE_CHECKING

import dbus
import dbus.bus
import pytest
from atspi_oracle import AtspiOracle
from probe_session import (
    KEY_KINDS,
    Probe,
    launch_probe,
    of_kind,
    spawn_probe,
    stop_process,
)
from session_harness import live_kwin
from test_eis_device_replacement import wait_for_entry_text

from driver.models import HeldInput, WindowSelector

if TYPE_CHECKING:
    from collections.abc import Callable, Generator
    from pathlib import Path

    from session_harness import LiveKWin

    from driver.core import AutomationEngine

WAIT_TIMEOUT_SECONDS = 10.0
# Every character here is on another key, or a dead key, in one of the tested layouts.
TEXT = "https://example.com/?q='zy'&w=[a]#{M}~_\\"
# X keycode = evdev keycode + 8, as the probe logs it.
_X = 8


@contextmanager
def _desktop(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    layouts: str,
    variants: str = "",
    options: str = "",
) -> Generator[LiveKWin]:
    config = tmp_path / "desktop-config"
    config.mkdir()
    (config / "kxkbrc").write_text(
        f"[Layout]\nLayoutList={layouts}\nVariantList={variants}\nUse=true\n"
        f"Options={options}\nResetOldOptions=true\n"
    )
    # A key that repeats while it is held would add events at any time.
    (config / "kcminputrc").write_text("[Keyboard]\nKeyRepeat=nothing\n")
    monkeypatch.setenv("XDG_CONFIG_HOME", str(config))
    with live_kwin() as live:
        yield live


def _connect(engine: AutomationEngine, live: LiveKWin) -> None:
    info = engine.session_connect(
        dbus_address=live.dbus_address, wayland_display=live.wayland_display
    )
    assert info.kind == "live" and info.input_backend == "eis", info.render()


def _set_layout(live: LiveKWin, index: int) -> None:
    """Switch the active layout like the user's switcher; the keymap stays the same."""
    bus = dbus.bus.BusConnection(live.dbus_address)
    try:
        layouts = dbus.Interface(
            bus.get_object("org.kde.KWin", "/Layouts"), "org.kde.KeyboardLayouts"
        )
        layouts.setLayout(dbus.UInt32(index))
        assert int(layouts.getLayout()) == index
    finally:
        bus.close()


def _key_events(probe: Probe, action: Callable[[], object]) -> list[tuple[str, str, int]]:
    mark = probe.mark()
    action()
    events = of_kind(probe.settle(since=mark), *KEY_KINDS)
    return [(str(e["kind"]), str(e["key"]), int(str(e["keycode"]))) for e in events]


def _pressed(probe: Probe, chord: str) -> list[str]:
    events = _key_events(probe, lambda: probe.engine.keyboard_press(chord))
    return [key for kind, key, _ in events if kind == "key_press"]


def _refused(probe: Probe, action: Callable[[], object]) -> str:
    """The error of an action that must fail without sending a key."""
    mark = probe.mark()
    with pytest.raises(ValueError) as excinfo:
        action()
    assert of_kind(probe.settle(since=mark), *KEY_KINDS) == []
    return str(excinfo.value)


@pytest.mark.qa("QA-INP-073")
@pytest.mark.parametrize(
    ("layout", "variant"),
    [("es", ""), ("de", ""), ("fr", ""), ("us", "dvorak"), ("us", "intl")],
    ids=["es", "de", "fr", "us-dvorak", "us-intl"],
)
def test_text_and_shortcuts_follow_the_desktop_layout(
    engine: AutomationEngine,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    layout: str,
    variant: str,
) -> None:
    with _desktop(monkeypatch, tmp_path, layout, variant) as live:
        _connect(engine, live)
        probe = launch_probe(engine, tmp_path)

        typed = engine.keyboard_type(TEXT)
        assert typed.route == "keys"
        wait_for_entry_text(probe, TEXT)

        for letter in "azwqcv":
            assert _pressed(probe, f"ctrl+{letter}") == ["Control_L", letter]
        assert _pressed(probe, "?")[-1] == "question"
        assert _pressed(probe, "shift+/")[-1] == "question"
        assert _pressed(probe, "plus")[-1] == "plus"
        assert _pressed(probe, "A") == ["a"]
        assert engine.session_info().held == HeldInput()

        engine.keyboard_press("ctrl+a")
        engine.keyboard_type("/é/", method="unicode")
        wait_for_entry_text(probe, "/é/")


@pytest.mark.qa("QA-INP-073")
def test_modifiers_follow_the_keyboard_options(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """Ctrl is on Caps Lock, and Alt and Super have changed places (#202)."""
    options = "ctrl:swapcaps,altwin:swap_alt_win"
    with _desktop(monkeypatch, tmp_path, "us", options=options) as live:
        _connect(engine, live)
        probe = launch_probe(engine, tmp_path)
        engine.keyboard_type("before")
        wait_for_entry_text(probe, "before")
        assert _pressed(probe, "ctrl+a") == ["Control_L", "a"]
        engine.keyboard_type("After")
        wait_for_entry_text(probe, "After")
        assert _pressed(probe, "alt") == ["Alt_L"]

        events = _key_events(probe, lambda: engine.keyboard_hold("press", "ctrl"))
        assert events == [("key_press", "Control_L", 58 + _X)]
        assert engine.session_info().held == HeldInput(keys=["ctrl"])
        mark = probe.mark()
        engine.pointer_click(probe.center("Click Target"))
        (click,) = of_kind(
            probe.wait_events(lambda evs: bool(of_kind(evs, "button_press")), since=mark),
            "button_press",
        )
        assert "ctrl" in click["mods"], click
        events = _key_events(probe, lambda: engine.keyboard_hold("release", "ctrl"))
        assert events == [("key_release", "Control_L", 58 + _X)]

        mark = probe.mark()
        engine.pointer_click(probe.center("Click Target"), modifiers="ctrl")
        (click,) = of_kind(
            probe.wait_events(lambda evs: bool(of_kind(evs, "button_press")), since=mark),
            "button_press",
        )
        assert "ctrl" in click["mods"], click


@pytest.mark.qa("QA-INP-073")
@pytest.mark.parametrize("layout", ["fr", "de"])
def test_select_all_and_undo_reach_kwrite(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path, layout: str
) -> None:
    """On these layouts the US keys of ctrl+a and ctrl+z quit KWrite and redo."""
    document = tmp_path / "layout.txt"
    document.write_text("hello")
    with _desktop(monkeypatch, tmp_path, layout) as live:
        _connect(engine, live)
        engine.app_launch(f"kwrite {shlex.quote(str(document))}")
        atspi = AtspiOracle(live.dbus_address)

        def wait_for_document(expected: str) -> None:
            deadline = time.monotonic() + WAIT_TIMEOUT_SECONDS
            texts: list[str | None] = []
            while time.monotonic() < deadline:
                nodes = atspi.find(app="kwrite", role="text")
                texts = [n.text for n in nodes if "focused" in n.states and n.error is None]
                if [text or "" for text in texts] == [expected]:
                    return
                time.sleep(0.1)
            pytest.fail(f"KWrite's document is {texts}, expected {expected!r}")

        live.wait_for_windows(lambda ws: any(w.resource_class == "org.kde.kwrite" for w in ws))
        engine.window_focus(WindowSelector(app_id="org.kde.kwrite"))
        wait_for_document("hello")
        engine.keyboard_press("ctrl+a")
        engine.keyboard_press("Delete")
        wait_for_document("")
        engine.keyboard_press("ctrl+z")
        wait_for_document("hello")


@pytest.mark.qa("QA-INP-074")
def test_input_follows_a_layout_switch(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    with _desktop(monkeypatch, tmp_path, "us,de") as live:
        _connect(engine, live)
        probe = launch_probe(engine, tmp_path)
        engine.keyboard_type("zy/?")
        wait_for_entry_text(probe, "zy/?")

        # A key held across the switch goes up with the keycode it went down with.
        events = _key_events(probe, lambda: engine.keyboard_hold("press", "z"))
        assert events[0] == ("key_press", "z", 44 + _X)
        assert engine.session_info().held == HeldInput(keys=["z"])
        _set_layout(live, 1)
        events = _key_events(probe, lambda: engine.keyboard_hold("release", "z"))
        assert [(kind, code) for kind, _, code in events] == [("key_release", 44 + _X)]
        assert engine.session_info().held == HeldInput()

        engine.keyboard_press("ctrl+a")
        engine.keyboard_type("zy/?")
        wait_for_entry_text(probe, "zy/?")
        _set_layout(live, 0)
        engine.keyboard_type("zy/?")
        wait_for_entry_text(probe, "zy/?zy/?")


@pytest.mark.qa("QA-INP-074")
def test_held_symbols_keep_their_hidden_modifiers_to_themselves(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """German types / with shift+7, ? with shift+ß and @ with AltGr+Q."""
    with _desktop(monkeypatch, tmp_path, "de") as live:
        _connect(engine, live)
        probe = launch_probe(engine, tmp_path)

        engine.keyboard_hold("press", "/")
        # KWin would see ctrl+shift+z.
        error = _refused(probe, lambda: engine.keyboard_press("ctrl+z"))
        assert "keyboard_hold(phase='release', keys='/')" in error, error
        assert engine.keyboard_hold("press", "?").held == HeldInput(keys=["/", "?"])
        assert engine.keyboard_hold("release", "/").held == HeldInput(keys=["?"])
        probe.settle()
        events = _key_events(probe, lambda: engine.keyboard_hold("release", "?"))
        assert [(kind, code) for kind, _, code in events] == [
            ("key_release", 12 + _X),
            ("key_release", 42 + _X),
        ]
        assert _pressed(probe, "ctrl+z") == ["Control_L", "z"]

        engine.keyboard_hold("press", "@")
        error = _refused(probe, lambda: engine.keyboard_type("é", method="unicode"))
        assert "@ is held by keyboard_hold" in error, error
        assert engine.keyboard_hold("release", "@").held == HeldInput()


@pytest.mark.qa("QA-INP-074")
def test_a_layout_switch_while_typing_stops_the_rest(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    total = 200
    with _desktop(monkeypatch, tmp_path, "us,de") as live:
        _connect(engine, live)
        probe = launch_probe(engine, tmp_path)
        errors: list[Exception] = []

        def type_text() -> None:
            try:
                engine.keyboard_type("y" * total)
            except ValueError as error:
                errors.append(error)

        typing = threading.Thread(target=type_text)
        typing.start()
        probe.wait_events(lambda events: len(of_kind(events, "key_press")) >= 5)
        _set_layout(live, 1)
        typing.join(timeout=30)

        assert len(errors) == 1, "typing went on after the layout changed"
        head, _, reason = str(errors[0]).partition(" characters: ")
        assert reason == ("the keyboard layout changed.\nCheck the text, then type the rest."), (
            errors[0]
        )
        prefix, _, count = head.removesuffix(f" of {total}").rpartition(" ")
        assert prefix == "keyboard_type stopped after"
        assert 5 <= int(count) < total
        # KWin may switch between the last check and its key press, never earlier.
        probe.settle()
        text = probe.entry_text()
        assert len(text) == int(count)
        assert set(text[:-1]) == {"y"}


@pytest.mark.qa("QA-INP-075")
def test_a_layout_without_latin_letters(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """Without a reliable key nothing is sent; named keys and method=unicode still work."""
    with _desktop(monkeypatch, tmp_path, "ru") as live:
        _connect(engine, live)
        probe = launch_probe(engine, tmp_path)
        assert _refused(probe, lambda: engine.keyboard_type("a/b")) == (
            "keyboard_type cannot type 'a', 'b' with the active keyboard layout (Russian).\n"
            'Retry with method="unicode".'
        )
        for chord in ("a", "ctrl+a"):
            error = _refused(probe, lambda chord=chord: engine.keyboard_press(chord))
            assert error.startswith(f"Cannot press '{chord}': "), error
            assert "Russian" in error
            assert (
                _refused(probe, lambda chord=chord: engine.keyboard_hold("press", chord)) == error
            )

        # The layout has a slash of its own, on another key.
        engine.keyboard_type("1/2")
        wait_for_entry_text(probe, "1/2")
        assert _pressed(probe, "ctrl+Home") == ["Control_L", "Home"]
        assert _pressed(probe, "ctrl+shift+End") == ["Control_L", "Shift_L", "End"]
        typed = engine.keyboard_type("https://é", method="unicode")
        assert typed.route == "paste:shift+insert"
        wait_for_entry_text(probe, "https://é")


@pytest.mark.qa("QA-INP-075")
def test_shortcut_letters_come_from_another_configured_layout(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    with _desktop(monkeypatch, tmp_path, "us,ru") as live:
        _connect(engine, live)
        probe = launch_probe(engine, tmp_path)
        engine.keyboard_type("before")
        _set_layout(live, 1)
        assert "Russian" in _refused(probe, lambda: engine.keyboard_press("a"))
        engine.keyboard_press("ctrl+a")
        engine.keyboard_press("Delete")
        wait_for_entry_text(probe, "")
        typed = engine.keyboard_type("é", method="unicode")
        assert typed.route == "paste:ctrl+v"
        wait_for_entry_text(probe, "é")


@pytest.mark.qa("QA-INP-075")
def test_missing_libxkbcommon_refuses_characters_only(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """A client container without KWin may lack the library that reads the keymap."""
    with _desktop(monkeypatch, tmp_path, "es") as live:
        log_path = tmp_path / "probe-events.jsonl"
        process = spawn_probe(
            dbus_address=live.dbus_address, wayland_display=live.wayland_display, log_path=log_path
        )
        try:
            # The loader stops at the first library of this name, and this one is unusable.
            broken = tmp_path / "lib"
            broken.mkdir()
            for name in ("libxkbcommon.so.0", "libxkbcommon.so"):
                (broken / name).write_bytes(b"not a library")
            monkeypatch.setenv("LD_LIBRARY_PATH", str(broken))
            _connect(engine, live)
            probe = Probe.attach(
                engine, pid=process.pid, log_path=log_path, dbus_address=live.dbus_address
            )
            missing = (
                "Cannot read the desktop's keyboard layout: libxkbcommon not found. Install "
                "libxkbcommon (e.g. 'sudo pacman -S libxkbcommon' or "
                "'sudo apt install libxkbcommon0')."
            )
            assert _refused(probe, lambda: engine.keyboard_press("ctrl+a")) == missing
            assert _refused(probe, lambda: engine.keyboard_type("a")) == (
                f'{missing}\nRetry with method="unicode".'
            )
            assert _pressed(probe, "ctrl+Return") == ["Control_L", "Return"]
            engine.keyboard_type("/", method="unicode")
            wait_for_entry_text(probe, "/")
        finally:
            stop_process(process)
