"""Run the installed kwin-mcp program with `python -m kwin_mcp`."""

import os
import sys
from importlib.metadata import distribution


def main() -> None:
    files = distribution("kwin-mcp").files or []
    program = next(file for file in files if file.name == "kwin-mcp")
    path = os.path.realpath(program.locate())
    os.execv(path, [path, *sys.argv[1:]])


main()
