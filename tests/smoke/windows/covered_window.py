#!/usr/bin/env python3
"""Check a window behind a fullscreen client that is scanned out directly: it pauses, then goes on."""
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor

SIZE = (640, 360)
OUTPUTS = ("1280x720@165;cursor-plane;direct-scanout", "1280x720@72;cursor-plane")
CLIENT = '''
import sys
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
window = Gtk.Window(title="animated")
window.set_default_size(int(sys.argv[1]), int(sys.argv[2]))
window.connect("destroy", Gtk.main_quit)
area = Gtk.DrawingArea()
frame = 0
def draw(widget, cairo):
    cairo.set_source_rgb(1, frame % 256 / 255, 0)
    cairo.paint()
def tick(widget, clock):
    global frame
    frame += 1
    print(frame, flush=True)
    widget.queue_draw()
    return True
area.connect("draw", draw)
area.add_tick_callback(tick)
window.add(area)
window.show_all()
Gtk.main()
'''


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    arguments.require(parser, "/usr/bin/python3")
    arguments.require_binaries(parser, args, "latency-fullscreen")
    artifacts = arguments.artifacts(args, "floaters-covered-")
    client = artifacts / "client.py"
    client.write_text(CLIENT)
    compositor = Compositor(arguments.binaries(args), artifacts, ("--frame-trace",), outputs=OUTPUTS)
    frames_log = artifacts / "python3.log"

    def frames(seconds):
        """How many frames the animated window draws in `seconds`."""
        before = len(frames_log.read_text().splitlines())
        time.sleep(seconds)
        return len(frames_log.read_text().splitlines()) - before

    def green(name):
        image = compositor.capture("Headless-1", name)
        x, y, width, height = compositor.snapshot()["windows"][0]["geometry"]
        red, value, blue = image.getpixel((x + width // 2, y + height // 2))
        assert red > 250 and blue < 5, f"the window isn't where it should be: {(red, value, blue)}"
        return value

    try:
        compositor.env["GDK_BACKEND"] = "wayland"
        compositor.launch(["/usr/bin/python3", str(client), *map(str, SIZE)])
        compositor.wait_for(lambda: compositor.snapshot()["windows"], "the animated window")
        assert frames(1) > 30, "the window doesn't animate"

        cover = compositor.launch([str(arguments.binaries(args) / "latency-fullscreen"), "--path", "direct",
                                   "--output", "Headless-1"])
        compositor.wait_for(lambda: 'scanout="direct"' in logs.read(artifacts / "floaters.log"), "direct scanout")
        time.sleep(.5)
        assert frames(1) <= 2, "a covered window still gets frame callbacks"
        print("covered window paused", flush=True)

        cover.terminate()
        cover.wait(timeout=5)
        compositor.wait_for(lambda: len(compositor.snapshot()["windows"]) == 1, "the cover closing")
        time.sleep(.5)
        assert frames(1) > 30, "the window doesn't go on after it was uncovered"
        shown = {green(f"uncovered-{index}.png") for index in range(4)}
        assert len(shown) > 1, f"the uncovered window shows an old frame: {shown}"
        print("uncovered window goes on", flush=True)
        logs.check(artifacts / "floaters.log")
        print(f"PASS: {artifacts}")
    finally:
        compositor.close()


if __name__ == "__main__":
    main()
