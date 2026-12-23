"""Regression tests for bounded AT-SPI service-file acquisition."""

from __future__ import annotations

import json
import os
import shlex
import stat
import subprocess
import sys
from pathlib import Path

import pytest

from driver._binary import BINARY

_SERVICE_NAME = "org.a11y.Bus"


def _service_path(root: Path) -> Path:
    return root / "dbus-1" / "services" / f"{_SERVICE_NAME}.service"


def _environment(*roots: Path) -> dict[str, str]:
    return {"XDG_DATA_DIRS": os.pathsep.join(str(root) for root in roots)}


def _cli_services(
    tmp_path: Path, *, exit_code: int = 0
) -> tuple[Path, dict[str, Path], dict[str, list[str]]]:
    """Provide executable recorders, not bus-name owners, for the hidden role."""
    root = tmp_path / "cli-share"
    records: dict[str, Path] = {}
    arguments: dict[str, list[str]] = {}
    for role, subdir, name in (
        ("launcher", "services", _SERVICE_NAME),
        ("registry", "accessibility-services", "org.a11y.atspi.Registry"),
    ):
        recorded = tmp_path / f"{role}-record.json"
        script = tmp_path / f"{role}-recorder"
        script.write_text(
            f"#!{sys.executable} -I\n"
            "import json\n"
            "import os\n"
            "import sys\n"
            f"with open({str(recorded)!r}, 'w') as record:\n"
            "    json.dump({'argv': sys.argv, 'environment': {\n"
            "        name: os.environ.get(name) for name in (\n"
            "            'XDG_DATA_DIRS', 'DBUS_SESSION_BUS_ADDRESS', 'AT_SPI_BUS_ADDRESS',\n"
            "            'KWIN_MCP_CLI_VALUE', 'PYTHONPATH'\n"
            "        )}}, record)\n"
            f"raise SystemExit({exit_code})\n"
        )
        script.chmod(0o755)
        literal = [
            str(script),
            f"{role} value with spaces",
            "",
            "$KWIN_MCP_CLI_VALUE",
            ";",
            "$(touch should-not-exist)",
            "*",
            "quote'and\"double",
        ]
        service = root / "dbus-1" / subdir / f"{name}.service"
        service.parent.mkdir(parents=True, exist_ok=True)
        command = shlex.join(literal).replace("\\", "\\\\")
        service.write_text(f"[D-BUS Service]\nName={name}\nExec={command}\n")
        records[role] = recorded
        arguments[role] = literal
    return root, records, arguments


def _run_internal_cli(
    args: list[str], environment: dict[str, str], *, cwd: Path
) -> subprocess.CompletedProcess[str]:
    """Run the hidden role that looks up, parses and executes a service file."""
    return subprocess.run(
        [BINARY, "__service-exec", *args],
        env=environment,
        cwd=cwd,
        capture_output=True,
        text=True,
        timeout=5,
        check=False,
    )


@pytest.mark.parametrize(
    "args",
    [
        [],
        [""],
        ["unknown"],
        ["--help"],
        ["launcher", "registry"],
        ["registry", "extra"],
        ["launcher", "extra", "extra"],
    ],
    ids=["zero", "empty", "unknown", "option", "two-roles", "extra", "odd-extra"],
)
def test_internal_atspi_cli_rejects_every_non_role_contract(
    tmp_path: Path, args: list[str]
) -> None:
    root, records, _arguments = _cli_services(tmp_path)
    environment = os.environ | _environment(root)

    result = _run_internal_cli(args, environment, cwd=tmp_path)

    assert result.returncode == 2, result.stderr
    assert result.stdout == ""
    assert result.stderr == ""
    assert not any(record.exists() for record in records.values())


@pytest.mark.parametrize(
    ("role", "broken_role"),
    [("launcher", "launcher"), ("launcher", "registry"), ("registry", "registry")],
    ids=["launcher-first", "launcher-preflight-registry", "registry-own"],
)
@pytest.mark.parametrize("kind", ["missing", "invalid"])
def test_internal_atspi_cli_fails_preflight_without_executing_either_service(
    tmp_path: Path, role: str, broken_role: str, kind: str
) -> None:
    root, records, _arguments = _cli_services(tmp_path)
    subdir, name = (
        ("services", _SERVICE_NAME)
        if broken_role == "launcher"
        else ("accessibility-services", "org.a11y.atspi.Registry")
    )
    service = root / "dbus-1" / subdir / f"{name}.service"
    if kind == "missing":
        service.unlink()
    else:
        service.write_text(f"[D-BUS Service]\nName={name}\nExec='unterminated\n")

    result = _run_internal_cli([role], os.environ | _environment(root), cwd=tmp_path)

    assert result.returncode == 1, result.stderr
    assert result.stdout == ""
    assert result.stderr == ""
    assert not any(record.exists() for record in records.values())


@pytest.mark.parametrize("role", ["launcher", "registry"])
@pytest.mark.parametrize("exit_code", [0, 23], ids=["success", "target-exit"])
def test_internal_atspi_cli_execs_literal_service_argv_and_environment_in_isolation(
    tmp_path: Path, role: str, exit_code: int
) -> None:
    root, records, arguments = _cli_services(tmp_path, exit_code=exit_code)
    environment = (
        os.environ
        | _environment(root)
        | {
            "PYTHONPATH": str(tmp_path / "not-a-python-import-root"),
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=/not-a-session-bus",
            "AT_SPI_BUS_ADDRESS": "unix:path=/not-an-accessibility-bus",
            "KWIN_MCP_CLI_VALUE": "literal environment ; $value with spaces",
        }
    )

    result = _run_internal_cli([role], environment, cwd=tmp_path)

    assert result.returncode == exit_code, result.stderr
    assert result.stdout == ""
    assert result.stderr == ""
    assert json.loads(records[role].read_text()) == {
        "argv": arguments[role],
        "environment": {
            name: environment[name]
            for name in (
                "XDG_DATA_DIRS",
                "DBUS_SESSION_BUS_ADDRESS",
                "AT_SPI_BUS_ADDRESS",
                "KWIN_MCP_CLI_VALUE",
                "PYTHONPATH",
            )
        },
    }
    counterpart = "registry" if role == "launcher" else "launcher"
    assert not records[counterpart].exists()
    assert not (tmp_path / "should-not-exist").exists()


def test_direct_atspi_child_skips_a_fifo_for_a_later_launcher_recorder(tmp_path: Path) -> None:
    """Exercise FIFO fallthrough through the hidden role, not D-Bus."""
    # A full session cannot isolate this fault on dbus-daemon 1.16.2: activation.c's
    # bus_activation_reload -> update_directory loads every *.service before the supervisor
    # runs the role. desktop-file.c's bus_desktop_file_load calls _dbus_file_get_contents,
    # whose dbus-file-unix.c open(O_RDONLY | O_BINARY) can block on this writerless FIFO
    # before fstat. The startup failure therefore never reaches the role, so it runs alone
    # here. Not all D-Bus versions scan identically.
    first_root = tmp_path / "fifo-first"
    first_path = _service_path(first_root)
    first_path.parent.mkdir(parents=True)
    os.mkfifo(first_path)
    later_root, records, arguments = _cli_services(tmp_path)
    launcher = Path(arguments["launcher"][0])
    environment_names = (
        "XDG_DATA_DIRS",
        "DBUS_SESSION_BUS_ADDRESS",
        "AT_SPI_BUS_ADDRESS",
        "KWIN_MCP_CLI_VALUE",
        "PYTHONPATH",
    )
    launcher.write_text(
        f"#!{sys.executable} -I\n"
        "import json\n"
        "import os\n"
        "import sys\n"
        "descriptors = {}\n"
        "for descriptor in os.listdir('/proc/self/fd'):\n"
        "    try:\n"
        "        descriptors[descriptor] = os.readlink('/proc/self/fd/' + descriptor)\n"
        "    except FileNotFoundError:\n"
        "        continue\n"
        f"with open({str(records['launcher'])!r}, 'w') as record:\n"
        "    json.dump({'argv': sys.argv, 'environment': {\n"
        f"        name: os.environ.get(name) for name in {environment_names!r}\n"
        "    }, 'descriptors': descriptors}, record)\n"
    )
    launcher.chmod(0o755)
    environment = (
        os.environ
        | _environment(first_root, later_root)
        | {
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=/not-a-session-bus",
            "AT_SPI_BUS_ADDRESS": "unix:path=/not-an-accessibility-bus",
            "KWIN_MCP_CLI_VALUE": "literal FIFO fallback ; $value with spaces",
            "PYTHONPATH": str(tmp_path / "not-a-python-import-root"),
        }
    )
    assert stat.S_ISFIFO(first_path.stat().st_mode)
    assert _service_path(later_root).is_file()
    assert (later_root / "dbus-1/accessibility-services/org.a11y.atspi.Registry.service").is_file()

    # subprocess.run kills and reaps the actual helper on timeout; there is no FIFO writer,
    # project-logic replacement, or internal timing assertion that could mask a blocked lookup.
    result = _run_internal_cli(["launcher"], environment, cwd=tmp_path)

    assert result.returncode == 0, result.stderr
    assert result.stdout == ""
    assert result.stderr == ""
    observed = json.loads(records["launcher"].read_text())
    assert observed["argv"] == arguments["launcher"]
    assert observed["environment"] == {name: environment[name] for name in environment_names}
    assert not records["registry"].exists(), "registry preflight must not exec the registry"
    assert stat.S_ISFIFO(first_path.stat().st_mode), "the first candidate was not replaced"
    descriptors = observed["descriptors"]
    assert {"0", "1", "2"} <= descriptors.keys(), descriptors
    assert not any(
        target == str(root) or target.startswith(str(root) + os.sep)
        for target in descriptors.values()
        for root in (first_root, later_root)
    ), descriptors
    assert not (tmp_path / "should-not-exist").exists()
