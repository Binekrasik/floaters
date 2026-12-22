#!/usr/bin/env python3
"""Check window dragging, hover isolation and X11 client pointer coordinates in Cage."""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time

from PIL import Image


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

HOVER_CLIENT = '''
import gi
import sys
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk
window = Gtk.Window(title=sys.argv[1])
window.set_default_size(440, 260)
window.connect("destroy", Gtk.main_quit)
area = Gtk.EventBox()
area.add(Gtk.Label(label="Hover must reach this window only when it is visible"))
window.add(area)
area.add_events(Gdk.EventMask.POINTER_MOTION_MASK | Gdk.EventMask.ENTER_NOTIFY_MASK |
                Gdk.EventMask.LEAVE_NOTIFY_MASK | Gdk.EventMask.BUTTON_PRESS_MASK)
for signal, name in [("motion-notify-event", "motion"), ("enter-notify-event", "enter"),
                     ("leave-notify-event", "leave"), ("button-press-event", "press")]:
    area.connect(signal, lambda widget, event, name=name: print("hover " + name, flush=True))
window.show_all()
Gtk.main()
'''


def check_hover(session, client_path, artifacts):
    hover_path = artifacts / "hover-client.py"
    hover_path.write_text(HOVER_CLIENT)
    for background in ["x11", "wayland"]:
        title = "Floaters hover background " + background
        environment = dict(GDK_BACKEND=background)
        if background == "wayland":
            environment["WAYLAND_DEBUG"] = "client"
        session.launch("hover-" + background, ["/usr/bin/python3", str(hover_path), title],
                       environment)
        window = session.wait_for(lambda: next((window for window in session.snapshot()["windows"]
                                                if window["title"] == title), None), title)
        background_id = window["id"]
        session.window_id = background_id
        session.action("maximize")
        hover_log = artifacts / f"hover-{background}.log"

        def hover_events(offset):
            events = hover_log.read_text()[offset:]
            if background == "wayland":
                # GTK can omit GDK motion after a focus change; Wayland tracing records every delivered event.
                names = re.findall(r"wl_pointer#\d+\.(enter|motion)\(", events)
                if re.search(r"wl_pointer#\d+\.button\(\d+,\s*\d+,\s*272,\s*1\)", events):
                    names.append("press")
                return names
            return re.findall(r"^hover (\w+)$", events, re.MULTILINE)

        def wait_for_hover(event, offset):
            session.wait_for(lambda: event in hover_events(offset),
                             background + " background " + event)

        def expose_background():
            offset = len(hover_log.read_text())
            session.motion(20, 100)
            session.wait_for(lambda: set(hover_events(offset)) & {"enter", "motion"},
                             background + " background pointer focus")
            offset = len(hover_log.read_text())
            session.motion(21, 100)
            wait_for_hover("motion", offset)

        def check_occlusion(name, start, end, resize=False):
            expose_background()
            offset = len(hover_log.read_text())
            session.motion(*start)
            before = session.window()["geometry"]
            session.button(True)
            for step in range(1, 7):
                session.motion(*(a + (b - a) * step / 6 for a, b in zip(start, end)))
                time.sleep(0.05)
            during = session.window()["geometry"]
            session.button(False)
            time.sleep(0.15)
            events = hover_events(offset)
            assert "enter" not in events and "motion" not in events, f"{name}: {events}"
            assert during != before, f"{name}: geometry did not change"
            if resize:
                assert during[2:] == [before[2] + 20, before[3] + 20], f"{name}: {during}"
            else:
                assert during[:2] != before[:2] and during[2:] == before[2:], f"{name}: {during}"
            assert session.window()["geometry"] == during, f"{name}: release changed geometry"
            expose_background()
            offset = len(hover_log.read_text())
            session.click(5, 100)
            wait_for_hover("press", offset)
            print(f"hover isolated: {name}", flush=True)

        for backend, decoration in [("x11", "server"), ("x11", "custom"), ("wayland", "custom")]:
            name = f"{backend}-{decoration}-over-{background}"
            title = "Floaters hover foreground " + name
            session.launch(name, ["/usr/bin/python3", str(client_path), title, decoration],
                           dict(GDK_BACKEND=backend))
            window = session.wait_for(lambda: next((window for window in session.snapshot()["windows"]
                                                    if window["title"] == title), None), title)
            session.window_id = window["id"]
            session.action("activate")
            time.sleep(0.15)
            x, y, width, _ = session.window()["geometry"]
            start = (x + width // 2, y + 20)
            check_occlusion(name + " move", start, (start[0] + 60, start[1] + 60))
            session.action("activate")
            if decoration == "server":
                x, y, _, _ = session.window()["geometry"]
                check_occlusion(name + " border resize", (x + 1, y + 1), (x - 19, y - 19), resize=True)
            session.action("close")
            session.wait_for(lambda: all(window["id"] != session.window_id for window in session.snapshot()["windows"]),
                             "hover foreground close")
        session.window_id = background_id
        session.action("close")
        session.wait_for(lambda: all(window["id"] != background_id for window in session.snapshot()["windows"]),
                         "hover background close")


def check_offscreen(session, name, client_log):
    original = session.window()["geometry"]
    _, _, output_width, output_height = session.snapshot()["outputs"][0]["geometry"]
    width, height = original[2:]

    def move_to(target_x, target_y):
        x, y, _, _ = session.window()["geometry"]
        start = (x + width // 2, y + 24)
        session.motion(*start)
        time.sleep(0.1)
        session.button(True)
        for step in range(1, 7):
            session.motion(start[0] + (target_x - x) * step / 6,
                           start[1] + (target_y - y) * step / 6)
            time.sleep(0.03)
        expected = [target_x, target_y, width, height]
        session.wait_for(lambda: session.window()["geometry"] == expected, name + " offscreen move")
        session.button(False)
        time.sleep(0.2)
        assert session.window()["geometry"] == expected, (name, expected, session.window())
        assert session.window()["placement"] == "floating", (name, session.window())

    for x, y in [(20 - width // 2, 100), (output_width - 20 - width // 2, 100),
                 (original[0], -4), (original[0], output_height - 44)]:
        move_to(x, y)
        move_to(*original[:2])

    move_to(20 - width // 2, 100)
    x, y, _, _ = session.window()["geometry"]
    start = (20, y + 100)
    log_offset = len(client_log.read_text())
    session.motion(*start)
    session.button(True)
    session.wait_for(lambda: "resize begin" in client_log.read_text()[log_offset:], name + " offscreen resize request")
    for target in [(output_width - 1, output_height - 1), (output_width + 200, output_height + 200),
                   (output_width - 41, output_height - 41)]:
        session.motion(*target)
        cursor_x = min(target[0], output_width - 1)
        cursor_y = min(target[1], output_height - 1)
        expected = [x, y, width + cursor_x - start[0], height + cursor_y - start[1]]
        session.wait_for(lambda: session.window()["geometry"] == expected,
                         f"{name} offscreen resize with cursor at {target}: {expected}")
    session.button(False)
    time.sleep(0.2)
    assert session.window()["geometry"] == expected, (name, expected, session.window())
    assert expected[2] > output_width and expected[1] + expected[3] > output_height
    print(f"{name}: offscreen movement, resizing and viewport cursor limit passed", flush=True)


def check_constrained_title_click(session, name, placement):
    before = session.window()["geometry"]
    x, y = before[0] + before[2] // 2, before[1] + 8
    session.motion(x, y)
    session.button(True)
    for point in [(x, y), (x + 3, y + 2)]:
        session.motion(*point)
        time.sleep(0.15)
        window = session.window()
        assert window["geometry"] == before and window["placement"] == placement, (
            name, placement, "title click or jitter changed placement", window)
    session.button(False)
    time.sleep(0.15)
    window = session.window()
    assert window["geometry"] == before and window["placement"] == placement, (
        name, placement, "title click release changed placement", window)
    print(f"{name}: {placement} title click and jitter preserve placement", flush=True)
    time.sleep(0.4)


def check_tile_drag(session, name):
    before = session.window()["geometry"]
    x, y = before[0] + before[2] // 2, before[1] + 20
    session.motion(x, y)
    session.button(True)
    for step in range(1, 7):
        session.motion(x + step * 10, y + step * 10)
        time.sleep(0.03)
    session.button(False)
    session.wait_for_animations()
    window = session.window()
    assert window["geometry"] == before and window["placement"] == "snapped", (
        name, "a tile dropped at home left its tile", window)
    print(f"{name}: a tile dropped at home returns to it", flush=True)
    session.action("restore")
    session.wait_for_animations()


def check_title_double_click(session, name):
    floating = session.window()["geometry"]
    for placement in ["maximized", "floating"]:
        before = session.window()["geometry"]
        x, y = before[0] + before[2] // 2, before[1] + 16
        session.click(x, y)
        time.sleep(0.08)
        session.click(x, y)
        session.wait_for(lambda: session.window()["placement"] == placement,
                         f"{name} title double-click to {placement}")
        session.wait_for_animations()
        time.sleep(0.45)
    assert session.window()["geometry"] == floating, (name, "double-click restore geometry", session.window())
    print(f"{name}: title double-click maximizes and restores", flush=True)


def check_tiling_preview(session, name, artifacts):
    output = session.snapshot()["outputs"][0]
    _, _, width, height = output["geometry"]
    work = output["work_area"]

    def capture(label):
        filename = f"{name}-preview-{label}"
        session.capture(filename)
        with Image.open(artifacts / f"{filename}.png") as frame:
            return frame.convert("RGB")

    def highlighted(pixel):
        # The preview's 36% gray tint covers the uniform background at 22% over a
        # blurred backdrop or 32% without blur; blurring a uniform color leaves it unchanged.
        return any(all(abs(channel - (base * (1 - alpha) + 255 * 0.36 * alpha)) <= 4
                       for channel, base in zip(pixel, background))
                   for alpha in (0.22, 0.32))

    baseline = capture("baseline")
    x, y, w, _ = session.window()["geometry"]
    client_pixel = baseline.getpixel((x + w - 30, y + 100))
    background = baseline.getpixel((width - 10, 80))
    start = (x + w // 2, y + 20)
    session.motion(*start)
    session.button(True)
    for step in range(1, 5):
        session.motion(start[0] + (2 - start[0]) * step / 4,
                       start[1] + (height // 2 - start[1]) * step / 4)
        time.sleep(0.03)
    frame = capture("left")
    assert highlighted(frame.getpixel((width // 4, 80))), (name, "left zone missing")
    assert frame.getpixel((width * 3 // 4, 80)) == background, (name, "left zone exceeds its bounds")
    x, y, w, _ = session.window()["geometry"]
    assert frame.getpixel((x + w - 30, y + 100)) == client_pixel, (name, "preview covers the window")
    assert session.window()["placement"] == "floating", (name, "hover snapped before release")

    for label, pointer, sample in [
        ("right", (width - 2, height // 2), (width * 3 // 4, 80)),
        ("top-left", (2, 2), (width // 2 - 16, height // 4)),
        ("top-right", (width - 2, 2), (width // 2 + 16, height // 4)),
        ("bottom-left", (2, height - 2), (width // 2 - 16, height * 3 // 4)),
        ("bottom-right", (width - 2, height - 2), (width // 2 + 16, height * 3 // 4)),
        ("maximize", (width // 2, 2), (40, height // 2)),
    ]:
        session.motion(*pointer)
        frame = capture(label)
        assert highlighted(frame.getpixel(sample)), (name, label, "zone missing")

    session.motion(width // 2, height // 2)
    frame = capture("retracted")
    assert frame.getpixel((40, height // 2)) == background, (name, "preview survived retraction")
    session.motion(2, height // 2)
    frame = capture("reentered")
    assert highlighted(frame.getpixel((width // 4, 80))), (name, "zone did not reactivate")
    session.button(False)
    session.wait_for_animations()
    assert session.window()["geometry"] == [work[0], work[1], max(1, work[2] // 2), work[3]]
    session.action("restore")
    session.wait_for_animations()
    x, y, w, _ = session.window()["geometry"]
    start = (max(30, x + w // 2), y + 20)
    session.motion(*start)
    session.button(True)
    for step in range(1, 5):
        session.motion(start[0] + (width // 2 - start[0]) * step / 4,
                       start[1] + (height // 2 - start[1]) * step / 4)
        time.sleep(0.03)
    session.button(False)
    frame = capture("released")
    assert frame.getpixel((40, height // 2)) == background, (name, "preview survived release")
    assert session.window()["placement"] == "floating"
    print(f"{name}: tiling preview, window stacking, retraction, reentry and drop passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "Xwayland", "grim", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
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
            session.wait_for_animations()
            check_title_double_click(session, name)
            check_tiling_preview(session, name, artifacts)
            window = session.window()
            client_log = artifacts / f"{name}.log"
            for placement, action in [("floating", None), ("maximized", "maximize"), ("snapped", "snap_left")]:
                if action:
                    session.action(action)
                    session.wait_for_animations()
                    check_constrained_title_click(session, name, placement)
                if placement == "snapped":
                    check_tile_drag(session, name)
                    continue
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
                pointer_during = json.loads(samples[-1]) if samples else None
                session.button(False)
                time.sleep(0.15)
                samples = re.findall(r"pointer (\[.*\])", client_log.read_text())
                pointer_after = json.loads(samples[-1]) if samples else None
                after = session.window()
                result = dict(backend=name, placement=placement, before=before, during=during["geometry"],
                              after=after["geometry"], pointer_during=pointer_during, pointer_after=pointer_after)
                print(json.dumps(result), flush=True)
                if during["geometry"][:2] == before[:2]:
                    failures.append(f"{name} {placement} header did not move")
                if during["geometry"][2:] != window["geometry"][2:]:
                    failures.append(f"{name} {placement} drag did not retain floating size")
                expected_origin = [round(x - (x - before[0]) * window["geometry"][2] / before[2]) + 60,
                                   before[1] + 60]
                if during["geometry"][:2] != expected_origin:
                    failures.append(f"{name} {placement} drag lost its title-bar anchor: {during['geometry']}")
                if after["geometry"] != during["geometry"] or after["placement"] != "floating":
                    failures.append(f"{name} {placement} drag did not end in floating placement")
                if pointer_during is not None and pointer_during[:2] == [x + 60, y + 60]:
                    failures.append(f"{name} {placement} pointer updated to drag endpoint while dragging: {pointer_during}")
                if backend == "x11" and decoration == "custom" and pointer_after[:2] != [x + 60, y + 60]:
                    failures.append(f"X11 pointer after release is {pointer_after[:2]}, expected {[x + 60, y + 60]}")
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
            check_offscreen(session, name, client_log)
            session.action("close")
            session.wait_for(lambda: all(window["id"] != session.window_id for window in session.snapshot()["windows"]),
                             "client close")
        check_hover(session, client_path, artifacts)
        log = compositor_log.read_text()
        assert not re.search(r"Validation Error|VUID-|panicked at", log), "compositor validation error or panic"
        assert not failures, "; ".join(failures)
        print(f"PASS: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
