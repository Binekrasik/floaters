#!/usr/bin/env python3
"""Check X11 launching, GLX, input, menus and clipboard in an isolated Cage session."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from PIL import Image

CLIENT = '''
import gi
import json
import os
import sys
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GLib, Gtk
name = sys.argv[1]
print("display " + os.environ.get("DISPLAY", "missing"), flush=True)
window = Gtk.Window(title=name)
window.set_default_size(440, 220)
window.connect("destroy", Gtk.main_quit)
layout = Gtk.Fixed()
window.add(layout)
entry = Gtk.Entry()
entry.set_size_request(400, 36)
layout.put(entry, 20, 20)
entry.connect("changed", lambda entry: print("entry " + entry.get_text(), flush=True))
clipboard = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
def copy(button):
    clipboard.set_text("clipboard-" + name, -1)
    print("copied", flush=True)
def paste(button):
    print("paste requested", flush=True)
    clipboard.request_text(lambda clipboard, text, data: print("paste " + str(text), flush=True), None)
menu = Gtk.Menu()
item = Gtk.MenuItem(label="Select X11 menu item")
menu.append(item)
item.connect("activate", lambda item: print("menu activated", flush=True))
css = Gtk.CssProvider()
css.load_from_data(b"menu, menuitem { background: #ff00ff; color: #000000; }")
Gtk.StyleContext.add_provider_for_screen(Gdk.Screen.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
def popup(button):
    menu.show_all()
    menu.popup_at_widget(button, Gdk.Gravity.SOUTH_WEST, Gdk.Gravity.NORTH_WEST, None)
    def report():
        origin = menu.get_window().get_origin()
        size = menu.get_window().get_geometry()
        print("menu " + json.dumps([origin[-2], origin[-1], size.width, size.height]), flush=True)
        return False
    GLib.timeout_add(150, report)
for label, x, handler in [("Menu", 20, popup), ("Copy", 160, copy), ("Paste", 300, paste)]:
    button = Gtk.Button(label=label)
    button.set_size_request(110, 36)
    button.connect("clicked", handler)
    layout.put(button, x, 80)
def client_command(window, event):
    if event.keyval == Gdk.KEY_F6:
        window.fullscreen()
    elif event.keyval == Gdk.KEY_F7:
        window.unfullscreen()
    elif event.keyval == Gdk.KEY_F8:
        window.hide()
        GLib.timeout_add(200, lambda: (window.show_all(), False)[1])
    return False
window.connect("key-press-event", client_command)
window.show_all()
display = Gdk.Display.get_default()
areas = [display.get_monitor(i).get_workarea() for i in range(display.get_n_monitors())]
print("workareas " + json.dumps([[a.x, a.y, a.width, a.height] for a in areas]), flush=True)
Gtk.main()
'''

# An override-redirect window with no transient parent, as Steam's notification toasts are.
TOAST = '''
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk
toast = Gtk.Window(type=Gtk.WindowType.POPUP)
toast.set_default_size(240, 90)
toast.move(60, 60)
css = Gtk.CssProvider()
css.load_from_data(b"window { background: #00ffff; }")
Gtk.StyleContext.add_provider_for_screen(Gdk.Screen.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
toast.connect("map-event", lambda *_: print("toast mapped", flush=True))
toast.show_all()
Gtk.main()
'''


def check_startup_failure(smoke, repository, artifacts, profile, client_path, native_env):
    artifacts.mkdir()
    fake_bin = artifacts / "bin"
    fake_bin.mkdir()
    executable = fake_bin / "Xwayland"
    executable.write_text("#!/bin/sh\nexit 1\n")
    executable.chmod(0o755)
    session = smoke.Session(repository, artifacts)
    try:
        process = session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                     "--wayland", "--socket", "wayland-floaters-test", "--test-input"],
                     native_env | dict(PATH=str(fake_bin) + os.pathsep + os.environ["PATH"]))
        session.wait_for(lambda: session.snapshot(), "IPC after Xwayland startup failure")
        session.wait_for(lambda: "Xwayland failed during startup" in (artifacts / "compositor.log").read_text(),
                         "Xwayland startup failure handling")
        session.launch("wayland-client", ["/usr/bin/python3", str(client_path), "Wayland after Xwayland failure"])
        session.wait_for(lambda: len(session.snapshot()["windows"]) == 1, "Wayland client after Xwayland startup failure")
        for key in [29, 56, 111]:
            session.input("key", code=key, pressed=True)
        assert process.wait(timeout=10) == 0
        assert "panicked at" not in (artifacts / "compositor.log").read_text()
    finally:
        session.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--chromium", action="store_true", help="Also launch Chromium with its X11 backend and an isolated profile")
    args = parser.parse_args()
    for tool in ["cage", "grim", "Xwayland", "glxinfo", "glxgears", "gio", "xprop", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-xwayland-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    client_path = artifacts / "client.py"
    client_path.write_text(CLIENT)
    toast_path = artifacts / "toast.py"
    toast_path.write_text(TOAST)
    applications = artifacts / "data" / "applications"
    applications.mkdir(parents=True)
    (applications / "floaters-x11-test.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=X11 smoke app\nKeywords=xwsmoke;\n"
        f'Exec=env GDK_BACKEND=x11 /usr/bin/python3 "{client_path}" "Floaters X11 test"\n')
    session = smoke.Session(repository, artifacts)
    profile = "release" if args.release else "debug"
    session.env["RUST_LOG"] = "info,smithay::xwayland::xwm=debug,smithay::wayland::selection=trace"
    session.env["XDG_DATA_HOME"] = str(artifacts / "data")
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        compositor = session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input", "--shell"], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        log_path = artifacts / "compositor.log"
        match = session.wait_for(lambda: re.search(r"Xwayland ready.*?:(\d+)", log_path.read_text()), "Xwayland readiness")
        display = ":" + match.group(1)
        session.env["DISPLAY"] = display
        session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar")
        bar = session.layer("floaters-taskbar")["geometry"]
        session.click(32, bar[1] + 22)
        session.wait_for(lambda: session.layer("floaters-launcher"), "launcher")
        for key in [45, 17, 31, 50, 24, 37, 18]:
            session.combination(key)
        session.combination(28)
        def window_named(title):
            return next((window for window in session.snapshot()["windows"] if window["title"] == title), None)
        x11 = session.wait_for(lambda: window_named("Floaters X11 test"), "X11 app from desktop entry")
        session.window_id = x11["id"]
        session.wait_for(lambda: "display " + display in log_path.read_text(), "launcher DISPLAY inheritance")
        assert x11["app_id"], "X11 WM_CLASS missing from snapshot"
        work_areas = [output["work_area"] for output in session.snapshot()["outputs"]]
        assert work_areas[0][3] < session.snapshot()["outputs"][0]["geometry"][3], "taskbar reserves no space"
        gdk_match = session.wait_for(lambda: re.search(r"workareas (\[.*\])", log_path.read_text()), "GDK work areas")
        assert json.loads(gdk_match.group(1)) == work_areas, (gdk_match.group(1), work_areas)
        root = subprocess.run(["xprop", "-root", "_NET_WORKAREA"], env=os.environ | dict(DISPLAY=display),
                              capture_output=True, text=True, check=True).stdout
        assert [int(value) for value in root.split("=")[1].split(",")] == work_areas[0], root
        session.launch("wayland-client", ["/usr/bin/python3", str(client_path), "Floaters Wayland test"])
        wayland = session.wait_for(lambda: window_named("Floaters Wayland test"), "Wayland clipboard peer")
        def activate(window_id):
            session.request(dict(type="action", action="activate", window=window_id))
            session.wait_for(lambda: session.snapshot()["focused"] == window_id, "keyboard focus")
            time.sleep(0.1)
        def client_click(window_id, x, y):
            activate(window_id)
            geometry = next(window["geometry"] for window in session.snapshot()["windows"] if window["id"] == window_id)
            session.click(geometry[0] + x, geometry[1] + 32 + y)
        client_click(x11["id"], 50, 36)
        session.combination(30)
        session.wait_for(lambda: "entry a" in log_path.read_text(), "X11 keyboard input")
        client_click(wayland["id"], 200, 98)
        session.wait_for(lambda: "copied" in (artifacts / "wayland-client.log").read_text(), "Wayland clipboard copy")
        client_click(x11["id"], 350, 98)
        session.wait_for(lambda: "paste clipboard-Floaters Wayland test" in log_path.read_text(), "Wayland to X11 clipboard")
        client_click(x11["id"], 200, 98)
        client_click(wayland["id"], 350, 98)
        session.wait_for(lambda: "paste clipboard-Floaters X11 test" in (artifacts / "wayland-client.log").read_text(), "X11 to Wayland clipboard")
        client_click(x11["id"], 60, 98)
        menu_match = session.wait_for(lambda: re.search(r"menu (\[.*\])", log_path.read_text()), "X11 menu mapping")
        menu = json.loads(menu_match.group(1))
        session.capture("x11-menu")
        with Image.open(artifacts / "x11-menu.png").convert("RGB") as screenshot:
            magenta = sum(1 for r, g, b in screenshot.get_flattened_data() if r > 240 and g < 15 and b > 240)
        assert magenta > 500, "X11 override-redirect menu was not rendered"
        session.click(menu[0] + menu[2] / 2, menu[1] + menu[3] / 2)
        session.wait_for(lambda: "menu activated" in log_path.read_text(), "X11 menu pointer input")
        session.combination(64)
        session.wait_for(lambda: session.window()["placement"] == "fullscreen", "X11 client fullscreen request")
        session.combination(65)
        session.wait_for(lambda: session.window()["placement"] == "floating", "X11 client fullscreen restore")
        for action, placement in [("maximize", "maximized"), ("fullscreen", "fullscreen"), ("fullscreen", "maximized"), ("restore", "floating")]:
            session.action(action)
            assert session.window()["placement"] == placement
        session.wait_for_animations()
        before = session.window()["geometry"]
        session.motion(before[0] + before[2] - 2, before[1] + before[3] - 2)
        session.button(True)
        session.motion(before[0] + before[2] + 60, before[1] + before[3] + 40)
        session.button(False)
        assert session.window()["geometry"][2] > before[2]
        session.action("minimize")
        assert session.window()["minimized"]
        def toast_pixels(name):
            session.capture(name)
            with Image.open(artifacts / f"{name}.png").convert("RGB") as screenshot:
                return sum(1 for r, g, b in screenshot.get_flattened_data() if r < 15 and g > 240 and b > 240)
        toast = session.launch("x11-toast", ["/usr/bin/python3", str(toast_path)], dict(GDK_BACKEND="x11"))
        session.wait_for(lambda: "toast mapped" in (artifacts / "x11-toast.log").read_text(), "X11 toast mapping")
        session.wait_for(lambda: toast_pixels("x11-toast-minimized") > 10000,
                         "X11 toast drawn while every X11 window is minimized")
        session.action("activate")
        assert not session.window()["minimized"]
        session.combination(29, 125, 106)
        assert session.snapshot()["workspace"] == 1
        session.wait_for(lambda: toast_pixels("x11-workspace-empty") > 10000, "X11 toast drawn on another workspace")
        toast.terminate()
        toast.wait(timeout=5)
        session.combination(29, 125, 105)
        activate(x11["id"])
        session.combination(66)
        previous_id = x11["id"]
        def remapped_window():
            window = window_named("Floaters X11 test")
            return window if window and window["id"] != previous_id else None
        x11 = session.wait_for(remapped_window, "X11 unmap and remap")
        session.window_id = x11["id"]
        info = subprocess.run(["glxinfo", "-B"], env=session.env, text=True, capture_output=True, timeout=15, check=True)
        (artifacts / "glxinfo.log").write_text(info.stdout + info.stderr)
        assert "direct rendering: Yes" in info.stdout
        assert "Accelerated: yes" in info.stdout
        assert "Initialized glamor GL provider" in log_path.read_text()
        gears = session.launch("glxgears", ["glxgears"], dict(GDK_BACKEND="x11"))
        gear_window = session.wait_for(lambda: window_named("glxgears"), "GLX window")
        activate(gear_window["id"])
        session.capture("glxgears")
        with Image.open(artifacts / "glxgears.png").convert("RGB") as screenshot:
            colors = sum(1 for r, g, b in screenshot.get_flattened_data() if max(r, g, b) > 100 and min(r, g, b) < 40 and max(r, g, b) - min(r, g, b) > 90)
        assert colors > 1000, "GLX window has no rendered gears"
        assert gears.poll() is None
        session.action("close")
        session.wait_for(lambda: not window_named("Floaters X11 test"), "X11 close")
        if args.chromium:
            browser = shutil.which("chromium-browser") or shutil.which("chromium")
            assert browser, "Chromium executable is required for --chromium"
            session.launch("chromium", [browser, "--ozone-platform=x11", "--no-first-run", "--no-default-browser-check",
                           "--disable-background-networking", "--disable-extensions", "--user-data-dir=" + str(artifacts / "chromium"), "about:blank"])
            browser_window = session.wait_for(lambda: next((window for window in session.snapshot()["windows"]
                                              if "chromium" in window["app_id"].lower()), None), "Chromium X11 window")
            activate(browser_window["id"])
            session.capture("chromium-x11")
            session.request(dict(type="action", action="close", window=browser_window["id"]))
            session.wait_for(lambda: all(window["id"] != browser_window["id"] for window in session.snapshot()["windows"]), "Chromium close")
        pending = [compositor.pid]
        xwayland_pid = None
        while pending:
            pid = pending.pop()
            if Path(f"/proc/{pid}/comm").read_text().strip() == "Xwayland":
                xwayland_pid = pid
                break
            pending.extend(int(child) for child in Path(f"/proc/{pid}/task/{pid}/children").read_text().split())
        assert xwayland_pid is not None
        os.kill(xwayland_pid, signal.SIGTERM)
        session.wait_for(lambda: len(session.snapshot()["windows"]) == 1, "Xwayland disconnect cleanup")
        activate(wayland["id"])
        assert window_named("Floaters Wayland test"), "Wayland peer disappeared with Xwayland"
        for key in [29, 56, 111]:
            session.input("key", code=key, pressed=True)
        assert compositor.wait(timeout=10) == 0
        for path in artifacts.glob("*.log"):
            log = path.read_text(errors="replace")
            assert not re.search(r"Validation Error|VUID-|panicked at|Xwayland failed", log), path
    except Exception:
        if session.processes and session.processes[0].poll() is None:
            try:
                session.capture("failure")
            except (OSError, subprocess.SubprocessError):
                pass
        raise
    finally:
        session.close()

    check_startup_failure(smoke, repository, artifacts / "startup-failure", profile, client_path, native_env)
    print(f"PASS X11 desktop launch, keyboard, menus, parentless toasts, clipboard both ways, window controls, remapping, accelerated GLX, Xwayland failure cleanup and shutdown. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
