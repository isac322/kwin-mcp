"""A D-Bus activated service: reports its environment and whether it can reach the compositor."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

import dbus.bus

NAME = "org.example.ServiceProbe"

if __name__ == "__main__":
    wayland = subprocess.run(["wayland-info"], capture_output=True, timeout=20, check=False)
    report = {"env": dict(os.environ), "wayland": wayland.returncode}
    out = Path(sys.argv[1])
    out.with_suffix(".tmp").write_text(json.dumps(report))
    out.with_suffix(".tmp").rename(out)
    bus = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
    bus.request_name(NAME)
