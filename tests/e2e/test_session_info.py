"""End-to-end coverage for ``session_info``.

``/proc/<pid>`` and ``os.waitpid`` observe their state independently of the
tool: a reported exit means the leader was already reaped, a running sleeper is
still alive.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from driver.core import AutomationEngine


def test_session_info_without_a_session_is_null(engine: AutomationEngine) -> None:
    status = engine.session_info()
    assert status.session is None
    assert status.apps == []
    assert status.render() == "No session running."
