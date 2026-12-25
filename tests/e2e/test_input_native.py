"""Clipboard helpers, typing routes and pointer release of the binary, provoked from outside.

The binary is its own clipboard helper: it runs itself as ``__clipboard-owner`` for
``clipboard_write`` and as ``__clipboard-paste`` for unicode typing. ``replace_helper`` swaps that
process for a script, which is how a slow, stuck or failing helper is made. The compositor is
stopped or replaced for everything else.
"""

from __future__ import annotations

import contextlib
import os
import shlex
import shutil
import signal
import sys
import tempfile
import textwrap
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import TYPE_CHECKING, TypedDict

import pytest
from _suite_policy import require_or_skip
from atspi_oracle import AtspiOracle
from input_fakes import VirtualKeyboardCompositor, fake_kwin
from probe_session import (
    PROBE_APP,
    STATE_TIMEOUT_S,
    Probe,
    counts,
    field,
    of_kind,
    spawn_probe,
    start_probe_session,
    stop_process,
)
from session_harness import live_kwin
from test_atspi_start_native import DIRECT_START_ENV, STARTED_DIRECTLY, _deny_activation
from test_clipboard_helper_protocol import _Compositor, _kwin_pid
from test_held_input import _key_refusal
from test_keyboard_type import (
    HINT_MIME,
    SENTINEL,
    _focused_kwrite_text,
    _offered_types,
    _seed,
    _selection,
    _type,
    _wait_for_entry,
    _wait_until,
    _wl_paste,
)
from test_pointer_hold import STUCK_LIMIT

from driver._binary import BINARY
from driver.core import NO_CLIPBOARD_TEXT, AutomationEngine
from driver.models import HeldInput, Locator, WindowSelector

if TYPE_CHECKING:
    from collections.abc import Callable, Generator

    from driver.models import AppLaunchResult, ElementList, SessionInfo


class Address(TypedDict):
    dbus_address: str
    wayland_display: str


WRITE_TIMEOUT_SECONDS = 5.0
# Longer than any readiness guess, shorter than the bound of clipboard_write.
SLOW_SECONDS = 1.5
KOREAN = "안녕하세요"


def _helpers(display: str, name: str) -> set[int]:
    """Live helper processes of the binary on ``display``."""
    found = set()
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            argv = (entry / "cmdline").read_bytes().split(b"\0")
            variables = (entry / "environ").read_bytes().split(b"\0")
        except OSError:
            continue
        # A zombie has an empty cmdline.
        if name.encode() in argv and f"WAYLAND_DISPLAY={display}".encode() in variables:
            found.add(int(entry.name))
    return found


@pytest.fixture
def replace_helper(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> Generator[Callable[[str], None]]:
    """Run the engine so that a script can take the place of its helpers later."""
    # The name must be short, see _exec_redirect.py.
    descriptor, name = tempfile.mkstemp(prefix="", dir="/tmp")
    os.close(descriptor)
    stand_in = Path(name)
    stand_in.unlink()
    program = tmp_path / "redirected-server"
    tracer = Path(__file__).with_name("_exec_redirect.py")
    command = shlex.join([sys.executable, str(tracer), name, BINARY])
    program.write_text(f'#!/bin/sh\nexec {command} "$@"\n')
    program.chmod(0o755)
    monkeypatch.setattr("driver.core.BINARY", str(program))

    def replace(script: str) -> None:
        text = f"#!{sys.executable}\n{textwrap.dedent(script)}"
        stand_in.write_text(text, encoding="utf-8")
        stand_in.chmod(0o755)

    yield replace
    stand_in.unlink(missing_ok=True)


@pytest.mark.parametrize("change", ["removed", "upgraded"])
def test_a_running_server_survives_a_change_of_its_file(
    change: str,
    engine: AutomationEngine,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Every helper is the version that runs: supervisor, service lookup, clipboard, paste."""
    program = tmp_path / "agent-kwin"
    shutil.copy2(BINARY, program)
    monkeypatch.setattr("driver.core.BINARY", str(program))
    monkeypatch.setenv(DIRECT_START_ENV, "1")
    _deny_activation(tmp_path, monkeypatch)
    assert engine.session_info().session is None  # The server runs now.
    program.unlink()
    if change == "upgraded":
        program.write_text("#!/bin/sh\nexit 9\n")
        program.chmod(0o755)

    probe = start_probe_session(engine, tmp_path, enable_clipboard=True)
    session = engine.session_info().session
    assert session is not None
    assert session.warnings == [STARTED_DIRECTLY]
    engine.clipboard_write("kept")
    (owner,) = _helpers(session.wayland_socket, "__clipboard-owner")
    # As a program started by its path, for ps, pkill and the like.
    assert Path(f"/proc/{owner}/comm").read_text() == "agent-kwin\n"
    assert Path(f"/proc/{owner}/cmdline").read_bytes().split(b"\0")[0] == b"agent-kwin"
    _type(probe, KOREAN, "unicode")
    _wait_for_entry(probe, KOREAN)
    assert engine.clipboard_read().text == "kept"


# -- clipboard_read and clipboard_write --------------------------------------


@pytest.mark.qa("QA-CLIP-004")
@pytest.mark.qa("QA-CLIP-002")
def test_clipboard_needs_no_helper_programs(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """An empty PATH changes nothing; an empty selection is still wl-paste's error."""
    with live_kwin() as live:
        reference = _wl_paste(live.wayland_display, "--no-newline")
        assert reference.returncode != 0
        with monkeypatch.context() as patched:
            patched.setenv("PATH", str(tmp_path))
            engine.session_connect(
                dbus_address=live.dbus_address, wayland_display=live.wayland_display
            )
        with pytest.raises(RuntimeError) as excinfo:
            engine.clipboard_read()
        assert str(excinfo.value) == f"Failed to read clipboard: {reference.stderr.decode()}"
        engine.clipboard_write("héllo\n")
        assert _selection(live.wayland_display) == "héllo\n".encode()
        assert engine.clipboard_read().text == "héllo\n"


@pytest.mark.qa("QA-CLIP-004")
@pytest.mark.qa("QA-CLIP-002")
def test_unconfirmed_write_times_out_and_kills_its_owner(engine: AutomationEngine) -> None:
    with live_kwin() as live:
        display = live.wayland_display
        engine.session_connect(dbus_address=live.dbus_address, wayland_display=display)
        _seed(display, SENTINEL)
        compositor = _Compositor(_kwin_pid(live))
        compositor.stop()
        try:
            with ThreadPoolExecutor(max_workers=1) as pool:
                started = time.monotonic()
                call = pool.submit(engine.clipboard_write, "x")
                _wait_until(lambda: bool(_helpers(display, "__clipboard-owner")), "the owner")
                with pytest.raises(RuntimeError) as excinfo:
                    call.result(timeout=60)
                elapsed = time.monotonic() - started
            assert _helpers(display, "__clipboard-owner") == set()
        finally:
            compositor.resume()
        assert str(excinfo.value) == (
            "Failed to set clipboard: wl-copy did not confirm the selection within 5s"
        )
        assert WRITE_TIMEOUT_SECONDS * 0.9 <= elapsed <= WRITE_TIMEOUT_SECONDS * 3, elapsed
        assert _selection(display) == SENTINEL.encode()


@pytest.mark.qa("QA-CLIP-004")
@pytest.mark.qa("QA-CLIP-002")
@pytest.mark.parametrize("fails", [False, True], ids=["slow-success", "slow-failure"])
def test_write_waits_for_a_slow_owner(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    replace_helper: Callable[[str], None],
    fails: bool,
) -> None:
    """The result is the owner's own outcome, however late it comes within the bound."""
    info = start_session(enable_clipboard=True)
    _seed(info.wayland_socket, SENTINEL)
    outcome = "sys.exit(2)" if fails else f"os.execv({BINARY!r}, [{BINARY!r}, *sys.argv[1:]])"
    replace_helper(
        f"""
        import os, sys, time
        assert sys.argv[1:] == ["__clipboard-owner"]
        time.sleep({SLOW_SECONDS})
        {outcome}
        """
    )
    started = time.monotonic()
    if fails:
        with pytest.raises(RuntimeError) as excinfo:
            engine.clipboard_write("slow")
        assert str(excinfo.value) == "Failed to set clipboard: wl-copy exited with status 2"
    else:
        engine.clipboard_write("slow")
    assert time.monotonic() - started >= SLOW_SECONDS
    expected = SENTINEL if fails else "slow"
    assert _selection(info.wayland_socket) == expected.encode()
    assert engine.clipboard_read().text == expected


# -- unicode typing ----------------------------------------------------------

# Speaks the paste helper's line protocol, answers every phase except STALL, and logs each
# command it reads, so the test sees whether RESTORE was still sent.
_STALLING_HELPER = """
import os, sys, time
assert sys.argv[1:] == ["__clipboard-paste"]
stall = {stall!r}
log = open({log!r}, "a", buffering=1)
log.write(f"pid {{os.getpid()}}\\n")
stdin = sys.stdin.buffer
def say(event):
    if event != stall:
        print(event, flush=True)
while line := stdin.readline():
    command = line.decode().split()
    log.write(command[0] + "\\n")
    if command[0] == "COPY":
        stdin.read(int(command[1]))
        say("READY")
    elif command[0] == "ARM":
        say("ARMED")
        if stall != "ARMED":
            say("TRANSFERRED")
    elif command[0] == "RESTORE":
        say("RESTORED")
log.write("eof\\n")
time.sleep(30)
"""


@pytest.mark.qa("QA-INP-065")
@pytest.mark.parametrize(
    ("stall", "bound", "sent"),
    [
        ("READY", 10.0, ["COPY"]),
        ("ARMED", 2.0, ["COPY", "ARM", "RESTORE"]),
        ("TRANSFERRED", 4.0, ["COPY", "ARM", "RESTORE"]),
        ("RESTORED", 5.0, ["COPY", "ARM", "RESTORE"]),
    ],
    ids=["ready-10s", "armed-2s", "transferred-4s", "restore-5s"],
)
def test_paste_helper_phase_timeouts(
    engine: AutomationEngine,
    replace_helper: Callable[[str], None],
    tmp_path: Path,
    stall: str,
    bound: float,
    sent: list[str],
) -> None:
    """A helper stalling in one phase fails the paste after that phase's bound.

    Once the helper owns the text, RESTORE is still sent whatever phase stalled. The paste chord
    goes out only after ARMED.
    """
    probe = start_probe_session(engine, tmp_path)
    log = tmp_path / "helper.log"
    replace_helper(_STALLING_HELPER.format(stall=stall, log=str(log)))
    mark = probe.mark()
    try:
        started = time.monotonic()
        with pytest.raises(RuntimeError) as excinfo:
            engine.keyboard_type("é", method="unicode")
        elapsed = time.monotonic() - started
        assert str(excinfo.value) == "Failed to type unicode: 'é'"
        assert bound * 0.9 <= elapsed <= bound * 3, (stall, elapsed)
        commands = log.read_text(encoding="utf-8").splitlines()
        assert [c for c in commands if c in {"COPY", "ARM", "RESTORE"}] == sent, commands
        pressed = [e["key"] for e in of_kind(probe.settle(since=mark), "key_press")]
        assert pressed == ([] if stall in {"READY", "ARMED"} else ["Control_L", "v"])
    finally:
        lines = log.read_text(encoding="utf-8").splitlines() if log.exists() else []
        for line in lines:
            if line.startswith("pid "):
                with contextlib.suppress(ProcessLookupError):
                    os.kill(int(line.split()[1]), signal.SIGKILL)


@pytest.mark.qa("QA-INP-059")
@pytest.mark.qa("QA-INP-039")
def test_unicode_paste_route_and_its_chord(
    engine: AutomationEngine,
    launch: Callable[..., AppLaunchResult],
    wait_for_app: Callable[[str], ElementList],
    tmp_path: Path,
) -> None:
    """KWin has no virtual keyboard, so text is pasted: Ctrl+V, or Ctrl+Shift+V in a terminal."""
    # Without enable_clipboard: the unicode method has its own private helper.
    probe = start_probe_session(engine, tmp_path)
    result, events = _type(probe, KOREAN, "unicode")
    assert (result.route, result.chars) == ("paste:ctrl+v", 5)
    assert result.render() == f"Typed unicode: {KOREAN!r}\nRoute: paste:ctrl+v; 5 characters"
    assert [(e["kind"], e["key"]) for e in events] == [
        ("key_press", "Control_L"),
        ("key_press", "v"),
        ("key_release", "v"),
        ("key_release", "Control_L"),
    ]
    _wait_for_entry(probe, KOREAN)
    keys = engine.keyboard_type("abc")
    assert (keys.route, keys.chars) == ("keys", 3)
    _wait_for_entry(probe, KOREAN + "abc")
    # The unicode method does not open the gate of clipboard_read.
    with pytest.raises(RuntimeError) as excinfo:
        engine.clipboard_read()
    assert str(excinfo.value) == NO_CLIPBOARD_TEXT

    launch("konsole --separate -e cat")
    wait_for_app("konsole")
    engine.window_focus(WindowSelector(app_id="org.kde.konsole"))
    terminal = engine.keyboard_type(KOREAN, method="unicode")
    assert terminal.route == "paste:ctrl+shift+v", terminal.render()


@pytest.mark.qa("QA-INP-059")
@pytest.mark.qa("QA-INP-039")
def test_unicode_through_a_virtual_keyboard(engine: AutomationEngine, tmp_path: Path) -> None:
    """Where the compositor has a virtual keyboard, text is typed on it, and nothing else is used.

    The route presses none of the session's keys, so a held ctrl neither matters nor changes.
    """
    # More distinct characters than one keymap page holds, so the keymap is replaced once.
    text = "한글 é\tA\n" + "".join(chr(code) for code in range(0x3041, 0x3041 + 60)) + "é"
    compositor = VirtualKeyboardCompositor(tmp_path / "wayland")
    try:
        with fake_kwin(compositor.display) as kwin:
            info = engine.session_connect(
                dbus_address=kwin.dbus_address, wayland_display=compositor.display
            )
            assert info.input_backend == "eis", info.render()
            engine.keyboard_hold("press", "ctrl")
            kwin.forget()
            typed = engine.keyboard_type(text, method="unicode")
            assert typed.route == "wtype" and typed.held == HeldInput(keys=["ctrl"])
            assert typed.chars == len(text)
            assert compositor.typed == text
            assert kwin.events() == []
            assert engine.keyboard_hold("release", "ctrl").held == HeldInput()
            engine.session_stop()
    finally:
        compositor.close()


@pytest.mark.qa("QA-INP-059")
@pytest.mark.qa("QA-INP-039")
def test_paste_chord_touching_a_held_ctrl_is_refused(
    engine: AutomationEngine, tmp_path: Path
) -> None:
    probe = start_probe_session(engine, tmp_path, enable_clipboard=True)
    engine.clipboard_write("before-paste")
    engine.keyboard_hold("press", "ctrl")
    probe.wait_status("raw_events:", lambda s: field(s, "held_mods") == "ctrl")
    mark = probe.mark()
    with pytest.raises(RuntimeError) as refused:
        engine.keyboard_type("한글", method="unicode")
    assert str(refused.value) == _key_refusal("keyboard_type", "ctrl")
    assert engine.clipboard_read().text == "before-paste"
    assert engine.session_info().held == HeldInput(keys=["ctrl"])
    time.sleep(0.5)
    assert probe.events_since(mark) == []
    assert engine.session_stop().released == HeldInput(keys=["ctrl"])


@pytest.mark.qa("QA-INP-064")
@pytest.mark.slow
def test_pasted_text_is_marked_as_a_secret(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    wait_for_app: Callable[[str], ElementList],
    tmp_path: Path,
) -> None:
    """KWrite is frozen while the test looks at the offer, so the paste cannot complete."""
    info = start_session()
    socket = info.wayland_socket
    kwrite = launch(f"kwrite {tmp_path / 'hint.txt'}")
    wait_for_app("kwrite")
    engine.window_focus(WindowSelector(app_id="org.kde.kwrite"))
    atspi = AtspiOracle(info.dbus_address)
    _seed(socket, SENTINEL)
    os.kill(kwrite.pid, signal.SIGSTOP)
    try:
        with ThreadPoolExecutor(max_workers=1) as pool:
            call = pool.submit(engine.keyboard_type, "pässwörd", "unicode")
            _wait_until(lambda: HINT_MIME in _offered_types(socket), "the transient offer")
            types = _offered_types(socket)
            hint = _wl_paste(socket, "--no-newline", "--type", HINT_MIME).stdout
            # The chord follows the offer within milliseconds; the app then has 4 s to paste.
            time.sleep(0.5)
            assert not call.done()
            os.kill(kwrite.pid, signal.SIGCONT)
            result = call.result(timeout=60)
    finally:
        os.kill(kwrite.pid, signal.SIGCONT)
    assert hint == b"secret"
    assert types == {"text/plain;charset=utf-8", "text/plain", HINT_MIME}
    assert result.route == "paste:ctrl+v", result.render()
    _wait_until(lambda: _focused_kwrite_text(atspi) == "pässwörd", "the pasted text")
    _wait_until(lambda: HINT_MIME not in _offered_types(socket), "the hint to go away")
    assert _selection(socket) == SENTINEL.encode()


# -- pointer -----------------------------------------------------------------


@pytest.mark.qa("QA-INP-030")
def test_release_frees_a_button_another_client_left_pressed(
    engine: AutomationEngine, tmp_path: Path
) -> None:
    """A second server on the same session holds the button; the first one never did."""
    probe = start_probe_session(engine, tmp_path)
    session = engine.session_info().session
    assert session is not None
    target = probe.to_global(300, 200)
    mark = probe.park()
    other = AutomationEngine()
    try:
        info = other.session_connect(
            dbus_address=probe.dbus_address, wayland_display=session.wayland_socket
        )
        if info.input_backend is None:
            require_or_skip("eis-second-client", f"{STUCK_LIMIT} ({info.warnings})", os.environ)
        other.pointer_hold("press", target)
        probe.wait_events(lambda evs: bool(of_kind(evs, "button_press")), since=mark)
        stuck = probe.wait_status("hold_status:", lambda s: field(s, "held") == "left")
        assert counts(stuck, "left") == (1, 0), stuck

        # Unparsed, because the text names the program.
        result = engine._request(
            "tools/call",
            {
                "name": "pointer_hold",
                "arguments": {"phase": "release", "target": target.model_dump()},
            },
        )
        structured = result["structuredContent"]
        assert structured["changed"] is False
        assert structured["held"] == {"buttons": [], "keys": []}
        assert result["content"][0]["text"] == (
            f"Button left released at ({target.x}, {target.y}) (it was not held by agent-kwin)"
        )
        deadline = time.monotonic() + STATE_TIMEOUT_S
        while not of_kind(probe.events_since(mark), "button_release"):
            if time.monotonic() >= deadline:
                require_or_skip("eis-cross-device-release", STUCK_LIMIT, os.environ)
            time.sleep(0.1)
        released = probe.wait_status("hold_status:", lambda s: field(s, "held") == "none")
        assert counts(released, "left") == (1, 1), released
    finally:
        other.session_stop()
        other.close()


@pytest.mark.qa("QA-INP-024")
def test_interrupted_drag_releases_button_then_modifier(tmp_path: Path) -> None:
    """A drag that fails after its press lets go of both, in reverse order; nothing is latched.

    A second server watches the app, so the one that is terminated only ever sends input.
    """
    with live_kwin() as live:
        address = Address(dbus_address=live.dbus_address, wayland_display=live.wayland_display)
        log = tmp_path / "events.jsonl"
        app = spawn_probe(**address, log_path=log)
        dragging, watching = AutomationEngine(), AutomationEngine()
        try:
            dragging.session_connect(**address)
            watching.session_connect(**address)
            probe = Probe.attach(
                watching, pid=app.pid, log_path=log, dbus_address=live.dbus_address
            )
            mark = probe.park()
            start, end = probe.to_global(100, 300), probe.to_global(400, 300)
            with ThreadPoolExecutor(max_workers=1) as pool:
                call = pool.submit(
                    dragging.pointer_drag, start, end, modifiers="ctrl", dwell_ms=30_000
                )
                probe.wait_events(
                    lambda evs: any(
                        probe.to_global(e["x"], e["y"]) == end for e in of_kind(evs, "motion")
                    ),
                    since=mark,
                )
                assert not of_kind(probe.events_since(mark), "button_release")
                assert dragging._server is not None
                dragging._server.terminate()
                with pytest.raises(RuntimeError):
                    call.result(timeout=20)
            probe.wait_events(lambda evs: bool(of_kind(evs, "key_release")), since=mark)
            wanted = ("key_press", "button_press", "button_release", "key_release")
            order = [
                (e["kind"], e.get("key") or e.get("button"))
                for e in of_kind(probe.settle(since=mark), *wanted)
            ]
            assert order == [
                ("key_press", "Control_L"),
                ("button_press", "left"),
                ("button_release", "left"),
                ("key_release", "Control_L"),
            ]

            assert field(probe.status("raw_events:"), "held_mods") == "none"
            assert field(probe.status("hold_status:"), "held") == "none"
            watching.keyboard_type("lowercase-clean")
            _wait_for_entry(probe, "lowercase-clean")
            before = probe.status("click_status:")
            watching.pointer_click(probe.center("Click Target"), button="right")
            clicked = probe.wait_status("click_status:", lambda s: s != before)
            assert (field(clicked, "button"), field(clicked, "modifiers")) == ("right", "none")
            watching.session_stop()
        finally:
            dragging.close()
            watching.close()
            stop_process(app)


def test_stop_right_after_keys_leaves_the_app_running(tmp_path: Path) -> None:
    """GTK 3 crashes when an AT-SPI client leaves the bus while the app handles key events.

    About one stop in ten did that on Fedora when the connection closed at once after the keys.
    """
    with live_kwin() as live:
        address = Address(dbus_address=live.dbus_address, wayland_display=live.wayland_display)
        log = tmp_path / "events.jsonl"
        app = spawn_probe(**address, log_path=log)
        engine = AutomationEngine()
        try:
            engine.session_connect(**address)
            Probe.attach(engine, pid=app.pid, log_path=log, dbus_address=live.dbus_address)
            for attempt in range(60):
                engine.element_query(Locator(app=PROBE_APP, query="raw_events:"))
                engine.keyboard_press("ctrl+a")
                engine.session_stop()
                time.sleep(0.25)
                assert app.poll() is None, f"stop {attempt} ended the app: {app.returncode}"
                engine.session_connect(**address)
            engine.session_stop()
        finally:
            engine.close()
            stop_process(app)
