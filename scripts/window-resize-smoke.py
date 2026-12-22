#!/usr/bin/env python3
"""Check resize geometry and cursor pixels for server, GTK and libadwaita decorations in Cage."""
import argparse
import importlib.util
from pathlib import Path
import re
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageChops


CLIENT = '''
import gi
import os
import sys
toolkit, title, fixed = sys.argv[1:]
gi.require_version("Gtk", "3.0" if toolkit == "gtk3" else "4.0")
if toolkit == "adw":
    gi.require_version("Adw", "1")
from gi.repository import Gtk
Gtk.init()
Gtk.Settings.get_default().set_property("gtk-cursor-theme-name", os.environ["XCURSOR_THEME"])
Gtk.Settings.get_default().set_property("gtk-cursor-theme-size", 24)
if toolkit == "gtk3":
    window = Gtk.Window(title=title)
    if "server" not in title:
        window.set_titlebar(Gtk.HeaderBar(title=title, show_close_button=True))
    button = Gtk.Button(label="Click after resizing")
    window.add(button)
    window.connect("destroy", Gtk.main_quit)
else:
    application = Gtk.Application(application_id="org.floaters.ResizeSmoke")
    application.register(None)
    if toolkit == "adw":
        from gi.repository import Adw
        Adw.init()
        window = Adw.ApplicationWindow(application=application, title=title)
        layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        layout.append(Adw.HeaderBar())
        button = Gtk.Button(label="Click after resizing", vexpand=True)
        layout.append(button)
        window.set_content(layout)
    else:
        window = Gtk.ApplicationWindow(application=application, title=title)
        window.set_titlebar(Gtk.HeaderBar())
        button = Gtk.Button(label="Click after resizing")
        window.set_child(button)
button.set_size_request(220, 140)
button.connect("clicked", lambda *args: print("clicked", flush=True))
window.set_default_size(440, 280)
window.set_resizable(fixed != "fixed")
if toolkit == "gtk3":
    window.show_all()
    Gtk.main()
else:
    application.connect("activate", lambda *args: window.present())
    application.run([])
'''

COLORS = {
    "default": 0xFF21C7E3,
    "grabbing": 0xFF7B51C7,
    "n-resize": 0xFFE32D51,
    "s-resize": 0xFF39E32D,
    "w-resize": 0xFFB32DE3,
    "e-resize": 0xFFE3C72D,
    "nw-resize": 0xFF2D51E3,
    "ne-resize": 0xFFE37B2D,
    "sw-resize": 0xFF2DE39B,
    "se-resize": 0xFFE32DB3,
}


def make_theme(artifacts):
    root = artifacts / "icons"
    theme = root / "FloatersResizeTest"
    cursors = theme / "cursors"
    cursors.mkdir(parents=True)
    (theme / "index.theme").write_text("[Icon Theme]\nName=FloatersResizeTest\nInherits=Adwaita\n")
    aliases = {
        "left_ptr": "default", "top_side": "n-resize", "bottom_side": "s-resize",
        "left_side": "w-resize", "right_side": "e-resize",
        "top_left_corner": "nw-resize", "top_right_corner": "ne-resize",
        "bottom_left_corner": "sw-resize", "bottom_right_corner": "se-resize",
        "nwse-resize": "se-resize", "nesw-resize": "ne-resize",
        "ns-resize": "s-resize", "ew-resize": "e-resize",
    }
    for name, color in COLORS.items():
        words = [16, 0x10000, 1, 0xFFFD0002, 24, 28,
                 36, 0xFFFD0002, 24, 1, 12, 12, 4, 4, 0] + [color] * 144
        (cursors / name).write_bytes(b"Xcur" + struct.pack(f"<{len(words)}I", *words))
    for alias, name in aliases.items():
        (cursors / alias).symlink_to(name)
    return dict(XCURSOR_PATH=f"{root}:/usr/share/icons:/usr/share/pixmaps",
                XCURSOR_THEME="FloatersResizeTest", XCURSOR_SIZE="24")


def cursor_pixel(session, name, point, expected):
    session.motion(*point)

    def cursor_presented():
        session.capture(name)
        with Image.open(session.artifacts / f"{name}.png") as image:
            pixel = image.convert("RGB").getpixel(point)
        return pixel if pixel in expected else None

    return session.wait_for(cursor_presented, name + " cursor presentation")


def rgb(color):
    return (color >> 16) & 255, (color >> 8) & 255, color & 255


def check_modifier_actions(session, name, fixed):
    def cursor_restored(point, label):
        owned = {rgb(color) for key, color in COLORS.items() if key != "default"}

        def restored():
            session.capture(label)
            with Image.open(session.artifacts / f"{label}.png") as image:
                return image.convert("RGB").getpixel(point) not in owned

        session.wait_for(restored, label + " client cursor restoration")

    original = session.window()["geometry"]
    x, y, width, height = original
    start = (x + width // 2, y + height // 2)
    session.motion(*start)
    session.input("key", code=125, pressed=True)
    session.button(True)
    target = (start[0] + 36, start[1] + 28)
    session.motion(*target)
    expected = [x + 36, y + 28, width, height]
    session.wait_for(lambda: session.window()["geometry"] == expected, name + " modifier move")
    cursor_pixel(session, name + "-modifier-move", target, {rgb(COLORS["grabbing"])})
    session.input("button", code=273, pressed=True)
    session.input("button", code=273, pressed=False)
    session.input("key", code=125, pressed=False)
    session.motion(*start)
    session.wait_for(lambda: session.window()["geometry"] == original,
                     name + " move continues after modifier and secondary release")
    cursor_pixel(session, name + "-modifier-move-before-release", start, {rgb(COLORS["grabbing"])})
    session.button(False)
    cursor_restored(start, name + "-modifier-move-released")

    for left, top, cursor in [(True, True, "nw-resize"), (False, True, "ne-resize"),
                              (True, False, "sw-resize"), (False, False, "se-resize")]:
        start = (x + width * (1 if left else 3) // 4,
                 y + height * (1 if top else 3) // 4)
        dx, dy = (-24 if left else 24), (-18 if top else 18)
        target = (start[0] + dx, start[1] + dy)
        session.motion(*start)
        session.input("key", code=126, pressed=True)
        session.input("button", code=273, pressed=True)
        session.motion(*target)
        expected = original if fixed else [x + (dx if left else 0), y + (dy if top else 0),
                                           width + 24, height + 18]
        session.wait_for(lambda: session.window()["geometry"] == expected,
                         name + " modifier " + cursor)
        cursor_pixel(session, name + "-modifier-" + cursor, target, {rgb(COLORS[cursor])})
        session.button(True)
        session.button(False)
        session.input("key", code=126, pressed=False)
        session.motion(*start)
        session.wait_for(lambda: session.window()["geometry"] == original,
                         name + " resize continues after modifier and secondary release")
        cursor_pixel(session, name + "-modifier-" + cursor + "-before-release", start,
                     {rgb(COLORS[cursor])})
        session.input("button", code=273, pressed=False)
        cursor_restored(start, name + "-modifier-" + cursor + "-released")

    if not fixed:
        start = (x + width // 2, y + 20)
        session.motion(*start)
        session.button(True)
        target = (start[0] + 24, start[1] + 24)
        for step in range(1, 7):
            session.motion(start[0] + step * 4, start[1] + step * 4)
            time.sleep(0.05)
        expected = [x + 24, y + 24, width, height]
        session.wait_for(lambda: session.window()["geometry"] == expected, name + " title-bar move")
        cursor_pixel(session, name + "-title-move", target, {rgb(COLORS["grabbing"])})
        session.motion(*start)
        session.wait_for(lambda: session.window()["geometry"] == original, name + " title-bar return")
        session.button(False)
    print(f"{name}: modifier move, four locked resize corners and grabbing cursor passed", flush=True)


CORNER = 10


def check_delayed_resize(session, process):
    x, y, width, height = session.window()["geometry"]
    point = (x + width - 2, y + height - 2)
    session.motion(*point)
    session.button(True)
    session.motion(point[0] - 160, point[1] - 120)
    session.button(False)
    width, height = width - 160, height - 120
    session.wait_for(lambda: session.window()["geometry"] == [x, y, width, height],
                     "room to grow the paused client's frame within the output")
    time.sleep(0.2)
    title_height = 34
    session.motion(1, 1)
    process.send_signal(signal.SIGSTOP)
    try:
        session.capture("delayed-original")
        with Image.open(session.artifacts / "delayed-original.png") as image:
            outline, desktop = (image.convert("RGB").getpixel((x + width + offset, y + title_height + 12))
                                for offset in (-1, 0))
            original = image.convert("RGB").crop((x, y + title_height, x + width, y + height))
        # The outline covers the window's outermost pixels and the bottom corners are rounded.
        # The client keeps a plain margin there, so rebuild those pixels from their neighbours.
        original.paste(original.crop((1, 0, 2, original.height)), (0, 0))
        original.paste(original.crop((original.width - 2, 0, original.width - 1, original.height)),
                       (original.width - 1, 0))
        margin_row = original.crop((0, original.height - CORNER - 1, original.width, original.height - CORNER))
        for row in range(original.height - CORNER, original.height):
            original.paste(margin_row, (0, row))
        for index, (dw, dh) in enumerate([(80, 60), (-80, -60), (80, -60), (-80, 60)]):
            current = session.window()["geometry"]
            point = (x + current[2] - 2, y + current[3] - 2)
            target_width, target_height = width + dw, height + dh
            session.motion(*point)
            session.button(True)
            session.motion(point[0] + target_width - current[2],
                           point[1] + target_height - current[3])
            session.button(False)
            session.wait_for(lambda: session.window()["geometry"] == [x, y, target_width, target_height],
                             "resize while the client is paused")
            name = f"delayed-resize-{index}"

            def presented_resize():
                session.capture(name)
                with Image.open(session.artifacts / f"{name}.png") as image:
                    image = image.convert("RGB")
                    edge = [image.getpixel((x + target_width + offset, y + title_height + 12))
                            for offset in (-1, 0)]
                    if all(max(abs(a - b) for a, b in zip(*pair)) <= 1
                           for pair in zip(edge, (outline, desktop))):
                        return image
                return None

            image = session.wait_for(presented_resize, "resized server border to be presented")
            actual = image.crop((x, y + title_height, x + target_width, y + target_height))
            expected = Image.new("RGB", actual.size)
            expected.paste(original, (0, 0))
            extra_width = target_width - original.width
            extra_height = actual.height - original.height
            if extra_width > 0:
                edge = original.crop((original.width - 1, 0, original.width, original.height))
                expected.paste(edge.resize((extra_width, original.height), Image.Resampling.NEAREST),
                               (original.width, 0))
            if extra_height > 0:
                edge = original.crop((0, original.height - 1, original.width, original.height))
                expected.paste(edge.resize((original.width, extra_height), Image.Resampling.NEAREST),
                               (0, original.height))
            if extra_width > 0 and extra_height > 0:
                expected.paste(original.getpixel((original.width - 1, original.height - 1)),
                               (original.width, original.height, expected.width, expected.height))
            # Captures vary by one step per channel; anything larger is a real difference.
            difference = ImageChops.difference(actual, expected).point(lambda value: 255 if value > 1 else 0)
            # The compositor cursor overlaps the bottom-right resize corner in the capture.
            difference.paste(0, (actual.width - 16, actual.height - 16, actual.width, actual.height))
            for box in [(0, 0, 1, actual.height), (actual.width - 1, 0, actual.width, actual.height),
                        (0, actual.height - 1, actual.width, actual.height),
                        (0, actual.height - CORNER, CORNER, actual.height)]:
                difference.paste(0, box)
            assert difference.getbbox() is None, (name, difference.getbbox())
        print("delayed client: native pixels, clipping and right/bottom/corner copies passed", flush=True)
    finally:
        process.send_signal(signal.SIGCONT)
    time.sleep(0.2)


def check_edges(session, name, client_decorated, margins, inset):
    for edge, horizontal, vertical in [
        ("nw", -1, -1), ("n", 0, -1), ("ne", 1, -1), ("w", -1, 0),
        ("e", 1, 0), ("sw", -1, 1), ("s", 0, 1), ("se", 1, 1),
    ]:
        before = session.window()["geometry"]
        x, y, width, height = before
        left, right, top, bottom = margins
        visible_x, visible_y = x + left, y + top
        visible_width, visible_height = width - left - right, height - top - bottom
        point = (visible_x + inset if horizontal < 0 else visible_x + visible_width - 1 - inset if horizontal else visible_x + visible_width // 2,
                 visible_y + inset if vertical < 0 else visible_y + visible_height - 1 - inset if vertical else visible_y + visible_height // 2)
        if client_decorated:
            expected_cursor = {rgb(color) for key, color in COLORS.items() if key.endswith("-resize")}
        else:
            expected_cursor = {rgb(COLORS[edge + "-resize"])}
        cursor_pixel(session, f"{name}-{edge}-hover", point, expected_cursor)
        session.button(True)
        delta = (-horizontal * 12, -vertical * 12)
        session.motion(point[0] + delta[0], point[1] + delta[1])
        expected = [x + (delta[0] if horizontal < 0 else 0), y + (delta[1] if vertical < 0 else 0),
                    width - abs(delta[0]), height - abs(delta[1])]
        session.wait_for(lambda: session.window()["geometry"] == expected, f"{name} {edge} resize {expected}")
        session.button(False)
        time.sleep(0.2)
        assert session.window()["geometry"] == expected, (name, edge, session.window())
        print(f"{name} {edge}: cursor and resize passed", flush=True)


def check_minimum(session, name, margins, inset):
    x, y, width, height = session.window()["geometry"]
    _, right, _, bottom = margins
    point = (x + width - right - 1 - inset, y + height - bottom - 1 - inset)
    session.motion(*point)
    time.sleep(0.1)
    session.button(True)
    session.motion(point[0] - width + 80, point[1] - height + 80)
    session.wait_for(lambda: session.window()["geometry"][2] < width, name + " minimum size")
    time.sleep(0.2)
    minimum = session.window()["geometry"]
    assert minimum[2] >= 220 and minimum[3] >= 140, (name, minimum)
    session.motion(point[0] - width + 60, point[1] - height + 60)
    time.sleep(0.2)
    assert session.window()["geometry"] == minimum, (name, minimum, session.window())
    session.button(False)


def check_taskbar(session, name, margins, inset):
    x, y, width, height = session.window()["geometry"]
    left, right, _, bottom = margins
    point = (x + left + (width - left - right) // 2, y + height - bottom - 1 - inset)
    work_area = next(output["work_area"] for output in session.snapshot()["outputs"]
                     if output["id"] == session.window()["output"])
    limit = work_area[1] + work_area[3]
    distance = limit - y - height
    session.motion(*point)
    time.sleep(0.1)
    session.button(True)
    for overshoot in [0, 8, 24, 40, 24, 8, 0, -12]:
        session.motion(point[0], point[1] + distance + overshoot)
        expected = [x, y, width, limit - y + overshoot]
        session.wait_for(lambda: session.window()["geometry"] == expected,
                         f"{name} taskbar resize at overshoot {overshoot}: {expected}")
    session.button(False)
    assert session.window()["geometry"] == expected, (name, session.window())
    print(f"{name}: resize beneath the taskbar and return passed", flush=True)


def leave_room_for_client_borders(session):
    x, y, width, _ = session.window()["geometry"]
    work_area = next(output["work_area"] for output in session.snapshot()["outputs"]
                     if output["id"] == session.window()["output"])
    target_y = work_area[1] + 4
    session.motion(x + width // 2, y + 20)
    time.sleep(0.1)
    session.button(True)
    for step in range(1, 5):
        session.motion(x + width // 2, y + 20 + (target_y - y) * step // 4)
        time.sleep(0.03)
    session.wait_for(lambda: session.window()["geometry"][1] == target_y, "room for client resize borders")
    session.button(False)
    time.sleep(0.2)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--shell", action="store_true", help="Check resizing beneath the taskbar")
    args = parser.parse_args()
    for tool in ["cage", "grim", "Xwayland", "xprop", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-window-resize-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    session.env.update(make_theme(artifacts))
    client_path = artifacts / "client.py"
    client_path.write_text(CLIENT)
    profile = "release" if args.release else "debug"
    try:
        environment = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            environment["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input",
                       *(["--shell"] if args.shell else [])], environment)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        if args.shell:
            session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar reservation")
        compositor_log = artifacts / "compositor.log"
        match = session.wait_for(lambda: re.search(r"Xwayland ready.*?:(\d+)", compositor_log.read_text()),
                                 "Xwayland readiness")
        session.env["DISPLAY"] = ":" + match.group(1)
        cases = [("vulkan", "wayland", "server", False), ("gtk3", "x11", "server", False),
                 ("gtk3", "wayland", "client", False), ("gtk3", "x11", "client", False),
                 ("gtk4", "wayland", "client", False), ("adw", "wayland", "client", False),
                 ("gtk3", "wayland", "client", True), ("adw", "wayland", "client", True)]
        for toolkit, backend, decoration, fixed in cases:
            name = f"{toolkit}-{backend}-{decoration}-{'fixed' if fixed else 'resizable'}"
            title = "Floaters Vulkan client" if toolkit == "vulkan" else name
            command = [str(repository / "target" / profile / "examples/window")] if toolkit == "vulkan" else [
                "/usr/bin/python3", str(client_path), toolkit, title, "fixed" if fixed else "resizable"]
            process = session.launch(name, command, dict(GDK_BACKEND=backend, WAYLAND_DEBUG="client"))
            window = session.wait_for(lambda: next((window for window in session.snapshot()["windows"]
                                                   if window["title"] == title), None), title)
            session.window_id = window["id"]
            time.sleep(0.3)
            check_modifier_actions(session, name, fixed)
            if toolkit == "vulkan":
                check_delayed_resize(session, process)
            margins = (0, 0, 0, 0)
            inset = -2 if decoration == "client" and backend == "wayland" else 1
            if backend == "x11" and decoration == "client":
                extents = subprocess.run(["xprop", "-name", title, "_GTK_FRAME_EXTENTS"],
                                         env=session.env, capture_output=True, text=True, check=True, timeout=5).stdout
                if match := re.search(r"= (\d+), (\d+), (\d+), (\d+)", extents):
                    margins = tuple(map(int, match.groups()))
            if fixed:
                before = session.window()["geometry"]
                x, y, width, height = before
                session.motion(x + width, y + height // 2)
                session.button(True)
                session.motion(x + width + 40, y + height // 2)
                session.button(False)
                time.sleep(0.2)
                assert session.window()["geometry"] == before, name
            else:
                if args.shell:
                    leave_room_for_client_borders(session)
                check_edges(session, name, decoration == "client", margins, inset)
                if toolkit != "vulkan":
                    check_minimum(session, name, margins, inset)
                if args.shell:
                    check_taskbar(session, name, margins, inset)
            if toolkit != "vulkan":
                session.wait_for_animations()
                x, y, width, height = session.window()["geometry"]
                session.motion(x + width // 2, y + height // 2)
                # A client still leaving its resize border can miss a press sent along with the motion.
                time.sleep(0.2)
                session.click(x + width // 2, y + height // 2)
                session.wait_for(lambda: "clicked" in (artifacts / f"{name}.log").read_text(), name + " content input")
            session.action("close")
            session.wait_for(lambda: all(window["id"] != session.window_id for window in session.snapshot()["windows"]),
                             name + " close")
        for log in artifacts.glob("*.log"):
            assert not re.search(r"Validation Error|VUID-|panicked at", log.read_text()), log
        print(f"PASS: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
