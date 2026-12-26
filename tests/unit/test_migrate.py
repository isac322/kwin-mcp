"""The migration help: the skill that the server offers and ``agent-kwin migrate``."""

from __future__ import annotations

import hashlib
import json
import subprocess
from pathlib import Path

from driver._binary import BINARY

from ._server import Server, output

CHANGELOG = Path(__file__).resolve().parents[2] / "CHANGELOG.md"
URI = "skill://migrate/SKILL.md"


def _tables(text: str) -> set[str]:
    return {line for line in text.splitlines() if line.startswith("| `")}


def test_skill_is_listed_and_its_file_matches_the_digest() -> None:
    with Server() as server:
        capabilities = server.initialized["capabilities"]
        listed = server.request("skills/list")["result"]["skills"]
        entry = server.request("skills/get", {"uri": URI})["result"]["skill"]
        unknown = server.request("skills/get", {"uri": "skill://nope/SKILL.md"})
        contents = server.request("resources/read", {"uri": URI})["result"]["contents"]
    assert capabilities["extensions"] == {"io.modelcontextprotocol/skills": {}}
    assert listed == [entry]
    assert unknown["error"]["code"] == -32602
    text = contents[0]["text"].encode()
    digest = f"sha256:{hashlib.sha256(text).hexdigest()}"
    assert entry["resources"] == [{"uri": URI, "digest": digest, "size": len(text)}]


def test_guide_has_the_migration_tables_of_the_changelog() -> None:
    changelog = CHANGELOG.read_text(encoding="utf-8")
    entry = changelog.split("\n## [1.0.0]", 1)[1].split("\n## [", 1)[0]
    tables = _tables(entry.split("#### Tool migration table", 1)[1])
    assert len(tables) > 90
    assert _tables(output("migrate", "--guide")) == tables


def _migrate(home: Path, project: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [BINARY, "migrate", *args],
        cwd=project,
        env={"HOME": str(home)},
        capture_output=True,
        text=True,
        timeout=30,
    )


def test_migrate_searches_the_files_of_each_client(tmp_path: Path) -> None:
    home, project = tmp_path / "home", tmp_path / "project"
    old = "Use the kwin-mcp tool `mouse_click`.\n"
    expected = [
        home / ".claude/skills/kde/SKILL.md",
        home / ".codex/AGENTS.md",
        home / ".gemini/config/skills/kde/SKILL.md",
        home / ".config/opencode/skills/kde/SKILL.md",
        home / ".agents/skills/kde/SKILL.md",
        project / "CLAUDE.md",
        project / ".opencode/commands/kde.md",
    ]
    ignored = [home / ".claude/plugins/kwin/SKILL.md", home / ".claude/projects/kwin.jsonl"]
    for path in expected + ignored:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(old)

    result = _migrate(home, project, "--json")
    assert result.returncode == 0, result.stderr
    findings = json.loads(result.stdout)["findings"]
    assert {finding["path"] for finding in findings} == {str(path) for path in expected}
    assert {(finding["line"], finding["name"]) for finding in findings} == {(1, "mouse_click")}
    assert all(path.read_text() == old for path in expected)


def test_migrate_reports_given_paths_nothing_found_and_errors(tmp_path: Path) -> None:
    notes = tmp_path / "notes.md"
    notes.write_text("one\nlaunch_app('kcalc')\n")
    found = _migrate(tmp_path, tmp_path, str(notes))
    assert "  2: launch_app -> app_launch(command, env)" in found.stdout
    assert found.returncode == 0

    empty = _migrate(tmp_path, tmp_path)
    assert (empty.returncode, empty.stdout.split(" (")[0]) == (0, "No names of kwin-mcp 0.12 found")

    missing = _migrate(tmp_path, tmp_path, "nope.md")
    assert (missing.returncode, missing.stdout) == (1, "")
    assert "nope.md" in missing.stderr

    assert _migrate(tmp_path, tmp_path, "--session", "x").returncode == 2
