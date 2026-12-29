#!/usr/bin/env python3
"""Exercise the taskbar's network, hotspot and Bluetooth indicators on headless Floaters.

Runs itself in a network namespace of its own that owns the addresses of the default check servers, so
echo requests are real but never leave it, and decides whether they are answered and whether a login page
answers in their place. A GIO helper stands in for NetworkManager and BlueZ on a private bus that stands
in for the system bus. The test finds the indicators in captures of the taskbar and checks how they
change, how their dots blink, which servers are asked and how often, and what a changed shell.toml does.
With a private sound server and a fake battery it also checks that the sound icons and the rest are two
controls. The icons of every state land in icons.png in the artifacts directory. It never touches the real system
or session bus, the network or the running desktop.
"""
import http.server
import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.battery import Battery
from harness.bus import start_private_bus
from harness.headless import Compositor
from harness.keys import KEY_ESC
from harness.pixels import differs
from harness.sound import PROGRAMS, Sound

SERVERS = ("1.1.1.1", "1.0.0.1", "8.8.8.8", "8.8.4.4", "9.9.9.9")
INSIDE = "FLOATERS_NETWORK_SMOKE"
BAR = 44
# Small, so captures are quick enough to time the blinking.
OUTPUT = "1024x360@60"
INTERVAL, TIMEOUT = 5, 1
# Seconds that blinking dots show, and then hide.
BLINK = 0.5
ELSEWHERE = 24

NM = "org.freedesktop.NetworkManager"
NM_PATH = "/org/freedesktop/NetworkManager"
ETHERNET, WIFI, ACCESS_POINT = f"{NM_PATH}/Devices/2", f"{NM_PATH}/Devices/3", f"{NM_PATH}/AccessPoint/1"
BLUEZ = "org.bluez"
ACTIVATING, ACTIVATED = 1, 2

SERVICES = r'''
import json, sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

MANAGER = """<node><interface name="org.freedesktop.DBus.ObjectManager">
<method name="GetManagedObjects"><arg type="a{oa{sa{sv}}}" direction="out"/></method></interface></node>"""
NETWORK = """<node><interface name="org.freedesktop.NetworkManager">
<method name="CheckConnectivity"><arg type="u" direction="out"/></method></interface></node>"""
PROFILE = """<node><interface name="org.freedesktop.NetworkManager.Settings.Connection">
<method name="GetSettings"><arg type="a{sa{sv}}" direction="out"/></method></interface></node>"""
ROOTS = {"org.freedesktop.NetworkManager": "/org/freedesktop", "org.bluez": "/"}
bus = Gio.bus_get_sync(Gio.BusType.SYSTEM)
objects = {name: {} for name in ROOTS}
names = {}
connectivity = 4

def variants(properties):
    return {name: GLib.Variant(kind, value) for name, (kind, value) in properties.items()}

def managed(service):
    return {path: {interface: variants(properties) for interface, properties in interfaces.items()}
            for path, interfaces in objects[service].items()}

def called(connection, sender, path, interface, method, parameters, invocation):
    if method == "GetManagedObjects":
        service = next(name for name, root in ROOTS.items() if root == path)
        invocation.return_value(GLib.Variant("(a{oa{sa{sv}}})", (managed(service),)))
    elif method == "CheckConnectivity":
        invocation.return_value(GLib.Variant("(u)", (connectivity,)))
    else:
        mode = "ap" if path.endswith("/hotspot") else "infrastructure"
        settings = {"802-11-wireless": {"mode": GLib.Variant("s", mode)}}
        invocation.return_value(GLib.Variant("(a{sa{sv}})", (settings,)))

def serve(path, xml):
    bus.register_object(path, Gio.DBusNodeInfo.new_for_xml(xml).interfaces[0], called, None, None)

for root in ROOTS.values():
    serve(root, MANAGER)
serve("/org/freedesktop/NetworkManager", NETWORK)
for profile in ("network", "hotspot"):
    serve(f"/org/freedesktop/NetworkManager/Settings/{profile}", PROFILE)

def emit(path, interface, member, kind, *values):
    bus.emit_signal(None, path, interface, member, GLib.Variant(kind, values))

def run(command):
    global connectivity
    operation, service, path = command["do"], command.get("service"), command.get("path")
    if operation == "put":
        interfaces = objects[service].setdefault(path, {})
        interface, properties = command["interface"], command["properties"]
        new = interface not in interfaces
        interfaces.setdefault(interface, {}).update(properties)
        if new:
            emit(ROOTS[service], "org.freedesktop.DBus.ObjectManager", "InterfacesAdded", "(oa{sa{sv}})",
                 path, {interface: variants(properties)})
        else:
            emit(path, "org.freedesktop.DBus.Properties", "PropertiesChanged", "(sa{sv}as)",
                 interface, variants(properties), [])
    elif operation == "remove":
        interfaces = objects[service].pop(path, {})
        emit(ROOTS[service], "org.freedesktop.DBus.ObjectManager", "InterfacesRemoved", "(oas)",
             path, list(interfaces))
    elif operation == "state":
        emit(path, "org.freedesktop.NetworkManager.Device", "StateChanged", "(uuu)",
             command["state"], 100, command["reason"])
    elif operation == "connectivity":
        connectivity = command["value"]
    elif command["up"]:
        names[service] = Gio.bus_own_name_on_connection(bus, service, Gio.BusNameOwnerFlags.NONE, None, None)
    else:
        Gio.bus_unown_name(names.pop(service))

def command(channel, condition):
    line = sys.stdin.readline()
    if not line:
        loop.quit()
        return False
    run(json.loads(line))
    print("ok", flush=True)
    return True

GLib.io_add_watch(GLib.IOChannel.unix_new(sys.stdin.fileno()), GLib.IO_IN, command)
print("ready", flush=True)
loop = GLib.MainLoop()
loop.run()
'''


class Services:
    """NetworkManager with a wired and a Wi-Fi device, and BlueZ, played by the helper process."""

    def __init__(self, artifacts, address):
        script = artifacts / "services.py"
        script.write_text(SERVICES)
        self.log = open(artifacts / "services.log", "w")
        self.process = subprocess.Popen(
            [sys.executable, "-I", str(script)], env=dict(os.environ, DBUS_SYSTEM_BUS_ADDRESS=address),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log, text=True, start_new_session=True,
        )
        assert self.process.stdout.readline().strip() == "ready", "the fake services did not start"
        self.connections = 0
        self.active = {}

    def tell(self, **command):
        self.process.stdin.write(json.dumps(command) + "\n")
        self.process.stdin.flush()
        assert self.process.stdout.readline().strip() == "ok", "the fake services failed; see services.log"

    def put(self, path, interface, service=NM, **properties):
        self.tell(do="put", service=service, path=path, interface=interface, properties=properties)

    def run(self, service, up=True):
        self.tell(do="run", service=service, up=up)

    def manager(self, connectivity=4, checks=False):
        self.tell(do="connectivity", value=connectivity)
        primary = next((path for path, primary in self.active.values() if primary), "/")
        self.put(NM_PATH, NM, PrimaryConnection=("o", primary), Connectivity=("u", connectivity),
                 ConnectivityCheckEnabled=("b", checks))

    def device(self, path, kind, state=30):
        self.put(path, f"{NM}.Device", DeviceType=("u", kind), State=("u", state), ActiveConnection=("o", "/"))
        self.put(NM_PATH, NM, Devices=("ao", [path]))

    def connect(self, device, state=ACTIVATED, profile="network", primary=True, strength=None):
        """Connects `device` anew."""
        self.disconnect(device)
        self.connections += 1
        path = f"{NM_PATH}/ActiveConnection/{self.connections}"
        kind = "802-3-ethernet" if device == ETHERNET else "802-11-wireless"
        self.active[device] = (path, primary and state == ACTIVATED)
        self.put(path, f"{NM}.Connection.Active", Type=("s", kind), State=("u", state),
                 Connection=("o", f"{NM_PATH}/Settings/{profile}"))
        if strength is not None:
            self.strength(strength)
            self.put(WIFI, f"{NM}.Device.Wireless", ActiveAccessPoint=("o", ACCESS_POINT), Mode=("u", 2))
        self.put(device, f"{NM}.Device", ActiveConnection=("o", path), State=("u", 100 if state == ACTIVATED else 50))
        self.manager()

    def prefer(self, device):
        """Gives the default route to `device`."""
        self.active = {other: (path, other == device) for other, (path, _) in self.active.items()}
        self.manager()

    def activated(self, device):
        path, _ = self.active[device]
        self.put(path, f"{NM}.Connection.Active", State=("u", ACTIVATED))

    def disconnect(self, device, state=30):
        if device in self.active:
            path, _ = self.active.pop(device)
            self.manager()
            self.put(device, f"{NM}.Device", ActiveConnection=("o", "/"), State=("u", state))
            self.tell(do="remove", service=NM, path=path)

    def end(self, device, state, reason, after=30):
        """The device leaves its connection the way NetworkManager reports it."""
        self.tell(do="state", path=device, state=state, reason=reason)
        self.disconnect(device, after)

    def strength(self, percent):
        self.put(ACCESS_POINT, f"{NM}.AccessPoint", Strength=("y", percent))

    def bluetooth(self, path, interface, **properties):
        self.put(path, f"{BLUEZ}.{interface}", service=BLUEZ, **properties)


class Internet:
    """The namespace's own internet: who gets asked, and what answers."""

    def __init__(self):
        run = lambda *command: subprocess.run(command, check=True)
        run("ip", "link", "set", "lo", "up")
        for server in SERVERS:
            run("ip", "address", "add", f"{server}/32", "dev", "lo")
        Path("/proc/sys/net/ipv4/ping_group_range").write_text(f"{os.getgid()} {os.getgid()}")
        self.requests = []
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP)
        threading.Thread(target=self.listen, daemon=True).start()
        self.page = None

    def listen(self):
        """Notes the time and server of each echo request."""
        while True:
            packet = self.socket.recv(2048)
            header = (packet[0] & 15) * 4
            if packet[header] == 8:
                self.requests.append((time.monotonic(), socket.inet_ntoa(struct.unpack("!4s", packet[16:20])[0])))

    def answers(self, yes):
        Path("/proc/sys/net/ipv4/icmp_echo_ignore_all").write_text("0" if yes else "1")

    def login_page(self, yes):
        if self.page:
            self.page.shutdown()
            self.page.server_close()
            self.page = None
        if yes:
            class Login(http.server.BaseHTTPRequestHandler):
                def do_GET(self):
                    self.send_response(302)
                    self.send_header("Location", "http://login.example/")
                    self.end_headers()

                def log_message(self, *_):
                    pass

            self.page = http.server.ThreadingHTTPServer(("0.0.0.0", 80), Login)
            threading.Thread(target=self.page.serve_forever, daemon=True).start()


def spans(bar):
    """The first and last column of each of the status area's icons from left to right. They are at least 8
    pixels apart, and the clock comes after them."""
    width, height = bar.size
    gray = bar.convert("L")
    background = gray.getpixel((0, 2))
    inked = [any(abs(gray.getpixel((x, y)) - background) > 9 for y in range(6, height - 6)) for x in range(width)]
    found = []
    for x, ink in enumerate(inked):
        if ink and found and x - found[-1][1] <= 6:
            found[-1][1] = x
        elif ink:
            found.append([x, x])
    return [(left, right) for left, right in found if right < width - 100]


def icons(bar):
    return [bar.crop((left, 0, right + 1, bar.height)) for left, right in spans(bar)]


def is_grey(icon):
    return max(icon.convert("L").tobytes()) < 150


def same(first, second, tolerance=4):
    """Whether two lists of icons look the same. A wider or narrower one doesn't. In another place the
    bar's grain behind them differs, which takes a `tolerance` of ELSEWHERE."""
    return len(first) == len(second) and all(
        a.size == b.size and not differs(a, b, tolerance=tolerance) for a, b in zip(first, second))


class Taskbar:
    def __init__(self, compositor, artifacts):
        self.compositor = compositor
        self.height = BAR
        self.sheet = artifacts / "icons.png"
        self.seen = {}

    def end(self):
        """The end of the bar, with the status area and the clock."""
        image = self.compositor.capture("Headless-1", "bar.png")
        width, total = image.size
        return image.crop((width - 520, total - self.height, width, total)).convert("RGB")

    def icons(self):
        return icons(self.end())

    def expect(self, name, count, like=None, unlike=(), timeout=8):
        """Waits for `count` icons that stay put for longer than a blink, look like the state `like` and
        unlike all of `unlike`, and names the state `name`."""
        deadline = time.monotonic() + timeout
        last, since = None, 0
        while time.monotonic() < deadline:
            shown = self.icons()
            if last is None or not same(shown, last):
                last, since = shown, time.monotonic()
            right = (len(shown) == count and (like is None or same(shown, self.seen[like]))
                     and not any(same(shown, self.seen[other]) for other in unlike))
            if right and time.monotonic() - since > 0.7:
                self.seen[name] = shown
                print(f"  {name}: ok", flush=True)
                return shown
            time.sleep(0.03)
        self.seen[f"{name} (wrong)"] = last
        raise AssertionError(f"{name}: {len(last)} icons, expected {count}"
                             + (f" like {like}" if like else "") + (f" unlike {unlike}" if unlike else ""))

    def expect_blinking(self, name, index, lit, seconds=2.6):
        """Checks that icon `index` alternates every half second between the look `lit` and one with less
        ink, while the others rest."""
        changes, hidden, state = [], None, None
        deadline = time.monotonic() + 5
        while state is None and time.monotonic() < deadline:
            # There is no icon for a moment while one connection takes over from another.
            state = True if same(self.icons()[index:index + 1], [lit]) else None
        assert state, f"{name}: the icon never showed its dots"
        # Each change happened between the start of the capture before it and the end of its own.
        earlier = time.monotonic()
        end = earlier + seconds
        while time.monotonic() < end:
            started = time.monotonic()
            shown = self.icons()[index]
            now_lit = same([shown], [lit])
            if not now_lit:
                hidden = hidden or shown
                assert same([shown], [hidden]), f"{name}: a third look"
            if now_lit != state:
                changes.append((earlier, time.monotonic()))
                state = now_lit
            earlier = started
        assert len(changes) >= 4, f"{name}: only {len(changes)} changes in {seconds} s"
        # One rhythm of half seconds has to fit all of them, give or take two frames.
        earliest = max(after - BLINK * number for number, (after, _) in enumerate(changes))
        latest = min(before - BLINK * number for number, (_, before) in enumerate(changes))
        spans = [(round(after - changes[0][0], 2), round(before - changes[0][0], 2)) for after, before in changes]
        assert earliest <= latest + 0.034, f"{name}: no rhythm of {BLINK} s fits {spans}"
        ink = lambda icon: sum(icon.convert("L").tobytes())
        assert ink(hidden) / hidden.width < ink(lit) / lit.width or hidden.width < lit.width, f"{name}: no dots hidden"
        self.seen[f"{name}, dots hidden"] = [hidden]
        print(f"  {name}: {len(changes)} changes in a rhythm of {BLINK} s", flush=True)

    def save(self):
        """One row per state, enlarged."""
        from PIL import ImageDraw

        rows = [(name, shown) for name, shown in self.seen.items() if shown]
        sheet = Image.new("RGB", (900, 100 * len(rows) + 10), "#101828")
        draw = ImageDraw.Draw(sheet)
        for row, (name, shown) in enumerate(rows):
            x, y = 10, row * 100 + 5
            for icon in shown:
                large = icon.crop((0, 8, icon.width, icon.height - 8)).resize(
                    (icon.width * 3, (icon.height - 16) * 3), Image.Resampling.NEAREST)
                sheet.paste(large, (x, y))
                x += large.width + 24
            draw.text((560, y + 35), name, fill="white")
        sheet.save(self.sheet)


def check_wired(taskbar, services, internet):
    taskbar.expect("no connection", 1)
    services.device(WIFI, 2)
    taskbar.expect("no connection, Wi-Fi hardware", 1, like="no connection")
    services.connect(ETHERNET)
    shown = taskbar.expect("wired", 1, unlike=["no connection"])
    assert not is_grey(shown[0]), "it is in use"

    # Found out by the next regular check, and later that it is over.
    internet.answers(False)
    taskbar.expect("wired, offline", 1, unlike=["wired"], timeout=INTERVAL + TIMEOUT + 4)
    internet.login_page(True)
    taskbar.expect("wired, login page", 1, unlike=["wired", "wired, offline"], timeout=INTERVAL + TIMEOUT + 4)
    internet.login_page(False)
    internet.answers(True)
    taskbar.expect("wired again", 1, like="wired", timeout=INTERVAL + TIMEOUT + 4)

    # NetworkManager's own finding counts at once when its check is on, even while servers answer.
    services.manager(connectivity=2, checks=True)
    taskbar.expect("wired, login page by NetworkManager", 1, like="wired, login page", timeout=3)
    services.manager(connectivity=4, checks=True)
    taskbar.expect("wired after the login", 1, like="wired", timeout=3)
    services.manager()


def check_wifi(taskbar, services, internet):
    services.connect(WIFI, state=ACTIVATING, strength=90, primary=False)
    taskbar.expect("wired, Wi-Fi connecting", 1, like="wired")
    services.connect(WIFI, strength=90)
    shown = taskbar.expect("both, wired in use", 2)
    assert same(shown[:1], taskbar.seen["wired"], ELSEWHERE) and is_grey(shown[1]), "only Wi-Fi is grey"
    services.prefer(WIFI)
    shown = taskbar.expect("both, Wi-Fi in use", 2, unlike=["both, wired in use"])
    assert is_grey(shown[0]) and not is_grey(shown[1]), "only the wired icon is grey"
    services.disconnect(ETHERNET)
    for bars, strength in ((3, 90), (2, 50), (1, 20)):
        services.strength(strength)
        others = [f"Wi-Fi {other}" for other in range(bars + 1, 4)]
        shown = taskbar.expect(f"Wi-Fi {bars}", 1, unlike=["no connection", "wired", *others])
        assert not is_grey(shown[0]), "it is in use"
    looks = [f"Wi-Fi {bars}" for bars in (1, 2, 3)]
    for what, page in (("offline", False), ("login page", True)):
        internet.answers(False)
        internet.login_page(page)
        # A new connection is checked at once.
        services.connect(WIFI, strength=20)
        for bars, strength in ((1, 20), (2, 50), (3, 90)):
            services.strength(strength)
            name = f"Wi-Fi {bars}, {what}"
            taskbar.expect(name, 1, unlike=["no connection", *looks], timeout=INTERVAL + TIMEOUT + 4)
            looks.append(name)
    internet.login_page(False)
    services.disconnect(WIFI)
    taskbar.expect("disconnected", 1, like="no connection")
    services.connect(WIFI, strength=90)


def configure(compositor, extra=""):
    """Writes shell.toml in one step, as an editor would."""
    path = Path(compositor.env["XDG_CONFIG_HOME"]) / "floaters" / "shell.toml"
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(".new")
    temporary.write_text(f"schema_version = 1\n{extra}")
    temporary.replace(path)


def check_blinking(taskbar, services, internet, compositor):
    """Nothing answers, and a long timeout leaves time to watch."""
    internet.answers(False)
    configure(compositor, "[network]\ncheck_timeout = 60\n")
    taskbar.expect_blinking("Wi-Fi, checking", 0, taskbar.seen["Wi-Fi 3"][0])
    services.disconnect(WIFI)
    services.connect(ETHERNET)
    taskbar.expect_blinking("wired, checking", 0, taskbar.seen["wired"][0])
    # The check ends as soon as a server answers.
    internet.answers(True)
    taskbar.expect("wired after a long check", 1, like="wired", timeout=3)


def check_hotspot(taskbar, services):
    services.connect(WIFI, state=ACTIVATING, profile="hotspot", primary=False)
    services.put(WIFI, f"{NM}.Device.Wireless", ActiveAccessPoint=("o", "/"), Mode=("u", 2))
    services.connections += 1
    deadline = time.monotonic() + 5
    while len(taskbar.icons()) != 2 and time.monotonic() < deadline:
        time.sleep(0.05)
    services.activated(WIFI)
    active = taskbar.expect("hotspot", 2)
    assert not is_grey(active[0]), "the hotspot is on"
    # Its icon fades out first, or that would pass for a part of the blinking.
    services.disconnect(WIFI)
    taskbar.expect("hotspot, stopped", 1, like="wired")
    services.connect(WIFI, state=ACTIVATING, profile="hotspot", primary=False)
    taskbar.expect_blinking("hotspot, starting", 0, active[0])
    # Starting the access point's DHCP server fails.
    services.end(WIFI, state=120, reason=18)
    taskbar.expect("hotspot, failed", 2, unlike=["hotspot"])
    services.connect(WIFI, profile="hotspot", primary=False)
    taskbar.expect("hotspot, started again", 2, like="hotspot")
    # Turned off by the user.
    services.end(WIFI, state=110, reason=39)
    taskbar.expect("hotspot, turned off", 1, like="wired")
    services.connect(WIFI, profile="hotspot", primary=False)
    taskbar.expect("hotspot, on again", 2, like="hotspot")
    # The radio is blocked while it runs.
    services.end(WIFI, state=20, reason=0, after=20)
    taskbar.expect("hotspot, blocked", 2, like="hotspot, failed")
    services.connect(WIFI, profile="hotspot", primary=False)
    services.disconnect(ETHERNET)
    offline = taskbar.expect("hotspot without internet access", 2, unlike=["hotspot", "hotspot, failed"])
    assert same(offline[:1], active[:1]), "a hotspot without internet access is no problem of its own"
    services.connect(ETHERNET)
    services.end(WIFI, state=110, reason=39)
    taskbar.expect("hotspot, off", 1, like="wired")


def check_bluetooth(taskbar, services):
    services.run(BLUEZ)
    services.bluetooth("/org/bluez/hci0", "Adapter1", Powered=("b", False))
    taskbar.expect("Bluetooth off", 2)
    services.bluetooth("/org/bluez/hci0", "Adapter1", Powered=("b", True))
    taskbar.expect("Bluetooth on", 2, unlike=["Bluetooth off"])
    for number in (1, 2):
        services.bluetooth(f"/org/bluez/hci0/dev_{number}", "Device1", Connected=("b", False))
    services.bluetooth("/org/bluez/hci0/dev_1", "Device1", Connected=("b", True))
    taskbar.expect("Bluetooth connected", 2, unlike=["Bluetooth off", "Bluetooth on"])
    services.bluetooth("/org/bluez/hci0/dev_2", "Device1", Connected=("b", True))
    services.bluetooth("/org/bluez/hci0/dev_1", "Device1", Connected=("b", False))
    taskbar.expect("another Bluetooth device connected", 2, like="Bluetooth connected")
    services.bluetooth("/org/bluez/hci0/dev_2", "Device1", Connected=("b", False))
    taskbar.expect("Bluetooth disconnected", 2, like="Bluetooth on")
    services.run(NM, up=False)
    taskbar.expect("without NetworkManager", 1)
    services.run(NM)
    taskbar.expect("NetworkManager is back", 2, like="Bluetooth on")
    services.tell(do="remove", service=BLUEZ, path="/org/bluez/hci0")
    taskbar.expect("without a Bluetooth adapter", 1, like="wired")


def check_servers(internet, compositor):
    asked = {server for _, server in internet.requests}
    assert asked <= set(SERVERS) and len(asked) >= 3, f"asked only {asked}"
    configure(compositor, f'[network]\ncheck_servers = ["9.9.9.9"]\ncheck_interval = {INTERVAL}\n')
    time.sleep(1.5)
    start = len(internet.requests)
    time.sleep(INTERVAL * 2 + 1)
    requests = internet.requests[start:]
    assert {server for _, server in requests} == {"9.9.9.9"}, requests
    times = [at for at, _ in requests]
    gaps = [round(b - a, 2) for a, b in zip(times, times[1:])]
    assert gaps and all(INTERVAL - 0.3 < gap < INTERVAL + 0.6 for gap in gaps), gaps
    print(f"  servers: asked {len(asked)} of {len(SERVERS)}, then only the configured one every {gaps} s", flush=True)


def check_compact(taskbar, compositor):
    configure(compositor, "[experimental]\ncompact_taskbar = true\n")
    compositor.wait_for(
        lambda: any(layer["namespace"] == "floaters-taskbar" and layer["geometry"][3] == 32
                    for layer in compositor.snapshot()["layers"]), "compact taskbar")
    taskbar.height = 32
    taskbar.expect("compact", 2)


def lit(before, after):
    """The first and last column that differ between two images of the bar's end, left of the clock."""
    width, height = before.size
    changed = [x for x in range(width - 100)
               if differs(before.crop((x, 0, x + 1, height)), after.crop((x, 0, x + 1, height)), tolerance=2)]
    return (changed[0], changed[-1]) if changed else None


def check_sections(taskbar, compositor, battery, artifacts):
    """The sound icons are one control, and the connections with the battery another beside it."""
    # High enough that no part of the pointer reaches the bar.
    compositor.test_input({"type": "motion", "x": 600.0, "y": 100.0})
    battery.set(True, 85, 2)
    sound = Sound(compositor.runtime, compositor.env, artifacts)
    try:
        # The microphone, the speaker, Bluetooth, the network, and the battery with its percentage.
        deadline = time.monotonic() + 10
        while len(spans(taskbar.end())) < 5 and time.monotonic() < deadline:
            time.sleep(0.1)
        time.sleep(0.5)
        rest = taskbar.end()
        found = spans(rest)
        assert len(found) >= 5, f"icons at {found}"
        screen_width, screen_height = compositor.capture("Headless-1", "sections.png").size
        left = screen_width - rest.width

        def hover(first, last):
            """Where the bar lights up with the pointer between two icons, and that middle."""
            middle = left + (found[first][0] + found[last][1]) / 2
            compositor.test_input({"type": "motion", "x": middle, "y": screen_height - taskbar.height / 2})
            # Longer than the highlight's fade and the tooltip's delay.
            time.sleep(1.2)
            return lit(rest, taskbar.end()), middle

        def panel():
            return any(layer["namespace"] == "floaters-sound" for layer in compositor.snapshot()["layers"])

        system, middle = hover(2, len(found) - 1)
        compositor.capture("Headless-1", "sections-system.png")
        compositor.click(middle, screen_height - taskbar.height / 2)
        time.sleep(0.5)
        assert not panel(), "the connections and the battery open no sound panel"
        audio, middle = hover(0, 1)
        compositor.capture("Headless-1", "sections-sound.png")
        assert audio and audio[0] < found[0][0] and found[1][1] < audio[1] < found[2][0], (audio, found)
        assert system and found[1][1] < system[0] < found[2][0] and found[-1][1] < system[1], (system, found)
        assert audio[1] < system[0], f"the highlights {audio} and {system} overlap"
        compositor.click(middle, screen_height - taskbar.height / 2)
        compositor.wait_for(panel, "the sound icons open the sound panel")
        print(f"  sections: sound lights up {audio}, the rest {system}", flush=True)
    finally:
        sound.close()


def run(binaries, artifacts):
    internet = Internet()
    runtime = Path(tempfile.mkdtemp(prefix="fn-", dir=f"/run/user/{os.getuid()}"))
    system_env = dict(os.environ)
    (artifacts / "system").mkdir(exist_ok=True)
    system_bus = start_private_bus(artifacts / "system", runtime, system_env)
    address = system_env["DBUS_SESSION_BUS_ADDRESS"]
    services = compositor = taskbar = battery = None
    try:
        battery = Battery(artifacts, address)
        battery.set(False, 0, 0)
        services = Services(artifacts, address)
        services.manager()
        services.device(ETHERNET, 1)
        services.run(NM)
        settings = artifacts / "home" / "config" / "floaters" / "shell.toml"
        settings.parent.mkdir(parents=True, exist_ok=True)
        settings.write_text(
            f"schema_version = 1\n[network]\ncheck_interval = {INTERVAL}\ncheck_timeout = {TIMEOUT}\n")
        compositor = Compositor(binaries, artifacts, ("--shell",), outputs=(OUTPUT,),
                                env={"DBUS_SYSTEM_BUS_ADDRESS": address})
        compositor.wait_for(lambda: ("floaters-taskbar", 1) in compositor.shell_layers(), "taskbar", 20)
        compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
        taskbar = Taskbar(compositor, artifacts)
        check_wired(taskbar, services, internet)
        check_wifi(taskbar, services, internet)
        check_blinking(taskbar, services, internet, compositor)
        check_hotspot(taskbar, services)
        check_bluetooth(taskbar, services)
        check_servers(internet, compositor)
        services.bluetooth("/org/bluez/hci0", "Adapter1", Powered=("b", True))
        check_sections(taskbar, compositor, battery, artifacts)
        battery.set(False, 0, 0)
        compositor.key(KEY_ESC)
        compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
        check_compact(taskbar, compositor)
    finally:
        if taskbar:
            taskbar.save()
        if compositor:
            compositor.close()
        if battery:
            battery.close()
        for process in (services and services.process, system_bus):
            if process and process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=5)
        if services:
            services.log.close()
        runtime.joinpath("bus").unlink(missing_ok=True)
        runtime.rmdir()
    logs.check(artifacts)


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    arguments.require(parser, "unshare", "ip", "dbus-broker-launch", *PROGRAMS)
    if INSIDE not in os.environ:
        os.environ[INSIDE] = "1"
        os.execvp("unshare", ["unshare", "--user", "--map-current-user", "--keep-caps", "--net", sys.executable,
                              "-I", *sys.argv])
    binaries = arguments.binaries(args)
    arguments.require_binaries(parser, args, "floaters", "floaters-shell")
    artifacts = arguments.artifacts(args, "floaters-network-")
    run(binaries, artifacts)
    print(f"network smoke passed; artifacts in {artifacts}")


if __name__ == "__main__":
    main()
