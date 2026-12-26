"""``agent-kwin mcp`` command-line flags: usage errors and the ``--help`` text."""

from __future__ import annotations

import re
import subprocess

import pytest

from driver._binary import BINARY

from ._server import NO_DESKTOP_ENV, output

_USAGE_ERROR_ARGV = [
    ["--default"],
    ["foo"],
    ["--screenshot-max-edge", "٣"],
    ["--screenshot-max-edge", "1", "--screenshot-max-edge", "2"],
    ["--screenshot-max-edge=-1"],
    ["--screenshot-max-edge", "0x10"],
    ["--live-consent=bogus"],
    ["--live-consent"],
    ["--live-consent=elicit", "--live-consent=refuse"],
    ["--live-consent", "refuse", "--live-consent", "refuse"],
]


@pytest.mark.qa("QA-MCP-022")
@pytest.mark.parametrize("argv", _USAGE_ERROR_ARGV, ids=" ".join)
def test_live_consent_argv_parsing(argv: list[str]) -> None:
    """Every malformed argv is a usage error: exit 2 with usage and the error on stderr."""
    result = subprocess.run(
        [BINARY, "mcp", *argv],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        check=False,
        env=NO_DESKTOP_ENV,
        timeout=30,
    )
    assert result.returncode == 2
    assert result.stdout == ""
    assert result.stderr.startswith("usage: agent-kwin mcp "), result.stderr
    assert "agent-kwin mcp: error: " in result.stderr


def test_usage_lists_every_flag() -> None:
    """``--help`` documents the four flags and help itself."""
    usage = output("mcp", "--help")
    assert output("mcp", "-h") == usage
    assert usage.startswith("usage: agent-kwin mcp ")
    for flag in (
        "-h, --help",
        "--default-live-session",
        "--screenshot-images",
        "--screenshot-max-edge N",
        "--live-consent {elicit,refuse}",
    ):
        assert flag in usage, flag
    assert usage.rstrip().endswith("Documentation: https://github.com/isac322/agent-kwin#readme")
    # The usage line names every flag the parser accepts.
    usage_line = usage.split("\n\n", 1)[0]
    assert re.findall(r"--[a-z-]+", usage_line) == [
        "--default-live-session",
        "--screenshot-images",
        "--screenshot-max-edge",
        "--live-consent",
    ]
