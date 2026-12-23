"""Window, Wayland and MCP errors when KWin does not answer or lacks input.

A stopped compositor stands for a KWin query that times out, and a KWin configuration without the
EIS plugin for a missing input backend.
"""

from __future__ import annotations

import os
import re
import signal
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from typing import TYPE_CHECKING

import pytest
from elements_fakes import wait_until
from kwin_oracle import KWinOracle
from mcp_harness import ERAS, TOOL_NAMES, running_client
from session_harness import live_kwin
from test_elements_native import _script_loads
from test_mcp_errors import (
    MINIMAL_ARGUMENTS,
    NO_INPUT,
    SESSION_ARGUMENTS,
    _error_table,
    _tool_error,
)
from test_wayland_list import _client_ids_masked, _globals_of, _raw_lines
from test_window_place_desktop import UNKNOWN_ID, _add_two_desktops, _kcalc_windows, _window
from test_window_selector_errors import EMPTY_SELECTOR, PLACE_NEEDS_A_PART

from driver.core import AutomationEngine
from driver.models import PartialRect, WindowPlaceResult, WindowSelector

if TYPE_CHECKING:
    from collections.abc import Callable, Iterator
    from pathlib import Path

    from session_harness import LiveKWin

QUERY_TIMEOUT = "KWin query timed out after 30s"
# KWin stopped after it had accepted the script, not before.
SCRIPT_TIMEOUT = "KWin did not answer the script within 5s"
# Interfaces whose details wayland-info prints only since wayland-utils 1.3.0.
NEW_DETAILS = {"wp_color_manager_v1", "wp_color_representation_manager_v1"}


@pytest.fixture
def anyio_backend() -> str:
    return "asyncio"


def _bus_address(engine: AutomationEngine) -> str:
    info = engine.session_info().session
    assert info is not None
    return info.dbus_address


def _kwin_pid(dbus_address: str) -> int:
    import dbus.bus

    bus = dbus.bus.BusConnection(dbus_address)
    try:
        name = "org.freedesktop.DBus"
        method = "GetConnectionUnixProcessID"
        return int(
            bus.call_blocking(name, "/org/freedesktop/DBus", name, method, "s", ("org.kde.KWin",))
        )
    finally:
        bus.close()


# ── KWin does not answer ─────────────────────────────────────────────────


@pytest.fixture
def connected() -> Iterator[Callable[[LiveKWin], AutomationEngine]]:
    engines: list[AutomationEngine] = []

    def connect(live: LiveKWin) -> AutomationEngine:
        engine = AutomationEngine()
        engines.append(engine)
        engine.session_connect(dbus_address=live.dbus_address, wayland_display=live.wayland_display)
        return engine

    yield connect
    for engine in engines:
        engine.session_stop()
        engine.close()


@pytest.mark.qa("QA-WIN-009")
@pytest.mark.qa("QA-ESC-012")
@pytest.mark.timeout(300)
def test_stopped_kwin_times_out_every_query(
    connected: Callable[[LiveKWin], AutomationEngine],
) -> None:
    """window_list, window_focus and wayland_list, at the same time on one stopped compositor."""

    def failure(call: Callable[[], object]) -> tuple[str, float]:
        started = time.monotonic()
        with pytest.raises(RuntimeError) as raised:
            call()
        return str(raised.value), time.monotonic() - started

    with live_kwin() as live, ThreadPoolExecutor() as pool:
        lister, focuser, wayland = (connected(live) for _ in range(3))
        selector = WindowSelector(app_id="kcalc")
        kwin = _kwin_pid(live.dbus_address)
        os.kill(kwin, signal.SIGSTOP)
        try:
            calls: list[Callable[[], object]] = [
                lambda: lister.window_list(selector),
                lambda: focuser.window_focus(selector),
                wayland.wayland_list,
            ]
            listed, focused, globals_ = pool.map(failure, calls)
        finally:
            os.kill(kwin, signal.SIGCONT)
        for message, elapsed in (listed, focused):
            assert message == f"Window list unavailable: {QUERY_TIMEOUT}"
            assert 24 <= elapsed < 45, elapsed
        assert globals_[0] == "wayland-info failed: timed out after 10 seconds"
        assert 10 <= globals_[1] < 30, globals_
        # The sessions are unaffected by the failed queries.
        assert lister.window_list(selector).windows == []
        assert wayland.wayland_list(filter="wl_compositor").globals


@pytest.mark.qa("QA-WIN-029")
@pytest.mark.timeout(300)
@pytest.mark.parametrize("move", [False, True], ids=["frame", "frame-and-desktop"])
def test_place_reports_a_failed_readback(kcalc_session: AutomationEngine, move: bool) -> None:
    """KWin stops answering once every part was requested, so nothing can be observed."""
    dbus_address = _bus_address(kcalc_session)
    oracle = KWinOracle(dbus_address)
    first, second, _ = _add_two_desktops(oracle)
    (kcalc,) = _kcalc_windows(oracle, 1)
    assert kcalc.frame is not None and kcalc.pid is not None
    width = kcalc.frame.as_ints()[2] + 40
    kwin = _kwin_pid(dbus_address)
    # Scripts before the readback: list, set the frame; also check and set the desktop.
    requests = 4 if move else 2
    # A stopped client cannot redraw, so the new width stays pending and the readback repeats.
    os.kill(kcalc.pid, signal.SIGSTOP)
    try:
        with _script_loads(dbus_address) as loads, ThreadPoolExecutor() as pool:
            place = pool.submit(
                kcalc_session.window_place,
                WindowSelector(id=kcalc.id),
                frame=PartialRect(width=width),
                desktop=second if move else None,
            )
            wait_until(lambda: len(loads) > requests or place.done(), "the readback")
            os.kill(kwin, signal.SIGSTOP)
            result = place.result(timeout=120)
    finally:
        os.kill(kwin, signal.SIGCONT)
        os.kill(kcalc.pid, signal.SIGCONT)
    assert result.window is None, result
    assert result.observation_error in (QUERY_TIMEOUT, SCRIPT_TIMEOUT), result
    assert result.applied.frame is False, result
    assert result.applied.desktop is (False if move else None), result
    assert result.pending == ["width"], result
    assert result.current_desktop_after is None, result
    assert (
        f"observation failed: {result.observation_error} (the window may already have moved)"
        in (result.render().splitlines())
    )

    # KWin did apply the request; only the readback failed. A window that went to a hidden desktop
    # before it could redraw keeps its old width on some KWin versions.
    if move:
        assert _window(oracle, kcalc.id).desktops == (second,)
        return
    assert _window(oracle, kcalc.id).desktops == (first,)

    def applied() -> bool:
        frame = _window(oracle, kcalc.id).frame
        return frame is not None and frame.as_ints()[2] == width

    wait_until(applied, "the new width")


# ── refusals ─────────────────────────────────────────────────────────────


@pytest.mark.qa("QA-WIN-026")
def test_unknown_window_or_desktop_changes_nothing(kcalc_session: AutomationEngine) -> None:
    oracle = KWinOracle(_bus_address(kcalc_session))
    first, second, third = _add_two_desktops(oracle)
    (kcalc,) = _kcalc_windows(oracle, 1)
    with pytest.raises(ValueError, match=r"^No window with id '\{0{8}-"):
        kcalc_session.window_place(WindowSelector(id=UNKNOWN_ID), desktop=second)
    # Ids only: pager positions, names and the empty string never match.
    for desktop in ("1", "2", "", "Two", UNKNOWN_ID.strip("{}")):
        with pytest.raises(RuntimeError) as error:
            kcalc_session.window_place(WindowSelector(id=kcalc.id), desktop=desktop)
        assert str(error.value) == (
            f"No virtual desktop with id {desktop!r} (unknown desktop id); nothing was changed.\n"
            f"Use an id from desktop_list: '{first}', '{second}', '{third}'."
        )
    # A position is not accepted as a number either.
    with pytest.raises(ValueError, match="desktop\n  Input should be a valid string"):
        window = WindowSelector(id=kcalc.id)
        kcalc_session._call(WindowPlaceResult, "window_place", window=window, desktop=2)
    assert _window(oracle, kcalc.id).desktops == (first,)
    assert oracle.current_desktop().id == first


def test_selector_or_placement_without_content_is_refused(kcalc_session: AutomationEngine) -> None:
    oracle = KWinOracle(_bus_address(kcalc_session))
    (kcalc,) = _kcalc_windows(oracle, 1)
    empty = [WindowSelector(), WindowSelector(id=None, app_id=None, caption=None)]
    calls: list[tuple[Callable[[], object], tuple[str, str]]] = [
        (lambda: kcalc_session.window_place(WindowSelector(id=kcalc.id)), PLACE_NEEDS_A_PART)
    ]
    for selector in empty:
        calls += [
            (partial(kcalc_session.window_focus, selector), EMPTY_SELECTOR),
            (partial(kcalc_session.window_close, selector), EMPTY_SELECTOR),
            (partial(kcalc_session.window_place, selector, desktop="desktop"), EMPTY_SELECTOR),
        ]
    for call, message in calls:
        with pytest.raises(ValueError) as refused:
            call()
        assert str(refused.value) == "\n".join(message)
    after = oracle.window(kcalc.id)
    assert after is not None and after.frame == kcalc.frame and after.desktops == kcalc.desktops


@pytest.mark.qa("QA-MCP-013")
@pytest.mark.anyio
@pytest.mark.parametrize("era", ERAS)
async def test_every_tool_error_has_its_two_lines(era: str, tmp_path: Path) -> None:
    async with running_client(era, "--screenshot-images") as client:

        async def listing_unchanged() -> None:
            assert [tool.name for tool in await client.list_tools()] == list(TOOL_NAMES)

        await _error_table(client, listing_unchanged)

    # KWin reads this as a system default; without its EIS plugin there is no input backend.
    (tmp_path / "kwinrc").write_text("[Plugins]\neisEnabled=false\n")
    config_dirs = f"{tmp_path}:{os.environ.get('XDG_CONFIG_DIRS') or '/etc/xdg'}"
    async with running_client(era, env={"XDG_CONFIG_DIRS": config_dirs}) as client:
        info, _ = await client.call_structured("session_start", SESSION_ARGUMENTS)
        try:
            assert info["input_backend"] is None, info
            for tool in ("pointer_click", "keyboard_press", "touch_tap"):
                assert await _tool_error(client, tool, MINIMAL_ARGUMENTS[tool]) == NO_INPUT
        finally:
            await client.call_structured("session_stop")


# ── wayland_list ─────────────────────────────────────────────────────────


def _sections(lines: list[str]) -> list[list[str]]:
    """The line of each global with the detail lines below it."""
    sections: list[list[str]] = []
    for line in lines:
        if line.startswith("interface: "):
            sections.append([])
        sections[-1].append(_client_ids_masked(line))
    return sections


@pytest.mark.qa("QA-ESC-010")
def test_globals_and_details_match_wayland_info(kcalc_session: AutomationEngine) -> None:
    result = kcalc_session.wayland_list()
    raw = _raw_lines(kcalc_session)
    assert result.globals == _globals_of(raw)
    assert {"wl_compositor", "wl_seat", "wl_output"} <= {item.interface for item in result.globals}
    version = subprocess.run(["wayland-info", "--version"], capture_output=True, text=True).stdout
    for ours, theirs in zip(_sections(result.lines), _sections(raw), strict=True):
        found = re.match(r"interface: '([^']+)'", ours[0])
        assert found is not None, ours
        if len(theirs) == 1 and found[1] in NEW_DETAILS:
            assert ours[0] == theirs[0], version
        else:
            assert ours == theirs, version
    assert result.render() == "\n".join(result.lines)


@pytest.mark.qa("QA-ESC-012")
def test_unreachable_compositor_is_reported(
    connected: Callable[[LiveKWin], AutomationEngine],
) -> None:
    with live_kwin() as live:
        engine = connected(live)
        hidden = live.socket_path.with_suffix(".hidden")
        live.socket_path.rename(hidden)
        try:
            with pytest.raises(RuntimeError) as failure:
                engine.wayland_list()
        finally:
            hidden.rename(live.socket_path)
        assert str(failure.value) == (
            "wayland-info failed: failed to create display: No such file or directory\n"
        )
        assert engine.wayland_list(filter="wl_compositor").globals
