from kwin_mcp._internal import missing

__getattr__ = missing(__name__)


class _Value:
    """Takes any fields and does nothing: test modules build these at import."""

    def __init__(self, *_: object, **__: object) -> None:
        pass


OutputGeometry = WorkspaceTopology = _RawFrame = _Value
