"""``agent-kwin repl``: its end on a shutdown signal, and line editing on a terminal."""

from __future__ import annotations

import os
import pty
import select
import signal
import subprocess
import termios
import time
from typing import TYPE_CHECKING

import pytest

from driver._binary import BINARY

from ._server import NO_DESKTOP_ENV, output

if TYPE_CHECKING:
    from collections.abc import Iterator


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


@pytest.mark.parametrize("option", [["--session", "x"], ["--json"]])
def test_options_of_the_one_shot_commands_are_refused(option: list[str]) -> None:
    for command in (["repl", *option], [*option, "repl"]):
        done = subprocess.run(
            [BINARY, *command],
            input="",
            capture_output=True,
            text=True,
            check=False,
            env=NO_DESKTOP_ENV,
            timeout=10,
        )
        assert done.returncode == 2, (command, done)
        assert f"unexpected argument '{option[0]}'" in done.stderr
    assert option[0] not in output("repl", "--help")


class Terminal:
    """``agent-kwin repl`` on a terminal of its own."""

    def __init__(self, term: str | None = "xterm") -> None:
        self._master, slave = pty.openpty()
        self.mode = termios.tcgetattr(slave)
        self.slave = slave
        env = {name: value for name, value in NO_DESKTOP_ENV.items() if name != "TERM"}
        self.process = subprocess.Popen(
            [BINARY, "repl"],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            env=env if term is None else {**env, "TERM": term},
        )
        self._unread = b""
        self.greeting = self.read_until("agent-kwin> ")

    def type(self, keys: str) -> None:
        os.write(self._master, keys.encode())

    def read_until(self, text: str) -> str:
        """The output up to and including ``text``; what follows stays for the next call."""
        end = text.encode()
        deadline = time.monotonic() + 10
        while end not in self._unread:
            ready, _, _ = select.select([self._master], [], [], deadline - time.monotonic())
            assert ready, f"no {text!r} in {self._unread!r}"
            self._unread += os.read(self._master, 4096)
        before, _, self._unread = self._unread.partition(end)
        return (before + end).decode()

    def close(self) -> None:
        self.process.kill()
        self.process.wait()
        os.close(self._master)
        os.close(self.slave)


@pytest.fixture
def terminal() -> Iterator[Terminal]:
    terminal = Terminal()
    yield terminal
    terminal.close()


@pytest.mark.parametrize(
    "keys",
    [
        pytest.param("session_i\t\r", id="tab-completes"),
        pytest.param("ession_info\x1b[Hs\r", id="home-moves-the-cursor"),
        pytest.param("nope\r\x1b[A\x01\x0bsession_info\r", id="history-then-edit"),
    ],
)
def test_the_prompt_edits_and_completes(terminal: Terminal, keys: str) -> None:
    terminal.type(keys)
    terminal.read_until("No session running.")


@pytest.mark.parametrize("term", [None, ""])
def test_a_terminal_of_unknown_type_gets_no_escape_codes(term: str | None) -> None:
    terminal = Terminal(term)
    try:
        terminal.type("session_info\r")
        shown = terminal.greeting + terminal.read_until("No session running.")
        shown += terminal.read_until("agent-kwin> ")
        assert "\x1b" not in shown
    finally:
        terminal.close()


def test_the_prompt_recalls_history(terminal: Terminal) -> None:
    terminal.type("session_info\r")
    terminal.read_until("No session running.")
    terminal.read_until("agent-kwin> ")
    terminal.type("\x1b[A\r")
    terminal.read_until("No session running.")


def test_an_old_tool_name_gets_its_replacement(terminal: Terminal) -> None:
    terminal.type("launch_app command=kcalc\r")
    terminal.read_until("Removed in kwin-mcp 1.0; use app_launch")


def test_help_completes_its_topic(terminal: Terminal) -> None:
    terminal.type("help touch_p\t\r")
    terminal.read_until("start_distance")


@pytest.mark.parametrize("stop", ["\x03", signal.SIGTERM, signal.SIGINT, "\x04"])
def test_the_editor_leaves_the_terminal_as_it_was(
    terminal: Terminal, stop: str | signal.Signals
) -> None:
    if isinstance(stop, str):
        terminal.type(stop)
    else:
        terminal.process.send_signal(stop)
    assert terminal.process.wait(timeout=10) == 0
    assert termios.tcgetattr(terminal.slave) == terminal.mode
