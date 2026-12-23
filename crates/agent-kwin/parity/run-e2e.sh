#!/bin/bash
# run-e2e.sh [pytest arguments]: the E2E suite against the binary, inside docker/agent-kwin.Dockerfile.
set -euo pipefail
cd /opt/parity
export PYTHONPATH=/opt/parity/site PATH=/opt/parity/bin:$PATH
exec /opt/kwin-mcp-venv/bin/python -m pytest -p kwin_mcp._exclusions -p no:cacheprovider \
  tests/e2e "$@"
