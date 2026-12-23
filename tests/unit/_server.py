"""A real ``agent-kwin mcp`` process for the unit tree.

The process gets an environment without a desktop, so a call that passes every
check still cannot start KWin or reach the session of whoever runs the tests.
"""

from __future__ import annotations

import json
import subprocess
from functools import cache
from typing import TYPE_CHECKING, Any, Self

from driver._binary import BINARY
from driver.server import published_tools

if TYPE_CHECKING:
    from types import TracebackType

NO_DESKTOP_ENV = {
    "PATH": "/nonexistent",
    "HOME": "/nonexistent",
    "XDG_RUNTIME_DIR": "/nonexistent",
}


@cache
def published(*flags: str) -> list[dict[str, Any]]:
    """The published tools; shared by all tests, so copy before changing one."""
    return published_tools(flags)


class Server:
    """A client of one server; ``requests`` holds what the server asked of the user."""

    def __init__(self, *flags: str, capabilities: dict[str, Any] | None = None) -> None:
        self.requests: list[dict[str, Any]] = []
        self._next_id = 0
        self._process = subprocess.Popen(
            [BINARY, "mcp", *flags],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=NO_DESKTOP_ENV,
        )
        self.initialized: dict[str, Any] = self.request(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": capabilities or {},
                "clientInfo": {"name": "unit", "version": "1"},
            },
        )["result"]
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def __enter__(self) -> Self:
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        # Closes stdin, which ends the server, and waits for it.
        self._process.__exit__(exc_type, exc, traceback)

    def _send(self, message: dict[str, Any]) -> None:
        assert self._process.stdin is not None
        self._process.stdin.write(json.dumps(message).encode() + b"\n")
        self._process.stdin.flush()

    def request(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        """The whole JSON-RPC response, so a protocol error can be asserted too."""
        self._next_id += 1
        self._send(
            {"jsonrpc": "2.0", "id": self._next_id, "method": method, "params": params or {}}
        )
        assert self._process.stdout is not None
        for line in self._process.stdout:
            message = json.loads(line)
            if "method" not in message:
                assert message["id"] == self._next_id, message
                return message
            if "id" in message:
                self.requests.append(message)
                self._send({"jsonrpc": "2.0", "id": message["id"], "result": {"action": "cancel"}})
        raise AssertionError(f"agent-kwin mcp exited during {method}")

    def call(self, tool: str, arguments: dict[str, Any] | None = None) -> tuple[bool, str]:
        """Whether the tool call failed, and its text."""
        result = self.request("tools/call", {"name": tool, "arguments": arguments or {}})["result"]
        [block] = result["content"]
        return result.get("isError", False), block["text"]

    def error(self, tool: str, arguments: dict[str, Any] | None = None) -> str:
        failed, text = self.call(tool, arguments)
        assert failed, (tool, arguments, text)
        return text


def instructions(*flags: str) -> str:
    with Server(*flags) as server:
        return server.initialized["instructions"]


def output(*command: str, stdin: str = "") -> str:
    """What ``agent-kwin <command>`` prints."""
    return subprocess.run(
        [BINARY, *command],
        input=stdin,
        capture_output=True,
        text=True,
        check=True,
        env=NO_DESKTOP_ENV,
        timeout=30,
    ).stdout
