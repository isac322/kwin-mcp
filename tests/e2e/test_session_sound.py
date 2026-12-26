"""A virtual session has a sound server of its own, or none, but never the host's."""

from __future__ import annotations

import os
import shlex
import shutil
import signal
import subprocess
import sys
import wave
from array import array
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import screencast_probe
from _suite_policy import SCREENCAST_SKIP_PREFIX, require_or_skip
from host_desktop import RUNTIME, HostSound, is_gone, pactl, service_dir, wait_until
from test_exit_cleanup_virtual import _session_pgid
from test_session_processes import _group_pids

from driver.core import AutomationEngine

if TYPE_CHECKING:
    from collections.abc import Callable, Generator, Iterator

    from driver.models import AppLaunchResult, SessionInfo

SERVERS = ("pipewire", "wireplumber", "pipewire-pulse")
PLAYERS = ("pw-play", "paplay")
RATE = 48000


@pytest.fixture
def host(tmp_path: Path) -> Iterator[HostSound]:
    sound = HostSound(tmp_path / "host-state")
    try:
        yield sound
    finally:
        sound.close()


@pytest.fixture
def tone(tmp_path: Path) -> Path:
    path = tmp_path / "tone.wav"
    with wave.open(str(path), "wb") as file:
        file.setparams((1, 2, RATE, 0, "NONE", ""))
        square = array("h", ([9000] * 60 + [-9000] * 60) * (RATE * 3 // 120))
        file.writeframes(square.tobytes())
    return path


def _servers(engine: AutomationEngine) -> dict[str, int]:
    """The sound servers in the session's process group, by program."""
    server = engine._server
    assert server is not None
    leader = _session_pgid(server.pid)
    assert leader is not None
    names = {}
    for pid in _group_pids(leader):
        names[Path(f"/proc/{pid}/comm").read_text().strip()] = pid
    return {name: names[name] for name in SERVERS if name in names}


def _exit_code(engine: AutomationEngine, pid: int) -> int | None:
    def app():
        return next(app for app in engine.session_info().apps if app.pid == pid)

    wait_until(lambda: not app().running, "the app did not end")
    return app().exit_code


def _pulse(info: SessionInfo) -> str:
    return f"unix:{service_dir(info.wayland_socket)}/pulse/native"


def _streams(info: SessionInfo) -> str:
    return pactl(_pulse(info), "list", "short", "sink-inputs")


def _peak(server: str, sink: str) -> int:
    """The loudest sample of one second of what ``sink`` plays."""
    command = ["parec", f"--server={server}", "-d", f"{sink}.monitor", "--format=s16le"]
    command += [f"--rate={RATE}", "--channels=1", "--latency-msec=50"]
    recorder = subprocess.Popen(command, stdout=subprocess.PIPE)
    try:
        assert recorder.stdout is not None
        samples = array("h", recorder.stdout.read(RATE * 2))
        return max(map(abs, samples))
    finally:
        recorder.kill()
        recorder.wait()


def _assert_silent(
    host: HostSound,
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
) -> None:
    """Apps fail at once instead of playing on the host."""
    for player in (*PLAYERS, "aplay"):
        assert _exit_code(engine, launch(f"{player} {tone}").pid) != 0, player
    assert "aplay" not in host.saved()
    assert "pw-play" not in host.saved()


@pytest.mark.parametrize("player", PLAYERS)
def test_apps_play_in_the_session_only(
    host: HostSound,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
    player: str,
) -> None:
    info = start_session()
    app = launch(f"{player} --volume={'0.5' if player == 'pw-play' else '32768'} {tone}")
    socket = service_dir(info.wayland_socket) / "pulse/native"
    wait_until(
        lambda: host.streams() or (socket.exists() and _streams(info)), "the app does not play"
    )
    assert host.streams() == "", "the app plays on the host"
    assert info.warnings == []
    assert pactl(_pulse(info), "get-default-sink") == "agent-kwin"
    assert _peak(_pulse(info), "agent-kwin") > 500
    assert _exit_code(engine, app.pid) == 0
    engine.session_stop()
    assert player not in host.saved()


def test_volume_changes_stay_in_the_session(
    host: HostSound,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
) -> None:
    before = host.pactl("get-sink-volume", "speakers")
    info = start_session()
    # PipeWire 1.4 ignores the volume of a sink that never played.
    launch(f"paplay {tone}")
    socket = service_dir(info.wayland_socket) / "pulse/native"
    wait_until(
        lambda: host.streams() or (socket.exists() and _streams(info)), "the app does not play"
    )
    assert _exit_code(engine, launch("pactl set-sink-volume @DEFAULT_SINK@ 33%").pid) == 0
    assert host.pactl("get-sink-volume", "speakers") == before
    volume = ("get-sink-volume", "agent-kwin")
    wait_until(lambda: "33%" in pactl(_pulse(info), *volume), "the volume did not change")
    # No hardware, no microphone; the monitor is the only source.
    assert len(pactl(_pulse(info), "list", "short", "sinks").splitlines()) == 1
    assert len(pactl(_pulse(info), "list", "short", "sources").splitlines()) == 1
    engine.session_stop()
    assert host.pactl("get-sink-volume", "speakers") == before


def test_host_variables_do_not_lead_out_but_the_callers_do(
    host: HostSound,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    pulse, pipewire = f"unix:{RUNTIME}/pulse/native", str(RUNTIME / "pipewire-0")
    monkeypatch.setenv("PULSE_SERVER", pulse)
    monkeypatch.setenv("PULSE_SINK", "speakers")
    monkeypatch.setenv("PIPEWIRE_REMOTE", pipewire)
    monkeypatch.setenv("PIPEWIRE_RUNTIME_DIR", str(RUNTIME))
    info = start_session()
    assert info.warnings == []
    for player in PLAYERS:
        launch(f"{player} {tone}")
    wait_until(lambda: len(_streams(info).splitlines()) == 2, "no two streams")
    assert host.streams() == ""

    launch(f"paplay {tone}", env={"PULSE_SERVER": pulse})
    launch(f"pw-play {tone}", env={"PIPEWIRE_REMOTE": pipewire})
    wait_until(lambda: len(host.streams().splitlines()) == 2, "app_launch env was ignored")
    engine.session_stop()


# A desktop without an ALSA plugin: its default device is not a sound server.
HOST_ALSA = """
pcm.default { type file slave.pcm { type null } file "%s" format raw }
"""


@pytest.fixture
def host_alsa(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """What the default device of the host's ALSA configuration played."""
    played, config = tmp_path / "host.raw", tmp_path / "host-asound.conf"
    config.write_text(HOST_ALSA % played)
    monkeypatch.setenv("ALSA_CONFIG_PATH", str(config))
    monkeypatch.setenv("ALSA_CONFIG_DIR", "/usr/share/alsa")
    for name in ("ALSA_CARD", "ALSA_PCM_CARD", "ALSA_CTL_CARD"):
        monkeypatch.setenv(name, "0")
    return played


def test_alsa_apps_play_in_the_session_only(
    host: HostSound,
    host_alsa: Path,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
) -> None:
    info = start_session()
    app = launch(f"aplay {tone}")
    socket = service_dir(info.wayland_socket) / "pulse/native"
    wait_until(
        lambda: host.streams() or host_alsa.exists() or (socket.exists() and _streams(info)),
        "aplay does not play",
    )
    assert not host_alsa.exists(), "aplay plays on the host's default device"
    assert host.streams() == ""
    assert _peak(_pulse(info), "agent-kwin") > 500
    assert _exit_code(engine, app.pid) == 0


@pytest.mark.parametrize("device", ["hw:0", "plughw:0", "sysdefault", "dmix:0", "dsnoop:0"])
@pytest.mark.parametrize("program", ["aplay", "arecord"])
def test_alsa_apps_know_no_sound_card(
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
    tmp_path: Path,
    program: str,
    device: str,
) -> None:
    """The container has no card, so the name must be unknown and not only the card missing."""
    start_session()
    file = tone if program == "aplay" else tmp_path / "recorded.wav"
    command = f"{program} -d 1 -D {device} {file}"

    def log(env: dict[str, str]) -> str:
        app = launch(command, env=env)
        assert _exit_code(engine, app.pid) != 0
        return "\n".join(engine.app_log(app.pid).lines)

    assert f"Unknown PCM {device}" in (unknown := log({}))
    assert "card" not in unknown
    # The caller's choice still leads to the system's configuration, which looks for the card.
    assert " card " in log({"ALSA_CONFIG_PATH": "/usr/share/alsa/alsa.conf"})


def test_alsa_mixers_know_no_sound_card(
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
) -> None:
    start_session()
    app = launch("amixer -D hw:0")
    assert _exit_code(engine, app.pid) != 0
    assert "Invalid CTL hw:0" in "\n".join(engine.app_log(app.pid).lines)


@pytest.mark.parametrize(
    ("missing", "warning"),
    [
        ("pipewire", "sound and screencasts are unavailable in this session: pipewire not found"),
        ("wireplumber", "sound and screencasts are unavailable in this session: wireplumber not"),
        ("pipewire-pulse", "sound is unavailable to PulseAudio apps in this session: pipewire-p"),
    ],
    ids=SERVERS,
)
@pytest.mark.parametrize("broken", [False, True], ids=["missing", "failing"])
def test_without_its_servers_a_session_is_silent(
    host: HostSound,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    missing: str,
    warning: str,
    broken: bool,
) -> None:
    programs = tmp_path / "bin"
    programs.mkdir()
    for directory in reversed(os.environ["PATH"].split(os.pathsep)):
        for entry in Path(directory).iterdir() if Path(directory).is_dir() else ():
            link = programs / entry.name
            link.unlink(missing_ok=True)
            link.symlink_to(entry)
    (programs / missing).unlink()
    if broken:
        (programs / missing).write_text("#!/bin/sh\nexit 1\n")
        (programs / missing).chmod(0o755)
        warning = warning.partition(": ")[0] + f": {missing} exited during startup"
    monkeypatch.setenv("PATH", str(programs))

    (found,) = start_session().warnings
    assert found.startswith(warning), found
    if missing == "pipewire-pulse":
        assert _exit_code(engine, launch(f"paplay {tone}").pid) != 0
        assert _exit_code(engine, launch(f"pw-play {tone}").pid) == 0
        assert host.streams() == ""
        assert "pw-play" not in host.saved()
    else:
        assert _servers(engine) == {}
        _assert_silent(host, launch, engine, tone)
    session = engine.session_info().session
    assert session is not None
    assert session.warnings == [found]


@pytest.mark.parametrize("victim", SERVERS)
def test_a_server_that_dies_later_is_reported(
    host: HostSound,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
    victim: str,
) -> None:
    assert start_session().warnings == []
    assert set(_servers(engine)) == set(SERVERS)
    os.kill(_servers(engine)[victim], signal.SIGKILL)

    def warnings() -> list[str]:
        session = engine.session_info().session
        assert session is not None, "the session ended with its sound"
        return session.warnings

    wait_until(warnings, "the loss was not reported")
    (warning,) = warnings()
    if victim == "pipewire-pulse":
        assert warning.startswith("sound is no longer available to PulseAudio apps")
        assert set(_servers(engine)) == {"pipewire", "wireplumber"}
        assert _exit_code(engine, launch(f"paplay {tone}").pid) != 0
        assert host.streams() == ""
    else:
        assert warning.startswith("sound and screencasts are no longer available")
        wait_until(lambda: _servers(engine) == {}, "the other servers still run")
        _assert_silent(host, launch, engine, tone)


@pytest.mark.parametrize("victim", SERVERS)
def test_a_server_that_dies_before_kwin_is_ready_is_reported(
    host: HostSound,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    victim: str,
) -> None:
    programs, died = tmp_path / "bin", tmp_path / "died"
    programs.mkdir()
    # The last server's socket appears, then the victim dies, and only then KWin starts.
    scripts = {
        victim: f"""{shutil.which(victim)} "$@" &
while [ ! -e "$XDG_RUNTIME_DIR/pulse/native" ]; do sleep 0.05; done
sleep 1
kill $!
wait $!
touch {shlex.quote(str(died))}
""",
        "kwin_wayland": f"""while [ ! -e {shlex.quote(str(died))} ]; do sleep 0.05; done
sleep 1
exec {shutil.which("kwin_wayland")} "$@"
""",
    }
    for name, script in scripts.items():
        (programs / name).write_text(f"#!/bin/sh\n{script}")
        (programs / name).chmod(0o755)
    monkeypatch.setenv("PATH", f"{programs}:{os.environ['PATH']}")

    (warning,) = start_session().warnings
    session = engine.session_info().session
    assert session is not None
    assert session.warnings == [warning], "one loss is reported once"
    if victim == "pipewire-pulse":
        assert warning.startswith("sound is no longer available to PulseAudio apps")
        assert _exit_code(engine, launch(f"paplay {tone}").pid) != 0
        assert host.streams() == ""
    else:
        assert warning.startswith("sound and screencasts are no longer available")
        assert _servers(engine) == {}
        _assert_silent(host, launch, engine, tone)


def test_a_server_that_hangs_does_not_hold_the_start(
    host: HostSound,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    (tmp_path / "wireplumber").write_text("#!/bin/sh\nexec sleep 600\n")
    (tmp_path / "wireplumber").chmod(0o755)
    monkeypatch.setenv("PATH", f"{tmp_path}:{os.environ['PATH']}")
    warning = "sound and screencasts are unavailable in this session: timed out"
    assert start_session().warnings == [warning]
    assert _servers(engine) == {}
    _assert_silent(host, launch, engine, tone)


@pytest.mark.parametrize("ending", ["stop", "killed", "signal"])
def test_no_server_outlives_the_session(
    start_session: Callable[..., SessionInfo], engine: AutomationEngine, ending: str
) -> None:
    info = start_session()
    pids = _servers(engine)
    assert set(pids) == set(SERVERS)
    server = engine._server
    assert server is not None
    if ending == "signal":
        server.send_signal(signal.SIGTERM)
        assert server.wait(30) == 128 + signal.SIGTERM
        engine._server = None
    else:
        if ending == "killed":
            leader = _session_pgid(server.pid)
            assert leader is not None
            os.kill(leader, signal.SIGKILL)
        engine.session_stop()
    for name, pid in pids.items():
        assert is_gone(pid), f"{name} still runs"
    assert not service_dir(info.wayland_socket).exists()


def test_two_sessions_have_separate_sound(
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    tone: Path,
) -> None:
    first = start_session()
    other = AutomationEngine()
    try:
        second = other.session_start()
        assert [first.warnings, second.warnings] == [[], []]
        launch(f"paplay {tone}")
        wait_until(lambda: _streams(first), "no stream")
        assert _streams(second) == ""
        other.session_stop()
        assert pactl(_pulse(first), "get-default-sink") == "agent-kwin"
    finally:
        other.close()


@pytest.fixture
def long_runtime(monkeypatch: pytest.MonkeyPatch) -> Generator[Callable[[int], Path]]:
    """Make a runtime directory whose path has `length` characters the current one."""
    made = []

    def make(length: int) -> Path:
        runtime = RUNTIME / ("r" * (length - len(f"{RUNTIME}/")))
        runtime.mkdir(mode=0o700)
        made.append(runtime)
        monkeypatch.setenv("XDG_RUNTIME_DIR", str(runtime))
        return runtime

    yield make
    for runtime in made:
        shutil.rmtree(runtime)


def test_everything_works_below_a_runtime_directory_of_78_characters(
    long_runtime: Callable[[int], Path],
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
) -> None:
    """As in 0.12. Every socket path must fit in 107 bytes, and in 99 for a D-Bus daemon."""
    runtime = long_runtime(78)
    info = start_session()
    assert info.warnings == []
    services = service_dir(info.wayland_socket)
    # Of gvfs, which not every test system has.
    assert len(f"{services}/gvfsd/socket-12345678") <= 107
    app = launch(f"paplay {tone}").pid
    wait_until(lambda: _streams(info), "no stream")
    assert _exit_code(engine, app) == 0
    assert engine.element_query(max_depth=1).elements
    engine.session_stop()
    # These two belong to the host, as below /run/user.
    assert {entry.name for entry in runtime.iterdir()} <= {"dbus-1", "dconf"}


def test_a_longer_runtime_directory_gives_a_warning_not_the_hosts_sound(
    host: HostSound,
    long_runtime: Callable[[int], Path],
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tone: Path,
) -> None:
    """The Wayland and bus sockets still fit the 108 bytes of a socket address, PipeWire's not."""
    long_runtime(83)
    info = start_session()
    (found,) = [w for w in info.warnings if "sound" in w]
    assert found.startswith("sound and screencasts are unavailable in this session:")
    _assert_silent(host, launch, engine, tone)
    engine.session_stop()


def test_portal_screencast_uses_the_sessions_pipewire(
    host: HostSound,
    start_session: Callable[..., SessionInfo],
    launch: Callable[..., AppLaunchResult],
    engine: AutomationEngine,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """KWin streams, the portal connects, the app receives: all on the same server."""
    portals = tmp_path / "portals"
    portals.mkdir()
    (portals / "probe.portal").write_text(screencast_probe.PORTAL_FILE)
    monkeypatch.setenv("XDG_DESKTOP_PORTAL_DIR", str(portals))
    start_session()
    script = [sys.executable, screencast_probe.__file__]
    backend = launch(shlex.join([*script, "backend"])).pid
    wait_until(lambda: "backend ready" in engine.app_log(backend).lines, "no portal backend")
    client = launch(shlex.join([*script, "client"])).pid
    code = _exit_code(engine, client)
    logs = [*engine.app_log(client).lines, *engine.app_log(backend).lines]
    if code and any(text in line for text in screencast_probe.NO_OPENGL for line in logs):
        require_or_skip("screencast", SCREENCAST_SKIP_PREFIX, os.environ)
    assert code == 0, "\n".join(logs)
    assert "frame received" in logs
