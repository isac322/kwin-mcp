"""``AutomationEngine`` as an MCP stdio client of the kwin-pilot binary."""

import contextlib
import inspect
import json
import os
import re
import subprocess
import threading
from typing import Any

from pydantic import BaseModel

from kwin_mcp import models
from kwin_mcp._binary import BINARY
from kwin_mcp._internal import missing
from kwin_mcp.server import published_tools

__getattr__ = missing(__name__)

SESSION_RUNNING_TEXT = "Session already running.\nCall session_stop first."
NO_SESSION_TEXT = (
    "No session running.\nCall session_start (virtual) or session_connect (live desktop)."
)
NO_INPUT_TEXT = (
    "No input backend (KWin EIS unavailable); install kwin-common or reconnect.\n"
    "Call session_stop, then session_start or session_connect again."
)
NO_CLIPBOARD_TEXT = (
    "Clipboard not enabled.\n"
    "Pass enable_clipboard=true to session_start, or use session_connect "
    "(clipboard is always enabled for live sessions)."
)

_RESULTS: dict[str, type[BaseModel]] = {
    "session_start": models.SessionInfo,
    "session_connect": models.SessionInfo,
    "session_stop": models.SessionStopResult,
    "session_info": models.SessionInfoResult,
    "app_launch": models.AppLaunchResult,
    "app_log": models.AppLogResult,
    "screen_capture": models.Frame,
    "element_query": models.ElementList,
    "element_act": models.ElementActResult,
    "window_list": models.WindowList,
    "desktop_list": models.DesktopList,
    "window_focus": models.WindowFocusResult,
    "window_place": models.WindowPlaceResult,
    "window_close": models.WindowCloseResult,
    "pointer_click": models.PointerClickResult,
    "pointer_move": models.PointerMoveResult,
    "pointer_scroll": models.PointerScrollResult,
    "pointer_drag": models.PointerDragResult,
    "pointer_hold": models.PointerHoldResult,
    "keyboard_press": models.KeyboardPressResult,
    "keyboard_type": models.KeyboardTypeResult,
    "keyboard_hold": models.KeyboardHoldResult,
    "touch_tap": models.TouchTapResult,
    "touch_swipe": models.TouchSwipeResult,
    "touch_pinch": models.TouchPinchResult,
    "clipboard_read": models.ClipboardText,
    "clipboard_write": models.ClipboardWriteResult,
    "dbus_call": models.DbusReply,
    "wayland_list": models.WaylandGlobals,
}


class EngineError(RuntimeError, ValueError):
    """MCP reports no exception class, so this satisfies tests expecting either.

    An ``[Errno N] reason: 'file'`` in the text becomes the ``OSError`` Python would chain.
    """

    def __init__(self, text: str) -> None:
        super().__init__(text)
        if found := re.search(r"\[Errno (\d+)\] ([^:\n]+)(?:: '([^'\n]*)')?", text):
            number, reason, file = found.groups()
            self.__cause__ = OSError(int(number), reason, *([file] if file is not None else []))


def _wire(value: object) -> object:
    if isinstance(value, BaseModel):
        return value.model_dump(mode="json", by_alias=True, exclude_unset=True)
    if isinstance(value, list | tuple):
        return [_wire(item) for item in value]
    if isinstance(value, dict):
        return {key: _wire(item) for key, item in value.items()}
    return value


class AutomationEngine:
    def __init__(self, screenshot_max_edge: int = 0) -> None:
        self._args = [f"--screenshot-max-edge={screenshot_max_edge}"] if screenshot_max_edge else []
        self._server: subprocess.Popen[bytes] | None = None
        self._id = 0
        # Tests stop a session from a second thread; replies must reach their own caller.
        self._turn = threading.RLock()

    def _request(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        with self._turn:
            return self._exchange(method, params)

    def _exchange(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        # Started on first use, so a test's monkeypatched environment reaches the server.
        if self._server is None:
            self._server = subprocess.Popen(
                [BINARY, "mcp", *self._args],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                env=dict(os.environ),
            )
            self._request(
                "initialize",
                {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "parity", "version": "1"},
                },
            )
            self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        self._id += 1
        self._send({"jsonrpc": "2.0", "id": self._id, "method": method, "params": params})
        assert self._server.stdout is not None
        while line := self._server.stdout.readline():
            message = json.loads(line)
            if message.get("id") == self._id and "method" not in message:
                if "error" in message:
                    raise EngineError(message["error"]["message"])
                return message["result"]
        raise EngineError(f"kwin-pilot exited with {self._server.wait()} during {method}")

    def _send(self, message: dict[str, Any]) -> None:
        assert self._server is not None and self._server.stdin is not None
        self._server.stdin.write(json.dumps(message).encode() + b"\n")
        self._server.stdin.flush()

    def _call(self, tool: str, arguments: dict[str, object]) -> Any:
        wired = {key.rstrip("_"): _wire(value) for key, value in arguments.items()}
        # The MCP tool takes the engine's list of fallback actions as one "|"-separated string.
        if tool == "element_act" and isinstance(actions := wired.get("action"), list):
            wired["action"] = "|".join(actions)
        result = self._request("tools/call", {"name": tool, "arguments": wired})
        text = "\n".join(c["text"] for c in result["content"] if c["type"] == "text")
        if result.get("isError"):
            raise EngineError(text.removeprefix(f"Error executing tool {tool}: "))
        model = _RESULTS[tool].model_validate(result["structuredContent"])
        assert model.render() == text  # type: ignore[attr-defined]
        return model

    def _session_env(self) -> dict[str, str]:
        """An environment for a test's own client of the running session."""
        session = self.session_info().session
        assert session is not None
        env = {name: value for name, value in os.environ.items() if name != "DISPLAY"}
        return env | {
            "DBUS_SESSION_BUS_ADDRESS": session.dbus_address,
            "WAYLAND_DISPLAY": session.wayland_socket,
        }

    @property
    def _atspi_generation(self) -> int:
        """The generation in the refs of a new query; KWin itself is always listed."""
        ref = self.element_query(max_depth=0).elements[0].ref
        return int(ref.removeprefix("e").partition(".")[0])

    def close(self) -> None:
        if self._server is not None:
            with contextlib.suppress(OSError):
                assert self._server.stdin is not None and self._server.stdout is not None
                self._server.stdin.close()
                self._server.stdout.close()
            self._server.wait(timeout=60)
            self._server = None

    def __del__(self) -> None:
        self.close()

    def __getattr__(self, name: str) -> Any:
        return missing("AutomationEngine")(name)


# What the binary publishes, so a test of the method signatures asks the binary.
_PUBLISHED = {tool["name"]: tool["inputSchema"]["properties"] for tool in published_tools()}


def _tool(name: str) -> Any:
    # The leading parameters tests pass by position, in the Python engine's order.
    import ast
    from pathlib import Path

    tree = ast.parse((Path(__file__).parent / "_reference_core.py.txt").read_text())
    for node in ast.walk(tree):
        if isinstance(node, ast.FunctionDef) and node.name == name:
            positional = [arg.arg for arg in node.args.args if arg.arg != "self"]
            break
    else:
        raise AssertionError(name)

    def method(self: AutomationEngine, *args: object, **kwargs: object) -> Any:
        return self._call(name, {**dict(zip(positional, args, strict=False)), **kwargs})

    method.__name__ = name
    parameters = ["self", *("from_" if key == "from" else key for key in _PUBLISHED[name])]
    method.__signature__ = inspect.Signature(  # type: ignore[attr-defined]
        [inspect.Parameter(key, inspect.Parameter.POSITIONAL_OR_KEYWORD) for key in parameters]
    )
    return method


for _name in _RESULTS:
    setattr(AutomationEngine, _name, _tool(_name))
