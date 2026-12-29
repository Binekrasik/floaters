#!/usr/bin/env python3
"""Press media keys on an isolated headless Floaters with fake MPRIS players on its private bus.

Checks that every key calls its method on the player that plays, else on the one controlled last,
that a player that never answers is passed over, and that keys without any player do nothing. It
never touches the real session bus.
"""
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor
from harness.keys import KEY_NEXTSONG, KEY_PAUSECD, KEY_PLAYPAUSE, KEY_PREVIOUSSONG, KEY_STOPCD

PLAYERS = r'''
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

XML = """<node><interface name="org.mpris.MediaPlayer2.Player">
<method name="PlayPause"/><method name="Pause"/><method name="Stop"/><method name="Next"/><method name="Previous"/>
<property name="PlaybackStatus" type="s" access="read"/>
</interface></node>"""
PATH = "/org/mpris/MediaPlayer2"
interface = Gio.DBusNodeInfo.new_for_xml(XML).interfaces[0]
address = Gio.dbus_address_get_for_bus_sync(Gio.BusType.SESSION, None)
connections = []

def connect(name):
    bus = Gio.DBusConnection.new_for_address_sync(
        address, Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
        | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)
    connections.append(bus)
    return bus, lambda: Gio.bus_own_name_on_connection(
        bus, "org.mpris.MediaPlayer2." + name, Gio.BusNameOwnerFlags.NONE, None, None)

def serve(name, status):
    state = {"status": status}
    def call(connection, sender, path, interface, method, parameters, invocation):
        playing = state["status"] == "Playing"
        state["status"] = {"PlayPause": "Paused" if playing else "Playing", "Pause": "Paused",
                           "Stop": "Stopped"}.get(method, state["status"])
        print(name, method, flush=True)
        invocation.return_value(None)
    bus, own = connect(name)
    bus.register_object(PATH, interface, call, lambda *_: GLib.Variant("s", state["status"]), None)
    own()

# Swallows every call, so its callers only ever time out.
hung, own = connect("a_hung")
hung.add_filter(lambda connection, message, incoming: None if incoming
                and message.get_message_type() == Gio.DBusMessageType.METHOD_CALL else message)
own()
serve("b_paused", "Paused")
serve("c_playing", "Playing")
print("ready", flush=True)
GLib.MainLoop().run()
'''


def run(binaries, artifacts):
    compositor = Compositor(binaries, artifacts)
    try:
        compositor.key(KEY_PLAYPAUSE)
        players = compositor.launch(["/usr/bin/python3", "-I", "-c", PLAYERS])
        log = artifacts / "python3.log"
        compositor.wait_for(lambda: "ready" in log.read_text(), "the players")
        time.sleep(0.3)
        for code, expected in (
            (KEY_NEXTSONG, "c_playing Next"),
            (KEY_PREVIOUSSONG, "c_playing Previous"),
            (KEY_PLAYPAUSE, "c_playing PlayPause"),
            # Both are paused now.
            (KEY_PLAYPAUSE, "c_playing PlayPause"),
            (KEY_PAUSECD, "c_playing Pause"),
            (KEY_STOPCD, "c_playing Stop"),
            # A paused player comes before a stopped one.
            (KEY_PLAYPAUSE, "b_paused PlayPause"),
        ):
            before = log.read_text().splitlines()
            compositor.key(code)
            compositor.wait_for(lambda: len(log.read_text().splitlines()) > len(before), expected)
            assert log.read_text().splitlines() == [*before, expected]
        assert players.poll() is None
        print("media keys: ok")
    finally:
        compositor.close()


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    binaries = arguments.binaries(args)
    arguments.require_binaries(parser, args, "floaters")
    artifacts = arguments.artifacts(args, "floaters-media-")
    run(binaries, artifacts)
    logs.check(artifacts)
    print(f"PASS the media keys. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
