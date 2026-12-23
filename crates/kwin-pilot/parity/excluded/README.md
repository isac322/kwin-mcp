# Tests that cannot run against the binary

Every test of `tests/e2e` has to pass against the binary unless a file here lists it:

```toml
[[exclude]]
tests = ["test_x.py::test_y", "test_z.py"]
reason = "patches kwin_mcp.session.Session"
covered = ["native/test_session_native.py::test_y"]
```

- `tests`: node ids below `tests/e2e`. Without a `[parameter]` all parameters are meant; a bare file
  name means the whole file.
- `reason`: what the test depends on that the binary does not have.
- `covered`: the tests that check the same behaviour of the binary, as `native/test_x.py::test_y`,
  `faults.py::check` or `src/x.rs::test_y`. Empty only when the behaviour does not exist in the
  binary.

`prepare.py` fails when a covering test does not exist. With `KWIN_PILOT_CHECK_EXCLUDED=1` an
unsharded run fails when an excluded test does not exist.
