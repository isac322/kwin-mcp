#!/usr/bin/env python3
"""Pack the program of the agent-kwin wheels for a GitHub release.

Usage: python3 scripts/release_archives.py OUT_DIR WHEEL [WHEEL ...]

Writes one agent-kwin-VERSION-ARCH-linux-gnu.tar.gz per wheel, with the program and its
licence files, and SHA256SUMS. The release therefore has the same binaries as PyPI.
"""

from __future__ import annotations

import gzip
import hashlib
import io
import re
import sys
import tarfile
import zipfile
from pathlib import Path

WHEEL_NAME = re.compile(r"agent_kwin-([^-]+)-py3-none-.*(x86_64|aarch64)\.whl")
MEMBERS = {"agent-kwin": 0o755, "LICENSE": 0o644, "THIRD-PARTY-LICENSES.txt": 0o644}


def pack(wheel: Path, out_dir: Path) -> Path:
    match = WHEEL_NAME.fullmatch(wheel.name)
    if match is None:
        raise SystemExit(f"not a wheel of agent-kwin: {wheel}")
    root = f"agent-kwin-{match[1]}-{match[2]}-linux-gnu"
    archive_path = out_dir / f"{root}.tar.gz"
    with (
        zipfile.ZipFile(wheel) as source,
        archive_path.open("wb") as raw,
        gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed,
        tarfile.open(fileobj=compressed, mode="w") as archive,
    ):
        paths = {path.rsplit("/", 1)[-1]: path for path in source.namelist()}
        for name, mode in MEMBERS.items():
            data = source.read(paths[name])
            member = tarfile.TarInfo(f"{root}/{name}")
            member.size = len(data)
            member.mode = mode
            archive.addfile(member, io.BytesIO(data))
    return archive_path


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    out_dir = Path(argv[0])
    out_dir.mkdir(parents=True, exist_ok=True)
    archives = [pack(Path(wheel), out_dir) for wheel in sorted(argv[1:])]
    sums = [f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n" for path in archives]
    (out_dir / "SHA256SUMS").write_text("".join(sums), encoding="utf-8")
    print("".join(sums), end="")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
