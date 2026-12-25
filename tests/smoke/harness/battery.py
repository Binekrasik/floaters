"""A stand-in for UPower and the power profiles service."""
import os
import signal
import subprocess
import sys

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
PROFILES = "org.freedesktop.UPower.PowerProfiles"
PROFILES_XML = """<node><interface name="org.freedesktop.UPower.PowerProfiles">
<property name="ActiveProfile" type="s" access="read"/>
</interface></node>"""
PROFILES_PATH = "/org/freedesktop/UPower/PowerProfiles"
profiles = {"ActiveProfile": GLib.Variant("s", "balanced")}
PATH = "/org/freedesktop/UPower/devices/DisplayDevice"
state = {"IsPresent": GLib.Variant("b", True), "Type": GLib.Variant("u", 2),
         "Percentage": GLib.Variant("d", 85.0), "State": GLib.Variant("u", 2)}
bus = Gio.bus_get_sync(Gio.BusType.SYSTEM)
bus.register_object(PATH, Gio.DBusNodeInfo.new_for_xml(XML).interfaces[0], None,
                    lambda connection, sender, path, interface, name: state[name], None)
Gio.bus_own_name_on_connection(bus, "org.freedesktop.UPower", Gio.BusNameOwnerFlags.NONE, None, None)
bus.register_object(PROFILES_PATH, Gio.DBusNodeInfo.new_for_xml(PROFILES_XML).interfaces[0], None,
                    lambda connection, sender, path, interface, name: profiles[name], None)
Gio.bus_own_name_on_connection(bus, PROFILES, Gio.BusNameOwnerFlags.NONE, None, None)

def command(channel, condition):
    line = sys.stdin.readline()
    if not line:
        loop.quit()
        return False
    if line.startswith("profile "):
        profiles["ActiveProfile"] = GLib.Variant("s", line.split()[1])
        bus.emit_signal(None, PROFILES_PATH, "org.freedesktop.DBus.Properties", "PropertiesChanged",
                        GLib.Variant("(sa{sv}as)", (PROFILES, profiles, [])))
        print("ok", flush=True)
        return True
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


class Battery:
    """UPower's display device and the power profile, played by a helper process on the bus at `address`."""

    def __init__(self, artifacts, address):
        script = artifacts / "upower.py"
        script.write_text(UPOWER)
        self.log = open(artifacts / "upower.log", "w")
        self.process = subprocess.Popen(
            [sys.executable, "-I", str(script)], env=dict(os.environ, DBUS_SYSTEM_BUS_ADDRESS=address),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log, text=True, start_new_session=True,
        )
        assert self.process.stdout.readline().strip() == "ready", "the fake UPower did not start"

    def tell(self, command):
        self.process.stdin.write(f"{command}\n")
        self.process.stdin.flush()
        assert self.process.stdout.readline().strip() == "ok", "the fake UPower failed; see upower.log"

    def set(self, present, percentage, charge):
        self.tell(f"{int(present)} {percentage} {charge}")

    def profile(self, name):
        self.tell(f"profile {name}")

    def close(self):
        if self.process.poll() is None:
            os.killpg(self.process.pid, signal.SIGTERM)
            self.process.wait(timeout=5)
        self.log.close()
