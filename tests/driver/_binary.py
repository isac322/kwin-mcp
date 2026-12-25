import os
import shutil

BINARY = os.environ.get("AGENT_KWIN_BINARY") or shutil.which("agent-kwin") or "agent-kwin"
