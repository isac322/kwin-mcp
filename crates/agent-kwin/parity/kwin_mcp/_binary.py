import os
import sys
from typing import NoReturn

BINARY = os.environ.get("AGENT_KWIN_BINARY", "/opt/agent-kwin/agent-kwin")


def run(*command: str) -> NoReturn:
    os.execv(BINARY, [BINARY, *command, *sys.argv[1:]])
