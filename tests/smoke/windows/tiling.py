#!/usr/bin/env python3
"""Check tiled window resizing, resistance, swapping and untiling with real clients, headless."""
import argparse
import importlib.util
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time

from PIL import Image

REPOSITORY = Path(__file__).resolve().parents[3]
CLIENT = '''
import gi
import sys
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk
title, color, decoration = sys.argv[1:]
window = Gtk.Window(title=title)
window.set_default_size(440, 260)
window.connect("destroy", Gtk.main_quit)
if decoration == "client":
    window.set_titlebar(Gtk.HeaderBar(title=title, show_close_button=True))
area = Gtk.DrawingArea()
def draw(widget, cairo):
    cairo.set_source_rgb(*(int(color[i:i + 2], 16) / 255 for i in (0, 2, 4)))
    cairo.paint()
area.connect("draw", draw)
window.add(area)
window.show_all()
Gtk.main()
'''
COLORS = {"red": (200, 40, 40), "blue": (40, 60, 200)}
LEFT, RIGHT = 272, 273


def load_compositor():
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location("output_config", REPOSITORY / "tests/smoke/outputs/output_config.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.Compositor


class Desktop:
    def __init__(self, compositor, artifacts):
        self.compositor = compositor
        self.artifacts = artifacts
        self.name = compositor.snapshot()["outputs"][0]["name"]
        self.work = compositor.snapshot()["outputs"][0]["work_area"]
        self.ids = {}

    def window(self, name):
        return next(w for w in self.compositor.snapshot()["windows"] if w["id"] == self.ids[name])

    def geometry(self, name):
        return self.window(name)["geometry"]

    def settle(self):
        self.compositor.wait_for(lambda: not self.compositor.snapshot()["animating"], "animations")

    def input(self, **event):
        self.compositor.test_input(event)

    def drag(self, start, end, button=LEFT, steps=8):
        """Presses at `start`, moves to `end` and waits for that to show, leaving the button down."""
        self.input(type="motion", x=start[0], y=start[1])
        self.input(type="button", code=button, pressed=True)
        for step in range(1, steps + 1):
            self.input(type="motion", x=start[0] + (end[0] - start[0]) * step / steps,
                       y=start[1] + (end[1] - start[1]) * step / steps)
            time.sleep(0.02)
        # A capture returns the last presented frame, which can predate the input just sent.
        time.sleep(0.3)

    def release(self, button=LEFT):
        self.input(type="button", code=button, pressed=False)

    def capture(self, name):
        path = self.artifacts / f"{name}.png"
        self.compositor.capture(self.name, path.name)
        with Image.open(path) as image:
            return image.convert("RGB")

    def span(self, image, color, y):
        """First and last column showing `color` at row `y`."""
        columns = [x for x in range(image.width)
                   if all(abs(a - b) <= 4 for a, b in zip(image.getpixel((x, y)), COLORS[color]))]
        return (columns[0], columns[-1] + 1) if columns else None

    def wait_painted(self, name, expected, y):
        """Waits until each client has painted its tile, and returns the capture."""
        def painted():
            image = self.capture(name)
            spans = {color: self.span(image, color, y) for color in expected}
            close = all(spans[c] and all(abs(a - b) <= 2 for a, b in zip(spans[c], expected[c])) for c in expected)
            return image if close else None
        try:
            return self.compositor.wait_for(painted, name)
        except TimeoutError:
            image = self.capture(name)
            raise AssertionError((name, expected, {c: self.span(image, c, y) for c in expected})) from None


def assert_tiles(desktop, divider, left, right):
    x, y, width, height = desktop.work
    assert desktop.geometry(left) == [x, y, divider, height], (left, desktop.window(left))
    assert desktop.geometry(right) == [x + divider, y, width - divider, height], (right, desktop.window(right))
    for name in (left, right):
        assert desktop.window(name)["placement"] == "snapped", desktop.window(name)


def check(desktop, title):
    x, y, width, height = desktop.work
    # Colours are sampled at `row`, away from the cursor at `hold`.
    middle, row, hold, bar = width // 2, y + height * 3 // 4, y + height // 2, y + 16
    floating = desktop.geometry("blue")
    for name, action in (("red", "snap_left"), ("blue", "snap_right")):
        desktop.compositor.request({"type": "action", "window": desktop.ids[name], "action": action})
    desktop.settle()
    assert_tiles(desktop, middle, "red", "blue")
    desktop.wait_painted(f"{title}-tiled", dict(red=(0, middle), blue=(middle, width)), row)

    # The shared edge resizes both windows from either side of it.
    for start, end in ((middle - 2, middle + 200), (middle + 202, middle + 2)):
        desktop.drag((start, hold), (end, hold))
        divider = middle + 202 if end > start else middle + 2
        assert_tiles(desktop, divider, "red", "blue")
        desktop.wait_painted(f"{title}-resizing", dict(red=(0, divider), blue=(divider, width)), row)
        desktop.release()
        assert_tiles(desktop, divider, "red", "blue")

    # Super and the right button move the same edge from anywhere in a window.
    desktop.input(type="key", code=125, pressed=True)
    desktop.drag((width - 60, hold), (width - 60 - 202, hold + 80), RIGHT)
    desktop.release(RIGHT)
    desktop.input(type="key", code=125, pressed=False)
    divider = middle - 200
    assert_tiles(desktop, divider, "red", "blue")
    desktop.wait_painted(f"{title}-modifier", dict(red=(0, divider), blue=(divider, width)), row)

    # A short drag barely moves a tile and returns it.
    grab = divider // 2
    desktop.drag((grab, bar), (grab + 96, bar))
    left, _ = desktop.span(desktop.capture(f"{title}-resisting"), "red", row)
    assert 22 <= left <= 27, ("96 px of pointer travel should show as 24", left)
    desktop.release()
    desktop.settle()
    assert_tiles(desktop, divider, "red", "blue")

    # A longer one comes loose, and still changes nothing until it is released over another tile.
    desktop.drag((grab, bar), (grab + 180, bar + 200))
    left, _ = desktop.span(desktop.capture(f"{title}-loose"), "red", row)
    assert abs(left - 180) <= 2, left
    for step in range(1, 9):
        desktop.input(type="motion", x=grab + 180 + (divider - 60 - 180) * step / 8, y=bar + 200 - 20 * step)
        time.sleep(0.02)
    time.sleep(0.3)
    desktop.capture(f"{title}-over-target")
    assert_tiles(desktop, divider, "red", "blue")
    desktop.release()
    assert_tiles(desktop, divider, "blue", "red")
    assert desktop.compositor.snapshot()["animating"], "the swap should glide"
    desktop.settle()
    desktop.wait_painted(f"{title}-swapped", dict(blue=(0, divider), red=(divider, width)), row)

    # Released where no tile pulls on it, a window floats under the pointer in its old size.
    desktop.drag((grab, bar), (grab + 180, bar + 200))
    desktop.release()
    window = desktop.window("blue")
    assert window["placement"] == "floating" and window["geometry"][2:] == floating[2:], (floating, window)
    left, top, w, h = window["geometry"]
    assert left <= grab + 180 < left + w and top == y + 200, window
    assert desktop.window("red")["placement"] == "snapped"
    desktop.settle()
    desktop.capture(f"{title}-untiled")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path, help="short path, such as /tmp/tiling")
    args = parser.parse_args()
    for tool in ("/usr/bin/python3", "Xwayland"):
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-tiling-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    client = artifacts / "client.py"
    client.write_text(CLIENT)
    compositor = load_compositor()("debug", artifacts, xwayland=True)
    try:
        log = artifacts / "floaters.log"
        display = compositor.wait_for(
            lambda: re.search(r"Xwayland ready.*?:(\d+)", re.sub(r"\x1b\[[0-9;]*m", "", log.read_text())), "Xwayland")
        compositor.env["DISPLAY"] = ":" + display.group(1)
        for backend, decoration in (("wayland", "client"), ("x11", "server")):
            title = f"{backend}-{decoration}"
            desktop = Desktop(compositor, artifacts)
            for name, color in COLORS.items():
                compositor.env["GDK_BACKEND"] = backend
                compositor.launch(["/usr/bin/python3", str(client), f"{title} {name}",
                                   "".join(f"{channel:02x}" for channel in color), decoration])
                desktop.ids[name] = compositor.wait_for(
                    lambda: next((w["id"] for w in compositor.snapshot()["windows"]
                                  if w["title"] == f"{title} {name}"), None), name)
            check(desktop, title)
            for window in desktop.ids.values():
                compositor.request({"type": "action", "window": window, "action": "close"})
            compositor.wait_for(lambda: not compositor.snapshot()["windows"], "clients closing")
            print(f"{title}: resizing, resistance, swapping and untiling passed", flush=True)
        assert not re.search(r"Validation Error|VUID-|panicked at", log.read_text()), "compositor error"
        print(f"PASS: {artifacts}")
    finally:
        compositor.close()


if __name__ == "__main__":
    main()
