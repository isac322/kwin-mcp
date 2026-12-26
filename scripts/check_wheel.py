#!/usr/bin/env python3
"""Check built wheels against the [project] table of their pyproject.toml and the 1.0 layout.

Usage: python3 scripts/check_wheel.py dist/*.whl

For every wheel:

- the file name carries the distribution name and the pyproject.toml version;
- METADATA reports the same name, version, Requires-Python and classifier list as
  pyproject.toml, requires no other distribution, carries the production-stable status
  classifier and no alpha one, and has a summary of at most 120 characters naming
  the product's primary keywords;
- the platform tag is one PyPI accepts and no newer than the oldest glibc of a
  distribution with Plasma 6;
- the archive holds the executables of its package and its metadata, nothing else.

Exits 1 and lists every mismatch otherwise. Only the standard library is used, so
the gate runs before any project dependency is installed.
"""

from __future__ import annotations

import email.message
import email.parser
import re
import sys
import tomllib
import zipfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

# The two PyPI packages, by the directory of their pyproject.toml, and their executables.
PACKAGES = {
    ".": ("agent-kwin", "kwin-mcp", "kwin-mcp-cli"),
    "packaging/agent-kwin": ("agent-kwin",),
}
LICENSE_FILES = ("LICENSE", "THIRD-PARTY-LICENSES.txt")
# KDE neon and Fedora 40 have glibc 2.39.
MAX_GLIBC = (2, 39)

STABLE_CLASSIFIER = "Development Status :: 5 - Production/Stable"
ALPHA_CLASSIFIER = "Development Status :: 3 - Alpha"
SUMMARY_MAX_CHARS = 120
SUMMARY_TERMS = ("MCP server", "Linux", "GUI automation", "KDE Plasma", "Wayland")


def normalize_name(name: str) -> str:
    """Return the PEP 503 normalized form of a distribution name."""
    return re.sub(r"[-_.]+", "-", name).lower()


def load_projects() -> dict[str, tuple[dict[str, object], tuple[str, ...]]]:
    """Return the [project] table and the executables of every package, by its name."""
    projects = {}
    for directory, executables in PACKAGES.items():
        with (REPO_ROOT / directory / "pyproject.toml").open("rb") as file:
            project = tomllib.load(file)["project"]
        projects[normalize_name(project["name"])] = (project, executables)
    return projects


def read_metadata(archive: zipfile.ZipFile) -> email.message.Message:
    names = [name for name in archive.namelist() if name.endswith(".dist-info/METADATA")]
    if len(names) != 1:
        raise ValueError(f"expected one .dist-info/METADATA, found {len(names)}")
    text = archive.read(names[0]).decode("utf-8")
    return email.parser.Parser().parsestr(text)


def check_file_name(wheel: Path, name: str, version: str) -> list[str]:
    file_parts = wheel.name.split("-")
    if len(file_parts) < 5 or not wheel.name.endswith(".whl"):
        return [f"file name {wheel.name!r} is not a wheel file name"]
    problems: list[str] = []
    if normalize_name(file_parts[0]) != normalize_name(name):
        problems.append(f"file name distribution {file_parts[0]!r} != {name!r}")
    if file_parts[1] != version:
        problems.append(f"file name version {file_parts[1]!r} != {version!r}")
    platform = wheel.stem.rsplit("-", 1)[1]
    tags = re.findall(r"manylinux_(\d+)_(\d+)_(?:x86_64|aarch64)", platform)
    if not tags or min((int(major), int(minor)) for major, minor in tags) > MAX_GLIBC:
        problems.append(f"platform tag {platform!r} is not manylinux up to glibc {MAX_GLIBC}")
    return problems


def check_contents(names: list[str], executables: tuple[str, ...]) -> list[str]:
    scripts = {path.rsplit("/", 1)[1] for path in names if ".data/scripts/" in path}
    problems = [f"wheel lacks executable {name}" for name in executables if name not in scripts]
    problems.extend(
        f"wheel lacks {name}"
        for name in LICENSE_FILES
        if not any(path.endswith(f".dist-info/licenses/{name}") for path in names)
    )
    problems.extend(
        f"wheel ships unexpected {path}"
        for path in names
        if ".dist-info/" not in path and path.rsplit("/", 1)[-1] not in executables
    )
    return problems


def check_metadata(metadata: email.message.Message, project: dict[str, object]) -> list[str]:
    problems: list[str] = []
    name = str(project["name"])
    version = str(project["version"])
    requires_python = str(project["requires-python"])
    classifiers_value = project.get("classifiers", [])
    classifiers = [str(c) for c in classifiers_value] if isinstance(classifiers_value, list) else []

    metadata_name = metadata.get("Name", "")
    if normalize_name(metadata_name) != normalize_name(name):
        problems.append(f"METADATA Name {metadata_name!r} != {name!r}")
    if metadata.get("Version") != version:
        problems.append(f"METADATA Version {metadata.get('Version')!r} != {version!r}")
    if metadata.get("Requires-Python") != requires_python:
        problems.append(
            f"METADATA Requires-Python {metadata.get('Requires-Python')!r} != {requires_python!r}"
        )

    metadata_classifiers = metadata.get_all("Classifier") or []
    problems.extend(
        f"METADATA lacks classifier {c!r}" for c in classifiers if c not in metadata_classifiers
    )
    problems.extend(
        f"METADATA has classifier {c!r} not in pyproject.toml"
        for c in metadata_classifiers
        if c not in classifiers
    )
    if STABLE_CLASSIFIER not in metadata_classifiers:
        problems.append(f"METADATA lacks classifier {STABLE_CLASSIFIER!r}")
    if ALPHA_CLASSIFIER in metadata_classifiers:
        problems.append(f"METADATA still has classifier {ALPHA_CLASSIFIER!r}")

    if requirements := metadata.get_all("Requires-Dist"):
        problems.append(f"METADATA has Requires-Dist {requirements!r}")

    summary = metadata.get("Summary", "")
    if len(summary) > SUMMARY_MAX_CHARS:
        problems.append(f"METADATA Summary has {len(summary)} characters (> {SUMMARY_MAX_CHARS})")
    problems.extend(
        f"METADATA Summary lacks {term!r}" for term in SUMMARY_TERMS if term not in summary
    )
    return problems


def check_wheel(wheel: Path, project: dict[str, object], executables: tuple[str, ...]) -> list[str]:
    problems = check_file_name(wheel, str(project["name"]), str(project["version"]))
    try:
        with zipfile.ZipFile(wheel) as archive:
            names = archive.namelist()
            metadata = read_metadata(archive)
    except (OSError, ValueError, zipfile.BadZipFile) as exc:
        problems.append(f"cannot read wheel: {exc}")
        return problems
    problems.extend(check_contents(names, executables))
    problems.extend(check_metadata(metadata, project))
    return problems


def main(argv: list[str]) -> int:
    if not argv:
        print("usage: python3 scripts/check_wheel.py WHEEL [WHEEL ...]", file=sys.stderr)
        return 2
    projects = load_projects()
    failed = False
    for arg in argv:
        wheel = Path(arg)
        package = projects.get(normalize_name(wheel.name.split("-")[0]))
        problems = check_wheel(wheel, *package) if package else ["unknown distribution"]
        if problems:
            failed = True
            print(f"FAIL {wheel}")
            for problem in problems:
                print(f"  - {problem}")
        else:
            print(f"OK   {wheel}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
