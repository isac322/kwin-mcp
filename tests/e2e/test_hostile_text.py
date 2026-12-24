"""Strings chosen by an app cannot pass for lines, fields or refs of a result text.

The apps here put line breaks, quotes and whole forged lines into every string an app controls.
The structured content must keep those strings exactly; the text must keep each in its field.
"""

from __future__ import annotations

import re
import subprocess
from typing import TYPE_CHECKING

import pytest
from elements_fakes import FakeApp, Node, button
from hostile_text import (
    ACTION,
    APP,
    APP_ID,
    CAPTION,
    ERROR,
    MARK,
    NAME,
    ROLE,
    assert_contained,
    outside_quotes,
    window_command,
)
from kwin_oracle import KWinOracle

from driver.models import Locator, PartialRect, RefAddr, StrictAddr, Wait, WindowSelector

if TYPE_CHECKING:
    from collections.abc import Callable

    from driver.core import AutomationEngine
    from driver.models import AppLaunchResult, SessionInfo

HOSTILE = Locator(app="hostile")


@pytest.mark.qa("QA-ELEM-043")
def test_element_strings_stay_in_their_fields(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    children = [Node(NAME, role=ROLE, actions=[ACTION, "Press"]), button("plain")]
    with FakeApp(start_session().dbus_address, APP, children):
        found = engine.element_query(HOSTILE)
        text = found.render()

    app, hostile, plain = found.elements
    assert (app.name, app.app, hostile.name, hostile.role) == (APP, APP, NAME, ROLE)
    assert hostile.actions == [ACTION, "Press"]
    assert_contained(text, 2 + len(found.elements))
    refs = re.findall(r"\[ref=([^],]+)", outside_quotes(text))
    assert refs == [element.ref for element in found.elements], text
    # Ordinary strings keep their plain form.
    assert f'- [button] "plain" (enabled, visible) @ unavailable ({plain.unavailable})' in text
    assert "[actions: Press]" in text


@pytest.mark.qa("QA-ELEM-043")
def test_action_results_and_refusals_keep_app_strings_in_their_fields(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    def refusal(address: StrictAddr | RefAddr, action: str) -> str:
        with pytest.raises(RuntimeError) as refused:
            engine.element_act(address, action)
        return str(refused.value)

    bus = start_session().dbus_address
    hostile = Node(NAME, role=ROLE, actions=[ACTION], do_action="error", error=ERROR)
    everything = StrictAddr(strict=Locator(app="hostile", query="Cancel"))
    with FakeApp(bus, APP, [hostile, hostile]):
        # Two candidates, then none.
        assert_contained(refusal(everything, ACTION), 2)
        assert_contained(refusal(everything, "Nope"), 2)
        ref = RefAddr(ref=engine.element_query(HOSTILE).elements[1].ref)
        assert_contained(refusal(ref, "Nope"), 2)
        sent = engine.element_act(ref, ACTION)
        assert sent.dispatch == "sent_unconfirmed"
        assert sent.dispatch_error is not None and ERROR in sent.dispatch_error
        assert_contained(sent.render(), 2)
    with FakeApp(bus, APP, [Node(NAME, role=ROLE, actions=[ACTION])]):
        assert_contained(engine.element_act(everything, ACTION).render(), 2)
    unreadable = Node(NAME, actions=["Press"], fault="name", error=ERROR)
    with FakeApp(bus, APP, [unreadable]):
        assert_contained(refusal(StrictAddr(strict=Locator(app="hostile", query="x")), "Press"), 2)
        assert_contained(refusal(StrictAddr(strict=Locator(role="button")), "Press"), 2)


@pytest.mark.qa("QA-ELEM-043")
def test_notes_on_an_incomplete_result_keep_app_strings_in_their_fields(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    once = Wait(until="absent", timeout_ms=0)
    with FakeApp(start_session().dbus_address, APP, [Node(NAME, role=ROLE)]) as app:
        renamed = engine.element_query(Locator(app="hostile", query="Cancel", role="x"), wait=once)
        assert_contained(renamed.render(), 3)
        app.set_delay(5.0)  # longer than any answer is waited for
        silent = engine.element_query(HOSTILE, wait=once)
    assert [unanswered.app for unanswered in silent.unanswered] == [APP]
    assert_contained(silent.render(), 3)


def test_window_strings_stay_in_their_fields(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
) -> None:
    oracle = KWinOracle(start_session().dbus_address)
    launch(window_command())
    launch(window_command())
    windows = oracle.wait_for_windows(lambda found: len(found) == 2)
    assert {(w.resource_class, w.caption) for w in windows} == {(APP_ID, windows[0].caption)}

    listed = engine.window_list(WindowSelector(app_id="hostile"))
    assert [w.app_id for w in listed.windows] == [APP_ID, APP_ID]
    assert all(w.caption.startswith(CAPTION.strip("\u202e ")) for w in listed.windows)
    assert_contained(listed.render(), 1 + 2 * 7)
    with pytest.raises(RuntimeError, match="2 windows match") as ambiguous:
        engine.window_focus(WindowSelector(app_id="hostile"))
    assert_contained(str(ambiguous.value), 2)

    target = WindowSelector(id=windows[0].id)
    assert_contained(engine.window_focus(target).render(), 1 + 7)
    placed = engine.window_place(target, frame=PartialRect(x=10, y=20)).render()
    assert MARK in placed and MARK not in outside_quotes(placed), placed
    assert_contained(engine.window_close(target).render(), 1)


def test_desktop_name_stays_in_its_field(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    name = f'Two" [current]\n- "{MARK}" [current]\n    id: {MARK}'
    subprocess.run(
        [
            "dbus-send",
            f"--bus={start_session().dbus_address}",
            "--print-reply",
            "--dest=org.kde.KWin",
            "/VirtualDesktopManager",
            "org.kde.KWin.VirtualDesktopManager.createDesktop",
            "uint32:1",
            f"string:{name}",
        ],
        check=True,
        capture_output=True,
        timeout=15,
    )
    desktops = engine.desktop_list()
    assert [desktop.name for desktop in desktops.desktops][1:] == [name]
    assert_contained(desktops.render(), 1 + 2 * 2)
