"""A fake logind on a private bus that stands in for the system bus."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from . import process
from .bus import start_private_bus

LOGIND = r'''
import os
import sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

XML = """<node><interface name="org.freedesktop.login1.Manager">
<method name="GetSessionByPID"><arg type="u" direction="in"/><arg type="o" direction="out"/></method>
<property name="LidClosed" type="b" access="read"/>
<method name="Inhibit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/>
<arg type="s" direction="in"/><arg type="h" direction="out"/></method>
<signal name="PrepareForSleep"><arg type="b"/></signal>
</interface><interface name="org.freedesktop.login1.Session">
<method name="SetLockedHint"><arg type="b" direction="in"/></method>
<property name="Id" type="s" access="read"/>
<signal name="Lock"/><signal name="Unlock"/>
</interface></node>"""
NAME = "org.freedesktop.login1"
MANAGER = "/org/freedesktop/login1"
SESSION = "/org/freedesktop/login1/session/_37"
compositor = None
lid_closed = sys.argv[2] == "closed"

def say(text):
    print(text, flush=True)

def call(connection, sender, path, interface, method, parameters, invocation):
    global compositor
    if method == "GetSessionByPID":
        compositor = sender
        invocation.return_value(GLib.Variant("(o)", (SESSION,)))
    elif method == "Inhibit":
        # Like logind's, the inhibitor lasts until the caller closes its end of a pipe.
        ours, theirs = os.pipe()
        GLib.io_add_watch(GLib.IOChannel.unix_new(ours), GLib.IO_HUP, released, ours)
        say(f"inhibit {parameters[0]} {parameters[3]}")
        invocation.return_value_with_unix_fd_list(
            GLib.Variant("(h)", (0,)), Gio.UnixFDList.new_from_array([theirs]))
    else:
        say(f"hint {parameters[0]}")
        invocation.return_value(None)

def released(channel, condition, pipe):
    say("released")
    os.close(pipe)
    return False

def prepare_for_sleep(connection, start):
    connection.emit_signal(None, MANAGER, NAME + ".Manager", "PrepareForSleep", GLib.Variant("(b)", (start,)))

def connect():
    return Gio.DBusConnection.new_for_address_sync(
        sys.argv[1], Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
        | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)

def lid_changed(connection, closed):
    changed = {"LidClosed": GLib.Variant("b", closed)}
    connection.emit_signal(None, MANAGER, "org.freedesktop.DBus.Properties", "PropertiesChanged",
                           GLib.Variant("(sa{sv}as)", (NAME + ".Manager", changed, [])))

bus, stranger = connect(), connect()
interfaces = Gio.DBusNodeInfo.new_for_xml(XML).interfaces
bus.register_object(MANAGER, interfaces[0], call, lambda *_: GLib.Variant("b", lid_closed), None)
bus.register_object(SESSION, interfaces[1], call, lambda *_: GLib.Variant("s", "7"), None)
Gio.bus_own_name_on_connection(bus, NAME, Gio.BusNameOwnerFlags.NONE, None, None)

def command(channel, condition):
    global lid_closed
    line = sys.stdin.readline().strip()
    if not line:
        loop.quit()
        return False
    if line == "forge":
        # Broadcast, and addressed straight at the compositor past its match rules.
        # Many more than the compositor queues, so a flood can't stall it.
        for target in (None, compositor) * 1500:
            stranger.emit_signal(target, SESSION, NAME + ".Session", "Unlock", None)
        stranger.flush_sync()
    elif line in ("lid closed", "lid open"):
        lid_closed = line == "lid closed"
        lid_changed(bus, lid_closed)
    elif line == "forge lid":
        lid_changed(stranger, not lid_closed)
    elif line in ("sleep", "wake"):
        prepare_for_sleep(bus, line == "sleep")
    elif line == "forge sleep":
        prepare_for_sleep(stranger, True)
    elif line == "other":
        bus.emit_signal(None, SESSION + "8", NAME + ".Session", "Unlock", None)
    else:
        bus.emit_signal(None, SESSION, NAME + ".Session", line, None)
    say("ok " + line)
    return True

GLib.io_add_watch(GLib.IOChannel.unix_new(sys.stdin.fileno()), GLib.IO_IN, command)
say("ready")
loop = GLib.MainLoop()
loop.run()
'''


class Logind:
    """Serves the session the compositor runs in and its lid. `env` points a compositor started with
    `--logind` at it, and its log is `logind.log`."""

    def __init__(self, artifacts, lid_closed=False):
        self.runtime = Path(tempfile.mkdtemp(prefix="fl-", dir=f"/run/user/{os.getuid()}"))
        env = dict(os.environ)
        (artifacts / "system").mkdir(exist_ok=True)
        self.bus = start_private_bus(artifacts / "system", self.runtime, env)
        address = env["DBUS_SESSION_BUS_ADDRESS"]
        self.env = {"DBUS_SYSTEM_BUS_ADDRESS": address}
        self.log = artifacts / "logind.log"
        self.process = subprocess.Popen(
            ["/usr/bin/python3", "-I", "-c", LOGIND, address, "closed" if lid_closed else "open"],
            stdin=subprocess.PIPE, stdout=self.log.open("w"), stderr=subprocess.STDOUT, text=True,
            start_new_session=True)
        try:
            self.wait(lambda: "ready" in self.log.read_text(), "the fake logind")
        except BaseException:
            self.close()
            raise

    def wait(self, check, what, timeout=10):
        deadline = time.monotonic() + timeout
        while not check():
            assert self.process.poll() is None and time.monotonic() < deadline, what
            time.sleep(0.02)

    def tell(self, command):
        """Has logind send `Lock`, `Unlock`, or `other` for another session's Unlock; move the lid with
        `lid closed` and `lid open`; announce a sleep and its end with `sleep` and `wake`; or a stranger
        send Unlocks with `forge`, the lid's opposite state with `forge lid` and a sleep with
        `forge sleep`."""
        sent = f"ok {command}\n"
        before = self.log.read_text().count(sent)
        self.process.stdin.write(command + "\n")
        self.process.stdin.flush()
        self.wait(lambda: self.log.read_text().count(sent) > before, f"logind to send {command}")

    def hint(self):
        """The last LockedHint the compositor set, as `["hint True"]`, or an empty list."""
        return [line for line in self.log.read_text().splitlines() if line.startswith("hint")][-1:]

    def inhibitors(self):
        """How many sleep delays the compositor took so far, and how many of them it let go of."""
        lines = self.log.read_text().splitlines()
        return lines.count("inhibit sleep delay"), lines.count("released")

    def close(self):
        process.stop([self.process, self.bus])
        shutil.rmtree(self.runtime, ignore_errors=True)
