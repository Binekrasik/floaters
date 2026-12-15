#!/usr/bin/env python3
"""Exercise the taskbar's battery indicator against a fake UPower on headless Floaters.

Starts a private bus that stands in for the system bus, serves UPower's display device on it from
a GIO helper, and runs output-config-smoke.py's isolated headless compositor with the shell. It
checks that the indicator appears between the clock and the application buttons at the regular
and compact taskbar heights, follows charge changes, and leaves when the device goes away, as on
a desktop. Captures of the taskbar's end land in the artifacts directory. It never touches the
real system or session bus or the running desktop.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

REPOSITORY = Path(__file__).resolve().parent.parent

UPOWER = r'''
import sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

XML = """<node><interface name="org.freedesktop.UPower.Device">
<property name="IsPresent" type="b" access="read"/>
<property name="Type" type="u" access="read"/>
<property name="Percentage" type="d" access="read"/>
<property name="State" type="u" access="read"/>
</interface></node>"""
PATH = "/org/freedesktop/UPower/devices/DisplayDevice"
state = {"IsPresent": GLib.Variant("b", True), "Type": GLib.Variant("u", 2),
         "Percentage": GLib.Variant("d", 85.0), "State": GLib.Variant("u", 2)}
bus = Gio.bus_get_sync(Gio.BusType.SYSTEM)
bus.register_object(PATH, Gio.DBusNodeInfo.new_for_xml(XML).interfaces[0], None,
                    lambda connection, sender, path, interface, name: state[name], None)
Gio.bus_own_name_on_connection(bus, "org.freedesktop.UPower", Gio.BusNameOwnerFlags.NONE, None, None)

def command(channel, condition):
    line = sys.stdin.readline()
    if not line:
        loop.quit()
        return False
    present, percentage, charge = line.split()
    state["IsPresent"] = GLib.Variant("b", present == "1")
    state["Percentage"] = GLib.Variant("d", float(percentage))
    state["State"] = GLib.Variant("u", int(charge))
    bus.emit_signal(None, PATH, "org.freedesktop.DBus.Properties", "PropertiesChanged",
                    GLib.Variant("(sa{sv}as)", ("org.freedesktop.UPower.Device", state, [])))
    print("ok", flush=True)
    return True

GLib.io_add_watch(GLib.IOChannel.unix_new(sys.stdin.fileno()), GLib.IO_IN, command)
print("ready", flush=True)
loop = GLib.MainLoop()
loop.run()
'''


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), REPOSITORY / "scripts" / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def bar_end(image, height):
    """The taskbar's right half, where the tray, the status area and the clock sit."""
    width, total = image.size
    return image.crop((width // 2, total - height, width, total))


def differs(a, b):
    return a.size != b.size or a.tobytes() != b.tobytes()


def run(profile, artifacts):
    smoke = load("output-config-smoke")
    visual = load("visual-smoke")
    runtime = Path(tempfile.mkdtemp(prefix="fb-", dir=f"/run/user/{os.getuid()}"))
    system_env = dict(os.environ)
    (artifacts / "system").mkdir(exist_ok=True)
    system_bus = visual.start_private_bus(artifacts / "system", runtime, system_env)
    address = system_env["DBUS_SESSION_BUS_ADDRESS"]
    (artifacts / "upower.py").write_text(UPOWER)
    upower_log = open(artifacts / "upower.log", "w")
    upower = subprocess.Popen(
        [sys.executable, "-I", str(artifacts / "upower.py")],
        env=dict(system_env, DBUS_SYSTEM_BUS_ADDRESS=address),
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=upower_log, text=True, start_new_session=True,
    )
    assert upower.stdout.readline().strip() == "ready", "the fake UPower did not start"

    def set_battery(present, percentage, charge):
        upower.stdin.write(f"{int(present)} {percentage} {charge}\n")
        upower.stdin.flush()
        assert upower.stdout.readline().strip() == "ok"

    os.environ["DBUS_SYSTEM_BUS_ADDRESS"] = address
    compositor = smoke.Compositor(profile, artifacts, ("--shell",))
    try:
        compositor.wait_for(lambda: ("floaters-taskbar", 1) in smoke.shell_layers(compositor), "taskbar", 20)
        compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})

        def capture(name):
            (artifacts / f"{name}.png").unlink(missing_ok=True)
            return compositor.capture("Headless-1", f"{name}.png").convert("RGB")

        def settle(name, height, previous=None):
            """The bar's end once two captures agree, and differs from `previous` when given."""
            last = None
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                image = bar_end(capture(name), height)
                if last is not None and not differs(image, last) and (previous is None or differs(image, previous)):
                    image.save(artifacts / f"{name}-bar.png")
                    return image
                last = image
                time.sleep(0.4)
            raise TimeoutError(name)

        regular = settle("regular-85", 44)
        set_battery(True, 23, 1)
        settle("regular-23-charging", 44, regular)
        set_battery(False, 0, 0)
        absent = settle("regular-absent", 44)
        set_battery(True, 85, 2)
        back = settle("regular-85-again", 44, absent)
        assert not differs(back, regular), "the indicator came back different"
        print("regular taskbar: ok")

        config = Path(compositor.env["XDG_CONFIG_HOME"]) / "floaters" / "shell.toml"
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text("schema_version = 1\n\n[experimental]\ncompact_taskbar = true\n")
        compositor.wait_for(
            lambda: next(
                (layer["geometry"][3] for layer in compositor.snapshot()["layers"]
                 if layer["namespace"] == "floaters-taskbar" and layer["output"] == 1), None
            ) == 32,
            "compact taskbar",
        )
        compact = settle("compact-85", 32)
        set_battery(True, 100, 4)
        settle("compact-full", 32, compact)
        print("compact taskbar: ok")
    finally:
        compositor.close()
        os.environ.pop("DBUS_SYSTEM_BUS_ADDRESS", None)
        for process in (upower, system_bus):
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=5)
        upower_log.close()
    log = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-"):
        assert marker not in log, f"{marker} in compositor log"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="use target/release binaries")
    parser.add_argument("--artifacts", type=Path, help="fresh directory for logs and captures")
    arguments = parser.parse_args()
    profile = "release" if arguments.release else "debug"
    artifacts = arguments.artifacts or Path(tempfile.mkdtemp(prefix="floaters-battery-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    run(profile, artifacts)
    print(f"battery smoke passed; artifacts in {artifacts}")


if __name__ == "__main__":
    main()
