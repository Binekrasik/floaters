"""A D-Bus session bus of a test's own."""
import subprocess
import time

BUS_CONFIG = """<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
"""

# dbus-broker-launch takes its listening socket by socket activation.
BUS_LAUNCHER = """
import os, socket, sys
path = sys.argv[1]
listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(path)
listener.listen(64)
if listener.fileno() != 3:
    os.dup2(listener.fileno(), 3)
os.set_inheritable(3, True)
env = dict(os.environ, LISTEN_FDS="1", LISTEN_PID=str(os.getpid()))
os.execve("/usr/bin/dbus-broker-launch",
          ["dbus-broker-launch", "--scope", "user", "--config-file", sys.argv[2]], env)
"""


def without_system_bus(runtime, env):
    """Points `env` at a system bus that doesn't exist, unless a test brought its own, so the machine's
    network, Bluetooth and battery neither show in the taskbar nor hear from it."""
    env.setdefault("DBUS_SYSTEM_BUS_ADDRESS", f"unix:path={runtime}/no-system-bus")


def start_private_bus(artifacts, runtime, env, timeout=10):
    """Start a session bus of the test's own and point `env` at it; returns the bus process.

    The shell serves org.kde.StatusNotifierWatcher and other names, which must never reach the real
    session bus. Start it before launching the compositor."""
    (artifacts / "bus.conf").write_text(BUS_CONFIG)
    (artifacts / "bus.py").write_text(BUS_LAUNCHER)
    path = runtime / "bus"
    env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={path}"
    with (artifacts / "bus.log").open("wb") as log:
        process = subprocess.Popen(["/usr/bin/python3", "-I", str(artifacts / "bus.py"), str(path),
                                    str(artifacts / "bus.conf")],
                                   env=env, stdout=log, stderr=log, start_new_session=True)
    deadline = time.monotonic() + timeout
    while not path.exists():
        if process.poll() is not None or time.monotonic() > deadline:
            raise AssertionError("the private session bus did not start; see bus.log")
        time.sleep(0.02)
    return process
