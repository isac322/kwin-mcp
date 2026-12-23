"""Arguments the server refuses before it looks for a session, a backend or KWin.

There is no session, so an accepted call ends with ``NO_SESSION_TEXT``. A refused one names
the argument instead: the caller learns that the call itself is wrong.
"""

from __future__ import annotations

import subprocess
from typing import TYPE_CHECKING, Any

import pytest

from driver._binary import BINARY
from driver.core import NO_SESSION_TEXT

from ._server import NO_DESKTOP_ENV, Server

if TYPE_CHECKING:
    from collections.abc import Iterator

HUGE = 10**30


@pytest.fixture(scope="module")
def server() -> Iterator[Server]:
    with Server() as running:
        yield running


@pytest.mark.parametrize(
    ("tool", "arguments", "message"),
    [
        (
            "app_log",
            {"pid": 1234, "last_n_lines": -1},
            "last_n_lines\n  Input should be greater than or equal to 0",
        ),
        ("app_log", {"pid": 1234, "last_n_lines": True}, "last_n_lines\n"),
        (
            "screen_capture",
            {"max_edge": -1},
            "max_edge\n  Input should be greater than or equal to 0",
        ),
        (
            "screen_capture",
            {"region": {"x": 0, "y": 0, "width": 0, "height": 10}},
            "region.width\n  Input should be greater than 0",
        ),
        (
            "screen_capture",
            {"region": {"x": 0, "y": 0, "width": 10}},
            "region.height\n  Field required",
        ),
    ],
)
def test_bad_arguments_are_named_before_the_session(
    server: Server, tool: str, arguments: dict[str, Any], message: str
) -> None:
    text = server.error(tool, arguments)
    assert message in text
    assert NO_SESSION_TEXT not in text


def test_untypeable_text_is_named_before_the_session() -> None:
    """``agent-kwin repl`` has no session gate in front of the tools, so it shows the order."""
    result = subprocess.run(
        [BINARY, "repl"],
        input="keyboard_type text=héllo€!\n",
        capture_output=True,
        text=True,
        env=NO_DESKTOP_ENV,
        timeout=30,
        check=False,
    )
    assert result.stderr == (
        "Error: keyboard_type cannot type 'é', '€'.\nRetry with method=\"unicode\".\n"
    )


@pytest.mark.parametrize("last_n_lines", [0, 1, 50])
def test_valid_last_n_lines_reach_the_session(server: Server, last_n_lines: int) -> None:
    text = server.error("app_log", {"pid": 1234, "last_n_lines": last_n_lines})
    assert text.endswith(NO_SESSION_TEXT)


@pytest.mark.parametrize(
    ("arguments", "message"),
    [
        (
            {"screen_width": 0, "screen_height": 1080},
            "screen_width\n  Input should be greater than or equal to 1",
        ),
        (
            {"screen_width": -5, "screen_height": 100},
            "screen_width\n  Input should be greater than or equal to 1",
        ),
        (
            {"screen_width": 1920, "screen_height": 0},
            "screen_height\n  Input should be greater than or equal to 1",
        ),
        ({"screen_width": True}, "screen_width\n"),
        *(
            ({"output_count": count}, "output_count\n")
            for count in (0, -1, True, False, 1.5, "2", None, HUGE)
        ),
    ],
)
def test_bad_session_sizes_start_nothing(
    server: Server, arguments: dict[str, Any], message: str
) -> None:
    text = server.error("session_start", arguments)
    assert message in text
    assert "kwin_wayland" not in text
    assert server.call("session_stop") == (False, "No session running.")


@pytest.mark.parametrize(
    ("argv", "message"),
    [
        (["--screenshot-max-edge"], "expected one argument"),
        (["--screenshot-max-edge", "--screenshot-images"], "expected one argument"),
        (["--screenshot-max-edge", "1568", "--screenshot-max-edge"], "expected one argument"),
        (["--screenshot-max-edge=-1"], "needs a pixel count"),
        (["--screenshot-max-edge=wide"], "needs a pixel count"),
        (["--screenshot-max-edge", "1568", "--screenshot-max-edge=wide"], "needs a pixel count"),
        # Digits only by Unicode's definition.
        (["--screenshot-max-edge", "\u00b2"], "needs a pixel count (0 = no limit), got '\u00b2'"),
        (["--screenshot-max-edge", "\u0663"], "needs a pixel count (0 = no limit), got '\u0663'"),
        *(
            (argv, "--screenshot-max-edge may only be specified once")
            for argv in (
                ["--screenshot-max-edge", "1568", "--screenshot-max-edge", "2576"],
                ["--screenshot-max-edge=1568", "--screenshot-max-edge=2576"],
                ["--screenshot-max-edge", "1568", "--screenshot-max-edge=2576"],
            )
        ),
    ],
)
def test_malformed_max_edge_flag_stops_the_server(argv: list[str], message: str) -> None:
    result = subprocess.run(
        [BINARY, "mcp", *argv],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        env=NO_DESKTOP_ENV,
        timeout=30,
        check=False,
    )
    assert (result.returncode, result.stdout) == (2, "")
    assert result.stderr.startswith("usage: agent-kwin mcp ")
    assert "agent-kwin mcp: error: " in result.stderr
    assert message in result.stderr
