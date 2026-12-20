#!/usr/bin/env python3
"""Check the session lock on an isolated headless Floaters with two outputs.

Uses examples/session-lock-client as the lock screen, which unlocks on Enter, and a fake logind on
a private bus that stands in for the system bus. Asserts that Super+L, logind and ordinary lock
clients lock the session; that a locked session shows no client pixels and passes it no keys; that
killed, missing and failing lock screens, refused clients, output changes, IPC requests and forged
logind signals leave it locked; that only the lock client's unlock request and logind's Unlock
end it; and that screen captures go on with a blank picture while locked and show real frames
again afterwards. `--hyprlock` also runs the real hyprlock, without typing into it.

It never touches the real system or session bus or the running desktop.
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageChops

sys.dont_write_bytecode = True
REPOSITORY = Path(__file__).resolve().parent.parent
KEY_ENTER, KEY_A, KEY_L, KEY_LEFTMETA = 28, 30, 38, 125
KEY_LEFTCTRL, KEY_LEFTALT, KEY_DELETE, KEY_F4 = 29, 56, 111, 62
OUTPUTS = {"Headless-1": (1920, 1080), "Headless-2": (1280, 1024)}

LOGIND = r'''
import sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

XML = """<node><interface name="org.freedesktop.login1.Manager">
<method name="GetSessionByPID"><arg type="u" direction="in"/><arg type="o" direction="out"/></method>
</interface><interface name="org.freedesktop.login1.Session">
<method name="SetLockedHint"><arg type="b" direction="in"/></method>
<property name="Id" type="s" access="read"/>
<signal name="Lock"/><signal name="Unlock"/>
</interface></node>"""
NAME = "org.freedesktop.login1"
MANAGER = "/org/freedesktop/login1"
SESSION = "/org/freedesktop/login1/session/_37"
compositor = None

def say(text):
    print(text, flush=True)

def call(connection, sender, path, interface, method, parameters, invocation):
    global compositor
    if method == "GetSessionByPID":
        compositor = sender
        invocation.return_value(GLib.Variant("(o)", (SESSION,)))
    else:
        say(f"hint {parameters[0]}")
        invocation.return_value(None)

def connect():
    return Gio.DBusConnection.new_for_address_sync(
        sys.argv[1], Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
        | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)

bus, stranger = connect(), connect()
interfaces = Gio.DBusNodeInfo.new_for_xml(XML).interfaces
bus.register_object(MANAGER, interfaces[0], call, None, None)
bus.register_object(SESSION, interfaces[1], call, lambda *_: GLib.Variant("s", "7"), None)
Gio.bus_own_name_on_connection(bus, NAME, Gio.BusNameOwnerFlags.NONE, None, None)

def command(channel, condition):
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

PROBE = '''
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk
window = Gtk.Window(title="Lock probe")
window.set_default_size(900, 600)
area = Gtk.DrawingArea()
window.add(area)
tick = 0
def draw(widget, context):
    context.set_source_rgb(1, 0, 1)
    context.paint()
    context.set_source_rgb(0, 0, 1)
    context.rectangle(tick % 200, 0, 20, 20)
    context.fill()
def step():
    global tick
    tick += 1
    area.queue_draw()
    return True
area.connect("draw", draw)
window.connect("key-press-event", lambda _, event: print("key", event.hardware_keycode - 8, flush=True))
GLib.timeout_add(50, step)
window.show_all()
Gtk.main()
'''


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), REPOSITORY / "scripts" / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def fraction(image, wanted):
    """The share of pixels within a few steps of `wanted`."""
    image = image.convert("RGB")
    red, green, blue = ImageChops.difference(image, Image.new("RGB", image.size, wanted)).split()
    furthest = ImageChops.lighter(ImageChops.lighter(red, green), blue)
    return sum(furthest.histogram()[:12]) / (image.width * image.height)


def magenta(image):
    return fraction(image, (255, 0, 255))


def green(image):
    return fraction(image, (0, 160, 0))


class Test:
    def __init__(self, profile, artifacts):
        self.artifacts = artifacts
        self.binaries = REPOSITORY / "target" / profile / "examples"
        self.smoke = load("output-config-smoke")
        self.client_log = artifacts / "lock-client.log"
        self.client_log.touch()
        self.lock_client = str(self.binaries / "session-lock-client")
        # The shell only appends the output to a log; `exec` keeps the client the started process.
        self.locker = ["sh", "-c", f"exec '{self.lock_client}' >>'{self.client_log}' 2>&1"]
        self.config = artifacts / "home" / "config" / "floaters" / "config.toml"
        self.config.parent.mkdir(parents=True, exist_ok=True)
        self.set_locker(self.locker)
        self.bus_runtime = Path(tempfile.mkdtemp(prefix="fl-", dir=f"/run/user/{os.getuid()}"))
        env = dict(os.environ)
        (artifacts / "system").mkdir(exist_ok=True)
        self.bus = load("visual-smoke").start_private_bus(artifacts / "system", self.bus_runtime, env)
        address = env["DBUS_SESSION_BUS_ADDRESS"]
        self.logind_log = artifacts / "logind.log"
        self.logind = subprocess.Popen(
            ["/usr/bin/python3", "-I", "-c", LOGIND, address], stdin=subprocess.PIPE,
            stdout=self.logind_log.open("w"), stderr=subprocess.STDOUT, text=True, start_new_session=True)
        self.compositor = None
        self.wait(lambda: "ready" in self.logind_log.read_text(), "the fake logind")
        os.environ["DBUS_SYSTEM_BUS_ADDRESS"] = address
        self.compositor = self.smoke.Compositor(profile, artifacts, ("--logind",))
        self.log = artifacts / "floaters.log"

    def wait(self, check, what, timeout=10):
        if self.compositor:
            return self.compositor.wait_for(check, what, timeout)
        deadline = time.monotonic() + timeout
        while not check():
            assert time.monotonic() < deadline, what
            time.sleep(0.02)

    def set_locker(self, command):
        # Renamed over, as editors do, so the watcher never reads half a file.
        new = self.config.with_suffix(".new")
        new.write_text(f"schema_version = 1\n[lock]\ncommand = {json.dumps(command)}\n")
        new.rename(self.config)

    def change_locker(self, command):
        self.set_locker(command)

        def active():
            state = self.compositor.request({"type": "config.get"}, version=2)["result"]
            return json.dumps(command) in json.dumps(state)
        self.wait(active, "the new lock command")

    def tell_logind(self, command):
        before = self.logind_log.read_text().count(f"ok {command}")
        self.logind.stdin.write(command + "\n")
        self.logind.stdin.flush()
        self.wait(lambda: self.logind_log.read_text().count(f"ok {command}") > before, f"logind to send {command}")

    def hint(self):
        return [line for line in self.logind_log.read_text().splitlines() if line.startswith("hint")][-1:]

    def client_lines(self):
        return self.client_log.read_text().splitlines()

    def locker_pid(self):
        return int([line for line in self.client_lines() if line.startswith("pid")][-1].split()[1])

    def count(self, line):
        return self.client_lines().count(line)

    def keys(self, *codes):
        for code in codes:
            self.compositor.test_input({"type": "key", "code": code, "pressed": True})
        for code in reversed(codes):
            self.compositor.test_input({"type": "key", "code": code, "pressed": False})

    def shots(self, name):
        for output, size in OUTPUTS.items():
            image = self.compositor.capture(output, f"{name}-{output}.png")
            assert image.size == size, (output, image.size)
            yield output, image

    def all_shots(self, name, check):
        return all([check(image) for _, image in self.shots(name)])

    def assert_locked(self, name):
        """No client pixel shows, the desktop gets no key and IPC can't act on it."""
        for output, image in self.shots(name):
            assert magenta(image) == 0, f"{name}: the desktop shows on {output}"
        before = self.probe_keys()
        self.keys(KEY_A)
        self.keys(KEY_LEFTCTRL, KEY_LEFTALT, KEY_DELETE)
        self.keys(KEY_LEFTALT, KEY_F4)
        for command in ({"type": "exit"}, {"type": "workspace", "index": 1},
                        {"type": "action", "action": "close", "window": None}):
            response = self.compositor.request(command)
            assert response["error"] == "the session is locked", response
        time.sleep(0.2)
        assert self.probe_keys() == before, f"{name}: keys reached the desktop"
        assert self.compositor.snapshot()["windows"], f"{name}: a locked session closed the window"

    def probe_keys(self):
        return (self.artifacts / "python3.log").read_text().count("key")

    def wait_for_lock_screen(self, locked_before, name):
        self.wait(lambda: self.count("locked") > locked_before, f"{name}: the lock client to hold the lock", 15)
        self.wait(lambda: self.all_shots(name, lambda image: green(image) > 0.999), f"{name}: both lock surfaces")

    def wait_for_desktop(self, name):
        self.wait(lambda: magenta(self.compositor.capture("Headless-1", f"{name}.png")) > 0.1, f"{name}: the desktop")
        self.wait(lambda: self.hint() == ["hint False"], f"{name}: LockedHint to clear")
        before = self.probe_keys()
        self.keys(KEY_A)
        self.wait(lambda: self.probe_keys() > before, f"{name}: keyboard focus to return")

    def lock(self, name):
        before = self.count("locked")
        self.keys(KEY_LEFTMETA, KEY_L)
        self.wait_for_lock_screen(before, name)
        self.wait(lambda: self.hint() == ["hint True"], f"{name}: LockedHint")

    def screencopy(self, *arguments):
        env = dict(self.compositor.env, WAYLAND_DISPLAY="wl-smoke")
        return subprocess.Popen([str(self.binaries / "screencopy-client"), *arguments], env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def wlr_screencopy(self, *arguments):
        env = dict(self.compositor.env, WAYLAND_DISPLAY="wl-smoke")
        return subprocess.Popen([str(self.binaries / "wlr-screencopy-client"), *arguments], env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def blank_captures(self):
        """New captures of outputs and windows succeed while locked and are black."""
        for mode in ("output-shm", "output-dmabuf", "window-shm"):
            path = self.artifacts / f"locked-{mode}.ppm"
            process = self.screencopy("--mode", mode, "--paint-cursors", "--save", str(path))
            _, errors = process.communicate(timeout=15)
            assert process.returncode == 0, f"{mode} while locked: {errors}"
            colours = Image.open(path).convert("RGB").getextrema()
            assert colours == ((0, 0),) * 3, f"{mode} while locked isn't blank: {colours}"
        for output, size in OUTPUTS.items():
            path = self.artifacts / f"locked-wlr-{output}.ppm"
            process = self.wlr_screencopy("--output", output, "--cursor", "--save", str(path))
            _, errors = process.communicate(timeout=15)
            assert process.returncode == 0, f"wlr-screencopy of {output} while locked: {errors}"
            image = Image.open(path).convert("RGB")
            assert image.size == size and image.getextrema() == ((0, 0),) * 3, f"{output} isn't blank"

    def foreign_client(self):
        """An ordinary lock client: its process and what it printed."""
        env = dict(self.compositor.env, WAYLAND_DISPLAY="wl-smoke")
        return subprocess.Popen([self.lock_client], env=env, stdout=subprocess.PIPE, text=True)

    def refuse_foreign_client(self):
        process = self.foreign_client()
        output, _ = process.communicate(timeout=10)
        assert process.returncode == 3 and "finished" in output and "locked" not in output.split(), output

    def run(self):
        compositor = self.compositor
        self.wait(lambda: "following logind's Lock and Unlock" in self.log.read_text(), "logind")
        compositor.test_input({"type": "motion", "x": 400.0, "y": 400.0})
        compositor.launch(["python3", "-c", PROBE])
        self.wait(lambda: compositor.snapshot()["windows"], "the probe window")
        self.wait_for_desktop("desktop")

        # Super+L, with captures running across the lock.
        streams = [self.screencopy("--mode", mode, "--duration", "9") for mode in ("output-shm", "window-shm")]
        wlr_stream = self.wlr_screencopy("--output", "Headless-1", "--damage", "--frames", "100000", "--duration", "9")
        started = time.monotonic()
        time.sleep(1)
        self.lock("super-l")
        self.assert_locked("super-l")
        assert f"key {KEY_A}" in self.client_lines(), "the lock client got no keys"
        self.blank_captures()
        assert time.monotonic() - started < 8, "the streams would end before the session unlocks"
        self.keys(KEY_ENTER)
        self.wait_for_desktop("unlocked")
        for stream in streams:
            output, errors = stream.communicate(timeout=30)
            assert stream.returncode == 0, errors
            shown = [frame[0] > 0 for frame in json.loads(output)["frame_magenta"]]
            runs = [value for index, value in enumerate(shown) if index == 0 or shown[index - 1] != value]
            assert runs == [True, False, True], f"stream across the lock: {runs}"
        output, errors = wlr_stream.communicate(timeout=30)
        assert wlr_stream.returncode == 0, errors
        shown = [json.loads(line)["magenta"] > 0 for line in output.splitlines()]
        runs = [value for index, value in enumerate(shown) if index == 0 or shown[index - 1] != value]
        assert runs == [True, False, True], f"wlr stream across the lock: {runs}"
        print("Super+L, unlock and captures across the lock: ok")

        # Locking again at once: no desktop frame may follow `locked`, whatever an output showed
        # during the lock before.
        for index in range(15):
            before = self.count("locked")
            self.keys(KEY_LEFTMETA, KEY_L)
            self.wait(lambda: self.count("locked") > before, "a quick lock")
            for output, image in self.shots("relock"):
                assert magenta(image) == 0, f"relock {index}: the desktop shows on {output} after locked"
            unlocked = self.count("unlocked")
            self.keys(KEY_ENTER)
            self.wait(lambda: self.count("unlocked") > unlocked, "a quick unlock")
        self.wait_for_desktop("relocked")
        print("quick locks: ok")

        # logind locks; a killed lock screen never shows the desktop and is started again.
        before = self.count("locked")
        self.tell_logind("Lock")
        self.wait_for_lock_screen(before, "logind-lock")
        for kill in (signal.SIGKILL, signal.SIGABRT):
            before = self.count("locked")
            os.kill(self.locker_pid(), kill)
            for index in range(5):
                for output, image in self.shots("killed"):
                    assert magenta(image) == 0, f"the desktop shows on {output} after the lock screen died"
            self.refuse_foreign_client()
            self.wait_for_lock_screen(before, "restarted")
        self.tell_logind("forge")
        self.tell_logind("other")
        self.refuse_foreign_client()
        self.wait(lambda: "logind didn't send" in self.log.read_text(), "the forged signal to be refused")
        time.sleep(0.5)
        self.assert_locked("forged")
        self.tell_logind("Unlock")
        self.wait_for_desktop("logind-unlock")
        print("logind, killed lock screens and forged signals: ok")

        # Outputs that change while locked.
        self.lock("outputs")
        identities = [output["identity"] for output in compositor.outputs()["outputs"]]
        settings = self.smoke.Settings(compositor)
        rule = self.smoke.rule
        request = settings.apply([rule(identities[0], mode="1280x720@60000"),
                                  rule(identities[1], position=(1280, 0))])
        settings.wait(request, {"trial", "committed"})
        self.wait(lambda: "configure 1280x720" in self.client_lines(), "a configure for the new mode")
        self.wait(lambda: (image := compositor.capture("Headless-1", "mode.png")).size == (1280, 720)
                  and green(image) > 0.999, "the lock surface at the new mode")
        # Enter belongs to the lock screen, not to the display confirmation beneath.
        self.keys(KEY_ENTER)
        self.wait(lambda: self.hint() == ["hint False"], "unlock with a display trial open")
        assert settings.status(request)["state"] == "trial", settings.status(request)
        self.wait(lambda: not settings.status(request)["awaiting_presentation"], "the confirmation card")
        compositor.key(KEY_ENTER)
        settings.wait(request, {"committed"})
        request = settings.apply([rule(identities[0]), rule(identities[1], enabled=False, position=(1920, 0))])
        settings.wait(request, {"trial"})
        self.wait(lambda: not settings.status(request)["awaiting_presentation"], "the confirmation card")
        compositor.key(KEY_ENTER)
        settings.wait(request, {"committed"})
        before = self.count("locked")
        self.keys(KEY_LEFTMETA, KEY_L)
        self.wait(lambda: self.count("locked") > before, "a lock with one output")
        request = settings.apply([rule(identities[0]), rule(identities[1], position=(1920, 0))])
        settings.wait(request, {"trial", "committed"})
        self.wait(lambda: self.all_shots("output-added", lambda image: green(image) > 0.999),
                  "a lock surface on the added output")
        self.assert_locked("output-added")
        self.keys(KEY_ENTER)
        self.wait(lambda: self.hint() == ["hint False"], "unlock with the output back")
        if settings.status(request)["state"] == "trial":
            self.wait(lambda: not settings.status(request)["awaiting_presentation"], "the confirmation card")
            compositor.key(KEY_ENTER)
            settings.wait(request, {"committed"})
        self.wait_for_desktop("outputs-unlocked")
        print("output changes while locked: ok")

        # Lock screens that don't exist, fail or never lock.
        for name, command in (("missing", ["/nonexistent/lock-screen"]), ("failing", ["false"]),
                              ("idle", ["sleep", "60"])):
            self.change_locker(command)
            self.keys(KEY_LEFTMETA, KEY_L)
            self.wait(lambda: self.hint() == ["hint True"], f"{name}: LockedHint")
            # The hint is set at once; a capture may still return the frame presented before.
            self.wait(lambda: self.all_shots(name, lambda image: magenta(image) == 0), f"{name}: the locked frame", 3)
            self.assert_locked(name)
            self.refuse_foreign_client()
            # The card appears after 3 s.
            self.wait(lambda: self.all_shots(f"{name}-notice", lambda image: len(image.getcolors(1 << 24)) > 8),
                      f"{name}: the notice", 8)
            self.assert_locked(f"{name}-notice")
            self.tell_logind("Unlock")
            self.wait_for_desktop(f"{name}-unlocked")
        print("broken lock screens: ok")

        # A lock screen fixed while locked takes over.
        self.keys(KEY_LEFTMETA, KEY_L)
        self.wait(lambda: self.hint() == ["hint True"], "LockedHint")
        before = self.count("locked")
        self.change_locker(self.locker)
        self.wait_for_lock_screen(before, "fixed")
        self.keys(KEY_ENTER)
        self.wait_for_desktop("fixed-unlocked")

        # An ordinary client may lock; when it dies, the compositor's lock screen takes over.
        foreign = self.foreign_client()
        self.wait(lambda: self.all_shots("foreign", lambda image: green(image) > 0.999), "the foreign lock client")
        before = self.count("locked")
        assert foreign.poll() is None
        foreign.kill()
        foreign.communicate()
        self.wait_for_lock_screen(before, "taken-over")
        self.assert_locked("taken-over")
        self.keys(KEY_ENTER)
        self.wait_for_desktop("taken-over-unlocked")
        print("fixed and foreign lock screens: ok")

    def run_hyprlock(self):
        """The real hyprlock draws, is replaced when killed and leaves when logind unlocks."""
        config = self.config.parent.parent / "hypr" / "hyprlock.conf"
        config.parent.mkdir(exist_ok=True)
        config.write_text("background {\n  color = rgb(102030)\n}\ninput-field {\n  size = 300, 60\n}\n")
        # Without `[lock]` the default command runs.
        new = self.config.with_suffix(".new")
        new.write_text("schema_version = 1\n")
        new.rename(self.config)
        self.wait(lambda: "session-lock-client" not in json.dumps(
            self.compositor.request({"type": "config.get"}, version=2)["result"]), "the default lock command")

        def shown(name):
            return lambda: self.all_shots(name, lambda image: fraction(image, (16, 32, 48)) > 0.5)

        def started():
            return [int(line.split("pid=")[1]) for line in re.sub(r"\x1b\[[0-9;]*m", "", self.log.read_text())
                    .splitlines() if "lock screen started" in line]
        before = len(started())
        self.keys(KEY_LEFTMETA, KEY_L)
        self.wait(shown("hyprlock"), "hyprlock on both outputs", 20)
        self.assert_locked("hyprlock")
        os.kill(started()[-1], signal.SIGKILL)
        self.wait(lambda: len(started()) > before + 1, "hyprlock to start again", 15)
        self.wait(shown("hyprlock-restarted"), "the second hyprlock", 20)
        self.assert_locked("hyprlock-restarted")
        assert len(started()) == before + 2, "hyprlock kept crashing"
        pid = started()[-1]
        self.tell_logind("Unlock")
        self.wait_for_desktop("hyprlock-unlocked")
        self.wait(lambda: not Path(f"/proc/{pid}").exists(), "hyprlock to exit", 15)

        # Started by itself, hyprlock captures the desktop before it locks. Both of its capture
        # modes show that picture behind the lock screen.
        for mode, name in ((0, "dmabuf"), (1, "shm")):
            config.write_text(f"general {{\n  screencopy_mode = {mode}\n}}\n"
                              "background {\n  path = screenshot\n}\n")
            env = dict(self.compositor.env, WAYLAND_DISPLAY="wl-smoke")
            with (self.artifacts / f"hyprlock-{name}.log").open("w") as log:
                process = subprocess.Popen(["hyprlock"], env=env, stdout=log, stderr=log)
            self.wait(lambda: self.hint() == ["hint True"], f"hyprlock ({name}) to lock", 20)
            # hyprlock fades from the picture to the same picture, so it shows all along.
            self.wait(lambda: magenta(self.compositor.capture("Headless-1", f"hyprlock-{name}.png")) > 0.1,
                      f"hyprlock's screenshot background ({name})")
            time.sleep(1)
            assert magenta(self.compositor.capture("Headless-1", f"hyprlock-{name}.png")) > 0.1, name
            assert process.poll() is None, f"hyprlock ({name}) exited with {process.returncode}"
            self.tell_logind("Unlock")
            self.wait_for_desktop(f"hyprlock-{name}-unlocked")
            process.wait(timeout=15)
        print("hyprlock: ok")

    def close(self):
        if self.compositor:
            self.compositor.close()
        for process in (self.logind, self.bus):
            process.kill()
            process.wait()
        load("output-config-smoke").shutil.rmtree(self.bus_runtime, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--hyprlock", action="store_true", help="also run the installed hyprlock")
    args = parser.parse_args()
    profile = "release" if args.release else "debug"
    for name in ("session-lock-client", "screencopy-client", "wlr-screencopy-client"):
        if not (REPOSITORY / "target" / profile / "examples" / name).exists():
            parser.error(f"missing {name}; build with cargo build --workspace --bins --examples")
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-lock-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    test = Test(profile, artifacts)
    try:
        test.run()
        if args.hyprlock:
            test.run_hyprlock()
    finally:
        test.close()
    log = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-"):
        assert marker not in log, f"{marker} in the compositor log"
    print(f"PASS the session lock. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
