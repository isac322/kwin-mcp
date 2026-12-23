from kwin_mcp._internal import missing

ATSPI_DIRECT_START_ENV = "AGENT_KWIN_ATSPI_DIRECT_START"
_APP_TERM_GRACE_SECONDS = 3.0
_APP_KILL_GRACE_SECONDS = 2.0
_A11Y_CALL_TIMEOUT_S = 5.0

__getattr__ = missing(__name__)
