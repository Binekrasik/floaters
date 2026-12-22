#!/usr/bin/env python3
"""Check the shell's notification area on an isolated headless Cage display and private D-Bus.

Three StatusNotifierItems in solid colours register with the shell's watcher. The test finds
them by colour in screenshots and checks pinning from settings, the chevron's drawer, clicks,
the items' own menus, a check row that leaves its menu open, unpinning from a menu, dragging an icon from the drawer onto the
taskbar and that one item's many icon updates leave the other icons alone.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib

from PIL import Image

KEY_HOME = 102
KEY_END = 107
KEY_UP = 103
KEY_ENTER = 28


# A StatusNotifierItem with a one-colour icon and a two-row dbusmenu, logging what it is asked.
ITEM = """
import sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib
key, rgb = sys.argv[1], bytes.fromhex(sys.argv[2])
ITEM_XML = '''<node><interface name="org.kde.StatusNotifierItem">
<property name="Category" type="s" access="read"/><property name="Id" type="s" access="read"/>
<property name="Title" type="s" access="read"/><property name="Status" type="s" access="read"/>
<property name="IconName" type="s" access="read"/><property name="IconPixmap" type="a(iiay)" access="read"/>
<property name="ToolTip" type="(sa(iiay)ss)" access="read"/><property name="Menu" type="o" access="read"/>
<property name="ItemIsMenu" type="b" access="read"/>
<method name="Activate"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
<method name="SecondaryActivate"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
<method name="ContextMenu"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
<method name="Scroll"><arg type="i" direction="in"/><arg type="s" direction="in"/></method>
</interface></node>'''
MENU_XML = '''<node><interface name="com.canonical.dbusmenu">
<method name="GetLayout"><arg type="i" direction="in"/><arg type="i" direction="in"/><arg type="as" direction="in"/>
<arg type="u" direction="out"/><arg type="(ia{sv}av)" direction="out"/></method>
<method name="AboutToShow"><arg type="i" direction="in"/><arg type="b" direction="out"/></method>
<method name="Event"><arg type="i" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="in"/><arg type="u" direction="in"/></method>
</interface></node>'''
pixels = bytes([255]) + rgb
side = 24
properties = {
    "Category": GLib.Variant("s", "ApplicationStatus"),
    "Id": GLib.Variant("s", key),
    "Title": GLib.Variant("s", key.title()),
    "Status": GLib.Variant("s", "Active"),
    "IconName": GLib.Variant("s", ""),
    "IconPixmap": GLib.Variant("a(iiay)", [(side, side, pixels * side * side)]),
    "ToolTip": GLib.Variant("(sa(iiay)ss)", ("", [], key.title(), "")),
    "Menu": GLib.Variant("o", "/Menu"),
    "ItemIsMenu": GLib.Variant("b", False),
}
def row(id, label, **extra):
    properties = {"label": GLib.Variant("s", label), **extra}
    return GLib.Variant("(ia{sv}av)", (id, properties, []))
def call(connection, sender, path, interface, method, args, invocation):
    print(f"{key} {method} {args.unpack()}", flush=True)
    if method == "GetLayout":
        layout = (0, {"children-display": GLib.Variant("s", "submenu")}, [
            row(1, "_First " + key),
            row(2, "Second"),
            row(3, "Check", **{"toggle-type": GLib.Variant("s", "checkmark"), "toggle-state": GLib.Variant("i", 0)}),
        ])
        invocation.return_value(GLib.Variant("(u(ia{sv}av))", (1, layout)))
    elif method == "AboutToShow":
        invocation.return_value(GLib.Variant("(b)", (False,)))
    else:
        invocation.return_value(None)
def get(connection, sender, path, interface, name):
    return properties.get(name)
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
name = f"org.kde.StatusNotifierItem-{key}-1"
bus.register_object("/StatusNotifierItem", Gio.DBusNodeInfo.new_for_xml(ITEM_XML).interfaces[0], call, get, None)
bus.register_object("/Menu", Gio.DBusNodeInfo.new_for_xml(MENU_XML).interfaces[0], call, None, None)
Gio.bus_own_name_on_connection(bus, name, Gio.BusNameOwnerFlags.NONE, None, None)
def register():
    try:
        bus.call_sync("org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher",
                      "RegisterStatusNotifierItem", GLib.Variant("(s)", (name,)), None, Gio.DBusCallFlags.NONE, 1000, None)
        print(f"{key} registered", flush=True)
        return False
    except GLib.Error as error:
        print(f"{key} waiting: {error.message}", flush=True)
        return True
GLib.timeout_add(200, register)
GLib.MainLoop().run()
"""

# Two items with named icons: "still" never signals, "churn" changes its icon name 600 times, more
# than the shell caches, and deletes older files as it goes.
CHURN = r"""
import struct, sys, zlib
from pathlib import Path
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib
root = Path(sys.argv[1])
root.mkdir()
ITEM_XML = '''<node><interface name="org.kde.StatusNotifierItem">
<property name="Id" type="s" access="read"/><property name="Title" type="s" access="read"/>
<property name="Status" type="s" access="read"/><property name="IconName" type="s" access="read"/>
<property name="IconThemePath" type="s" access="read"/><signal name="NewIcon"/>
</interface></node>'''
def png(name, rgb):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    rows = (b"\0" + bytes(rgb) * 32) * 32
    (root / f"{name}.png").write_bytes(
        b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 32, 32, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))
class Item:
    def __init__(self, key, icon):
        self.key, self.icon = key, icon
        self.bus = Gio.DBusConnection.new_for_address_sync(
            Gio.dbus_address_get_for_bus_sync(Gio.BusType.SESSION),
            Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)
        self.bus.register_object("/StatusNotifierItem", Gio.DBusNodeInfo.new_for_xml(ITEM_XML).interfaces[0],
                                 None, self.get, None)
        self.bus.call_sync("org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher",
                           "RegisterStatusNotifierItem", GLib.Variant("(s)", (self.bus.get_unique_name(),)), None,
                           Gio.DBusCallFlags.NONE, 1000, None)
    def get(self, connection, sender, path, interface, name):
        return GLib.Variant("s", {"Id": self.key, "Title": self.key, "Status": "Active", "IconName": self.icon,
                                  "IconThemePath": str(root)}[name])
png("still", (255, 128, 0))
png("status_0", (0, 0, 255))
still, churn = Item("still", "still"), Item("churn", "status_0")
count = 0
def update():
    global count
    count += 1
    png(f"status_{count}", (0, 255, 0) if count == 600 else (0, 0, 255))
    churn.icon = f"status_{count}"
    churn.bus.emit_signal(None, "/StatusNotifierItem", "org.kde.StatusNotifierItem", "NewIcon", None)
    (root / f"status_{count - 20}.png").unlink(missing_ok=True)
    if count == 600:
        print("churn done", flush=True)
    return count < 600
def start():
    GLib.timeout_add(25, update)
    return False
GLib.timeout_add(1000, start)
GLib.MainLoop().run()
"""

CHURN_COLORS = {"still": (255, 128, 0), "last": (0, 255, 0)}
COLORS = {"alpha": (255, 0, 255), "beta": (0, 255, 255), "gamma": (255, 255, 0)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim", "/usr/bin/dbus-broker-launch", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-tray-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    (artifacts / "item.py").write_text(ITEM)
    (artifacts / "churn.py").write_text(CHURN)
    config = artifacts / "config" / "floaters"
    config.mkdir(parents=True)
    (config / "shell.toml").write_text('schema_version = 1\n\n[tray]\npins = ["alpha"]\n')
    session = smoke.Session(repository, artifacts)
    profile = "release" if args.release else "debug"
    session.env["XDG_CONFIG_HOME"] = str(artifacts / "config")
    session.env["XDG_DATA_HOME"] = str(artifacts / "data")
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input", "--no-xwayland",
                       "--shell"], native_env)
        bar = session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar")["geometry"]
        width, top, height = bar[2], bar[1], bar[3]
        bar_y = top + height // 2
        for key, rgb in COLORS.items():
            session.launch(f"item-{key}", ["/usr/bin/python3", str(artifacts / "item.py"), key,
                                           "%02x%02x%02x" % rgb])
            session.wait_for(lambda key=key: f"{key} registered" in (artifacts / f"item-{key}.log").read_text(),
                             f"{key} registering with the shell's watcher")

        def find(name, rgb, region):
            """The centre of the pixels of colour `rgb` inside `region`, or None."""
            session.capture(name)
            with Image.open(artifacts / f"{name}.png").convert("RGB") as shot:
                left, upper, right, lower = region
                xs, ys = [], []
                for y in range(upper, lower):
                    for x in range(left, right):
                        r, g, b = shot.getpixel((x, y))
                        if abs(r - rgb[0]) < 24 and abs(g - rgb[1]) < 24 and abs(b - rgb[2]) < 24:
                            xs.append(x)
                            ys.append(y)
            if len(xs) < 100:
                return None
            return (sum(xs) // len(xs), sum(ys) // len(ys))

        def tray_settings():
            return tomllib.loads(session.read_settings()).get("tray", {})

        taskbar = (0, top, width, top + height)
        alpha = session.wait_for(lambda: find("tray-pinned", COLORS["alpha"], taskbar), "the pinned icon on the taskbar")
        assert find("tray-pinned", COLORS["beta"], taskbar) is None, "an unpinned icon is on the taskbar"
        # The chevron sits just before the pinned icons.
        chevron = (alpha[0] - 28, bar_y)
        session.click(*chevron)
        drawer = session.wait_for(lambda: session.layers_named("floaters-menu"), "the drawer opening")[0]["geometry"]
        assert drawer[1] + drawer[3] <= top, drawer
        region = (drawer[0], drawer[1], drawer[0] + drawer[2], drawer[1] + drawer[3])
        beta = session.wait_for(lambda: find("tray-drawer", COLORS["beta"], region), "beta in the drawer")
        gamma = session.wait_for(lambda: find("tray-drawer", COLORS["gamma"], region), "gamma in the drawer")

        # Right-clicking an icon in the drawer opens its menu above the drawer without covering it.
        session.click(*beta, code=273)
        session.wait_for(lambda: len(session.layers_named("floaters-menu")) == 2, "beta's menu above the drawer")
        assert find("tray-drawer-with-menu", COLORS["beta"], region), "beta's menu covered the tray drawer"
        assert find("tray-drawer-with-menu", COLORS["gamma"], region), "beta's menu covered gamma in the tray drawer"
        # Clicking gamma in the drawer closes beta's menu and activates gamma.
        session.click(*gamma)
        session.wait_for(lambda: "gamma Activate" in (artifacts / "item-gamma.log").read_text(), "clicking gamma while beta's menu was open")
        session.wait_for(lambda: not session.layers_named("floaters-menu"), "activation closing the menu and drawer")

        # Reopen drawer and check direct activation on beta.
        session.click(*chevron)
        drawer = session.wait_for(lambda: session.layers_named("floaters-menu"), "reopening drawer")[0]["geometry"]
        region = (drawer[0], drawer[1], drawer[0] + drawer[2], drawer[1] + drawer[3])
        beta = session.wait_for(lambda: find("tray-drawer-beta", COLORS["beta"], region), "beta in reopened drawer")
        session.click(*beta)
        session.wait_for(lambda: "beta Activate" in (artifacts / "item-beta.log").read_text(), "a click activating beta")
        session.wait_for(lambda: not session.layers_named("floaters-menu"), "activation closing the drawer")

        # The pinned icon's menu: the item's rows, then Unpin.
        session.click(*alpha, code=273)
        session.wait_for(lambda: session.layers_named("floaters-menu"), "alpha's menu")
        session.wait_for(lambda: "alpha GetLayout" in (artifacts / "item-alpha.log").read_text(), "the menu layout read")
        session.capture("tray-menu")
        session.combination(KEY_HOME)
        session.combination(KEY_ENTER)
        session.wait_for(lambda: "alpha Event (1, 'clicked'" in (artifacts / "item-alpha.log").read_text(),
                         "the first menu row reaching the item")
        session.click(*alpha, code=273)
        session.wait_for(lambda: session.layers_named("floaters-menu"), "alpha's menu again")
        time.sleep(0.4)
        # A check row flips in place and leaves the menu open.
        session.combination(KEY_END)
        session.combination(KEY_UP)
        session.combination(KEY_ENTER)
        session.wait_for(lambda: "alpha Event (3, 'clicked'" in (artifacts / "item-alpha.log").read_text(),
                         "the check row reaching the item")
        time.sleep(0.4)
        assert session.layers_named("floaters-menu"), "flipping a check row closed the menu"
        session.combination(KEY_END)
        session.combination(KEY_ENTER)
        session.wait_for(lambda: tray_settings().get("pins") == [], "unpinning alpha")
        session.wait_for(lambda: find("tray-unpinned", COLORS["alpha"], taskbar) is None, "alpha leaving the taskbar")

        # Drag gamma out of the drawer across the screen (icon follows cursor everywhere) onto the taskbar.
        # With nothing pinned the chevron sits right before the clock, where alpha was.
        chevron_x = alpha[0]
        session.click(chevron_x, bar_y)
        session.wait_for(lambda: session.layers_named("floaters-menu"), "the drawer opening again")
        drawer = session.layers_named("floaters-menu")[0]["geometry"]
        region = (drawer[0], drawer[1], drawer[0] + drawer[2], drawer[1] + drawer[3])
        gamma = session.wait_for(lambda: find("tray-drawer-again", COLORS["gamma"], region), "gamma in the drawer")
        session.motion(*gamma)
        session.button(True)
        # First drag out to open desktop to verify the drag icon follows the cursor system-wide.
        mid = (width // 2, top // 2)
        for step in range(1, 6):
            session.motion(gamma[0] + (mid[0] - gamma[0]) * step // 5,
                           gamma[1] + (mid[1] - gamma[1]) * step // 5)
            time.sleep(0.02)
        drag_box = (mid[0] - 24, mid[1] - 24, mid[0] + 24, mid[1] + 24)
        drag_pos = session.wait_for(lambda: find("tray-drag-mid", COLORS["gamma"], drag_box),
                                    "gamma drag icon pinned to cursor outside drawer")
        assert abs(drag_pos[0] - mid[0]) <= 6 and abs(drag_pos[1] - mid[1]) <= 6, (drag_pos, mid)
        for step in range(1, 9):
            session.motion(mid[0] + (chevron_x - 40 - mid[0]) * step // 8,
                           mid[1] + (bar_y - mid[1]) * step // 8)
            time.sleep(0.02)
        session.button(False)
        session.wait_for(lambda: tray_settings().get("pins") == ["gamma"], "dropping gamma on the taskbar")
        session.motion(width // 2, top // 2)
        gamma_bar = session.wait_for(lambda: find("tray-dragged", COLORS["gamma"], taskbar), "gamma on the taskbar")

        # Holding a pinned icon on the taskbar must not close an already-open tray drawer.
        chevron_pinned = (gamma_bar[0] - 28, bar_y)
        if not session.layers_named("floaters-menu"):
            session.click(*chevron_pinned)
            session.wait_for(lambda: session.layers_named("floaters-menu"), "opening drawer before bar hold")
        session.motion(*gamma_bar)
        session.button(True)
        time.sleep(0.25)
        assert session.layers_named("floaters-menu"), "pressing a pinned taskbar icon closed the open drawer"
        session.button(False)
        session.wait_for(lambda: not session.layers_named("floaters-menu"), "clicking gamma closes drawer")

        # Dragging a pinned taskbar icon over the chevron expands the closed drawer, keeps the icon
        # centered on the cursor, and dropping in the drawer unpins it.
        session.motion(*gamma_bar)
        session.button(True)
        for step in range(1, 6):
            session.motion(gamma_bar[0] + (chevron_pinned[0] - gamma_bar[0]) * step // 5, bar_y)
            time.sleep(0.02)
        expanded = session.wait_for(lambda: session.layers_named("floaters-menu"),
                                    "drawer expanding on hover with dragged taskbar icon")[0]["geometry"]
        drop_target = (expanded[0] + expanded[2] // 2, expanded[1] + expanded[3] // 2)
        for step in range(1, 6):
            session.motion(chevron_pinned[0] + (drop_target[0] - chevron_pinned[0]) * step // 5,
                           bar_y + (drop_target[1] - bar_y) * step // 5)
            time.sleep(0.02)
        session.button(False)
        session.wait_for(lambda: tray_settings().get("pins") == [], "dropping gamma into expanded drawer to unpin")
        session.motion(width // 2, top // 2)
        session.wait_for(lambda: find("tray-re-unpinned", COLORS["gamma"], taskbar) is None,
                         "gamma leaving taskbar after drop in drawer")

        # An application that names every icon update differently, as Chromium's do, overflows the
        # shell's icon cache. The icons of items that never signal must survive that.
        session.launch("item-churn", ["/usr/bin/python3", str(artifacts / "churn.py"), str(artifacts / "churn")])
        session.wait_for(lambda: "churn done" in (artifacts / "item-churn.log").read_text(), "the icon updates", timeout=60)
        # The drop above left the drawer open.
        drawer = session.wait_for(lambda: session.layers_named("floaters-menu"), "the drawer after the updates")[0]["geometry"]
        region = (drawer[0], drawer[1], drawer[0] + drawer[2], drawer[1] + drawer[3])
        session.wait_for(lambda: find("tray-churned", CHURN_COLORS["last"], region), "the last update's icon")
        assert find("tray-churned", CHURN_COLORS["still"], region), "a quiet item lost its icon to another item's updates"

        for path in artifacts.glob("*.log"):
            log = path.read_text(errors="replace")
            assert "panicked at" not in log and "Validation Error" not in log, path
        print(f"PASS tray pins, drawer, activation, item menus, unpinning, dragging and icon updates. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
