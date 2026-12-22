#!/usr/bin/env python3
"""Verify cursor themes and GTK drag previews in an isolated headless Cage session."""
import argparse
import importlib.util
from pathlib import Path
import shutil
import sys
import tempfile
import time

from PIL import Image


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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-cursors-"))
    artifacts.mkdir(parents=True, exist_ok=True)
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
        session.wait_for(lambda: (artifacts / "drag-client.log").read_text().splitlines().count("begin") == 2, "drag to cancel")
        session.motion(x + 400, y + 110)
        session.capture("accepted-drag-before-minimize")
        session.action("minimize")
        session.wait_for(lambda: (artifacts / "drag-client.log").read_text().splitlines().count("end") == 2, "drag cancellation")
        assert (artifacts / "drag-client.log").read_text().splitlines().count("received") == 1, "cancellation performed a drop"
        session.button(False)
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
    for log in artifacts.glob("*.log"):
        text = log.read_text(errors="replace")
        assert not any(marker in text for marker in ["Validation Error", "VUID-", "panicked at"]), log
    print(f"PASS themed pointer, drag offsets, motion, data transfer and disconnect cleanup. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
