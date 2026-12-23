"""Run by path under ``python -I -S``, so it imports nothing from this package."""

import os
import sys

_BINARY = os.environ.get("AGENT_KWIN_BINARY", "/opt/agent-kwin/agent-kwin")

if __name__ == "__main__":
    os.execv(_BINARY, [_BINARY, "__service-exec", *sys.argv[1:]])

from kwin_mcp._internal import missing  # noqa: E402

__getattr__ = missing(__name__)
