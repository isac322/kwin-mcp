import os
import sys
from typing import NoReturn

BINARY = os.environ.get("KWIN_PILOT_BINARY", "/opt/pilot/kwin-pilot")


def run(*command: str) -> NoReturn:
    os.execv(BINARY, [BINARY, *command, *sys.argv[1:]])
