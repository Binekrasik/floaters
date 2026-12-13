#!/usr/bin/env python3
"""Check the shell's notification area on an isolated headless Cage display and private D-Bus.

Three StatusNotifierItems in solid colours register with the shell's watcher. The test finds
them by colour in screenshots and checks pinning from settings, the chevron's drawer, clicks,
the items' own menus, unpinning from a menu and dragging an icon from the drawer onto the
taskbar.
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
KEY_ENTER = 28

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
def row(id, label):
    return GLib.Variant("(ia{sv}av)", (id, {"label": GLib.Variant("s", label)}, []))
def call(connection, sender, path, interface, method, args, invocation):
    print(f"{key} {method} {args.unpack()}", flush=True)
    if method == "GetLayout":
        layout = (0, {"children-display": GLib.Variant("s", "submenu")}, [row(1, "_First " + key), row(2, "Second")])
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

COLORS = {"alpha": (255, 0, 255), "beta": (0, 255, 255), "gamma": (255, 255, 0)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim", "/usr/bin/dbus-broker-launch", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-tray-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    (artifacts / "bus.conf").write_text(BUS_CONFIG)
    (artifacts / "bus.py").write_text(BUS_LAUNCHER)
    (artifacts / "item.py").write_text(ITEM)
    config = artifacts / "config" / "floaters"
    config.mkdir(parents=True)
    (config / "shell.toml").write_text('schema_version = 1\n\n[tray]\npins = ["alpha"]\n')
    session = smoke.Session(repository, artifacts)
    profile = "release" if args.release else "debug"
    bus_path = session.runtime / "bus"
    session.env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={bus_path}"
    session.env["XDG_CONFIG_HOME"] = str(artifacts / "config")
    session.env["XDG_DATA_HOME"] = str(artifacts / "data")
    try:
        session.launch("bus", ["/usr/bin/python3", "-I", str(artifacts / "bus.py"), str(bus_path),
                               str(artifacts / "bus.conf")])
        session.wait_for(lambda: bus_path.exists(), "private session bus")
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
        assert find("tray-drawer", COLORS["gamma"], region), "gamma is missing from the drawer"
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
        session.combination(KEY_END)
        session.combination(KEY_ENTER)
        session.wait_for(lambda: tray_settings().get("pins") == [], "unpinning alpha")
        session.wait_for(lambda: find("tray-unpinned", COLORS["alpha"], taskbar) is None, "alpha leaving the taskbar")

        # Drag gamma out of the drawer onto the taskbar.
        # With nothing pinned the chevron sits right before the clock, where alpha was.
        chevron_x = alpha[0]
        session.click(chevron_x, bar_y)
        session.wait_for(lambda: session.layers_named("floaters-menu"), "the drawer opening again")
        drawer = session.layers_named("floaters-menu")[0]["geometry"]
        region = (drawer[0], drawer[1], drawer[0] + drawer[2], drawer[1] + drawer[3])
        gamma = session.wait_for(lambda: find("tray-drawer-again", COLORS["gamma"], region), "gamma in the drawer")
        session.motion(*gamma)
        session.button(True)
        for step in range(1, 9):
            session.motion(gamma[0] + (chevron_x - 40 - gamma[0]) * step // 8,
                           gamma[1] + (bar_y - gamma[1]) * step // 8)
            time.sleep(0.02)
        session.button(False)
        session.wait_for(lambda: tray_settings().get("pins") == ["gamma"], "dropping gamma on the taskbar")
        session.motion(width // 2, top // 2)
        session.wait_for(lambda: find("tray-dragged", COLORS["gamma"], taskbar), "gamma on the taskbar")
        for path in artifacts.glob("*.log"):
            log = path.read_text(errors="replace")
            assert "panicked at" not in log and "Validation Error" not in log, path
        print(f"PASS tray pins, drawer, activation, item menus, unpinning and dragging. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
