"""Verify the kwin-mcp wheel installed in the E2E image: its files, metadata and executables."""

from __future__ import annotations

import importlib.metadata
import os
import subprocess
import time
import tomllib
from pathlib import Path

import pytest
from mcp_harness import running_mcp_server
from tool_surface import TOOL_NAMES

from driver.server import published_tools

VENV_BIN = Path("/opt/kwin-mcp-venv/bin")
PYPROJECT = Path(__file__).resolve().parents[2] / "pyproject.toml"
STABLE_CLASSIFIER = "Development Status :: 5 - Production/Stable"
ALPHA_CLASSIFIER = "Development Status :: 3 - Alpha"
EXECUTABLES = ("agent-kwin", "kwin-mcp", "kwin-mcp-cli")
PACKAGE_FILES = ("kwin_mcp/__init__.py", "kwin_mcp/__main__.py", "kwin_mcp/py.typed")
SERVER_FLAGS = (
    "--default-live-session",
    "--screenshot-images",
    "--screenshot-max-edge",
    "--live-consent {elicit,refuse}",
)
DOCUMENTATION_LINE = "Documentation: https://github.com/isac322/kwin-mcp#readme\n"
SERVER_HELP_COMMANDS = (
    (VENV_BIN / "agent-kwin", "mcp", "--help"),
    (VENV_BIN / "kwin-mcp", "--help"),
    (VENV_BIN / "kwin-mcp", "-h"),
    (VENV_BIN / "python", "-m", "kwin_mcp", "--help"),
    (VENV_BIN / "kwin-mcp", "--default-live-session", "--help"),
    # Help wins over any other argument, even an invalid one before or after it.
    (VENV_BIN / "kwin-mcp", "--bogus", "--help"),
    (VENV_BIN / "kwin-mcp", "--screenshot-max-edge", "abc", "--help"),
    (VENV_BIN / "kwin-mcp", "--help", "--screenshot-max-edge", "abc"),
    (VENV_BIN / "kwin-mcp", "--live-consent=bogus", "--help"),
)
# Arguments the server rejects as a usage error (exit 2) before it starts serving,
# with the stable fragment of the error line.
SERVER_USAGE_ERRORS = (
    (("--bogus-flag",), "unrecognized arguments: --bogus-flag"),
    (("extra",), "unrecognized arguments: extra"),
    # An abbreviation of --default-live-session must not switch on live mode.
    (("--default",), "unrecognized arguments: --default"),
    # Digits outside ASCII are not a pixel count.
    (("--screenshot-max-edge", "\u00b2"), "needs a pixel count"),
    (("--screenshot-max-edge", "\u0663"), "needs a pixel count"),
    (("--screenshot-max-edge=-1",), "needs a pixel count"),
    (("--screenshot-max-edge", "0x10"), "needs a pixel count"),
    (
        ("--screenshot-max-edge", "1", "--screenshot-max-edge", "2"),
        "--screenshot-max-edge may only be specified once",
    ),
    (("--live-consent=bogus",), "argument --live-consent: invalid choice"),
    (("--live-consent",), "argument --live-consent: expected one argument"),
    (
        ("--live-consent=elicit", "--live-consent=refuse"),
        "--live-consent may only be specified once",
    ),
)


@pytest.fixture
def anyio_backend() -> str:
    """The MCP stdio client runs on asyncio."""
    return "asyncio"


def _pyproject_project() -> dict[str, object]:
    return tomllib.loads(PYPROJECT.read_text(encoding="utf-8"))["project"]


@pytest.mark.qa("QA-PKG-001")
def test_wheel_contents() -> None:
    """The wheel is the three executables and the ``python -m kwin_mcp`` package, nothing else."""
    distribution = importlib.metadata.distribution("kwin-mcp")
    assert distribution.files is not None
    installed = {
        Path(os.path.normpath(str(distribution.locate_file(file)))): file.as_posix()
        for file in distribution.files
        if "__pycache__" not in file.parts
    }

    for name in EXECUTABLES:
        program = installed.pop(VENV_BIN / name, None)
        assert program is not None, f"{name} is not in RECORD: {sorted(installed.values())}"
        assert os.access(VENV_BIN / name, os.X_OK), name
        assert (VENV_BIN / name).read_bytes()[:4] == b"\x7fELF", f"{name} is not a native program"
    others = [path for path in installed.values() if ".dist-info/" not in path]
    assert sorted(others) == sorted(PACKAGE_FILES)

    metadata = distribution.metadata
    assert metadata["Requires-Python"] == ">=3.12"
    assert metadata.get_all("Requires-Dist") is None
    summary = metadata["Summary"]
    assert len(summary) <= 120
    for term in ("MCP server", "Linux", "GUI automation", "KDE Plasma", "Wayland"):
        assert term in summary, term


@pytest.mark.qa("QA-PKG-005")
def test_classifier_production_stable() -> None:
    classifiers = importlib.metadata.distribution("kwin-mcp").metadata.get_all("Classifier") or []

    assert STABLE_CLASSIFIER in classifiers
    assert ALPHA_CLASSIFIER not in classifiers
    assert classifiers == _pyproject_project()["classifiers"]


@pytest.mark.qa("QA-PKG-002")
@pytest.mark.anyio
async def test_console_entry_points_and_version() -> None:
    """The package metadata, pyproject.toml, --version and serverInfo agree."""
    installed_version = importlib.metadata.version("kwin-mcp")
    assert installed_version == _pyproject_project()["version"]

    result = subprocess.run(
        [VENV_BIN / "agent-kwin", "--version"], capture_output=True, text=True, timeout=10
    )
    assert (result.returncode, result.stdout) == (0, f"agent-kwin {installed_version}\n"), result

    async with running_mcp_server() as client:
        server_info = client.initialize_result.server_info
    assert server_info.version == installed_version


@pytest.mark.qa("QA-PKG-002")
@pytest.mark.parametrize("launcher", ["kwin-mcp", "module", "symlink"])
def test_every_launcher_serves_the_29_tools(
    launcher: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # agent-kwin is found next to the launcher, not on the PATH.
    monkeypatch.setenv("PATH", "/usr/bin")
    link = tmp_path / "linked-kwin-mcp"
    link.symlink_to(VENV_BIN / "kwin-mcp")
    command = {
        "kwin-mcp": [str(VENV_BIN / "kwin-mcp")],
        "module": [str(VENV_BIN / "python"), "-m", "kwin_mcp"],
        "symlink": [str(link)],
    }[launcher]

    tools = published_tools(command=command)

    assert len(tools) == 29
    assert [tool["name"] for tool in tools] == list(TOOL_NAMES)


@pytest.mark.qa("QA-PKG-002")
def test_cli_launcher_runs_the_repl() -> None:
    result = subprocess.run(
        [VENV_BIN / "kwin-mcp-cli"],
        input="session_info\nquit\n",
        capture_output=True,
        env={**os.environ, "PATH": "/usr/bin"},
        text=True,
        timeout=10,
    )

    assert result.returncode == 0, result.stderr
    assert "No session running." in result.stdout, result


@pytest.mark.parametrize("name", ["ATSPI_DIRECT_START", "X11_SCREENSHOT"])
@pytest.mark.parametrize("launcher", ["kwin-mcp", "kwin-mcp-cli"])
@pytest.mark.parametrize(
    ("former", "current", "expected"),
    [("1", None, "1"), ("1", "0", "0"), ("1", "", ""), (None, "1", "1"), (None, None, None)],
    ids=["former", "current-wins", "empty-current-wins", "current", "neither"],
)
def test_former_environment_names_reach_agent_kwin(
    name: str, launcher: str, former: str | None, current: str | None, expected: str | None
) -> None:
    variables = {f"KWIN_MCP_{name}": former, f"AGENT_KWIN_{name}": current}
    environment = {key: value for key, value in os.environ.items() if key not in variables}
    environment |= {key: value for key, value in variables.items() if value is not None}

    process = subprocess.Popen(
        [VENV_BIN / launcher],
        env=environment,
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        # The launcher replaces itself, so the process keeps its pid.
        proc = Path("/proc") / str(process.pid)
        program = VENV_BIN / "agent-kwin"
        deadline = time.monotonic() + 10
        while (proc / "exe").resolve() != program.resolve():
            assert time.monotonic() < deadline, f"{launcher} did not start {program}"
            time.sleep(0.01)
        entries = (proc / "environ").read_bytes().decode().split("\0")
    finally:
        process.communicate(timeout=10)

    received = dict(entry.split("=", 1) for entry in entries if entry)
    assert received.get(f"AGENT_KWIN_{name}") == expected


def test_cli_help_runs_without_a_kwin_executable_on_path() -> None:
    environment = os.environ.copy()
    environment["PATH"] = str(VENV_BIN)

    result = subprocess.run(
        [str(VENV_BIN / "kwin-mcp-cli"), "--help"],
        capture_output=True,
        check=False,
        env=environment,
        text=True,
        timeout=10,
    )

    assert result.returncode == 0, result.stderr
    assert "Usage:" in result.stdout
    assert "--default-live-session" in result.stdout


def _run_server_with_stdin_open(argv: list[str]) -> tuple[int, str, str]:
    """Run the server with stdin held open; return its exit code, stdout and stderr.

    A server that went on to serve MCP would block on the open stdin instead of
    exiting, so the bounded wait fails the test rather than passing on EOF.
    """
    environment = os.environ.copy()
    environment["PATH"] = str(VENV_BIN)
    process = subprocess.Popen(
        argv,
        env=environment,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        try:
            returncode = process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pytest.fail(f"{argv} started the MCP server instead of exiting")
        assert process.stdout is not None
        assert process.stderr is not None
        stdout = process.stdout.read()
        stderr = process.stderr.read()
    finally:
        process.kill()
        process.wait()
        for stream in (process.stdin, process.stdout, process.stderr):
            if stream is not None:
                stream.close()
    return returncode, stdout, stderr


@pytest.mark.qa("QA-MCP-021")
@pytest.mark.parametrize(
    "command",
    SERVER_HELP_COMMANDS,
    ids=(
        "agent-kwin-mcp--help",
        "kwin-mcp--help",
        "kwin-mcp-h",
        "python-m-kwin_mcp--help",
        "default-live-session-then-help",
        "unknown-flag-then-help",
        "invalid-max-edge-then-help",
        "help-then-invalid-max-edge",
        "invalid-live-consent-then-help",
    ),
)
def test_server_help_prints_usage_without_starting_the_stdio_server(
    command: tuple[Path | str, ...],
) -> None:
    returncode, stdout, stderr = _run_server_with_stdin_open([str(arg) for arg in command])

    assert returncode == 0, stderr
    assert stdout.startswith("usage: agent-kwin mcp")
    assert "-h, --help" in stdout
    for flag in SERVER_FLAGS:
        assert flag in stdout, flag
    assert stdout.endswith(DOCUMENTATION_LINE)
    assert stderr == ""


@pytest.mark.qa("QA-MCP-022")
@pytest.mark.parametrize(
    ("args", "message"),
    SERVER_USAGE_ERRORS,
    ids=(
        "unknown-option",
        "positional",
        "abbreviation",
        "superscript-max-edge",
        "arabic-indic-max-edge",
        "negative-max-edge",
        "hex-max-edge",
        "repeated-max-edge",
        "invalid-live-consent",
        "live-consent-without-value",
        "repeated-live-consent",
    ),
)
def test_server_rejects_invalid_arguments_with_a_usage_error(
    args: tuple[str, ...], message: str
) -> None:
    returncode, stdout, stderr = _run_server_with_stdin_open([str(VENV_BIN / "kwin-mcp"), *args])

    assert returncode == 2, stderr
    assert stderr.startswith("usage: agent-kwin mcp "), stderr
    assert "agent-kwin mcp: error: " in stderr, stderr
    assert message in stderr, stderr
    # Rejected before the server starts: no MCP output and no exit-cleanup report.
    assert stdout == ""
    assert "exit cleanup" not in stderr, stderr


@pytest.mark.qa("QA-MCP-022")
@pytest.mark.anyio
@pytest.mark.parametrize("consent", ["elicit", "refuse"])
async def test_server_accepts_each_live_consent_value(consent: str) -> None:
    async with running_mcp_server(f"--live-consent={consent}") as client:
        listing = await client.session.list_tools()

    assert sorted(tool.name for tool in listing.tools) == sorted(TOOL_NAMES)
