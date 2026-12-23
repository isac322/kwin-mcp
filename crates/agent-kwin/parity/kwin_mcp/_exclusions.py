"""Pytest plugin: leave out the tests listed in excluded/*.toml."""

import os
import tomllib
from pathlib import Path

import pytest

SITE = Path(__file__).resolve().parents[1]
EXCLUDED = {
    name
    for path in (SITE / "excluded").glob("*.toml")
    for entry in tomllib.loads(path.read_text())["exclude"]
    for name in entry["tests"]
}


def pytest_ignore_collect(collection_path: Path) -> bool | None:
    return True if collection_path.name in EXCLUDED else None


@pytest.hookimpl(tryfirst=True)
def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    kept, left_out, unused = [], [], {name for name in EXCLUDED if "::" in name}
    for item in items:
        name = item.nodeid.removeprefix("tests/e2e/")
        matches = {name, name.partition("[")[0]} & EXCLUDED
        unused -= matches
        (left_out if matches else kept).append(item)
    if unused and os.environ.get("AGENT_KWIN_CHECK_EXCLUDED") == "1":
        raise pytest.UsageError(f"excluded/ names unknown tests: {sorted(unused)}")
    if left_out:
        config.hook.pytest_deselected(items=left_out)
        items[:] = kept
