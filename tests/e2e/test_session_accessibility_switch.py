"""The ``org.a11y.Status.IsEnabled`` switch in virtual and live sessions.

Firefox exposes no accessibility tree while the switch is off, and a stock
Plasma session leaves it off. Virtual sessions own a private bus, so they
switch it on; a live connection changes it only on request and switches it
back off at ``session_stop``.

``SessionInfo.accessibility`` has four states (S §2.2): ``on``, ``switched_on``,
``off`` and ``unavailable``. Each non-``on`` state carries its remedy line in
``warnings[]`` and in the text. Live-bus reads use ``dbus-send`` directly on
the compositor's bus, never the program under test.
"""

from __future__ import annotations

import contextlib
import os
import select
import signal
import subprocess
import tempfile
import time
from pathlib import Path
from typing import TYPE_CHECKING
from uuid import uuid4

import pytest
from session_harness import (
    LiveKWin,
    _stderr_excerpt,
    _terminate_process_group,
    live_kwin,
)

from driver.core import AutomationEngine

if TYPE_CHECKING:
    from collections.abc import Callable, Generator

    from driver.models import SessionInfo

ON_LINE = "Accessibility: on (org.a11y.Status.IsEnabled)"
SWITCHED_ON_LINE = (
    "Accessibility: switched on for this connection (org.a11y.Status.IsEnabled); "
    "session_stop switches it back off. Firefox follows it at once; an app that "
    "reads it only at startup must be restarted."
)
OFF_LINE = (
    "Accessibility: off (org.a11y.Status.IsEnabled is false), so apps that check it, "
    "such as Firefox, expose no accessibility tree. Reconnect with "
    "enable_accessibility=true to switch it on until session_stop."
)
UNAVAILABLE_LINE = "Accessibility: org.a11y.Status unavailable"
SWITCHED_ON_REMEDY = (
    "switched on for this connection; an app that reads it only at startup must be restarted"
)
OFF_REMEDY = "Reconnect with enable_accessibility=true"


def _accessibility_lines(text: str) -> list[str]:
    return [line for line in text.splitlines() if line.startswith("Accessibility: ")]


def _warning_lines(text: str) -> list[str]:
    return [line for line in text.splitlines() if line.startswith("Warning: ")]


# ── Oracle: dbus-send on the bus under test ─────────────


def _a11y_property(dbus_address: str, method: str, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            "dbus-send",
            f"--bus={dbus_address}",
            "--print-reply",
            "--reply-timeout=10000",
            "--dest=org.a11y.Bus",
            "/org/a11y/bus",
            f"org.freedesktop.DBus.Properties.{method}",
            "string:org.a11y.Status",
            "string:IsEnabled",
            *args,
        ],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )


def _oracle_is_enabled(dbus_address: str) -> bool:
    result = _a11y_property(dbus_address, "Get")
    assert result.returncode == 0, result.stderr
    value = result.stdout.split()[-2:]
    assert value in (["boolean", "true"], ["boolean", "false"]), result.stdout
    return value[1] == "true"


def _oracle_set(dbus_address: str, enabled: bool) -> None:
    result = _a11y_property(
        dbus_address, "Set", f"variant:boolean:{'true' if enabled else 'false'}"
    )
    assert result.returncode == 0, result.stderr
    assert _oracle_is_enabled(dbus_address) is enabled


@contextlib.contextmanager
def _switch_restored_off(live: LiveKWin) -> Generator[None]:
    """Leave the switch off however the test ends.

    at-spi stores the switch in GSettings, so it outlives this bus: later live
    buses would start with it on.
    """
    try:
        yield
    finally:
        _a11y_property(live.dbus_address, "Set", "variant:boolean:false")


# A session bus with no service directories: org.a11y.Bus is neither running
# nor activatable on it, as on a desktop without at-spi2-core.
_BUS_WITHOUT_A11Y_CONFIG = """\
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"""


@contextlib.contextmanager
def _kwin_without_a11y_bus(tmp_path: Path) -> Generator[LiveKWin]:
    """A real ``kwin_wayland --virtual`` on a session bus that lacks org.a11y.Bus."""
    runtime_dir = Path(os.environ["XDG_RUNTIME_DIR"])
    wayland_display = f"wayland-no-a11y-{os.getpid()}-{uuid4().hex}"
    socket_path = runtime_dir / wayland_display
    config = tmp_path / "bus-without-a11y.conf"
    config.write_text(_BUS_WITHOUT_A11Y_CONFIG)
    script = f"""\
set -eu
printf 'DBUS_SESSION_BUS_ADDRESS=%s\\n' "$DBUS_SESSION_BUS_ADDRESS"
env -u WAYLAND_DISPLAY -u QT_QPA_PLATFORM \\
    KWIN_WAYLAND_NO_PERMISSION_CHECKS=1 \\
    kwin_wayland --virtual --no-lockscreen --width 1280 --height 800 \\
    --socket {wayland_display} &
KWIN_PID=$!
trap 'kill "$KWIN_PID" 2>/dev/null || true; wait "$KWIN_PID" 2>/dev/null || true' \\
    EXIT TERM INT HUP
for _ in $(seq 1 300); do
    [ -S "$XDG_RUNTIME_DIR/{wayland_display}" ] && break
    kill -0 "$KWIN_PID" 2>/dev/null || break
    sleep 0.1
done
if [ ! -S "$XDG_RUNTIME_DIR/{wayland_display}" ]; then
    echo FAILED
    exit 1
fi
sleep 0.3
echo READY
wait "$KWIN_PID"
"""
    env = {**os.environ, "XDG_SESSION_TYPE": "wayland"}
    env.pop("WAYLAND_DISPLAY", None)
    env.pop("DISPLAY", None)
    stderr_file = tempfile.TemporaryFile()  # noqa: SIM115
    process = subprocess.Popen(
        ["dbus-run-session", f"--config-file={config}", "--", "bash", "-c", script],
        stdout=subprocess.PIPE,
        stderr=stderr_file,
        env=env,
        start_new_session=True,
    )
    dbus_address = ""
    ready = False
    try:
        assert process.stdout is not None
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline and not ready:
            readable, _, _ = select.select(
                [process.stdout], [], [], min(deadline - time.monotonic(), 0.5)
            )
            if not readable:
                if process.poll() is not None:
                    break
                continue
            line = process.stdout.readline().decode(errors="replace").strip()
            if line.startswith("DBUS_SESSION_BUS_ADDRESS="):
                dbus_address = line.split("=", 1)[1]
            elif line == "READY":
                ready = True
            elif line == "FAILED":
                break
        if not dbus_address or not ready or not socket_path.is_socket():
            msg = (
                "KWin without an accessibility bus failed to start: "
                f"dbus={bool(dbus_address)}, ready={ready}, "
                f"stderr={_stderr_excerpt(stderr_file)}"
            )
            raise RuntimeError(msg)
        yield LiveKWin(dbus_address, wayland_display, socket_path, process)
    finally:
        _terminate_process_group(process)
        if process.stdout is not None:
            process.stdout.close()
        stderr_file.close()
        socket_path.unlink(missing_ok=True)
        socket_path.with_name(f"{socket_path.name}.lock").unlink(missing_ok=True)


# ── Virtual sessions ─────────────────────────────────────────────────────


def test_virtual_session_switches_accessibility_on(
    engine: AutomationEngine, start_session: Callable[..., SessionInfo]
) -> None:
    info = start_session()
    text = info.render()
    assert info.kind == "virtual"
    assert info.accessibility == "on"
    assert info.warnings == [], text
    assert "Session started. Wayland socket: " in text, text
    assert _accessibility_lines(text) == [ON_LINE], text
    assert _warning_lines(text) == [], text

    reply = engine.dbus_call(
        service="org.a11y.Bus",
        path="/org/a11y/bus",
        interface="org.freedesktop.DBus.Properties",
        method="Get",
        args=["string:org.a11y.Status", "string:IsEnabled"],
    )
    assert reply.reply is True, reply
    assert reply.render().splitlines()[1] == "true", reply.render()


def _fresh_bus_switch(set_to: bool | None = None) -> bool:
    """Read the switch on a new, unrelated session bus, optionally setting it first.

    at-spi stores the switch in GSettings, so a value written through the user's
    dconf database is what any later bus, such as the host desktop's, starts with.
    """
    prefix = "dbus-send --session --print-reply --reply-timeout=10000 --dest=org.a11y.Bus "
    prefix += "/org/a11y/bus org.freedesktop.DBus.Properties."
    script = ""
    if set_to is not None:
        value = "true" if set_to else "false"
        script += f"{prefix}Set string:org.a11y.Status string:IsEnabled variant:boolean:{value}"
        script += " >/dev/null && "
    script += f"{prefix}Get string:org.a11y.Status string:IsEnabled"
    result = subprocess.run(
        ["dbus-run-session", "--", "sh", "-c", script],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    return result.stdout.split()[-1] == "true"


def test_virtual_session_switch_does_not_reach_the_user_settings(
    start_session: Callable[..., SessionInfo],
) -> None:
    """The virtual session's switch does not reach the user's own settings.

    at-spi stores the switch in GSettings; in a virtual session dconf writes it
    under the per-session ``XDG_CONFIG_HOME``, so a new bus elsewhere, such as the
    host desktop's, still starts with it off.
    """
    assert not _fresh_bus_switch(set_to=False)

    info = start_session()
    assert info.kind == "virtual"
    assert info.accessibility == "on", info.render()

    assert not _fresh_bus_switch(), "the virtual session switched the user's setting on"


# ── Live connections ─────────────────────────────────────────────────────


def test_live_connect_reports_the_switch_off_and_leaves_it_off(engine: AutomationEngine) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        assert not _oracle_is_enabled(live.dbus_address)

        info = engine.session_connect(
            dbus_address=live.dbus_address, wayland_display=live.wayland_display
        )
        text = info.render()
        assert info.accessibility == "off", text
        assert info.warnings == [OFF_REMEDY], text
        assert _accessibility_lines(text) == [OFF_LINE], text
        assert _warning_lines(text) == [f"Warning: {OFF_REMEDY}"], text
        assert not _oracle_is_enabled(live.dbus_address)

        stopped = engine.session_stop()
        assert stopped.kind == "live"
        assert stopped.render() == "Disconnected from live session."
        assert not _oracle_is_enabled(live.dbus_address)


def test_live_connect_switches_accessibility_on_until_session_stop(
    engine: AutomationEngine,
) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        info = engine.session_connect(
            dbus_address=live.dbus_address,
            wayland_display=live.wayland_display,
            enable_accessibility=True,
        )
        text = info.render()
        assert info.accessibility == "switched_on", text
        assert info.warnings == [SWITCHED_ON_REMEDY], text
        assert _accessibility_lines(text) == [SWITCHED_ON_LINE], text
        assert _oracle_is_enabled(live.dbus_address)

        stopped = engine.session_stop()
        assert stopped.render() == "Disconnected from live session."
        assert not _oracle_is_enabled(live.dbus_address)


def test_live_connect_leaves_a_switch_that_was_already_on(engine: AutomationEngine) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        _oracle_set(live.dbus_address, True)

        info = engine.session_connect(
            dbus_address=live.dbus_address,
            wayland_display=live.wayland_display,
            enable_accessibility=True,
        )
        text = info.render()
        assert info.accessibility == "on", text
        assert info.warnings == [], text
        assert _accessibility_lines(text) == [ON_LINE], text

        assert engine.session_stop().render() == "Disconnected from live session."
        assert _oracle_is_enabled(live.dbus_address)


@pytest.mark.qa("QA-SES-012")
def test_accessibility_four_states_with_remedy_lines(
    engine: AutomationEngine, tmp_path: Path
) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        # (a) IsEnabled already true: on, no remedy.
        _oracle_set(live.dbus_address, True)
        info = engine.session_connect(
            dbus_address=live.dbus_address, wayland_display=live.wayland_display
        )
        text = info.render()
        assert info.accessibility == "on", text
        assert info.warnings == [], text
        assert _accessibility_lines(text) == [ON_LINE], text
        assert _warning_lines(text) == [], text
        engine.session_stop()
        assert _oracle_is_enabled(live.dbus_address)

        # (b) false + enable_accessibility=false: off, reconnect remedy.
        _oracle_set(live.dbus_address, False)
        info = engine.session_connect(
            dbus_address=live.dbus_address,
            wayland_display=live.wayland_display,
            enable_accessibility=False,
        )
        text = info.render()
        assert info.accessibility == "off", text
        assert info.warnings == [OFF_REMEDY], text
        assert _accessibility_lines(text) == [OFF_LINE], text
        assert _warning_lines(text) == [f"Warning: {OFF_REMEDY}"], text
        assert not _oracle_is_enabled(live.dbus_address)
        engine.session_stop()

        # (c) false + enable_accessibility=true: switched_on, restart remedy.
        info = engine.session_connect(
            dbus_address=live.dbus_address,
            wayland_display=live.wayland_display,
            enable_accessibility=True,
        )
        text = info.render()
        assert info.accessibility == "switched_on", text
        assert info.warnings == [SWITCHED_ON_REMEDY], text
        assert _accessibility_lines(text) == [SWITCHED_ON_LINE], text
        assert _warning_lines(text) == [f"Warning: {SWITCHED_ON_REMEDY}"], text
        assert _oracle_is_enabled(live.dbus_address)
        engine.session_stop()
        assert not _oracle_is_enabled(live.dbus_address)

    # (d) A bus without org.a11y.Status: unavailable, the bus error as remedy.
    with _kwin_without_a11y_bus(tmp_path) as bare:
        probe = _a11y_property(bare.dbus_address, "Get")
        assert probe.returncode != 0, probe.stdout
        assert "org.freedesktop.DBus.Error.ServiceUnknown" in probe.stderr, probe.stderr

        info = engine.session_connect(
            dbus_address=bare.dbus_address,
            wayland_display=bare.wayland_display,
            enable_accessibility=True,
        )
        text = info.render()
        assert info.accessibility == "unavailable", text
        assert len(info.warnings) == 1, text
        warning = info.warnings[0]
        assert warning.startswith(
            "org.a11y.Status unavailable (org.a11y.Bus call failed: Error "
            "org.freedesktop.DBus.Error.ServiceUnknown: "
        ), text
        assert warning.endswith(")"), text
        assert _accessibility_lines(text) == [UNAVAILABLE_LINE], text
        assert _warning_lines(text) == [f"Warning: {warning}"], text
        assert engine.session_stop().kind == "live"


@pytest.mark.qa("QA-SES-013")
def test_accessibility_restored_after_stop(engine: AutomationEngine) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        _oracle_set(live.dbus_address, False)

        info = engine.session_connect(
            dbus_address=live.dbus_address,
            wayland_display=live.wayland_display,
            enable_accessibility=True,
        )
        assert info.accessibility == "switched_on", info.render()
        assert _oracle_is_enabled(live.dbus_address)

        stopped = engine.session_stop()
        assert stopped.stopped
        assert stopped.kind == "live"
        assert stopped.render() == "Disconnected from live session."
        assert not _oracle_is_enabled(live.dbus_address)


# -- Several clients on one desktop ----------------------------------------


@pytest.fixture
def other() -> Generator[AutomationEngine]:
    """A second client with a server of its own."""
    client = AutomationEngine()
    try:
        yield client
    finally:
        client.close()


def _connect(client: AutomationEngine, live: LiveKWin) -> str:
    info = client.session_connect(
        dbus_address=live.dbus_address,
        wayland_display=live.wayland_display,
        enable_accessibility=True,
    )
    return info.accessibility


def _switch_locks() -> list[str]:
    names = os.listdir(os.environ["XDG_RUNTIME_DIR"])
    return [name for name in names if name.startswith("agent-kwin-a11y")]


@pytest.mark.parametrize("first_to_stop", ["switched_on", "on"])
def test_the_last_of_two_clients_switches_accessibility_off(
    engine: AutomationEngine, other: AutomationEngine, first_to_stop: str
) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        clients = {_connect(engine, live): engine, _connect(other, live): other}
        assert list(clients) == ["switched_on", "on"]

        clients.pop(first_to_stop).session_stop()
        assert _oracle_is_enabled(live.dbus_address)
        (last,) = clients.values()
        last.session_stop()
        assert not _oracle_is_enabled(live.dbus_address)
        assert _switch_locks() == []


@pytest.mark.parametrize("connected_before", [True, False])
def test_a_client_switches_accessibility_off_for_a_killed_one(
    engine: AutomationEngine, other: AutomationEngine, connected_before: bool
) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        assert _connect(other, live) == "switched_on"
        if connected_before:
            assert _connect(engine, live) == "on"
        assert other._server is not None
        other._server.send_signal(signal.SIGKILL)
        other._server.wait()
        if not connected_before:
            assert _connect(engine, live) == "on"
        assert _oracle_is_enabled(live.dbus_address)

        engine.session_stop()
        assert not _oracle_is_enabled(live.dbus_address)
        assert _switch_locks() == []


def test_two_clients_leave_a_switch_that_was_already_on(
    engine: AutomationEngine, other: AutomationEngine
) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        _oracle_set(live.dbus_address, True)
        assert _connect(engine, live) == _connect(other, live) == "on"
        engine.session_stop()
        other.session_stop()
        assert _oracle_is_enabled(live.dbus_address)
        assert _switch_locks() == []


def test_accessibility_is_restored_without_a_lock_file(
    engine: AutomationEngine, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    with live_kwin() as live, _switch_restored_off(live):
        display = str(live.socket_path)
        # Before the server starts, which is with the first call.
        monkeypatch.setenv("XDG_RUNTIME_DIR", str(tmp_path / "missing"))
        info = engine.session_connect(
            dbus_address=live.dbus_address, wayland_display=display, enable_accessibility=True
        )
        assert info.accessibility == "switched_on"
        assert _oracle_is_enabled(live.dbus_address)
        engine.session_stop()
        assert not _oracle_is_enabled(live.dbus_address)
