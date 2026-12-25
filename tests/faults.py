"""Failure and isolation checks of the agent-kwin binary: faults.py BINARY.

Broken compositors, killed processes, missing programs, the CLI's session daemons, and a PATH
without any helper program.
Run it only inside an isolated container or sandbox: it counts and kills processes.
"""

import contextlib
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

BINARY = sys.argv[1]
RUNTIME = Path(os.environ["XDG_RUNTIME_DIR"])
# Same switch as the E2E suite: KWin < 6.8 has no ScreenShot2 in a virtual session without a GPU.
SCREENSHOTS = os.environ.get("KWIN_MCP_E2E_SCREENSHOT") == "1"
HELPERS = [
    "wl-copy",
    "wl-paste",
    "wtype",
    "wayland-info",
    "dbus-send",
    "dbus-run-session",
    "spectacle",
    "scrot",
    "xdotool",
    "xwininfo",
    "xdpyinfo",
    "dbus-update-activation-environment",
    "bash",
    "python",
    "python3",
]


class Server:
    def __init__(self, *command: str) -> None:
        self.process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.id = 0
        client = {"name": "faults", "version": "1"}
        self.initialize = self.request(
            "initialize",
            {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": client},
        )
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, message: dict) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()

    def request(self, method: str, params: dict) -> dict:
        assert self.process.stdout is not None
        self.id += 1
        self.send({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        while True:
            message = json.loads(self.process.stdout.readline())
            if message.get("id") == self.id:
                return message.get("result") or message["error"]

    def close_stdin(self) -> None:
        assert self.process.stdin is not None
        self.process.stdin.close()


def cli(*args: str, env: dict | None = None, timeout: float = 60) -> subprocess.CompletedProcess:
    return subprocess.run(
        [BINARY, *args],
        capture_output=True,
        text=True,
        timeout=timeout,
        env={**os.environ, **(env or {})},
    )


def ok(*args: str, **kwargs) -> str:
    done = cli(*args, **kwargs)
    assert done.returncode == 0, (args, done)
    return done.stdout


def processes() -> dict[int, list[str]]:
    found = {}
    for entry in Path("/proc").iterdir():
        if entry.name.isdigit():
            try:
                argv = (entry / "cmdline").read_bytes().decode(errors="replace").split("\0")[:-1]
            except OSError:
                continue
            if argv:
                found[int(entry.name)] = argv
    return found


def leftovers() -> list[str | list[str]]:
    names = (
        "kwin",
        "dbus-daemon",
        "at-spi",
        "kcalc",
        "Xwayland",
        "pipewire",
        "wireplumber",
        os.path.basename(BINARY),
    )
    live = [
        a
        for p, a in processes().items()
        if p != os.getpid() and os.path.basename(a[0]).startswith(names)
    ]
    files = [str(p) for p in RUNTIME.iterdir() if p.name.startswith(("wayland-", "ak-"))]
    files += [str(p) for p in Path("/tmp").iterdir() if p.name.startswith("agent-kwin-")]
    return live + files


def settles_clean(seconds: float = 15) -> None:
    deadline = time.monotonic() + seconds
    while (left := leftovers()) and time.monotonic() < deadline:
        time.sleep(0.2)
    assert not left, left


def path_without(*names: str, stubs: dict[str, str] | None = None) -> str:
    """A PATH with every program of /usr/bin except `names`, plus stub scripts."""
    directory = Path(tempfile.mkdtemp(prefix="faults-path-"))
    for entry in Path("/usr/bin").iterdir():
        if entry.name not in names and entry.name not in (stubs or {}):
            (directory / entry.name).symlink_to(entry)
    for name, text in (stubs or {}).items():
        (directory / name).write_text(text)
        (directory / name).chmod(0o755)
    return str(directory)


def supervisor() -> int:
    (pid,) = [p for p, a in processes().items() if "__supervisor" in a]
    return pid


def capture(*args: str) -> None:
    done = cli("screen", "capture", *args)
    if SCREENSHOTS:
        assert "Screenshot saved" in done.stdout, done
    else:
        assert done.returncode == 1 and "ScreenShot2" in done.stderr, done


def find_app(*session: str) -> None:
    found = ok(*session, "element", "query", "--locator", "app=kcalc", "--wait", "{}")
    assert "Wait satisfied" in found and '"Seven"' in found, found[:2000]


def every_feature_without_helpers() -> None:
    env = {"PATH": path_without(*HELPERS)}
    for name in HELPERS:
        assert shutil.which(name, path=env["PATH"]) is None
    ok("session", "start", "--enable-clipboard", env=env)
    ok("app", "launch", "kcalc")
    find_app()
    capture()
    ok("clipboard", "write", "héllo")
    assert ok("clipboard", "read").strip() == "héllo"
    assert "Typed unicode" in ok("keyboard", "type", "7", "--method", "unicode")
    assert "wl_compositor" in ok("wayland", "list")
    assert "KCalc" in ok("window", "list")
    ok("session", "stop")


def every_command_runs() -> None:
    """All 29 tools as one-shot commands; `session connect` runs against the first session."""
    started = json.loads(ok("--json", "session", "start", "--enable-clipboard"))
    pid = str(json.loads(ok("--json", "app", "launch", "kcalc"))["pid"])
    find_app()
    window = json.loads(ok("--json", "window", "list"))["windows"][0]["id"]
    query = ("element", "query", "--locator", "app=kcalc,query=Seven", "--wait", "{}")
    ref = next(e["ref"] for e in json.loads(ok("--json", *query))["elements"] if e["rect"])
    kwin = ("org.kde.KWin", "/KWin", "org.kde.KWin", "currentDesktop")
    commands = [
        ("session", "info"),
        ("app", "log", pid),
        ("element", "act", ref, "Press"),
        ("desktop", "list"),
        ("window", "focus", f"id={window}"),
        ("window", "place", f"id={window}", "--frame", '{"x": 10, "y": 10}'),
        ("pointer", "move", ref),
        ("pointer", "click", f"{ref}+2,-2", "--count", "2"),
        ("pointer", "scroll", "100,100", "3"),
        ("pointer", "drag", "900,700", "950,720"),
        ("pointer", "hold", "press", "900,700"),
        ("pointer", "hold", "release", "900,700"),
        ("keyboard", "press", "Escape"),
        ("keyboard", "type", "12"),
        ("keyboard", "hold", "press", "shift"),
        ("keyboard", "hold", "release", "shift"),
        ("touch", "tap", "900,700"),
        ("touch", "swipe", "900,700", "950,700"),
        ("touch", "pinch", "900,600", "100", "40"),
        ("clipboard", "write", "x"),
        ("clipboard", "read"),
        ("dbus", "call", *kwin),
        ("wayland", "list"),
        ("window", "close", f"id={window}"),
    ]
    capture("--region", "0,0,200,100")
    for command in commands:
        ok(*command)
    address = ("--dbus-address", started["dbus_address"])
    display = ("--wayland-display", started["wayland_socket"])
    ok("--session", "live", "session", "connect", *address, *display)
    ok("--session", "live", "session", "stop")
    ok("session", "stop")
    ran = {c[:2] for c in commands} | {("session", v) for v in ("start", "connect", "stop")}
    ran |= {("screen", "capture"), ("app", "launch"), ("window", "list"), ("element", "query")}
    assert len(ran) == 29, len(ran)


def missing_programs_name_the_package() -> None:
    for name, package in (("kwin_wayland", "kwin"), ("dbus-daemon", "dbus")):
        failed = cli("session", "start", env={"PATH": path_without(name)})
        assert failed.returncode == 1, failed
        assert f"{name} not found. Install {name}" in failed.stderr, failed
        assert f"pacman -S {package}" in failed.stderr and "apt install" in failed.stderr, failed


def broken_compositors_fail_and_clean_up() -> None:
    stubs = {
        "exits at once": "#!/bin/sh\necho stub-died >&2\nexit 3\n",
        "socket, no bus name": '#!/bin/sh\nwhile [ "$1" != --socket ]; do shift; done\n'
        'touch "$XDG_RUNTIME_DIR/$2"\nsleep 1\nexit 4\n',
    }
    for label, text in stubs.items():
        started = time.monotonic()
        failed = cli("session", "start", env={"PATH": path_without(stubs={"kwin_wayland": text})})
        assert failed.returncode == 1 and "Error" in failed.stderr, (label, failed)
        assert time.monotonic() - started < 30, label
        if label == "exits at once":
            assert "stub-died" in failed.stderr, failed
        settles_clean()


def killed_supervisor_leaves_nothing() -> None:
    ok("session", "start")
    ok("app", "launch", "kcalc")
    os.kill(supervisor(), signal.SIGKILL)
    ok("session", "stop")
    settles_clean()


def killed_compositor_ends_the_session() -> None:
    ok("session", "start")
    ok("app", "launch", "kcalc")
    for pid, argv in processes().items():
        if os.path.basename(argv[0]) == "kwin_wayland":
            os.kill(pid, signal.SIGKILL)
    settles_clean()
    assert "No session running" in ok("session", "info")
    ok("session", "start")
    ok("session", "stop")


def terminated_daemon_and_server_leave_nothing() -> None:
    ok("session", "start")
    ok("app", "launch", "kcalc")
    (daemon,) = [p for p, a in processes().items() if "__daemon" in a]
    os.kill(daemon, signal.SIGTERM)
    settles_clean()
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, None):
        server = Server(BINARY, "mcp")
        start = server.request("tools/call", {"name": "session_start", "arguments": {}})
        assert not start.get("isError"), start
        server.request("tools/call", {"name": "app_launch", "arguments": {"command": "kcalc"}})
        server.close_stdin() if sig is None else server.process.send_signal(sig)
        assert server.process.wait(20) == (0 if sig is None else 128 + sig)
        settles_clean()


def two_starts_race() -> None:
    first, second = (
        subprocess.Popen([BINARY, "session", "start"], stdout=-1, stderr=-1, text=True)
        for _ in "ab"
    )
    outcomes = sorted((p.wait(60), p.communicate()[1]) for p in (first, second))
    assert outcomes[0][0] == 0 and outcomes[1][0] == 1, outcomes
    assert "Session already running" in outcomes[1][1], outcomes
    ok("session", "stop")


def named_sessions_are_independent() -> None:
    ok("--session", "a", "session", "start", "--screen-width", "800")
    ok("--session", "b", "session", "start", "--screen-width", "900")
    ok("--session", "a", "app", "launch", "kcalc")
    find_app("--session", "a")
    assert "KCalc" not in ok("--session", "b", "window", "list")
    ok("--session", "a", "session", "stop")
    info = json.loads(ok("--session", "b", "--json", "session", "info"))
    assert info["session"]["screen"]["width"] == 900, info
    ok("--session", "b", "session", "stop")


def listed() -> dict[str, dict]:
    sessions = json.loads(ok("--json", "session", "list"))["sessions"]
    return {session.pop("name"): session for session in sessions}


def sessions_are_listed_and_stopped_together() -> None:
    assert ok("session", "list").strip() == "No sessions running."
    assert ok("session", "stop", "--all").strip() == "No sessions running."
    ok("session", "start", "--idle-timeout", "30m")
    ok("--session", "b", "session", "start")
    ok("--session", "b", "app", "launch", "kcalc")
    find_app("--session", "b")
    sessions = listed()
    assert set(sessions) == {"default", "b"}, sessions
    assert all(s["responding"] and s["kind"] == "virtual" for s in sessions.values()), sessions
    assert sessions["default"]["idle_timeout_s"] == 1800, sessions
    assert sessions["b"]["idle_timeout_s"] is None, sessions
    table = ok("session", "list").splitlines()
    assert [line.split()[0] for line in table] == ["NAME", "b", "default"], table

    # A long call neither blocks the list nor counts as idle.
    waiting = subprocess.Popen(
        [
            *(BINARY, "--session", "b", "element", "query", "--locator", "query=no-such-element"),
            *("--wait", '{"until": "present", "timeout_ms": 6000}'),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    time.sleep(3)
    before = time.monotonic()
    assert listed()["b"]["idle_s"] == 0
    assert time.monotonic() - before < 1.5 and waiting.poll() is None
    waiting.wait(30)

    refused = cli("--session", "b", "session", "stop", "--all")
    assert refused.returncode == 2 and set(listed()) == {"default", "b"}, refused

    # A daemon that hangs is reported, and the others still stop.
    (hung,) = [p for p, a in processes().items() if "__daemon" in a and "b" in a]
    os.kill(hung, signal.SIGSTOP)
    try:
        assert listed()["b"] == {"responding": False}
        stopped = cli("session", "stop", "--all")
        assert stopped.returncode == 1 and "default: " in stopped.stdout, stopped
        assert "b: The session daemon does not respond" in stopped.stderr, stopped
    finally:
        os.kill(hung, signal.SIGCONT)
    assert set(listed()) == {"b"}
    assert ok("session", "stop", "--all").startswith("b: ")
    settles_clean()
    assert listed() == {}


def a_daemon_leaves_the_socket_of_its_successor() -> None:
    """The first daemon's directory is gone, so a second one of the same name can start."""
    ok("session", "start")
    (first,) = [p for p, a in processes().items() if "__daemon" in a]
    shutil.rmtree(RUNTIME / "agent-kwin")
    ok("session", "start")
    os.kill(first, signal.SIGTERM)
    deadline = time.monotonic() + 15
    while first in processes() and time.monotonic() < deadline:
        time.sleep(0.1)
    assert first not in processes()
    ok("session", "info")
    ok("session", "stop")
    settles_clean()


def idle_session_ends_and_a_used_one_stays() -> None:
    for bad in ("30", "0s", "soon", "-1m"):
        refused = cli("session", "start", "--idle-timeout", bad)
        assert refused.returncode == 2 and "90s, 30m or 2h" in refused.stderr, refused
    ok("session", "start", "--idle-timeout", "6s")
    ok("app", "launch", "kcalc")
    # Used for longer than the timeout; listing it is no use.
    for _ in range(4):
        time.sleep(3)
        ok("session", "info")
    assert "Session already running" in cli("session", "start", "--idle-timeout", "9h").stderr
    assert listed()["default"]["idle_timeout_s"] == 6
    deadline = time.monotonic() + 20
    while listed():
        assert time.monotonic() < deadline, listed()
        time.sleep(1)
    settles_clean()
    assert "No session running" in ok("session", "info")


def variable_selects_the_session() -> None:
    mine = {"AGENT_KWIN_SESSION": "mine"}
    ok("session", "start", env=mine)
    assert set(listed()) == {"mine"}
    assert "No session running" in ok("session", "info", env={"AGENT_KWIN_SESSION": ""})
    assert "No session running" in ok("--session", "other", "session", "info", env=mine)
    assert "virtual" in ok("session", "info", env=mine)
    assert cli("session", "info", env={"AGENT_KWIN_SESSION": "../x"}).returncode == 2
    ok("session", "stop", env=mine)


def retention_keeps_and_isolates() -> None:
    started = json.loads(
        ok(
            "--json",
            "session",
            "start",
            "--home",
            "isolated",
            "--retention",
            '{"artifacts": true, "home": true}',
        )
    )
    launched = json.loads(ok("--json", "app", "launch", "sh -c 'echo $HOME'"))
    time.sleep(0.5)
    assert started["home_dir"] in ok("app", "log", str(launched["pid"]))
    capture()
    ok("session", "stop")
    home, artifacts = Path(started["home_dir"]), Path(started["artifacts_dir"])
    assert home.is_dir() and bool(list(artifacts.glob("*.png"))) == SCREENSHOTS
    shutil.rmtree(home)
    shutil.rmtree(artifacts)


def live_session_attaches_and_only_detaches() -> None:
    host = json.loads(ok("--session", "host", "--json", "session", "start"))
    ok("--session", "host", "app", "launch", "kcalc")
    find_app("--session", "host")
    live = ["--session", "live"]
    text = ok(
        *live,
        "session",
        "connect",
        "--dbus-address",
        host["dbus_address"],
        "--wayland-display",
        host["wayland_socket"],
    )
    assert "Input backend: KWin EIS" in text, text
    refused = json.loads(ok(*live, "--json", "window", "close", "app_id=kcalc"))
    assert refused["requested"] is False and refused["refusal"] == "no_consent", refused
    ok(*live, "keyboard", "press", "ctrl+a")
    ok(*live, "session", "stop")
    assert "KCalc" in ok("--session", "host", "window", "list")
    ok("--session", "host", "session", "stop")


def busy_server_exits_promptly() -> None:
    query = {"locator": {"query": "absent-xyz"}, "wait": {"timeout_ms": 60000}}
    drag = {"from": {"x": 1, "y": 1}, "to": {"x": 9, "y": 9}, "dwell_ms": 60000}
    for tool, arguments in (("element_query", query), ("pointer_drag", drag)):
        for sig in (signal.SIGTERM, None):
            server = Server(BINARY, "mcp")
            server.request("tools/call", {"name": "session_start", "arguments": {}})
            call = {"name": tool, "arguments": arguments}
            server.send({"jsonrpc": "2.0", "id": 999, "method": "tools/call", "params": call})
            time.sleep(1)
            server.close_stdin() if sig is None else server.process.send_signal(sig)
            assert server.process.wait(15) == (0 if sig is None else 128 + sig), tool
            settles_clean()


def unicode_typing_gives_the_clipboard_back() -> None:
    info = json.loads(ok("--json", "session", "start", "--enable-clipboard"))
    env = {**os.environ, "WAYLAND_DISPLAY": info["wayland_socket"]}

    def paste(*args: str) -> str:
        return subprocess.run(
            ["wl-paste", "-n", *args], env=env, capture_output=True, text=True
        ).stdout

    def helpers() -> int:
        return sum("__clipboard-paste" in argv for argv in processes().values())

    ok("app", "launch", "kwrite /tmp/typed.txt")
    ok("element", "query", "--locator", "app=kwrite", "--wait", '{"timeout_ms": 15000}')
    subprocess.run(
        ["wl-copy", "--type", "text/html", "<b>keep</b>"],
        env=env,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    offered = paste("--list-types")
    assert "text/html" in offered, offered
    for text in ("é", "한글", "😀"):
        assert "Typed unicode" in ok("keyboard", "type", text, "--method", "unicode")
        assert paste("--list-types") == offered
        assert paste("--type", "text/html") == "<b>keep</b>"
    typed = ok("element", "query", "--locator", "app=kwrite,states=focused")
    assert "é한글😀" in typed, typed
    assert helpers() == 1
    subprocess.run(
        ["wl-copy", "new"],
        env=env,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    time.sleep(1)
    assert helpers() == 0 and paste() == "new"
    ok("session", "stop")


def resized_window_is_reported_applied() -> None:
    ok("session", "start")
    ok("app", "launch", "kcalc")
    find_app()
    for width in (700, 760, 820):
        placed = json.loads(
            ok("--json", "window", "place", "app_id=kcalc", "--frame", json.dumps({"width": width}))
        )
        assert placed["applied"]["frame"] is True and placed["pending"] == [], placed
        assert placed["window"]["frame"]["width"] == width, placed
    ok("session", "stop")


def connect_waits_for_a_starting_compositor() -> None:
    """The bus name of a compositor can appear shortly after its Wayland socket."""
    host = json.loads(ok("--session", "host", "--json", "session", "start"))
    env = {**os.environ, "DBUS_SESSION_BUS_ADDRESS": host["dbus_address"]}
    refused = cli(
        "--session",
        "live",
        "session",
        "connect",
        "--dbus-address",
        "unix:path=/nonexistent",
        "--wayland-display",
        host["wayland_socket"],
    )
    assert refused.returncode == 1 and "Cannot reach KWin on D-Bus" in refused.stderr, refused
    bus = subprocess.Popen(
        ["dbus-daemon", "--session", "--nofork", "--print-address=1"], stdout=-1, text=True, env=env
    )
    assert bus.stdout is not None
    address = bus.stdout.readline().strip()
    started = time.monotonic()
    unknown = cli(
        "--session",
        "live",
        "session",
        "connect",
        "--dbus-address",
        address,
        "--wayland-display",
        host["wayland_socket"],
    )
    bus.kill()
    bus.wait()
    assert "ServiceUnknown" in unknown.stderr and 2 <= time.monotonic() - started < 6, unknown
    ok("--session", "host", "session", "stop")


def direct_accessibility_start() -> None:
    """With activation broken, the launcher starts only when the operator opted in."""
    data = Path(tempfile.mkdtemp(prefix="faults-data-"))
    services = data / "dbus-1" / "services"
    services.mkdir(parents=True)
    real = Path("/usr/share/dbus-1")
    launcher = (real / "services/org.a11y.Bus.service").read_text()
    # The bus daemon needs the file to be unusable, our own reader needs it valid.
    config = {"XDG_DATA_DIRS": f"{data}:/usr/share"}
    (services / "org.a11y.Bus.service").write_text(
        "[D-BUS Service]\nName=org.a11y.Bus\nExec=/bin/false\n"
    )
    started = ok("session", "start", env=config)
    assert (
        "AT-SPI bus activation failed" in started and "AGENT_KWIN_ATSPI_DIRECT_START=1" in started
    ), started
    ok("session", "stop")
    assert "Exec=" in launcher


def main() -> int:
    failures = 0
    for check in [
        f
        for f in globals().values()
        if callable(f)
        and getattr(f, "__module__", "") == "__main__"
        and f
        not in (
            Server,
            cli,
            ok,
            processes,
            leftovers,
            settles_clean,
            path_without,
            supervisor,
            find_app,
            capture,
            listed,
            main,
        )
    ]:
        started = time.monotonic()
        try:
            check()
            settles_clean()
            verdict = "ok  "
        except Exception:
            traceback.print_exc()
            verdict, failures = "FAIL", failures + 1
            for name in ("default", "a", "b", "host", "live"):
                cli("--session", name, "session", "stop")
            for pid, argv in processes().items():
                if "kwin_wayland" in " ".join(argv) or argv[0].endswith("agent-kwin"):
                    with contextlib.suppress(ProcessLookupError):
                        os.kill(int(pid), signal.SIGKILL)
            time.sleep(1)
            for path in Path(tempfile.gettempdir()).glob("agent-kwin-*"):
                shutil.rmtree(path, ignore_errors=True)
        print(f"{verdict} {time.monotonic() - started:5.1f}s {check.__name__}", flush=True)
    return failures


if __name__ == "__main__":
    sys.exit(main())
