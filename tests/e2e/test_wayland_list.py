"""End-to-end coverage for ``wayland_list``.

The oracle is ``wayland-info`` itself, run by the test in the session environment
the engine uses (same compositor socket), so the tool's raw lines, its
case-sensitive substring filter and its parsed ``globals[]`` are checked against
an independent run, not against the tool's own output.
"""

from __future__ import annotations

import re
import subprocess
from typing import TYPE_CHECKING

import pytest
from conftest import SCREEN_HEIGHT, SCREEN_WIDTH

from driver.core import AutomationEngine
from driver.models import WaylandGlobal, WaylandGlobals

if TYPE_CHECKING:
    from collections.abc import Iterator

# wayland-info prints one line per global, e.g.
# "interface: 'wl_compositor',                            version:  6, name:  1".
_GLOBAL_LINE = re.compile(r"^interface: '([^']+)',\s+version:\s+(\d+),\s+name:\s+(\d+)$")
# The one per-client value in wayland-info output (KWin 6.7.5 color management).
_CLIENT_IMAGE_DESCRIPTION_ID = re.compile(r"(image description id: )\d+$")
WAYLAND_INFO_TIMEOUT_S = 10.0


@pytest.fixture(scope="module")
def session() -> Iterator[AutomationEngine]:
    """One virtual session shared by the read-only wayland_list calls."""
    engine = AutomationEngine()
    try:
        info = engine.session_start(screen_width=SCREEN_WIDTH, screen_height=SCREEN_HEIGHT)
        assert info.kind == "virtual", info
        yield engine
    finally:
        engine.session_stop()


def _raw_lines(engine: AutomationEngine) -> list[str]:
    """``wayland-info`` run directly by the test against the session's compositor."""
    result = subprocess.run(
        ["wayland-info"],
        env=engine._session_env(),
        capture_output=True,
        timeout=WAYLAND_INFO_TIMEOUT_S,
        check=True,
    )
    return result.stdout.decode(errors="replace").splitlines()


def _client_ids_masked(line: str) -> str:
    return _CLIENT_IMAGE_DESCRIPTION_ID.sub(r"\1N", line)


def _globals_of(lines: list[str]) -> list[WaylandGlobal]:
    parsed: list[WaylandGlobal] = []
    for line in lines:
        match = _GLOBAL_LINE.match(line.strip())
        if match is not None:
            parsed.append(
                WaylandGlobal(
                    interface=match.group(1),
                    version=int(match.group(2)),
                    name=int(match.group(3)),
                )
            )
    return parsed


@pytest.mark.qa("QA-ESC-011")
def test_filter_raw_line_substring_case_sensitive(session: AutomationEngine) -> None:
    raw = _raw_lines(session)

    seat = session.wayland_list(filter="wl_seat")
    expected_seat = [line for line in raw if "wl_seat" in line]
    assert expected_seat, raw
    assert seat.filter == "wl_seat"
    assert seat.lines == expected_seat
    assert seat.globals == _globals_of(expected_seat)
    assert {item.interface for item in seat.globals} == {"wl_seat"}, seat.globals
    assert seat.render() == "\n".join(expected_seat)

    # Case-sensitive, and the filter is a literal substring, never a regex.
    for literal in ("WL_SEAT", "zzz", ".*"):
        assert [line for line in raw if literal in line] == [], literal
        result = session.wayland_list(filter=literal)
        assert result.lines == [], (literal, result.lines[:5])
        assert result.globals == [], literal
        assert result.render() == f"No protocols matching '{literal}' found."


def test_wayland_list_filter_narrows_globals_to_wl_seat(session: AutomationEngine) -> None:
    all_protocols = session.wayland_list()
    seat_protocols = session.wayland_list(filter="wl_seat")

    assert len(all_protocols.globals) > 1, all_protocols.lines[:20]
    assert 0 < len(seat_protocols.globals) < len(all_protocols.globals), seat_protocols.lines
    assert {item.interface for item in seat_protocols.globals} == {"wl_seat"}
    assert set(seat_protocols.lines) <= set(all_protocols.lines)


def test_wayland_list_reports_when_filter_matches_nothing(session: AutomationEngine) -> None:
    protocol = "definitely-not-a-wayland-protocol"

    result = session.wayland_list(filter=protocol)

    assert result == WaylandGlobals(filter=protocol, lines=[], globals=[])
    assert result.render() == f"No protocols matching '{protocol}' found."
