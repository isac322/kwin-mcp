"""Build a runnable copy of tests/ for the kwin-pilot binary: prepare.py OUT_DIR."""

import json
import re
import shutil
import sys
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]

VERSION = tomllib.loads((HERE.parent / "Cargo.toml").read_text())["package"]["version"]

# The rename, applied to what the product creates or reads; test-owned names stay.
RENAMES = [
    (r"kwin-mcp-(screenshots|home|config)-", r"kwin-pilot-\1-"),
    (r"wayland-mcp-", "wayland-pilot-"),
    (r"KWIN_MCP_(X11_SCREENSHOT|ATSPI_DIRECT_START)", r"KWIN_PILOT_\1"),
    (r'server_info\.name == "kwin-mcp"', 'server_info.name == "kwin-pilot"'),
    (r"kwin-mcp: exit cleanup", "kwin-pilot: exit cleanup"),
    (r"kwin-mcp wants to close", "kwin-pilot wants to close"),
    (r'os\.path\.basename\(argv\[0\]\) == "dbus-run-session"', '"__supervisor" in argv'),
    (r"\[sys\.executable, \"-m\", \"kwin_mcp\"\]", '["kwin-mcp"]'),
    (r"\[sys\.executable, \"-m\", \"kwin_mcp\.cli\"\]", '["kwin-mcp-cli"]'),
    (r"usage: kwin-mcp", "usage: kwin-pilot mcp"),
    (r"kwin-mcp: error", "kwin-pilot mcp: error"),
    (r"_v1#", "_v1[#@]"),
    (r"_control_(\w+)#", r"_control_\1[#@]"),
    # KWin numbers its EIS clients from 1, and the binary is the first of a session.
    (r"engine\._input\._client\._cookie", "1"),
    # The binary's clipboard helpers are itself, and its environment is that of its start.
    (
        r"marker in variables and target in variables",
        'b"__clipboard-" in argv and target in variables',
    ),
    (
        r'argv0 = cmdline\.read\(\)\.split\(b"\\0", 1\)\[0\]',
        'argv0 = b"wl-copy" if b"__clipboard-owner" in cmdline.read() else b""',
    ),
    # The engine's own range checks sit behind the tool schema, which MCP clients meet first.
    (r'match="back"', "match=\"button\\\\n  Input should be 'left', 'right' or 'middle'\""),
    (
        r'match=r"count must be 1, 2 or 3, got 4\\\."',
        r'match=r"count\\n  Input should be less than or equal to 3"',
    ),
    (
        r'match="touch_swipe fingers must be at least 1, got 0"',
        r'match=r"fingers\\n  Input should be greater than or equal to 1"',
    ),
    (r'importlib\.metadata\.version\("kwin-mcp"\)', f'"{VERSION}"'),
    (r'server_info\.version == "1\.0\.0"', f'server_info.version == "{VERSION}"'),
    (r'"kwin-mcp( CLI|\[live\]> |> ?")', r'"kwin-pilot\1'),
    (r'"usage:" in result\.stdout', '"Usage:" in result.stdout'),
    # KWin delivers events together after a frame that took long to draw, and the binary leaves no
    # slack between its waits that would hide it. native/test_input_eis_native.py measures the
    # waits themselves; here the lower bound only applies to the long ones.
    (r"_DELIVERY_LAG_MS: Final = 1\.0", "_DELIVERY_LAG_MS: Final = 30.0"),
    # The binary walks this tree in the time between two of the windows the test opens.
    (r'"labels 200"', '"labels 2000"'),
    (r'"EQ Label 0199"', '"EQ Label 1999"'),
    # Validation errors no longer echo the rejected value; they still list the allowed ones.
    (
        r'assert "toolbar" in "\\n"\.join\(lines\)',
        r"""assert "should be 'normal'" in "\\n".join(lines)""",
    ),
    # window_place answers as soon as the frame is applied. A window that closes 50 ms later is
    # still open then, so it closes before it draws at the new size.
    (r"timeout_add\(50, lambda: widget\.destroy\(\)", "timeout_add(0, lambda: widget.destroy()"),
]

# Tool descriptions that name the product or a helper program the binary does not run. The rest
# of the published surface has to stay equal to the Python server's.
SURFACE_RENAMES = [
    ("through kwin-mcp", "through kwin-pilot"),
    ("keys kwin-mcp holds", "keys kwin-pilot holds"),
    ("(off: wl-clipboard may hang)", "(off by default)"),
    ("unicode = wtype, else", "unicode = virtual keyboard, else"),
    ("clipboard text (wl-paste).", "clipboard text."),
    ("(wl-copy, waits up to", "(waits up to"),
    ("advertises (wayland-info).", "advertises."),
]


def check_coverage() -> None:
    """Every excluded test needs a reason, and the tests said to replace it have to exist."""
    problems = []
    files = sorted((HERE / "excluded").glob("*.toml"))
    entries = [e for f in files for e in tomllib.loads(f.read_text())["exclude"]]
    for entry in entries:
        if not entry["reason"]:
            problems.append(f"no reason: {entry['tests']}")
        for reference in entry["covered"]:
            file, _, name = reference.partition("::")
            path = (HERE.parent if file.startswith("src/") else HERE) / file
            keyword = "fn" if file.endswith(".rs") else "def"
            text = path.read_text() if path.is_file() else ""
            if not re.search(rf"\b{keyword} {re.escape(name)}\(", text):
                problems.append(f"no such test: {reference}")
    if problems:
        sys.exit("excluded: " + "\n".join(problems))


def main() -> None:
    check_coverage()
    out = Path(sys.argv[1])
    shutil.rmtree(out, ignore_errors=True)
    shutil.copytree(REPO / "tests", out / "tests", ignore=shutil.ignore_patterns("__pycache__"))
    # The binary's own tests use the fixtures of the suite; they need no renames.
    native = [shutil.copy(path, out / "tests/e2e") for path in (HERE / "native").glob("*.py")]
    # Shard weights: the native files are not in the suite's own list.
    durations = out / "tests/e2e/durations.json"
    weights = json.loads(durations.read_text()) | json.loads(
        (HERE / "native/durations.json").read_text()
    )
    durations.write_text(json.dumps(weights))
    for path in set((out / "tests").rglob("*.py")) - set(map(Path, native)):
        text = path.read_text()
        for pattern, replacement in RENAMES:
            text = re.sub(pattern, replacement, text)
        path.write_text(text)
    surface = out / "tests/unit/snapshots/tool_surface.json"
    text = surface.read_text()
    for old, new in SURFACE_RENAMES:
        assert old in text, old
        text = text.replace(old, new)
    surface.write_text(text)
    for name in ("pyproject.toml", "README.md", "CHANGELOG.md", "CONTRIBUTING.md", "ROADMAP.md"):
        shutil.copy(REPO / name, out / name)
    for name in ("docker", "scripts"):
        shutil.copytree(REPO / name, out / name)
    package = out / "site" / "kwin_mcp"
    shutil.copytree(HERE / "kwin_mcp", package)
    for name in ("models.py", "spoken_name.py"):
        text = (REPO / "src/kwin_mcp" / name).read_text()
        (package / name).write_text(text)
    # The tests' own Wayland client is built from the bindings in this module.
    shutil.copy(REPO / "src/kwin_mcp/clipboard.py", package / "_reference_clipboard.py")
    shutil.copy(REPO / "src/kwin_mcp/core.py", package / "_reference_core.py.txt")
    shutil.copytree(HERE / "excluded", out / "site/excluded")
    bin_dir = out / "bin"
    bin_dir.mkdir()
    for name, command in (("kwin-mcp", "mcp"), ("kwin-mcp-cli", "repl")):
        script = bin_dir / name
        script.write_text(
            f'#!/bin/bash\nexec -a {name} "${{KWIN_PILOT_BINARY:-/opt/pilot/kwin-pilot}}" '
            f'{command} "$@"\n'
        )
        script.chmod(0o755)


if __name__ == "__main__":
    main()
