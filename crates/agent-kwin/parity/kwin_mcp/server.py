import json
import subprocess
from collections.abc import Sequence
from typing import Any

from kwin_mcp._binary import BINARY, run
from kwin_mcp._internal import missing

EXIT_DRAIN_SECONDS = 2.0
EXIT_REPORT_SECONDS = 1.0

_missing = missing(__name__)


def __getattr__(name: str) -> Any:
    if name == "_USAGE":
        return subprocess.run(
            [BINARY, "mcp", "--help"], capture_output=True, text=True, check=True, timeout=10
        ).stdout
    return _missing(name)


def published_tools(argv: Sequence[str] = ()) -> list[dict[str, Any]]:
    """The ``tools/list`` result of a fresh server process."""
    client = {"name": "parity", "version": "1"}
    hello = {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": client}
    messages = (
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": hello},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
    )
    with subprocess.Popen(
        [BINARY, "mcp", *argv],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    ) as server:
        assert server.stdin is not None and server.stdout is not None
        server.stdin.write(b"".join(json.dumps(m).encode() + b"\n" for m in messages))
        server.stdin.flush()
        for line in server.stdout:
            message = json.loads(line)
            if message.get("id") == 2:
                server.stdin.close()
                return message["result"]["tools"]
    raise AssertionError("agent-kwin mcp exited without listing its tools")


class _Server:
    def __init__(self, argv: Sequence[str]) -> None:
        self._argv = argv

    async def list_tools(self) -> list[Any]:
        from mcp.types import Tool

        return [Tool.model_validate(tool) for tool in published_tools(self._argv)]


def build_server(argv: Sequence[str] = ()) -> _Server:
    return _Server(argv)


def main() -> None:
    run("mcp")


if __name__ == "__main__":
    main()
