#!/usr/bin/env python3
"""Drag an item between windows that cover each other, on an isolated headless compositor.

A GTK window offers an item that two applications take, one of them with two windows. The test holds the item over the
first one's taskbar button, which brings up its window, and over the second one's, which opens the window picker, where
a card brings up its window. It also switches windows with Alt+Tab with the item in hand, lets go of it over the panel,
and passes over the taskbar too quickly to bring anything up. Captures land in the artifacts directory.
"""
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor
from harness.keys import KEY_LEFTALT, KEY_TAB
from harness.shell import app_x

WIDTH, HEIGHT = 1280, 720
# The picker's shadow margin and padding, and the size of a card with the space to the next one.
PICKER_EDGE = 24 + 6
CARD_WIDTH = 228 + 6

CLIENT = '''
import sys
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GLib, Gtk
name, count = sys.argv[1], int(sys.argv[2])
GLib.set_prgname(name)
entries = [Gtk.TargetEntry.new("text/plain", 0, 0)]
def log(*words):
    print(*words, flush=True)
def received(widget, context, x, y, selection, info, timestamp):
    log(widget.get_toplevel().get_title(), "received", selection.get_text())
    Gtk.drag_finish(context, True, False, timestamp)
for index in range(count):
    window = Gtk.Window(title=f"{name} {index}")
    window.set_default_size(600, 400)
    box = Gtk.EventBox()
    box.add(Gtk.Label(label=f"{name} {index}"))
    window.add(box)
    if name == "source":
        box.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, entries, Gdk.DragAction.COPY)
        box.connect("drag-begin", lambda *_: log("begin"))
        box.connect("drag-data-get", lambda widget, context, selection, *_: selection.set_text("item", -1))
        box.connect("drag-end", lambda *_: log("end"))
    else:
        box.drag_dest_set(Gtk.DestDefaults.ALL, entries, Gdk.DragAction.COPY)
        box.connect("drag-data-received", received)
    window.show_all()
Gtk.main()
'''


class Desktop:
    """The windows of the test and the item in hand."""

    def __init__(self, compositor, artifacts):
        self.compositor = compositor
        self.artifacts = artifacts
        self.drags = 0
        for name, count in (("target", 1), ("pair", 2), ("source", 1)):
            compositor.launch([str(self.script(name)), name, str(count)])
            compositor.wait_for(lambda: name in {window["app_id"] for window in self.windows()}, name)
        compositor.wait_for(lambda: len(self.windows()) == 4, "all windows")
        compositor.wait_for(lambda: self.layer("floaters-taskbar"), "the taskbar")
        # Buttons are in the order the applications opened in.
        self.buttons = {name: app_x(slot, 3, WIDTH) for slot, name in enumerate(("target", "pair", "source"))}
        time.sleep(1)

    def script(self, name):
        """The client as a program of its own, so each logs to its own file."""
        path = self.artifacts / name
        path.write_text(f"#!/usr/bin/python3\n{CLIENT}")
        path.chmod(0o755)
        return path

    def windows(self):
        return self.compositor.snapshot()["windows"]

    def window(self, title):
        return next(window for window in self.windows() if window["title"] == title)

    def focused(self):
        snapshot = self.compositor.snapshot()
        return next((window["title"] for window in snapshot["windows"] if window["id"] == snapshot["focused"]), None)

    def layer(self, namespace):
        return next(
            (layer["geometry"] for layer in self.compositor.snapshot()["layers"] if layer["namespace"] == namespace), None
        )

    def lines(self, name):
        return (self.artifacts / f"{name}.log").read_text().splitlines()

    def button(self, pressed):
        self.compositor.test_input({"type": "button", "code": 0x110, "pressed": pressed})

    def move(self, x, y):
        self.compositor.test_input({"type": "motion", "x": float(x), "y": float(y)})

    def carry(self, start, end, steps=8):
        for step in range(1, steps + 1):
            self.move(*(a + (b - a) * step / steps for a, b in zip(start, end)))
            time.sleep(0.01)

    def middle(self, title):
        x, y, width, height = self.window(title)["geometry"]
        return x + width // 2, y + height // 2

    def pick_up(self):
        """Brings up the source and starts dragging its item. Returns where the pointer is."""
        source = self.window("source 0")
        self.compositor.request({"type": "action", "action": "activate", "window": source["id"]})
        self.compositor.wait_for(lambda: self.focused() == "source 0", "the source on top")
        time.sleep(0.3)
        x, y = self.middle("source 0")
        self.move(x, y)
        self.button(True)
        self.carry((x, y), (x + 40, y))
        self.drags += 1
        self.compositor.wait_for(lambda: self.lines("source").count("begin") == self.drags, "the drag")
        return x + 40, y

    def is_dragging(self):
        return self.lines("source").count("end") == self.drags - 1

    def drop_on(self, title, start):
        """Drops the item on the window called `title`, which has to be on top."""
        received = f"{title} received item"
        log = title.split()[0]
        before = self.lines(log).count(received)
        self.carry(start, self.middle(title))
        time.sleep(0.2)
        self.button(False)
        self.compositor.wait_for(lambda: self.lines(log).count(received) == before + 1, f"{title} gets the item")
        self.compositor.wait_for(lambda: not self.is_dragging(), "the drag ends")


def check_taskbar(desktop):
    """An application's only window comes up without a preview."""
    compositor = desktop.compositor
    at = desktop.pick_up()
    over = (desktop.buttons["target"], HEIGHT - 22)
    desktop.carry(at, over)
    held = time.monotonic()
    while desktop.focused() != "target 0":
        assert time.monotonic() - held < 3, "the window did not come up"
        assert not desktop.layer("floaters-picker"), "one window needs no picker"
        time.sleep(0.02)
    assert time.monotonic() - held > 0.35, "it came up before the item was held there"
    assert desktop.is_dragging()
    compositor.capture("Headless-1", "raised-by-button.png")
    desktop.drop_on("target 0", over)
    print("taskbar button: ok")


def check_picker(desktop):
    """The picker opens for an application with several windows, and each card brings up its own."""
    compositor = desktop.compositor
    for card, title in enumerate(("pair 0", "pair 1")):
        at = desktop.pick_up()
        over = (desktop.buttons["pair"], HEIGHT - 22)
        desktop.carry(at, over)
        x, y, _, height = compositor.wait_for(lambda: desktop.layer("floaters-picker"), "the picker")
        time.sleep(0.8)
        assert desktop.focused() == "source 0", "the button itself brings up none of them"
        assert desktop.layer("floaters-picker"), "the picker stays while the item is held there"
        compositor.capture("Headless-1", f"picker-{card}.png")
        on_card = (x + PICKER_EDGE + CARD_WIDTH * card + CARD_WIDTH // 2, y + height // 2)
        desktop.carry(over, on_card)
        compositor.wait_for(lambda: desktop.focused() == title, f"{title} comes up")
        compositor.wait_for(lambda: not desktop.layer("floaters-picker"), "the picker leaves")
        assert desktop.is_dragging()
        compositor.capture("Headless-1", f"raised-by-card-{card}.png")
        desktop.drop_on(title, on_card)
    print("window picker: ok")


def check_passing(desktop):
    """Crossing the taskbar raises nothing, and a drag that left it leaves nothing behind."""
    at = desktop.pick_up()
    for name in ("target", "pair", "source"):
        over = (desktop.buttons[name], HEIGHT - 22)
        desktop.carry(at, over, steps=4)
        time.sleep(0.1)
        at = over
    desktop.carry(at, (40, 40))
    time.sleep(1)
    assert desktop.focused() == "source 0" and not desktop.layer("floaters-picker")
    desktop.button(False)
    desktop.compositor.wait_for(lambda: not desktop.is_dragging(), "the drag ends")

    # Without an item, hovering shows previews of a single window again.
    desktop.move(desktop.buttons["target"], HEIGHT - 22)
    desktop.compositor.wait_for(lambda: desktop.layer("floaters-picker"), "a preview for the pointer")
    time.sleep(0.6)
    assert desktop.focused() == "source 0", "hovering alone raises nothing"
    desktop.move(40, 40)
    desktop.compositor.wait_for(lambda: not desktop.layer("floaters-picker"), "the preview leaves")
    print("passing over: ok")


def check_alt_tab(desktop):
    """The item stays in hand through Alt+Tab, and letting go of it over the panel drops it nowhere."""
    compositor = desktop.compositor

    def alt(pressed):
        compositor.test_input({"type": "key", "code": KEY_LEFTALT, "pressed": pressed})

    at = desktop.pick_up()
    alt(True)
    compositor.key(KEY_TAB)
    compositor.wait_for(lambda: compositor.snapshot()["switcher"], "the switcher")
    time.sleep(0.3)
    compositor.capture("Headless-1", "alt-tab.png")
    assert desktop.is_dragging()
    alt(False)
    chosen = compositor.wait_for(lambda: desktop.focused() not in (None, "source 0") and desktop.focused(), "a switch")
    assert desktop.is_dragging()
    desktop.drop_on(chosen, at)

    desktop.pick_up()
    counts = [len(desktop.lines(name)) for name in ("target", "pair")]
    alt(True)
    compositor.key(KEY_TAB)
    desktop.button(False)
    compositor.wait_for(lambda: not desktop.is_dragging(), "letting go ends the drag")
    assert compositor.snapshot()["switcher"], "the switcher waits for Alt"
    alt(False)
    time.sleep(0.3)
    assert [len(desktop.lines(name)) for name in ("target", "pair")] == counts, "nothing was dropped"
    print("Alt+Tab: ok")


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    arguments.require(parser, "/usr/bin/python3")
    binaries = arguments.binaries(args)
    artifacts = arguments.artifacts(args, "floaters-item-drag-")
    compositor = Compositor(binaries, artifacts, ("--shell",), outputs=(f"{WIDTH}x{HEIGHT}@60",))
    try:
        desktop = Desktop(compositor, artifacts)
        check_taskbar(desktop)
        check_picker(desktop)
        check_passing(desktop)
        check_alt_tab(desktop)
    finally:
        compositor.close()
    logs.check(artifacts)
    print(f"item drag smoke passed; artifacts in {artifacts}")


if __name__ == "__main__":
    main()
