"""Send one scenario to the Python server and to agent-kwin, and diff every reply.

differential.py PYTHON_SERVER RUST_SERVER   (each a shell-style command line)

Both servers run their own virtual session, one after the other. Values that differ between any two
sessions (ids, pids, paths, addresses, times) are replaced by placeholders before comparing.
"""

import difflib
import json
import re
import shlex
import subprocess
import sys
import time

KCALC = {"app": "kcalc"}
WAIT = {"timeout_ms": 15000}

# (tool, arguments). "$WIN" is the first window's id, "$DESK" the desktop's, "$PID" the app's,
# "$REF" the ref of kcalc's "Seven" button.
STEPS: list[tuple[str, dict]] = [
    ("session_info", {}),
    ("pointer_click", {"target": {"x": 1, "y": 1}}),
    ("session_start", {"screen_width": 0}),
    ("session_start", {"retention": {"home": True}}),
    ("session_start", {"screen_width": 1280, "screen_height": 800, "enable_clipboard": True}),
    ("session_start", {}),
    ("app_launch", {"command": "no-such-program-xyz"}),
    ("app_launch", {"command": "'unbalanced"}),
    ("app_launch", {"command": "kcalc", "env": {"LC_ALL": "C.UTF-8"}}),
    ("element_query", {"locator": KCALC, "wait": WAIT}),
    ("element_query", {"locator": KCALC, "wait": WAIT, "max_depth": 1}),
    ("element_query", {"max_depth": 0}),
    ("element_query", {"locator": {**KCALC, "role": "button"}}),
    ("element_query", {"locator": {"query": "seven", "match": "spoken"}}),
    ("element_query", {"locator": {"query": "Seven", "match": "exact", "role": "button"}}),
    ("element_query", {"locator": {"states": ["bogus"]}}),
    (
        "element_query",
        {"locator": {"query": "absent-xyz"}, "wait": {"timeout_ms": 300, "until": "present"}},
    ),
    ("element_act", {"element": {"ref": "$REF"}, "action": "Press"}),
    ("element_act", {"element": {"ref": "$REF"}, "action": "Nope"}),
    ("element_act", {"element": {"ref": "bad"}, "action": "Press"}),
    ("element_act", {"element": {"strict": {"query": "e"}}, "action": "Press"}),
    ("window_list", {}),
    ("window_list", {"filter": {"active": True}}),
    ("window_list", {"filter": {"app_id": "nothing"}}),
    ("desktop_list", {}),
    ("window_focus", {"window": {"app_id": "kcalc"}}),
    ("window_focus", {"window": {}}),
    ("window_place", {"window": {"id": "$WIN"}, "frame": {"x": 40, "y": 50}}),
    ("window_place", {"window": {"id": "$WIN"}, "desktop": "$DESK"}),
    ("window_place", {"window": {"id": "$WIN"}, "desktop": "nope"}),
    ("screen_capture", {}),
    ("screen_capture", {"region": {"x": 10, "y": 10, "width": 300, "height": 200}}),
    ("screen_capture", {"max_edge": 333, "include_cursor": True}),
    ("screen_capture", {"region": {"x": 9000, "y": 0, "width": 5, "height": 5}}),
    # A pressed button stays down for a moment; wait for its release before describing it again.
    (
        "element_query",
        {
            "locator": {**KCALC, "query": "Seven", "states": ["pressed"]},
            "wait": {"until": "absent", "timeout_ms": 5000},
        },
    ),
    ("pointer_move", {"target": {"ref": "$REF", "dx": 2}}),
    ("pointer_click", {"target": {"ref": "$REF"}, "count": 2, "modifiers": "ctrl+shift"}),
    ("pointer_click", {"target": {"x": 5, "y": 5}, "count": 9}),
    ("pointer_click", {"target": {"x": True, "y": 5}}),
    ("pointer_click", {"target": {"x": 700, "y": 700}, "capture": {"delays_ms": [50, 0]}}),
    ("pointer_scroll", {"target": {"x": 200, "y": 300}, "delta": 3, "steps": 3}),
    ("pointer_scroll", {"target": {"x": 200, "y": 300}, "delta": -2, "unit": "detent"}),
    (
        "pointer_drag",
        {
            "from": {"x": 600, "y": 600},
            "to": {"x": 700, "y": 650},
            "waypoints": [{"x": 650, "y": 610, "dwell_ms": 20}],
            "dwell_ms": 10,
        },
    ),
    ("pointer_hold", {"phase": "press", "target": {"x": 900, "y": 700}}),
    ("pointer_click", {"target": {"x": 901, "y": 700}}),
    ("session_info", {}),
    ("pointer_hold", {"phase": "release", "target": {"x": 900, "y": 700}}),
    ("window_focus", {"window": {"id": "$WIN"}}),
    ("keyboard_press", {"keys": "Escape"}),
    ("keyboard_press", {"keys": "ctrl+bogus"}),
    ("keyboard_type", {"text": "12+30"}),
    ("keyboard_press", {"keys": "Return"}),
    ("keyboard_type", {"text": "한글"}),
    ("keyboard_type", {"text": "3", "method": "unicode"}),
    ("keyboard_hold", {"phase": "press", "keys": "shift"}),
    ("keyboard_hold", {"phase": "press", "keys": "shift"}),
    ("keyboard_hold", {"phase": "release", "keys": "shift"}),
    ("touch_tap", {"target": {"x": 900, "y": 700}}),
    ("touch_swipe", {"from": {"x": 900, "y": 700}, "to": {"x": 950, "y": 700}, "fingers": 2}),
    ("touch_pinch", {"center": {"x": 900, "y": 600}, "start_distance": 100, "end_distance": 40}),
    ("clipboard_write", {"text": "line\n한글 \u0000 \"q\" 'x'"}),
    ("clipboard_read", {}),
    ("clipboard_write", {"text": ""}),
    ("clipboard_read", {}),
    (
        "dbus_call",
        {
            "service": "org.kde.KWin",
            "path": "/KWin",
            "interface": "org.kde.KWin",
            "method": "currentDesktop",
        },
    ),
    (
        "dbus_call",
        {
            "service": "org.freedesktop.DBus",
            "path": "/org/freedesktop/DBus",
            "interface": "org.freedesktop.DBus",
            "method": "NameHasOwner",
            "args": ["string:org.kde.KWin"],
        },
    ),
    (
        "dbus_call",
        {
            "service": "org.freedesktop.DBus",
            "path": "/org/freedesktop/DBus",
            "interface": "org.freedesktop.DBus",
            "method": "NameHasOwner",
            "args": ["int32:5"],
        },
    ),
    ("dbus_call", {"service": "a.b", "path": "/", "interface": "a.b", "method": "C"}),
    (
        "dbus_call",
        {
            "service": "org.kde.KWin",
            "path": "/VirtualDesktopManager",
            "interface": "org.freedesktop.DBus.Properties",
            "method": "GetAll",
            "args": [{"type": "string", "value": "org.kde.KWin.VirtualDesktopManager"}],
        },
    ),
    ("wayland_list", {}),
    ("wayland_list", {"filter": "wl_seat"}),
    ("mouse_click", {}),
    ("pointer_click", {"targt": {}}),
    ("window_close", {"window": {"app_id": "kcalc"}, "capture": {"delays_ms": [300]}}),
    ("window_close", {"window": {"id": "$WIN"}}),
    ("app_log", {"pid": "$PID"}),
    ("app_log", {"pid": 1}),
    ("session_stop", {}),
    ("session_stop", {}),
]

NORMALIZE = [
    # Intended: descriptions do not name programs the binary does not run.
    (r"advertises \(wayland-info\)", "advertises"),
    (r"unicode = wtype, else", "unicode = virtual keyboard, else"),
    (r"clipboard text \(wl-paste\)", "clipboard text"),
    (r"\(wl-copy, waits up to 5 s", "(waits up to 5 s"),
    # The binary always lists what the colour manager supports; wayland-info only since 1.3.
    (r"(interface: 'wp_color_manager_v1'[^\n]*)(\n *\"?\\t[^\n]*)+", r"\1"),
    (r"0x[0-9a-f]{12}\b", "<address>"),
    (r"\(off: wl-clipboard may hang\)", "(off by default)"),
    (r"(kwin-mcp|agent-kwin)-(screenshots|home)-\w+", "<dir>"),
    (r"wayland-(mcp|agent-kwin)-\d+-\d+", "<socket>"),
    (r"(kwin-mcp|agent-kwin)", "<product>"),
    (r"unix:[\w=/.<>,-]+", "<bus>"),
    (r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>"),
    (r"(PID[= ]|apps/|\"pid\": )\d+", r"\1<pid>"),
    (r"\d{8}_\d{6}(_\d+)?", "<time>"),
    (r"PIDs: \[\d+\]", "PIDs: <pids>"),
    (r"\n +For further information visit https://errors\.pydantic\.dev/[^\s\"]+", ""),
    (r"(elapsed(_ms\": |  ?)|after )\d+", r"\1<ms>"),
    (r"\(?\d+\.\d+ KB\)?|\"size_kb\": [\d.]+", "<size>"),
]


class Server:
    def __init__(self, command: str) -> None:
        self.process = subprocess.Popen(
            shlex.split(command), stdin=subprocess.PIPE, stdout=subprocess.PIPE
        )
        self.id = 0
        client = {"name": "differential", "version": "1"}
        self.initialize = self.request(
            "initialize",
            {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": client},
        )
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, message: dict) -> None:
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()

    def request(self, method: str, params: dict) -> dict:
        self.id += 1
        self.send({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        while True:
            message = json.loads(self.process.stdout.readline())
            if message.get("id") == self.id:
                return message.get("result") or message["error"]


def normalized(value: object) -> str:
    text = json.dumps(value, ensure_ascii=False, indent=1, sort_keys=True).replace("\\n", "\n")
    for pattern, replacement in NORMALIZE:
        text = re.sub(pattern, replacement, text)
    # KWin lists dmabuf formats in hash order, which changes with every compositor start.
    formats = iter(
        sorted(re.findall(r"0x[0-9a-f]{8} = '.*LINEAR|0x[0-9a-f]{8} = '.*INVALID", text))
    )
    return re.sub(r"0x[0-9a-f]{8} = '.*(LINEAR|INVALID)", lambda _: next(formats), text)


def play(command: str) -> tuple[list[str], list[float]]:
    server = Server(command)
    replies = [normalized(server.request("tools/list", {}))]
    seconds = [0.0]
    known: dict[str, object] = {}
    for tool, arguments in STEPS:
        text = json.dumps(arguments)
        for name, value in known.items():
            text = text.replace(json.dumps(name), json.dumps(value))
        started = time.perf_counter()
        result = server.request("tools/call", {"name": tool, "arguments": json.loads(text)})
        seconds.append(time.perf_counter() - started)
        replies.append(normalized(result))
        data = result.get("structuredContent") or {}
        if tool == "app_launch" and data:
            known["$PID"] = data["pid"]
        if tool == "window_list" and data.get("windows"):
            known["$WIN"] = data["windows"][0]["id"]
        if tool == "desktop_list" and data:
            known["$DESK"] = data["desktops"][0]["id"]
        if tool == "element_query":
            for element in data.get("elements", []):
                if element["name"] == "Seven" and element["rect"]:
                    known["$REF"] = element["ref"]
    server.process.stdin.close()
    server.process.wait(60)
    return replies, seconds


def main() -> int:
    (python, python_s), (rust, rust_s) = play(sys.argv[1]), play(sys.argv[2])
    labels = ["tools/list", *(f"{tool} {json.dumps(args)[:90]}" for tool, args in STEPS)]
    different = 0
    for label, old, new, old_s, new_s in zip(labels, python, rust, python_s, rust_s, strict=True):
        same = old == new
        different += not same
        print(f"{'same' if same else 'DIFF'} {old_s * 1000:7.0f} {new_s * 1000:7.0f} ms  {label}")
        if not same:
            lines = difflib.unified_diff(old.splitlines(), new.splitlines(), "python", "rust", n=1)
            for line in list(lines)[:40]:
                print("    " + line[:220])
    print(
        f"{len(labels) - different} same, {different} different; tools: "
        f"{len({tool for tool, _ in STEPS} - {'mouse_click'})}"
    )
    return different != 0


if __name__ == "__main__":
    sys.exit(main())
