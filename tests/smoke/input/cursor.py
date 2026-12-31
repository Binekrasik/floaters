#!/usr/bin/env python3
"""Verify cursor themes and GTK drag previews in an isolated headless Cage session."""
from pathlib import Path
import sys
import time

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.nested import Session

CLIENT = '''
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GdkPixbuf, Gtk

window = Gtk.Window(title="Floaters drag test")
window.set_decorated(False)
window.set_default_size(520, 240)
window.connect("destroy", Gtk.main_quit)
layout = Gtk.Fixed()
window.add(layout)
source = Gtk.EventBox()
source.add(Gtk.Label(label="Drag this file"))
source.set_size_request(160, 100)
layout.put(source, 20, 70)
target = Gtk.EventBox()
target.add(Gtk.Label(label="Drop here"))
target.set_size_request(160, 100)
layout.put(target, 340, 70)
entries = [Gtk.TargetEntry.new("text/plain", 0, 0)]
source.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, entries, Gdk.DragAction.COPY)
target.drag_dest_set(Gtk.DestDefaults.ALL, entries, Gdk.DragAction.COPY)
icon = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, True, 8, 48, 40)
icon.fill(0xff00ffff)
def begin(widget, context):
    Gtk.drag_set_icon_pixbuf(context, icon, 12, 18)
    print("begin", flush=True)
def get_data(widget, context, selection, info, timestamp):
    selection.set_text("file-preview-test", -1)
def received(widget, context, x, y, selection, info, timestamp):
    assert selection.get_text() == "file-preview-test"
    Gtk.drag_finish(context, True, False, timestamp)
    print("received", flush=True)
source.connect("drag-begin", begin)
source.connect("drag-data-get", get_data)
source.connect("drag-end", lambda *args: print("end", flush=True))
target.connect("drag-data-received", received)
window.show_all()
Gtk.main()
'''


def magenta_bounds(path):
    with Image.open(path).convert("RGB") as screenshot:
        pixels = screenshot.load()
        points = [(x, y) for y in range(screenshot.height) for x in range(screenshot.width)
                  if pixels[x, y][0] > 240 and pixels[x, y][1] < 15 and pixels[x, y][2] > 240]
    if not points:
        return None
    return min(x for x, _ in points), min(y for _, y in points), max(x for x, _ in points), max(y for _, y in points)


def wait_for_preview(session, name, expected):
    """Captures `name` until the drag preview covers `expected`; None means no preview is left."""
    found = []

    def matches():
        session.capture(name)
        found[:] = [magenta_bounds(session.artifacts / f"{name}.png")]
        return found[0] == expected

    # Input is acknowledged before the frame that shows it reaches the parent compositor.
    try:
        session.wait_for(matches, f"{name} at {expected}")
    except AssertionError as error:
        raise AssertionError(f"{error}; last preview: {found}") from error


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    arguments.require(parser, "cage", "grim", "/usr/bin/python3")
    artifacts = arguments.artifacts(args, "floaters-cursors-")
    session = Session(artifacts)
    binaries = arguments.binaries(args)
    try:
        session.start_compositor(binaries / "floaters")
        session.motion(100, 100)
        session.capture("theme-pointer")
        client = session.launch("drag-client", ["/usr/bin/python3", "-c", CLIENT], dict(WAYLAND_DEBUG="client"))
        session.wait_for(lambda: session.snapshot()["windows"], "GTK drag client")
        window = next(window for window in session.snapshot()["windows"] if window["title"] == "Floaters drag test")
        x, y, _, _ = window["geometry"]
        session.motion(x + 60, y + 110)
        session.button(True)
        for step in range(1, 7):
            session.motion(x + 60 + step * 5, y + 110)
            time.sleep(0.03)
        session.wait_for(lambda: "begin" in (artifacts / "drag-client.log").read_text(), "drag start")
        session.motion(x + 260, y + 110)
        wait_for_preview(session, "drag-preview", (x + 248, y + 92, x + 295, y + 131))
        session.motion(x + 290, y + 130)
        wait_for_preview(session, "drag-moved", (x + 278, y + 112, x + 325, y + 151))
        session.motion(x + 400, y + 110)
        time.sleep(0.1)
        session.button(False)
        session.wait_for(lambda: "received" in (artifacts / "drag-client.log").read_text(), "drop data transfer")
        wait_for_preview(session, "after-drop", None)
        session.window_id = window["id"]
        session.motion(x + 60, y + 110)
        session.button(True)
        session.motion(x + 100, y + 110)
        session.wait_for(lambda: (artifacts / "drag-client.log").read_text().splitlines().count("begin") == 2, "drag to minimize")
        session.motion(x + 400, y + 110)
        session.capture("accepted-drag-before-minimize")
        session.action("minimize")
        wait_for_preview(session, "drag-after-minimize", (x + 388, y + 92, x + 435, y + 131))
        assert (artifacts / "drag-client.log").read_text().splitlines().count("end") == 1, "minimizing ended the drag"
        # Nothing is under the item any more, so letting go cancels.
        session.button(False)
        session.wait_for(lambda: (artifacts / "drag-client.log").read_text().splitlines().count("end") == 2, "drag cancellation")
        assert (artifacts / "drag-client.log").read_text().splitlines().count("received") == 1, "cancellation performed a drop"
        session.action("activate")
        wait_for_preview(session, "after-cancellation-restore", None)
        session.motion(x + 60, y + 110)
        session.button(True)
        session.motion(x + 100, y + 110)
        session.wait_for(lambda: (artifacts / "drag-client.log").read_text().splitlines().count("begin") == 3, "drag after cancellation")
        session.motion(40, 40)
        wait_for_preview(session, "drag-outside-window", (28, 22, 75, 61))
        client.terminate()
        client.wait(timeout=5)
        session.wait_for(lambda: not session.snapshot()["windows"], "drag client disconnect")
        wait_for_preview(session, "after-disconnect", None)
        session.button(False)
    finally:
        session.close()
    logs.check(artifacts)
    print(f"PASS themed pointer, drag offsets, motion, data transfer and disconnect cleanup. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
