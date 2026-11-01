#!/usr/bin/env python3
"""Check client decorations and X11 pointer coordinates while moving windows in Cage."""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time


CLIENT = '''
import gi
import json
import sys
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GLib, Gtk
window = Gtk.Window(title=sys.argv[1])
window.set_default_size(440, 260)
window.connect("destroy", Gtk.main_quit)
if sys.argv[2] == "custom":
    header = Gtk.HeaderBar(title=sys.argv[1], show_close_button=True)
    window.set_titlebar(header)
layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(layout)
resize = Gtk.EventBox()
resize.add(Gtk.Label(label="Drag here to resize"))
layout.pack_start(resize, True, True, 0)
def begin_resize(widget, event):
    window.begin_resize_drag(Gdk.WindowEdge.SOUTH_EAST, event.button,
                             int(event.x_root), int(event.y_root), event.time)
    print("resize begin", flush=True)
    return True
resize.connect("button-press-event", begin_resize)
button = Gtk.Button(label="Click after dragging")
button.connect("clicked", lambda button: print("clicked", flush=True))
layout.pack_end(button, False, False, 0)
window.show_all()
pointer = Gdk.Display.get_default().get_default_seat().get_pointer()
def report():
    _, x, y = pointer.get_position()
    _, local_x, local_y, mask = window.get_window().get_device_position(pointer)
    print("pointer " + json.dumps([x, y, local_x, local_y]), flush=True)
    return True
GLib.timeout_add(50, report)
Gtk.main()
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "Xwayland", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-window-drag-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    client_path = artifacts / "client.py"
    client_path.write_text(CLIENT)
    session = smoke.Session(repository, artifacts)
    profile = "release" if args.release else "debug"
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input"], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        compositor_log = artifacts / "compositor.log"
        match = session.wait_for(lambda: re.search(r"Xwayland ready.*?:(\d+)", compositor_log.read_text()),
                                 "Xwayland readiness")
        session.env["DISPLAY"] = ":" + match.group(1)
        failures = []
        for backend, decoration in [("wayland", "custom"), ("x11", "custom"), ("x11", "server")]:
            name = backend + "-" + decoration
            title = "Floaters header " + name
            session.launch(name, ["/usr/bin/python3", str(client_path), title, decoration], dict(GDK_BACKEND=backend))
            window = session.wait_for(lambda: next((window for window in session.snapshot()["windows"]
                                                    if window["title"] == title), None), title)
            session.window_id = window["id"]
            session.action("activate")
            client_log = artifacts / f"{name}.log"
            for placement, action in [("floating", None), ("maximized", "maximize"), ("snapped", "snap_left")]:
                if action:
                    session.action(action)
                    time.sleep(0.2)
                before = session.window()["geometry"]
                x, y = before[0] + before[2] // 2, before[1] + 20
                session.motion(x, y)
                session.button(True)
                for step in range(1, 7):
                    session.motion(x + step * 10, y + step * 10)
                    time.sleep(0.05)
                during = session.window()
                time.sleep(0.15)
                samples = re.findall(r"pointer (\[.*\])", client_log.read_text())
                pointer = json.loads(samples[-1]) if samples else None
                session.button(False)
                after = session.window()
                result = dict(backend=name, placement=placement, before=before, during=during["geometry"],
                              after=after["geometry"], pointer=pointer, expected_pointer=[x + 60, y + 60])
                print(json.dumps(result), flush=True)
                if during["geometry"][:2] == before[:2]:
                    failures.append(f"{name} {placement} header did not move")
                if during["geometry"][2:] != window["geometry"][2:]:
                    failures.append(f"{name} {placement} drag did not retain floating size")
                if after["geometry"] != during["geometry"] or after["placement"] != "floating":
                    failures.append(f"{name} {placement} drag did not end in floating placement")
                if backend == "x11" and pointer[:2] != [x + 60, y + 60]:
                    failures.append(f"X11 pointer is {pointer[:2]}, expected {[x + 60, y + 60]}")
            before = session.window()["geometry"]
            x, y = before[0] + 50, before[1] + 100
            session.motion(x, y)
            session.button(True)
            session.wait_for(lambda: "resize begin" in client_log.read_text(), "client resize request")
            session.motion(x + 40, y - 30)
            session.wait_for(lambda: session.window()["geometry"][2:] == [before[2] + 40, before[3] - 30],
                             "interactive resize geometry")
            session.button(False)
            time.sleep(0.15)
            geometry = session.window()["geometry"]
            session.click(geometry[0] + geometry[2] // 2, geometry[1] + geometry[3] - 18)
            session.wait_for(lambda: "clicked" in client_log.read_text(), "pointer input after dragging")
            session.action("close")
            session.wait_for(lambda: all(window["id"] != session.window_id for window in session.snapshot()["windows"]),
                             "client close")
        log = compositor_log.read_text()
        assert not re.search(r"Validation Error|VUID-|panicked at", log), "compositor validation error or panic"
        assert not failures, "; ".join(failures)
        print(f"PASS: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
