"""End-to-end coverage for element_act: native AT-SPI actions by ref or strict locator.

The strict resolver is the 0.11 ``invoke_ui_action`` one, unchanged (G11): a
fail-closed, depth-64 walk that acts only on exactly one (element, action)
candidate. The KCalc and window-zoo tests drive the real path end to end and
read the outcome through independent oracles (``atspi_oracle``, the zoo's
press log, ``kwin_oracle``). ``test_elements_native.py``
pins the discovery refusals over fake accessibility trees.
"""

from __future__ import annotations

import os
import signal
import time
from typing import TYPE_CHECKING

import pytest
from atspi_oracle import AtspiNode, AtspiOracle
from kwin_oracle import KWinOracle
from window_zoo import APP_ID, MAIN_CAPTION, ZooProcess

from driver.models import (
    Locator,
    RefAddr,
    StrictAddr,
    Wait,
    WindowSelector,
)

if TYPE_CHECKING:
    from collections.abc import Callable, Iterator

    from driver.core import AutomationEngine
    from driver.models import AppLaunchResult, ElementList, SessionInfo

# How long KCalc gets to show the result of an action in its display.
DISPLAY_TIMEOUT_S = 10.0
# libatspi gives an application it learned about less than this long ago the
# startup timeout (15 s) instead of the method-call timeout (0.8 s); a stopped
# application is only probed after this, so each unreadable read fails fast.
ATSPI_APP_STARTUP_S = 16.0


# ── KCalc display through the independent AT-SPI oracle ─────────────────


def _session_dbus(engine: AutomationEngine) -> str:
    info = engine.session_info().session
    assert info is not None
    return info.dbus_address


def _kcalc_binary(nodes: list[AtspiNode]) -> str | None:
    """KCalc's binary display: the label right before the base label ``2`` (pre-order)."""
    for index, node in enumerate(nodes):
        if index == 0 or node.role != "label" or node.name != "2":
            continue
        previous = nodes[index - 1]
        if previous.role == "label" and previous.name is not None:
            return previous.name.replace(" ", "")
    return None


def _wait_for_binary(oracle: AtspiOracle, expected: str) -> None:
    oracle.wait_for(
        lambda nodes: _kcalc_binary(nodes) == expected, app="kcalc", timeout_s=DISPLAY_TIMEOUT_S
    )


def _assert_binary_stays(oracle: AtspiOracle, expected: str) -> None:
    """The display keeps ``expected`` (read twice, so a late action would show)."""
    for _ in range(2):
        actual = _kcalc_binary(oracle.walk("kcalc"))
        assert actual == expected, actual
        time.sleep(0.5)


def _kcalc_seven(engine: AutomationEngine) -> ElementList:
    found = engine.element_query(Locator(app="kcalc", query="Seven"))
    sevens = [e for e in found.elements if e.name == "Seven"]
    assert len(sevens) == 1, found.render()
    return found


def _press_seven(engine: AutomationEngine) -> StrictAddr:
    return StrictAddr(strict=Locator(query="Seven", app="kcalc"))


# ── KCalc (real AT-SPI) ───────────────────────────────


def test_element_act_works_on_background_window(
    kcalc_session: AutomationEngine,
    launch: Callable[..., AppLaunchResult],
    wait_for_app: Callable[[str], ElementList],
) -> None:
    dbus = _session_dbus(kcalc_session)
    launch("kwrite /tmp/kwin-mcp-action-background.txt")
    wait_for_app("kwrite")

    # Make the second app definitively foreground; KCalc must remain actionable
    # through its semantic accessibility interface without pointer coordinates.
    focused = kcalc_session.window_focus(WindowSelector(app_id="kwrite"))
    assert focused.window is not None and focused.window.active, focused.render()
    kwin = KWinOracle(dbus)
    active = kwin.active_window()
    assert active is not None and "kwrite" in active.resource_class.lower(), active

    result = kcalc_session.element_act(_press_seven(kcalc_session), "Press")
    assert result.dispatch == "confirmed", result.render()
    assert result.summary().startswith("Invoked AT-SPI action: Press on ["), result.render()

    _wait_for_binary(AtspiOracle(dbus), "111")

    # Invoking the background control must not require focusing KCalc first.
    active = kwin.active_window()
    assert active is not None and "kwrite" in active.resource_class.lower(), active


def test_element_act_fails_closed_on_ambiguous_match(
    kcalc_session: AutomationEngine,
) -> None:
    with pytest.raises(RuntimeError, match=r"^Refused ambiguous AT-SPI action:"):
        kcalc_session.element_act(StrictAddr(strict=Locator(query="button", app="kcalc")), "Press")


def test_element_act_respects_application_filter(
    kcalc_session: AutomationEngine,
) -> None:
    expected = (
        "No element matching query='Seven', app='definitely-not-kcalc' exposes AT-SPI "
        "action 'Press'. Matching elements expose: (none).\n"
    )
    with pytest.raises(RuntimeError) as failure:
        kcalc_session.element_act(
            StrictAddr(strict=Locator(query="Seven", app="definitely-not-kcalc")), "Press"
        )
    assert str(failure.value).startswith(expected), str(failure.value)


@pytest.mark.qa("QA-ELEM-046")
def test_element_act_exact_match_on_kcalc(kcalc_session: AutomationEngine) -> None:
    """Exact accessible names disambiguate Clear from KCalc's other clear buttons."""
    with pytest.raises(RuntimeError, match=r"^Refused ambiguous AT-SPI action:"):
        kcalc_session.element_act(StrictAddr(strict=Locator(query="Clear", app="kcalc")), "Press")

    cleared = kcalc_session.element_act(
        StrictAddr(strict=Locator(query="clear", app="kcalc", match="exact")), "Press"
    )
    assert cleared.action == "Press", cleared
    assert cleared.dispatch == "confirmed", cleared
    assert cleared.element is not None and cleared.element.name == "Clear", cleared
    assert cleared.summary().startswith("Invoked AT-SPI action: Press on "), cleared.render()

    # Neither a partial accessible name nor a role is an exact name.
    for query in ("Seve", "button"):
        with pytest.raises(
            RuntimeError,
            match=(
                rf"^No element matching query='{query}', match='exact', app='kcalc' "
                r"exposes AT-SPI action 'Press'\."
            ),
        ):
            kcalc_session.element_act(
                StrictAddr(strict=Locator(query=query, app="kcalc", match="exact")), "Press"
            )

    result = kcalc_session.element_act(
        StrictAddr(strict=Locator(query="seven", app="kcalc", match="exact")), "Press"
    )
    assert result.action == "Press" and result.dispatch == "confirmed", result
    assert result.element is not None and result.element.name == "Seven", result
    _wait_for_binary(AtspiOracle(_session_dbus(kcalc_session)), "111")


def test_element_act_spoken_match_on_kcalc(kcalc_session: AutomationEngine) -> None:
    """A dictated SEVEN. matches Seven; the preferred listed action is reported."""
    result = kcalc_session.element_act(
        StrictAddr(strict=Locator(query="SEVEN.", app="kcalc", match="spoken")),
        ["Press", "click"],
    )
    assert result.action == "Press" and result.dispatch == "confirmed", result
    assert result.element is not None and result.element.name == "Seven", result
    assert result.summary().startswith("Invoked AT-SPI action: Press on "), result.render()
    _wait_for_binary(AtspiOracle(_session_dbus(kcalc_session)), "111")


# ── QA items (real sessions) ─────────────────────────────────────────────


@pytest.fixture
def zoo_in_session(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    wait_for_app: Callable[[str], ElementList],
) -> Iterator[ZooProcess]:
    """A window zoo in a fresh virtual session, queryable over AT-SPI."""
    info = start_session()
    with ZooProcess(wayland_display=info.wayland_socket, dbus_address=info.dbus_address) as zoo:
        zoo.expect(f"window: {MAIN_CAPTION}")
        wait_for_app(APP_ID)
        yield zoo


def _zoo_presses(zoo: ZooProcess, name: str) -> int:
    return zoo.lines.count(f"pressed: {name}")


def _zoo_ok_button(engine: AutomationEngine) -> list[str]:
    """The actions the zoo's OK button exposes, read by the independent AT-SPI oracle."""
    nodes = AtspiOracle(_session_dbus(engine)).find(app=APP_ID, name="OK")
    buttons = [n for n in nodes if n.actions]
    assert len(buttons) == 1, nodes
    return list(buttons[0].actions)


@pytest.mark.qa("QA-ELEM-023")
def test_strict_address_unchanged_resolver_depth64_fail_closed(
    engine: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    wait_for_app: Callable[[str], ElementList],
) -> None:
    info = start_session()
    # The zoo registers first, so KCalc is a later sibling of the subtree that
    # becomes unreadable once the zoo is stopped.
    with ZooProcess(wayland_display=info.wayland_socket, dbus_address=info.dbus_address) as zoo:
        zoo.expect(f"window: {MAIN_CAPTION}")
        wait_for_app(APP_ID)
        launch("kcalc")
        wait_for_app("kcalc")
        _kcalc_seven(engine)
        time.sleep(ATSPI_APP_STARTUP_S)

        os.kill(zoo.pid, signal.SIGSTOP)
        try:
            # The lenient walk skips the unreadable zoo and still lists KCalc.
            found = engine.element_query(Locator(query="Seven"))
            assert [(e.app, e.name) for e in found.elements if e.name == "Seven"] == [
                ("kcalc", "Seven")
            ], found.render()

            # The strict walk fails closed: it names the zoo and how to scope around it.
            with pytest.raises(RuntimeError) as failure:
                engine.element_act(StrictAddr(strict=Locator(query="Seven")), "Press")
            message = str(failure.value)
            assert message.startswith(f"Incomplete discovery in application '{APP_ID}': "), message
            assert message.endswith(f"\nSet app='{APP_ID}' to scope the search."), message

            # Scoped to KCalc, the zoo is never read and the press goes through.
            result = engine.element_act(
                StrictAddr(strict=Locator(query="Seven", app="kcalc")), "Press"
            )
            assert result.dispatch == "confirmed", result.render()
            assert result.element is not None and result.element.app == "kcalc", result.render()
        finally:
            os.kill(zoo.pid, signal.SIGCONT)

        # Exactly one press reached KCalc: the refused act pressed nothing.
        oracle = AtspiOracle(info.dbus_address)
        _wait_for_binary(oracle, "111")
        _assert_binary_stays(oracle, "111")


@pytest.mark.qa("QA-ELEM-026")
def test_act_by_ref_presses_kcalc_seven(kcalc_session: AutomationEngine) -> None:
    # KCalc names its '7' key "Seven" (an independent oracle pins this).
    found = _kcalc_seven(kcalc_session)
    seven = next(e for e in found.elements if e.name == "Seven")
    role_found = kcalc_session.element_query(Locator(app="kcalc", query="Seven", role=seven.role))
    assert [e.name for e in role_found.elements] == ["Seven"], role_found.render()
    ref = role_found.elements[0].ref

    result = kcalc_session.element_act(RefAddr(ref=ref), "Press")
    assert result.tool == "element_act"
    assert result.dispatch == "confirmed" and result.dispatch_error is None, result.render()
    assert result.element is not None, result.render()
    assert result.element.name == "Seven" and result.element.ref == ref, result.render()
    assert result.summary() == (
        f'Invoked AT-SPI action: Press on [{seven.role}] "Seven" in {seven.app}'
    )
    _wait_for_binary(AtspiOracle(_session_dbus(kcalc_session)), "111")


@pytest.mark.qa("QA-ELEM-027")
def test_zero_candidates_error_lists_exposed_actions(
    engine: AutomationEngine, zoo_in_session: ZooProcess
) -> None:
    zoo = zoo_in_session
    exposed = _zoo_ok_button(engine)
    strict = StrictAddr(strict=Locator(app=APP_ID, query="OK"))
    # 'OK?' is a label without actions: it matches the query but is never a candidate.
    if "Press" not in exposed:
        with pytest.raises(RuntimeError) as failure:
            engine.element_act(strict, "Press")
        assert str(failure.value) == (
            f"No element matching query='OK', app='{APP_ID}' exposes AT-SPI action 'Press'. "
            f"Matching elements expose: {', '.join(exposed)}.\n"
            "Use one of those action names, or check the locator with element_query."
        )
        assert _zoo_presses(zoo, "OK") == 0

    result = engine.element_act(strict, exposed[0])
    assert result.dispatch == "confirmed", result.render()
    assert result.element is not None and result.element.name == "OK", result.render()
    zoo.expect("pressed: OK")
    time.sleep(0.5)
    assert _zoo_presses(zoo, "OK") == 1, zoo.lines


@pytest.mark.qa("QA-ELEM-028")
def test_action_name_ci_and_candidate_errors(
    kcalc_session: AutomationEngine,
) -> None:
    engine = kcalc_session
    dbus = _session_dbus(engine)
    oracle = AtspiOracle(dbus)
    seven = _press_seven(engine)

    # Action names compare case-insensitively.
    assert engine.element_act(seven, "press").dispatch == "confirmed"
    _wait_for_binary(oracle, "111")
    assert engine.element_act(seven, "PRESS").dispatch == "confirmed"
    _wait_for_binary(oracle, "1001101")  # 77

    seven_element = next(e for e in _kcalc_seven(engine).elements if e.name == "Seven")
    exposed = ", ".join(seven_element.actions)

    with pytest.raises(RuntimeError) as failure:
        engine.element_act(seven, "Pre")
    assert str(failure.value) == (
        "No element matching query='Seven', app='kcalc' exposes AT-SPI action 'Pre'. "
        f"Matching elements expose: {exposed}.\n"
        "Use one of those action names, or check the locator with element_query."
    )

    with pytest.raises(RuntimeError) as failure:
        engine.element_act(StrictAddr(strict=Locator(app="kcalc", query="zzz")), "Press")
    assert str(failure.value) == (
        "No element matching query='zzz', app='kcalc' exposes AT-SPI action 'Press'. "
        "Matching elements expose: (none).\n"
        "Use one of those action names, or check the locator with element_query."
    )

    with pytest.raises(RuntimeError) as failure:
        engine.element_act(
            StrictAddr(strict=Locator(app="kcalc", role=seven_element.role)), "Press"
        )
    message = str(failure.value)
    assert message.startswith("Refused ambiguous AT-SPI action: "), message
    assert f"elements matching role='{seven_element.role}', app='kcalc' expose 'Press': " in (
        message
    ), message
    assert f'[{seven_element.role}] "Seven" in kcalc (e' in message, message
    assert message.endswith("\nNarrow the locator (role, states, app) or act on one ref."), message

    # No refusal touched the display.
    _assert_binary_stays(oracle, "1001101")

    # Two 'Apply' buttons in the zoo: an unknown action lists what they expose,
    # an exposed one is refused as ambiguous with both candidates; none is pressed.
    session = engine.session_info().session
    assert session is not None
    with ZooProcess(
        wayland_display=session.wayland_socket,
        dbus_address=dbus,
    ) as zoo:
        zoo.expect(f"window: {MAIN_CAPTION}")
        engine.element_query(
            Locator(app=APP_ID, query="Apply"),
            wait=Wait(timeout_ms=15000),
        )
        apply = StrictAddr(strict=Locator(app=APP_ID, query="Apply"))
        with pytest.raises(RuntimeError) as failure:
            engine.element_act(apply, "Frobnicate")
        message = str(failure.value)
        assert message.startswith(
            f"No element matching query='Apply', app='{APP_ID}' exposes AT-SPI action "
            "'Frobnicate'. Matching elements expose: "
        ), message
        assert "(none)" not in message, message

        action = _zoo_apply_action(dbus)
        with pytest.raises(RuntimeError) as failure:
            engine.element_act(apply, action)
        message = str(failure.value)
        assert message.startswith(
            "Refused ambiguous AT-SPI action: 2 elements matching query='Apply', "
            f"app='{APP_ID}' expose '{action}': "
        ), message
        assert message.count('"Apply" in window-zoo (e') == 2, message
        time.sleep(0.5)
        assert _zoo_presses(zoo, "Apply") == 0, zoo.lines

    _assert_binary_stays(oracle, "1001101")


def _zoo_apply_action(dbus: str) -> str:
    nodes = AtspiOracle(dbus).find(app=APP_ID, name="Apply")
    assert len(nodes) == 2 and all(n.actions for n in nodes), nodes
    return nodes[0].actions[0]


def _kwrite_open_item(engine: AutomationEngine) -> str:
    """Ref of KWrite's File > Open… menu item (its QAction opens a modal file dialog)."""
    found = engine.element_query(Locator(app="kwrite", query="Open"), max_depth=30)
    items = [e for e in found.elements if e.role == "menu item" and e.name.rstrip(".…") == "Open"]
    assert len(items) == 1, found.render()
    assert "Press" in items[0].actions, found.render()
    return items[0].ref


@pytest.mark.qa("QA-ELEM-029")
def test_dispatch_confirmed_vs_sent_unconfirmed(
    kcalc_session: AutomationEngine,
    launch: Callable[..., AppLaunchResult],
    wait_for_app: Callable[[str], ElementList],
) -> None:
    engine = kcalc_session
    dbus = _session_dbus(engine)

    # A button press is answered at once: the dispatch is confirmed.
    confirmed = engine.element_act(_press_seven(engine), "Press")
    assert confirmed.dispatch == "confirmed" and confirmed.dispatch_error is None
    _wait_for_binary(AtspiOracle(dbus), "111")

    # Qt triggers a menu item's QAction inside the DoAction call, and KWrite's
    # File > Open… runs a modal file dialog there: the application cannot answer
    # the call until the dialog closes, so the dispatch stays unconfirmed.
    launch("kwrite")
    wait_for_app("kwrite")
    ref = _kwrite_open_item(engine)
    kwin = KWinOracle(dbus)
    before = {w.id for w in kwin.windows()}

    modal = engine.element_act(RefAddr(ref=ref), "Press")
    assert modal.dispatch == "sent_unconfirmed", modal.render()
    assert modal.dispatch_error, modal.render()
    element = modal.element
    assert element is not None and element.ref == ref, modal.render()
    assert modal.render().splitlines()[0] == (
        f"Sent AT-SPI action 'Press' to [{element.role}] \"{element.name}\" in "
        f"{element.app}, but the application did not confirm ({modal.dispatch_error}); "
        "the action may have run — check the UI before retrying."
    )

    # Exactly one modal: the unconfirmed action ran once and was not retried.
    kwin.wait_for_windows(lambda ws: any(w.id not in before for w in ws))
    time.sleep(2.0)
    added = [w for w in kwin.windows() if w.id not in before]
    assert len(added) == 1, added
    assert added[0].transient_for is not None or added[0].modal, added
