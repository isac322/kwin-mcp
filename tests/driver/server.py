import json
import subprocess
from collections.abc import Sequence
from typing import Any

from driver._binary import BINARY


def published_tools(
    argv: Sequence[str] = (), command: Sequence[str] = (BINARY, "mcp")
) -> list[dict[str, Any]]:
    """The ``tools/list`` result of a fresh server process."""
    client = {"name": "kwin-mcp-e2e", "version": "1"}
    hello = {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": client}
    messages = (
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": hello},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
    )
    with subprocess.Popen(
        [*command, *argv],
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
