"""Accessibility failures that no real application produces on demand.

A connection to the accessibility bus is cut or stalled by ``BusProxy``. Unreadable
elements, refused actions and requests that do not end come from an application of the
test's own (``FakeApp``).
"""

from __future__ import annotations

import contextlib
import os
import signal
import subprocess
import threading
import time
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from _asserts import has_kcalc_binary
from atspi_oracle import AtspiOracle
from elements_fakes import BusProxy, FakeApp, Node, a11y_address, button, nested, wait_until
from session_harness import live_kwin
from test_element_query import _cpu_seconds
from test_element_refs import _kcalc_button, _kcalc_display, _parts, _wait_display_changed

from driver.core import AutomationEngine
from driver.models import ElementActResult, ElementPoint, Locator, Point, RefAddr, StrictAddr, Wait

if TYPE_CHECKING:
    from collections.abc import Callable, Generator, Iterator

    from driver.models import AppLaunchResult, ElementList, SessionInfo

SCREEN_WIDTH, SCREEN_HEIGHT = 1280, 800
SEARCH_MAX_DEPTH = 64
REQUEST_TIMEOUT_S = 30.0
RETRY_PAUSE_S = 0.5
SLOW_S = 0.1
MAY_HAVE_RUN = "The action may still have run; check the UI before retrying."
SEVEN = StrictAddr(strict=Locator(query="Seven", app="kcalc"))


def _stale(ref: str) -> str:
    return f"Stale ref {ref} (AT-SPI worker restarted); re-run element_query."


def _refusal(engine: AutomationEngine, address: StrictAddr | RefAddr, action: str = "Press") -> str:
    with pytest.raises(RuntimeError) as failure:
        engine.element_act(address, action)
    return str(failure.value)


def _tree_apps(engine: AutomationEngine) -> set[str]:
    found = engine.element_query(max_depth=0)
    return {element.name.lower() for element in found.elements if element.depth == 0}


def _seven(engine: AutomationEngine, app: str = "kcalc") -> str:
    """Ref of a KCalc "Seven" button (its 7 key)."""
    found = engine.element_query(Locator(app=app, query="Seven", role="button"))
    exact = [element for element in found.elements if element.name == "Seven"]
    assert len(exact) == 1, found.render()[:2000]
    return exact[0].ref


def _binary_display(found: ElementList) -> list[str]:
    """Names of KCalc's labels (its displays), in tree order."""
    return [element.name for element in found.elements if element.role == "label"]


def _wait_for_display(engine: AutomationEngine, expected: str) -> None:
    """Poll until a KCalc binary display shows ``expected`` (5 s)."""
    deadline = time.monotonic() + 5.0
    found = engine.element_query(Locator(app="kcalc"))
    while not has_kcalc_binary(found, expected):
        assert time.monotonic() < deadline, _binary_display(found)
        time.sleep(0.2)
        found = engine.element_query(Locator(app="kcalc"))


# ── processes ────────────────────────────────────────────────────────────


def _kill_accessibility_bus() -> None:
    """Kill the AT-SPI bus trio so the next GetAddress relaunches it with a new guid."""
    # comm is truncated to 15 characters.
    subprocess.run(["pkill", "-KILL", "-x", "at-spi2-registr"], check=False, capture_output=True)
    subprocess.run(["pkill", "-KILL", "-x", "at-spi-bus-laun"], check=False, capture_output=True)
    # The a11y dbus-daemon is distinguished from the session daemon by its config.
    listing = subprocess.run(
        ["pgrep", "-a", "-x", "dbus-daemon"], check=False, capture_output=True, text=True
    )
    for line in listing.stdout.splitlines():
        if "at-spi2" in line:
            with contextlib.suppress(ProcessLookupError):
                os.kill(int(line.split()[0]), signal.SIGKILL)


def _server_pid(engine: AutomationEngine) -> int:
    assert engine._server is not None
    return engine._server.pid


def _stat(pid: int) -> list[str] | None:
    """State, parent, process group and session of a process that has not exited."""
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()
    except (FileNotFoundError, ProcessLookupError):
        return None
    return None if fields[0] in "ZX" else fields


def _session_processes(engine: AutomationEngine) -> dict[int, str]:
    """The command line of every living process of the session.

    The accessibility services detach from the bus that starts them, so they are found by the
    Wayland socket name, which every process has in its arguments or environment.
    """
    info = engine.session_info().session
    assert info is not None
    commands: dict[int, str] = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or _stat(int(entry.name)) is None:
            continue
        with contextlib.suppress(OSError):
            command = (entry / "cmdline").read_bytes()
            if info.wayland_socket.encode() in command + (entry / "environ").read_bytes():
                commands[int(entry.name)] = command.replace(b"\0", b" ").decode().strip()
    return commands


def _crash_session(engine: AutomationEngine) -> None:
    """SIGKILL the compositor, the bus and their supervisor, without session_stop."""
    processes = _session_processes(engine)
    (supervisor,) = [pid for pid, command in processes.items() if "__supervisor" in command]
    group = [pid for pid in processes if (stat := _stat(pid)) and int(stat[2]) == supervisor]
    assert any("kwin_wayland" in processes[pid] for pid in group), processes
    os.killpg(supervisor, signal.SIGKILL)
    wait_until(lambda: not any(_stat(pid) for pid in group), "the session to die")


# ── strict search: every element in scope must be readable ───────────────


@pytest.fixture(scope="module")
def fake_session() -> Iterator[tuple[AutomationEngine, str]]:
    """A virtual session without applications, and its bus address."""
    engine = AutomationEngine()
    try:
        yield engine, engine.session_start(SCREEN_WIDTH, SCREEN_HEIGHT).dbus_address
    finally:
        engine.session_stop()


_READS = [
    ("name", "element name"),
    ("role", "element role"),
    ("description", "element description"),
    ("action_iface", "action interface"),
    ("action_count", "action count"),
    ("action_name", "action name"),
]


@pytest.mark.parametrize(
    ("other", "reason"),
    [
        *[
            pytest.param(
                button("Seven", fault=fault),
                f"could not read {what}: atspi_error: injected {fault} read failure (1)",
                id=f"candidate-{fault}",
            )
            for fault, what in _READS
        ],
        *[
            pytest.param(
                Node("panel", [button("Seven")], fault=fault),
                f"could not read {what}: atspi_error: injected {fault} read failure (1)",
                id=f"subtree-{fault}",
            )
            for fault, what in [("child_count", "child count"), ("child", "child")]
        ],
        pytest.param(
            Node("Status bar", fault="name"),
            "could not read element name: atspi_error: injected name read failure (1)",
            id="non-candidate",
        ),
        pytest.param(
            nested(button("Seven"), SEARCH_MAX_DEPTH),
            f"accessibility subtree deeper than {SEARCH_MAX_DEPTH} levels",
            id="below-the-depth-limit",
        ),
    ],
)
def test_strict_search_refuses_when_anything_in_scope_is_unreadable(
    fake_session: tuple[AutomationEngine, str], other: Node, reason: str
) -> None:
    """The unread part could hide a second match, so the readable match is not pressed."""
    engine, bus = fake_session
    with FakeApp(bus, "kcalc", [button("Seven"), other]) as app:
        assert _refusal(engine, SEVEN) == (
            f"Incomplete discovery in application 'kcalc': {reason}.\n"
            "Find the element with element_query, then act on its ref."
        )
        assert app.presses == []


def test_unreadable_application_name_refuses(fake_session: tuple[AutomationEngine, str]) -> None:
    engine, bus = fake_session
    with FakeApp(bus, "kcalc", [button("Seven")], fault="name") as app:
        # Named by its process, because it has no other name. app= does not compare that one.
        assert _refusal(engine, StrictAddr(strict=Locator(query="Seven"))) == (
            "Incomplete discovery in application 'python': could not read element name: "
            "atspi_error: injected name read failure (1).\n"
            "Find the element with element_query, then act on its ref."
        )
        assert _refusal(engine, SEVEN).startswith("No element matching query='Seven', app='kcalc'")
        assert app.presses == []


def test_strict_search_presses_the_only_match_once(
    fake_session: tuple[AutomationEngine, str],
) -> None:
    """A match without an Action interface is not a candidate."""
    engine, bus = fake_session
    with FakeApp(bus, "kcalc", [button("Seven"), Node("Seven label")]) as app:
        result = engine.element_act(SEVEN, "Press")
        assert result.dispatch == "confirmed" and result.action == "Press", result
        element = result.element
        assert element is not None
        assert (element.name, element.role, element.app) == ("Seven", "button", "kcalc")
        assert element.depth == 1
        assert app.presses == ["Seven"]


def test_strict_search_refuses_two_matches(fake_session: tuple[AutomationEngine, str]) -> None:
    engine, bus = fake_session
    with FakeApp(bus, "kcalc", [button("Seven"), button("Seven")]) as app:
        message = _refusal(engine, SEVEN)
        assert message.startswith(
            "Refused ambiguous AT-SPI action: 2 elements matching query='Seven', app='kcalc' "
            "expose 'Press': "
        ), message
        assert message.count('[button] "Seven" in kcalc (e') == 2, message
        assert message.endswith("\nNarrow the locator (role, states, app) or act on one ref.")
        assert app.presses == []


def test_strict_search_reaches_the_depth_limit(fake_session: tuple[AutomationEngine, str]) -> None:
    engine, bus = fake_session
    with FakeApp(bus, "kcalc", [nested(button("Seven"), SEARCH_MAX_DEPTH - 1)]) as app:
        result = engine.element_act(SEVEN, "Press")
        assert result.element is not None and result.element.depth == SEARCH_MAX_DEPTH
        assert app.presses == ["Seven"]


def test_incomplete_discovery_names_the_application_to_scope_around(
    fake_session: tuple[AutomationEngine, str],
) -> None:
    engine, bus = fake_session
    deep = [nested(button("Seven"), SEARCH_MAX_DEPTH)]
    with FakeApp(bus, "kcalc", [button("Seven")]) as app, FakeApp(bus, "deep", deep) as other:
        assert _refusal(engine, StrictAddr(strict=Locator(query="Seven"))) == (
            "Incomplete discovery in application 'deep': accessibility subtree deeper than "
            f"{SEARCH_MAX_DEPTH} levels.\nSet app='deep' to scope the search."
        )
        assert app.presses == other.presses == []
        result = engine.element_act(SEVEN, "Press")
        assert result.summary() == 'Invoked AT-SPI action: Press on [button] "Seven" in kcalc'
        assert result.dispatch == "confirmed"
        assert app.presses == ["Seven"] and other.presses == []


# ── dispatch: what the application answered ──────────────────────────────


@pytest.mark.qa("QA-ELEM-030")
def test_application_that_reports_failure_is_an_error(
    fake_session: tuple[AutomationEngine, str],
) -> None:
    engine, bus = fake_session
    with FakeApp(bus, "kcalc", [button("Seven", do_action="false")]) as app:
        assert _refusal(engine, SEVEN) == (
            "AT-SPI action 'Press' matched one element but the application reported failure."
        )
        assert app.presses == ["Seven"], "a reported failure is not retried"


def test_dispatch_that_fails_is_reported_as_sent(
    fake_session: tuple[AutomationEngine, str],
) -> None:
    engine, bus = fake_session
    with FakeApp(bus, "kcalc", [button("Seven", do_action="error")]) as app:
        result = engine.element_act(SEVEN, "Press")
        error = "atspi_error: injected action failure (1)"
        assert (result.dispatch, result.dispatch_error) == ("sent_unconfirmed", error)
        assert result.element is not None and result.element.name == "Seven"
        assert result.render().splitlines()[0] == (
            "Sent AT-SPI action 'Press' to [button] \"Seven\" in kcalc, but the application did "
            f"not confirm ({error}); the action may have run — check the UI before retrying."
        )
        assert app.presses == ["Seven"], "an unconfirmed action is not retried"


@pytest.mark.parametrize(
    ("element", "action", "expected"),
    [
        ({}, "Press", ["RefAddr.ref\n  Field required", "StrictAddr.strict\n  Field required"]),
        ({"strict": {"query": "Seven"}}, "", ['element_act needs an action name, e.g. "Press".']),
        ({"strict": {"query": "Seven"}}, "Press||x", ["action names must be non-blank strings."]),
    ],
    ids=["no-address", "no-action", "blank-alternative"],
)
def test_element_act_rejects_empty_arguments(
    fake_session: tuple[AutomationEngine, str],
    element: dict[str, object],
    action: str,
    expected: list[str],
) -> None:
    engine, bus = fake_session
    with FakeApp(bus, "kcalc", [button("Seven")]) as app:
        with pytest.raises(ValueError) as failure:
            engine._call(ElementActResult, "element_act", element=element, action=action)
        message = str(failure.value)
        assert all(part in message for part in expected), message
        assert app.presses == []


# ── lost connections and requests that do not end ────────────────────────


@dataclass
class Proxied:
    engine: AutomationEngine
    proxy: BusProxy
    app: FakeApp

    def ref(self, name: str) -> str:
        (element,) = self.engine.element_query(Locator(app="kcalc", query=name)).elements
        return element.ref


@contextmanager
def _proxied(monkeypatch: pytest.MonkeyPatch, directory: Path) -> Generator[Proxied]:
    engine = AutomationEngine()
    with live_kwin() as live, BusProxy(a11y_address(live.dbus_address), directory) as proxy:
        # Only the binary goes through the proxy.
        monkeypatch.setenv("AT_SPI_BUS_ADDRESS", proxy.address)
        try:
            engine.session_connect(
                dbus_address=live.dbus_address, wayland_display=live.wayland_display
            )
            monkeypatch.delenv("AT_SPI_BUS_ADDRESS")
            # With SLOW_S per answer, reading the crowd takes longer than one request may.
            children = [button("Seven"), button("Eight"), *map(Node, ["crowd"] * 200)]
            with FakeApp(live.dbus_address, "kcalc", children) as app:
                yield Proxied(engine, proxy, app)
        finally:
            engine.session_stop()
            engine.close()


@pytest.fixture
def proxied(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Iterator[Proxied]:
    with _proxied(monkeypatch, tmp_path) as made:
        yield made


@pytest.mark.qa("QA-ELEM-033")
def test_lost_connection_is_replaced_and_its_refs_are_stale(proxied: Proxied) -> None:
    engine = proxied.engine
    first = proxied.ref("Seven")
    proxied.proxy.drop()
    second = proxied.ref("Eight")
    assert len(proxied.proxy.connected_at) == 2

    # Both tables start at 1, so only the generation tells the refs apart.
    (generation, n), (next_generation, next_n) = _parts(first), _parts(second)
    assert n == next_n == 1, (first, second)
    assert next_generation == generation + 1

    assert _refusal(engine, RefAddr(ref=first)) == _stale(first)
    with pytest.raises(RuntimeError) as clicked:
        engine.pointer_click(ElementPoint(ref=first))
    assert str(clicked.value) == _stale(first)
    assert proxied.app.presses == []
    assert engine.element_act(RefAddr(ref=second), "Press").dispatch == "confirmed"
    assert proxied.app.presses == ["Eight"]


@pytest.mark.qa("QA-ELEM-035")
@pytest.mark.qa("QA-ELEM-021")
@pytest.mark.timeout(300)
def test_query_that_does_not_end_is_retried_on_a_new_connection(proxied: Proxied) -> None:
    before = proxied.ref("Seven")
    proxied.app.set_delay(SLOW_S)

    def recover_for_the_retry() -> None:
        wait_until(lambda: len(proxied.proxy.connected_at) == 2, "the retry", timeout_s=60)
        proxied.app.set_delay(0.0)

    recovery = threading.Thread(target=recover_for_the_retry, daemon=True)
    recovery.start()
    started = time.monotonic()
    after = proxied.ref("Seven")
    elapsed = time.monotonic() - started
    recovery.join(timeout=60)
    assert len(proxied.proxy.connected_at) == 2
    assert REQUEST_TIMEOUT_S + RETRY_PAUSE_S <= elapsed < REQUEST_TIMEOUT_S + 15, elapsed
    assert _parts(after)[0] == _parts(before)[0] + 1
    assert _refusal(proxied.engine, RefAddr(ref=before)) == _stale(before)
    assert proxied.app.presses == []


@pytest.mark.qa("QA-ELEM-019")
@pytest.mark.timeout(300)
def test_query_that_never_ends_fails_at_its_deadline(proxied: Proxied) -> None:
    proxied.ref("Seven")
    proxied.app.set_delay(SLOW_S)
    # Long enough for the retry to outlast the answers to the calls of the first attempt.
    timeout_s = 8.0
    deadline = timeout_s + REQUEST_TIMEOUT_S
    started = time.monotonic()
    with pytest.raises(RuntimeError) as failure:
        wait = Wait(timeout_ms=round(timeout_s * 1000))
        proxied.engine.element_query(Locator(app="kcalc"), wait=wait)
    elapsed = time.monotonic() - started
    assert str(failure.value) == (
        "AT-SPI2 query timed out after 38s (op=wait). "
        "Retried once but still failed — the AT-SPI2 bus may be unstable."
    )
    _, retried_at = proxied.proxy.connected_at
    assert deadline + RETRY_PAUSE_S <= retried_at - started < deadline + 15, retried_at - started
    assert 2 * deadline + RETRY_PAUSE_S <= elapsed < 2 * deadline + 15, elapsed

    proxied.app.set_delay(0.0)
    assert "kcalc" in _tree_apps(proxied.engine)


@pytest.mark.timeout(300)
def test_action_whose_search_does_not_end_never_runs(proxied: Proxied) -> None:
    """The binary sends the action itself, so it knows that none was sent before the timeout."""
    proxied.ref("Seven")
    proxied.app.set_delay(SLOW_S)
    assert _refusal(proxied.engine, SEVEN) == "AT-SPI2 query timed out after 30s (op=action)"
    assert len(proxied.proxy.connected_at) == 1, "an action was retried"
    proxied.app.set_delay(0.0)
    assert proxied.ref("Seven")
    assert proxied.app.presses == []


@pytest.mark.qa("QA-ELEM-031")
def test_connection_lost_after_the_action_was_sent_warns_it_may_have_run(proxied: Proxied) -> None:
    proxied.ref("Seven")
    proxied.proxy.cut_on = b"DoAction"
    message = _refusal(proxied.engine, SEVEN)
    assert message.startswith("AT-SPI2 query failed: "), message
    assert message.endswith(f". {MAY_HAVE_RUN}"), message
    proxied.proxy.cut_on = b""
    assert proxied.ref("Seven")
    assert proxied.app.presses == ["Seven"], "the action must be sent exactly once"


def test_unreachable_bus_does_not_claim_the_action_may_have_run(proxied: Proxied) -> None:
    proxied.ref("Seven")
    proxied.proxy.refuse()
    message = _refusal(proxied.engine, SEVEN)
    assert message.startswith("AT-SPI2 query failed: "), message
    assert "may still have run" not in message
    assert proxied.app.presses == []


# ── KCalc ────────────────────────────────────────────────────────────────


@pytest.mark.qa("QA-ELEM-046")
def test_unavailable_first_action_falls_back_on_kcalc(kcalc_session: AutomationEngine) -> None:
    """Qt ignores a press during the 100 ms click animation of the one before, so wait for it."""
    seven = StrictAddr(strict=Locator(query="seven", app="kcalc", match="exact"))
    for actions, display in (("click|Press", "111"), ("nope | press", "1001101")):
        result = kcalc_session.element_act(seven, actions)
        assert (result.action, result.dispatch) == ("Press", "confirmed"), result
        assert result.element is not None and result.element.name == "Seven"
        assert result.summary().startswith("Invoked AT-SPI action: Press on ")
        _wait_for_display(kcalc_session, display)
        time.sleep(0.2)


# ── the connection follows the session ───────────────────────────────────


@pytest.mark.qa("QA-ELEM-022")
def test_accessibility_recovers_when_the_a11y_bus_restarts(
    kcalc_session: AutomationEngine, launch: Callable[..., AppLaunchResult]
) -> None:
    info = kcalc_session.session_info().session
    assert info is not None
    old_ref = _seven(kcalc_session)
    old_address = a11y_address(info.dbus_address)
    _kill_accessibility_bus()

    def restarted() -> bool:
        with contextlib.suppress(Exception):
            return a11y_address(info.dbus_address) != old_address
        return False

    wait_until(restarted, "the accessibility bus to restart")
    # An application from before the restart is bound to the dead bus and does not return.
    launch("kcalc")
    seven = Locator(app="kcalc", query="Seven", role="button")
    found = kcalc_session.element_query(seven, wait=Wait(timeout_ms=15000))
    assert found.wait is not None and found.wait.satisfied, found.render()[:2000]
    new_ref = next(element.ref for element in found.elements if element.name == "Seven")
    assert _parts(new_ref)[0] == _parts(old_ref)[0] + 1

    before = _binary_display(kcalc_session.element_query(Locator(app="kcalc")))
    assert _refusal(kcalc_session, RefAddr(ref=old_ref)) == _stale(old_ref)
    assert _binary_display(kcalc_session.element_query(Locator(app="kcalc"))) == before
    pressed = kcalc_session.element_act(RefAddr(ref=new_ref), "Press")
    assert pressed.dispatch == "confirmed", pressed.render()
    _wait_for_display(kcalc_session, "111")


def test_accessibility_follows_a_session_started_after_a_crash(
    kcalc_session: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    wait_for_app: Callable[[str], ElementList],
) -> None:
    crashed = kcalc_session.session_info().session
    assert crashed is not None
    assert any("kcalc" in name for name in _tree_apps(kcalc_session))
    _crash_session(kcalc_session)
    info = start_session()
    assert info.render().startswith("Session started")
    assert info.dbus_address != crashed.dbus_address
    launch("kwrite")
    wait_for_app("kwrite")
    apps = _tree_apps(kcalc_session)
    assert any("kwrite" in name for name in apps), apps
    assert not any("kcalc" in name for name in apps), apps


def test_session_starts_at_once_after_a_crash(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    """What the crashed session left behind must not get in the way of the next one."""
    start_session()
    for _ in range(4):
        _crash_session(engine)
        assert start_session().render().startswith("Session started")


def test_accessibility_follows_session_connect_after_a_crash(
    kcalc_session: AutomationEngine,
) -> None:
    assert any("kcalc" in name for name in _tree_apps(kcalc_session))
    other = AutomationEngine()
    try:
        started = other.session_start(SCREEN_WIDTH, SCREEN_HEIGHT)
        other.app_launch("kwrite")
        _crash_session(kcalc_session)
        connected = kcalc_session.session_connect(
            dbus_address=started.dbus_address, wayland_display=started.wayland_socket
        )
        assert connected.render().startswith("Connected to live KWin session")
        kwrite = Locator(app="kwrite")
        found = kcalc_session.element_query(kwrite, wait=Wait(timeout_ms=15000))
        assert found.wait is not None and found.wait.satisfied, found.render()[:500]
        apps = _tree_apps(kcalc_session)
        assert any("kwrite" in name for name in apps), apps
        assert not any("kcalc" in name for name in apps), apps
    finally:
        kcalc_session.session_stop()
        other.session_stop()
        other.close()


@pytest.mark.qa("QA-ELEM-034")
def test_new_session_starts_a_new_ref_generation(
    kcalc_session: AutomationEngine,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    wait_for_app: Callable[[str], ElementList],
) -> None:
    engine = kcalc_session
    listed = engine.element_query(Locator(app="kcalc"))
    generations, numbers = zip(*(_parts(element.ref) for element in listed.elements), strict=True)
    assert len(set(generations)) == 1 and len(set(numbers)) == len(numbers) > 1, listed.render()

    seven = _kcalc_button(engine, "Seven")
    old_ref, rect = seven.ref, seven.rect
    assert _parts(old_ref)[0] == generations[0]
    moved = engine.pointer_move(ElementPoint(ref=old_ref))
    assert moved.element is not None and moved.element.ref == old_ref
    assert rect is not None
    assert moved.at == Point(x=rect.x + rect.width // 2, y=rect.y + rect.height // 2)

    assert engine.session_stop().stopped
    info = start_session()
    launch("kcalc")
    wait_for_app("kcalc")
    oracle = AtspiOracle(info.dbus_address)
    new_ref = _kcalc_button(engine, "Seven").ref
    assert _parts(new_ref)[0] > _parts(old_ref)[0]
    before = _kcalc_display(oracle)
    assert _refusal(engine, RefAddr(ref=old_ref)) == _stale(old_ref)
    time.sleep(1.0)
    assert _kcalc_display(oracle) == before
    pressed = engine.element_act(RefAddr(ref=new_ref), "Press")
    assert pressed.dispatch == "confirmed" and pressed.element is not None
    assert pressed.element.ref == new_ref
    _wait_display_changed(oracle, before)


# ── processes of a session ───────────────────────────────────────────────


@pytest.mark.parametrize("stopped", [False, True], ids=["running", "sigstopped"])
def test_session_stop_ends_the_accessibility_processes(
    kcalc_session: AutomationEngine, stopped: bool
) -> None:
    """Also when they are stopped and cannot react to the end of the session."""
    kcalc_session.element_query()
    kcalc_session.window_list()
    children = _session_processes(kcalc_session)
    helpers = [pid for pid, command in children.items() if "at-spi" in command]
    assert len(helpers) >= 3, children  # launcher, its bus, registry
    try:
        if stopped:
            for pid in helpers:
                os.kill(pid, signal.SIGSTOP)
        started = time.monotonic()
        result = kcalc_session.session_stop()
        elapsed = time.monotonic() - started
        assert result.render() == "Session stopped."
        assert elapsed < 10, elapsed
        wait_until(
            lambda: not any(_stat(pid) for pid in children), f"{children} to exit", timeout_s=5
        )
    finally:
        for pid in helpers:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGCONT)


def test_terminal_signals_cannot_reach_the_session(kcalc_session: AutomationEngine) -> None:
    """Ctrl-C goes to the process group of the caller; no process of the session is in it."""
    children = _session_processes(kcalc_session)
    assert any("at-spi" in command for command in children.values()), children
    for pid, command in children.items():
        if (stat := _stat(pid)) is not None:
            assert int(stat[2]) != os.getpgrp() and int(stat[3]) != os.getsid(0), command
    assert any("kcalc" in name for name in _tree_apps(kcalc_session))


# ── waits ────────────────────────────────────────────────────────────────


@pytest.mark.timeout(300)
def test_wait_longer_than_the_request_timeout_ends_softly(kcalc_session: AutomationEngine) -> None:
    generation = _parts(_seven(kcalc_session))[0]
    timeout_ms = int(REQUEST_TIMEOUT_S * 1000) + 1500
    result = kcalc_session.element_query(Locator(query="zzz"), wait=Wait(timeout_ms=timeout_ms))
    assert result.wait is not None and not result.wait.satisfied
    assert timeout_ms <= result.wait.elapsed_ms < timeout_ms + 10_000, result.wait
    assert result.render().startswith(f"NOT SATISFIED: Timeout after {timeout_ms} ms")
    assert _parts(_seven(kcalc_session))[0] == generation


@contextmanager
def _script_loads(dbus_address: str) -> Generator[list[str]]:
    """Every KWin script loaded meanwhile; a poll loads one before and one after its walk."""
    monitor = subprocess.Popen(
        [
            *("dbus-monitor", "--address", dbus_address),
            "type='method_call',interface='org.kde.kwin.Scripting',member='loadScript'",
        ],
        stdout=subprocess.PIPE,
        text=True,
    )
    assert monitor.stdout is not None
    lines: list[str] = []
    loads: list[str] = []

    def read() -> None:
        assert monitor.stdout is not None
        for line in monitor.stdout:
            lines.append(line)
            if line.startswith("method call") and "member=loadScript" in line:
                loads.append(line)

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    try:
        wait_until(lambda: bool(lines), "dbus-monitor")
        time.sleep(0.5)
        yield loads
    finally:
        monitor.kill()
        monitor.wait(timeout=10)
        reader.join(timeout=10)
        monitor.stdout.close()


@pytest.mark.qa("QA-ELEM-017")
def test_wait_without_time_polls_exactly_once(kcalc_session: AutomationEngine) -> None:
    info = kcalc_session.session_info().session
    assert info is not None
    present = Locator(app="kcalc", query="seven", role="button")
    absent = Locator(app="kcalc", query="never")
    kcalc_session.element_query(present)
    with _script_loads(info.dbus_address) as loads:
        for timeout_ms in (0, -5, -999999):
            for locator, satisfied in ((present, True), (absent, False)):
                loads.clear()
                started = time.monotonic()
                result = kcalc_session.element_query(locator, wait=Wait(timeout_ms=timeout_ms))
                wall_s = time.monotonic() - started
                time.sleep(0.3)
                assert len(loads) == 2, loads
                assert result.wait is not None and result.wait.satisfied is satisfied
                assert result.wait.timeout_ms == timeout_ms
                assert wall_s < 1.0 and result.wait.elapsed_ms < 1000, (timeout_ms, wall_s)
                assert bool(result.elements) is satisfied
                if not satisfied:
                    assert result.render().startswith(
                        f"NOT SATISFIED: Timeout after {timeout_ms} ms"
                    ), result.render()


@pytest.mark.qa("QA-ELEM-017")
def test_negative_poll_interval_does_not_spin(kcalc_session: AutomationEngine) -> None:
    absent = Locator(app="kcalc", query="never")
    kcalc_session.element_query(absent)
    server = _server_pid(kcalc_session)
    cpu_before = _cpu_seconds(server)
    started = time.monotonic()
    result = kcalc_session.element_query(absent, wait=Wait(timeout_ms=300, poll_interval_ms=-53))
    wall_s = time.monotonic() - started
    cpu_s = _cpu_seconds(server) - cpu_before
    assert result.wait is not None and not result.wait.satisfied
    assert result.wait.elapsed_ms >= 300 and wall_s <= 0.9, (result.wait, wall_s)
    assert cpu_s < 0.5 * wall_s, (cpu_s, wall_s)
