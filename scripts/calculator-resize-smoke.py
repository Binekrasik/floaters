#!/usr/bin/env python3
"""Check GNOME Calculator mode changes and manual resizing in an isolated Cage display."""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time


FOCUS_CLIENT = '''
import gi
import sys
from pathlib import Path
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
window = Gtk.Window(title="Floaters focus interruption")
window.connect("map-event", lambda *args: Path(sys.argv[1]).touch())
window.show_all()
Gtk.main()
'''


def client_geometries(log):
    text = log.read_text()
    root = re.search(r"xdg_surface#(\d+)\.get_toplevel", text)
    if root is None:
        return []
    return [tuple(map(int, match)) for match in re.findall(
        rf"xdg_surface#{root[1]}\.set_window_geometry\((-?\d+), (-?\d+), (\d+), (\d+)\)", text)]


def wait_for_matching_geometry(session, log):
    def matches():
        geometries = client_geometries(log)
        return geometries and list(geometries[-1][2:]) == session.window()["geometry"][2:]
    session.wait_for(matches, "committed client size matching compositor geometry")


def check_mode(session, log, name, key):
    before = session.window()["geometry"]
    count = len(client_geometries(log))
    session.combination(29, 56, key)
    session.wait_for(lambda: len(client_geometries(log)) > count
                     and client_geometries(log)[-1][2] != before[2], name + " client resize")
    wait_for_matching_geometry(session, log)
    after = session.window()["geometry"]
    assert after[:2] == before[:2], (name, before, after)
    session.capture(name)
    print(json.dumps(dict(mode=name, client=client_geometries(log)[-1], policy=after)), flush=True)


def check_manual_resize(session, log, name):
    for edge in ["right", "left", "bottom-right"]:
        x, y, width, height = session.window()["geometry"]
        point = (x - 1 if edge == "left" else x + width + 1,
                 y + height + 1 if edge == "bottom-right" else y + height // 2)
        session.motion(*point)
        time.sleep(0.1)
        session.button(True)
        try:
            distances = [12, 24, 12, 0] if edge == "left" else [24, 48, 24, 0]
            for distance in distances:
                dx = -distance if edge == "left" else distance
                dy = distance // 3 if edge == "bottom-right" else 0
                session.motion(point[0] + dx, point[1] + dy)
                expected = [x + (dx if edge == "left" else 0), y, width + distance, height + dy]
                session.wait_for(lambda: session.window()["geometry"] == expected,
                                 f"{name} {edge} resize to {expected}")
                wait_for_matching_geometry(session, log)
        finally:
            session.button(False)
        wait_for_matching_geometry(session, log)
        assert session.window()["geometry"] == [x, y, width, height], (name, edge, session.window())
    print(name + ": manual edges and corner passed", flush=True)


def check_interrupted_resize(session, log):
    x, y, width, height = session.window()["geometry"]
    point = x + width + 1, y + height // 2
    session.motion(*point)
    time.sleep(0.1)
    session.button(True)
    session.motion(point[0] + 12, point[1])
    expected = [x, y, width + 12, height]
    session.wait_for(lambda: session.window()["geometry"] == expected, "resize before focus loss")
    wait_for_matching_geometry(session, log)
    marker = session.artifacts / "parent-focused"
    parent = session.launch("focus-client", ["/usr/bin/python3", "-c", FOCUS_CLIENT, str(marker)],
                            dict(WAYLAND_DISPLAY="wayland-floaters-parent"))
    try:
        session.wait_for(marker.exists, "parent window mapping")
        session.capture("focus-lost-during-resize")
        session.motion(point[0] + 40, point[1])
        time.sleep(0.15)
        assert session.window()["geometry"] == expected, session.window()
    finally:
        parent.terminate()
        parent.wait(timeout=5)
        session.button(False)
    session.capture("focus-restored-after-resize")
    check_manual_resize(session, log, "after-focus-loss")
    print("Interrupted resize stops and border control recovers", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--shell", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim", "gnome-calculator"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-calculator-resize-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    profile = "release" if args.release else "debug"
    try:
        environment = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            environment["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        binary = repository / "target" / profile / "floaters"
        session.launch("parent", ["cage", "--", str(binary), "--wayland", "--no-xwayland",
                       "--socket", "wayland-floaters-parent", "--test-input"], environment)
        def parent_request(command):
            return session.request(command, socket_name="wayland-floaters-parent")
        session.wait_for(lambda: parent_request(dict(type="snapshot")), "parent compositor IPC")
        session.launch("compositor", [str(binary), "--wayland", "--socket", "wayland-floaters-test",
                       "--test-input", *(["--shell"] if args.shell else [])],
                       dict(WAYLAND_DISPLAY="wayland-floaters-parent"))
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        parent_window = session.wait_for(lambda: next(iter(parent_request(dict(type="snapshot"))["snapshot"]["windows"]), None),
                                         "inner compositor window")
        parent_request(dict(type="action", action="fullscreen", window=parent_window["id"]))
        if args.shell:
            session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar reservation")
        session.launch("calculator", ["gnome-calculator"], dict(
            WAYLAND_DEBUG="client", GSETTINGS_BACKEND="memory", LC_ALL="C",
            DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(artifacts / "no-session-bus"),
            XDG_CONFIG_HOME=str(artifacts / "config"), XDG_CACHE_HOME=str(artifacts / "cache"),
            XDG_DATA_HOME=str(artifacts / "data")))
        window = session.wait_for(lambda: next((window for window in session.snapshot()["windows"]
                                               if window["app_id"] == "gnome-calculator"), None),
                                  "Calculator mapping")
        session.window_id = window["id"]
        log = artifacts / "calculator.log"
        wait_for_matching_geometry(session, log)
        x, y, width, height = session.window()["geometry"]
        work_area = next(output["work_area"] for output in session.snapshot()["outputs"]
                         if output["id"] == window["output"])
        target_y = work_area[1] + 4
        session.motion(x + 120, y + 23)
        time.sleep(0.1)
        session.button(True)
        session.motion(x + 120, target_y + 23)
        session.wait_for(lambda: session.window()["geometry"][1] == target_y, "room for resize borders")
        session.button(False)
        for index, (name, key) in enumerate([("programming", 25), ("basic", 48)] * 2):
            name = f"{index}-{name}"
            check_mode(session, log, name, key)
            check_manual_resize(session, log, name)
        check_interrupted_resize(session, log)
        (artifacts / "snapshot.json").write_text(json.dumps(session.snapshot(), indent=2))
        session.action("close")
        session.wait_for(lambda: not session.snapshot()["windows"], "Calculator close")
        for path in artifacts.glob("*.log"):
            assert not re.search(r"Validation Error|VUID-|panicked at", path.read_text()), path
        print(f"PASS: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
