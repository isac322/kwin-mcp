"""The paste helper of the binary, plus the Python bindings the tests' own client is made of."""

from kwin_mcp._binary import run
from kwin_mcp._reference_clipboard import *  # noqa: F403
from kwin_mcp._reference_clipboard import (  # noqa: F401
    _DISPATCHER_T,
    _ProtocolTables,
    _Wl,
    _WlArgument,
)


def main() -> None:
    run("__clipboard-paste")


if __name__ == "__main__":
    main()
