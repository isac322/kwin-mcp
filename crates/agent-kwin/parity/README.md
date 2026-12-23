# Parity harness

Runs the Python E2E suite in `tests/` against the `agent-kwin` binary.

`prepare.py` copies the suite, applies the product rename, and puts the package in `kwin_mcp/` in
place of the Python implementation. That package has the engine's public API, but every call goes
over MCP stdio to the binary, so an unmodified test asserts on the binary's behaviour.

Some tests cannot run that way: they patch private Python helpers, or replace a program the binary
no longer runs (`wl-copy`, `dbus-send`, `wayland-info`, ...) with a stub. `excluded/` lists each of
them with the reason and with the tests that check the same behaviour of the binary instead. Most
of those are in `native/`, which runs together with the suite. Every test that is not listed has to
pass.

- `run-e2e.sh`: the converted suite and the native tests; takes pytest arguments.
- `faults.py`: failures, clean-up and isolation of the binary alone.
- `differential.py`: plays one scenario on the Python server and on the binary and diffs every
  reply. It exits non-zero for any difference it does not list as intended.

Run all of them only in a container; see `docker/agent-kwin.Dockerfile`. The `agent-kwin` jobs of
`.github/workflows/e2e.yml` run them on every distribution and architecture of the Python suite.
