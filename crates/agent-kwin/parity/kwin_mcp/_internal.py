"""Names the Python implementation has and the binary does not.

Importing one works, so the rest of a test file runs; using one fails with a fixed marker, so a
test of Python internals is told apart from a behaviour difference.
"""

from collections.abc import Callable
from typing import Any

MARKER = "PARITY-INTERNAL"


class InternalError(AssertionError):
    pass


class _Internal:
    def __init__(self, name: str) -> None:
        self.__dict__["_name"] = name

    def _refuse(self, *_: object, **__: object) -> Any:
        raise InternalError(f"{MARKER}: {self.__dict__['_name']}")

    def __repr__(self) -> str:
        return f"<{MARKER}: {self.__dict__['_name']}>"

    __call__ = __getattr__ = __setattr__ = __delattr__ = __enter__ = __iter__ = _refuse


def missing(module: str) -> Callable[[str], Any]:
    def lookup(name: str) -> Any:
        if name.startswith("__"):
            raise AttributeError(name)
        return _Internal(f"{module}.{name}")

    return lookup
