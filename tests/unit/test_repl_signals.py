"""A shutdown signal ends ``agent-kwin repl`` although its input stays open."""

from __future__ import annotations

import signal
import subprocess

import pytest

from driver._binary import BINARY

from ._server import NO_DESKTOP_ENV


@pytest.mark.qa("QA-CLI-005")
@pytest.mark.parametrize("signum", [signal.SIGTERM, signal.SIGHUP, signal.SIGINT])
def test_a_shutdown_signal_ends_the_repl(signum: signal.Signals) -> None:
    with subprocess.Popen(
        [BINARY, "repl"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
        env=NO_DESKTOP_ENV,
    ) as repl:
        try:
            assert repl.stdin is not None
            assert repl.stdout is not None
            repl.stdin.write("session_info\n")
            repl.stdin.flush()
            # The answer proves that the signal handlers are installed.
            assert repl.stdout.readline() == "No session running.\n"
            repl.send_signal(signum)
            assert repl.wait(timeout=10) == 0
            assert "Interrupted." in repl.stdout.read()
        finally:
            repl.kill()
