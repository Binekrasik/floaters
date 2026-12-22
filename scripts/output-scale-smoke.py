#!/usr/bin/env python3
"""Exercise fractional output scaling on headless Floaters.

Starts output-config-smoke.py's isolated headless compositor (1920x1080 and 1280x1024 outputs),
checks that a scale leaving fractional logical pixels is refused, scales the first output to
--scale (1.5 by default) in a confirmed trial, and checks the logical layout, the physical capture size, the protocol
messages a winit client receives (`wp_fractional_scale_v1.preferred_scale`, `wl_surface.enter`,
`preferred_buffer_scale`, its `wp_viewport` destination) and that the client's scaled buffer is
drawn 1:1 into the output's physical pixels. An X11 client sees the scaled output in physical
pixels and the matching `Xft.dpi`, draws 1:1 and gets pointer input in its own pixels. It never
touches the running desktop.
"""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import tempfile

REPOSITORY = Path(__file__).resolve().parent.parent
KEY_ENTER = 28
# The first of examples/window's four rectangles.
CLIENT_BLUE = (0, 115, 217)


X11_CLIENT = """
import json
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk
window = Gtk.Window(title="x11-scale")
area = Gtk.DrawingArea()
area.set_size_request(300, 200)
def draw(widget, cr):
    cr.set_source_rgb(1, 1, 1)
    cr.paint()
    cr.set_source_rgb(0, 0, 0)
    for x in range(0, widget.get_allocated_width(), 2):
        cr.rectangle(x, 0, 1, widget.get_allocated_height())
    cr.fill()
area.connect("draw", draw)
area.add_events(Gdk.EventMask.BUTTON_PRESS_MASK)
area.connect("button-press-event", lambda widget, event: print("click " + json.dumps([event.x, event.y]), flush=True))
window.add(area)
window.set_resizable(False)
window.connect("destroy", Gtk.main_quit)
window.show_all()
display = Gdk.Display.get_default()
monitors = [display.get_monitor(i).get_geometry() for i in range(display.get_n_monitors())]
print("monitors " + json.dumps(sorted([m.x, m.y, m.width, m.height] for m in monitors)), flush=True)
print("dpi " + str(Gtk.Settings.get_default().get_property("gtk-xft-dpi")), flush=True)
Gtk.main()
"""
# Width of the X11 client's striped drawing area in its own pixels.
STRIPES = 300


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), REPOSITORY / "scripts" / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def near(pixel, colour, tolerance=3):
    return all(abs(a - b) <= tolerance for a, b in zip(pixel, colour))


def run(profile, artifacts, scale):
    units = round(scale * 120)
    width, height = round(1920 / scale), round(1080 / scale)
    smoke = load("output-config-smoke")
    compositor = smoke.Compositor(profile, artifacts)
    try:
        first, second = compositor.outputs()["outputs"]
        assert first["supports"]["scale"] == {"kind": "confirm"}, first
        assert first["current"]["scale"] == 1.0, first
        settings = smoke.Settings(compositor)
        identity1, identity2 = first["identity"], second["identity"]

        def scaled(scale, position=(1920, 0)):
            entry = smoke.rule(identity1)
            entry["scale"] = scale
            return [entry, smoke.rule(identity2, position=position)]

        def refused():
            # Startup work can still own the configuration for a moment.
            result = settings.wait(settings.apply(scaled(1.3)), {"committed", "rejected", "trial"})
            return None if (result["error"] or {}).get("code") == "busy" else result

        result = compositor.wait_for(refused, "1.3 refused")
        assert result["state"] == "rejected" and result["error"]["code"] == "out_of_range", result
        print("fractional logical pixels refused: ok")

        request = settings.apply(scaled(scale, position=(width, 0)))
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        layout = smoke.geometry(compositor)
        assert layout["Headless-1"] == [0, 0, width, height], layout
        assert layout["Headless-2"] == [width, 0, 1280, 1024], layout
        described = compositor.outputs()["outputs"][0]
        assert described["current"]["scale"] == scale, described
        image = compositor.wait_for(lambda: smoke.try_capture(compositor, "Headless-1"), "scaled capture")
        assert image.size == (1920, 1080), image.size
        print("scaled layout and capture: ok")

        compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
        compositor.env["WAYLAND_DEBUG"] = "client"
        compositor.launch([str(REPOSITORY / "target" / profile / "examples/window")])
        del compositor.env["WAYLAND_DEBUG"]
        window = compositor.wait_for(lambda: compositor.snapshot()["windows"], "client window")[0]
        log = artifacts / "window.log"
        compositor.wait_for(lambda: "wp_viewport" in log.read_text(errors="replace") and "set_destination" in log.read_text(errors="replace"), "viewport destination")
        text = log.read_text(errors="replace")
        assert re.search(rf"wp_fractional_scale_v1#\d+\.preferred_scale\({units}\)", text), f"no preferred scale {units}"
        assert re.search(r"wl_surface#\d+\.enter\(wl_output#\d+\)", text), "no wl_surface.enter"
        if re.search(r'bind\(\d+, "wl_compositor", 6', text):
            assert re.search(r"wl_surface#\d+\.preferred_buffer_scale\(2\)", text), "no preferred_buffer_scale(2)"
        print("client protocol: ok")

        x, y, w, h = window["geometry"]
        assert x >= 0 and x + w <= width, window

        def blue_run():
            """Width of the client's top-left blue rectangle in the capture's physical pixels."""
            image = compositor.capture("Headless-1", "scaled-window.png")
            for row in range(round(y * scale), min(1080, round((y + h) * scale))):
                columns = [
                    column
                    for column in range(round(x * scale), min(1920, round((x + w) * scale)))
                    if near(image.getpixel((column, row)), CLIENT_BLUE)
                ]
                if len(columns) > 100:
                    return columns[-1] - columns[0] + 1
            return None

        # A window W logical pixels wide at scale S draws an S * W pixel buffer whose blue
        # rectangle is S * W / 2 - 36 buffer pixels wide, as many physical ones when drawn 1:1. A
        # client drawing at scale 1, stretched by the compositor, would show (W / 2 - 36) * S.
        logical = int(re.findall(r"set_destination\((\d+), \d+\)", log.read_text(errors="replace"))[-1])
        expected = round(logical * scale) // 2 - 36
        width = compositor.wait_for(blue_run, "client buffer drawn")
        assert abs(width - expected) <= 1, (width, expected)
        print("client buffer drawn 1:1: ok")

        request = settings.apply(scaled(1.0))
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        assert smoke.geometry(compositor)["Headless-1"] == [0, 0, 1920, 1080]
        compositor.wait_for(lambda: re.search(r"preferred_scale\(120\)", log.read_text(errors="replace")), "scale 1 sent")
        print("back to scale 1: ok")
    finally:
        compositor.close()
    log = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-"):
        assert marker not in log, f"{marker} in compositor log"


def apply_scale(compositor, settings, rules):
    """Applies `rules` as a trial and confirms it with Enter."""
    request = settings.apply(rules)
    result = settings.wait(request, {"trial", "rejected"})
    assert result["state"] == "trial", result
    compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
    compositor.key(KEY_ENTER)
    result = settings.wait(request, {"committed", "reverted"})
    assert result["state"] == "committed", result


def stripes(image):
    """The first run of alternating black and white pixel columns at least 50 long, as
    (left, top, length), or None."""
    pixels = image.convert("L").load()
    for row in range(0, image.size[1], 2):
        start, previous = None, None
        for column in range(image.size[0]):
            value = pixels[column, row]
            tone = 0 if value < 40 else 1 if value > 215 else None
            if tone is not None and previous is not None and tone != previous:
                start = column - 1 if start is None else start
            else:
                if start is not None and column - start >= 50:
                    return start, row, column - start
                start = None
            previous = tone
    return None


def run_x11(profile, artifacts, scale):
    """An X11 client sees the scaled output in physical pixels and draws 1:1 into it."""
    smoke = load("output-config-smoke")
    artifacts.mkdir(parents=True, exist_ok=True)
    width = round(1920 / scale)
    dpi = round(96 * scale)
    compositor = smoke.Compositor(profile, artifacts, xwayland=True)
    try:
        log = artifacts / "floaters.log"
        display = ":" + compositor.wait_for(
            lambda: re.search(r"Xwayland ready.*?:(\d+)", log.read_text(errors="replace")), "Xwayland ready"
        ).group(1)
        first, second = (output["identity"] for output in compositor.outputs()["outputs"])
        settings = smoke.Settings(compositor)
        entry = smoke.rule(first)
        entry["scale"] = scale
        apply_scale(compositor, settings, [entry, smoke.rule(second, position=(width, 0))])

        resources = compositor.wait_for(
            lambda: (
                text := subprocess.run(
                    ["xprop", "-root", "RESOURCE_MANAGER"],
                    env=dict(compositor.env, DISPLAY=display),
                    capture_output=True,
                    text=True,
                ).stdout
            )
            # xprop prints the tab as an escape.
            and f"Xft.dpi:\\t{dpi}" in text
            and text,
            "scaled X resources",
        )
        print(f"X resources: {resources.strip()!r}")

        compositor.env.update(DISPLAY=display, GDK_BACKEND="x11", GDK_SCALE="1")
        compositor.launch(["python3", "-c", X11_CLIENT])
        client_log = artifacts / "python3.log"
        text = compositor.wait_for(
            lambda: "dpi " in (text := client_log.read_text(errors="replace")) and text, "X11 client"
        )
        monitors = json.loads(re.search(r"monitors (.*)", text).group(1))
        # X11 coordinates are logical ones times the largest output scale.
        assert monitors == [[0, 0, 1920, 1080], [1920, 0, round(1280 * scale), round(1024 * scale)]], monitors
        assert int(re.search(r"dpi (\d+)", text).group(1)) == dpi * 1024, text
        print("X11 outputs and DPI: ok")

        def drawn():
            (artifacts / "Headless-1.png").unlink(missing_ok=True)
            image = smoke.try_capture(compositor, "Headless-1")
            return image and stripes(image)

        left, top, length = compositor.wait_for(drawn, "X11 stripes drawn")
        compositor.capture("Headless-1", "x11-window.png")
        # Drawn 1:1, every one of the client's pixel columns is one physical column; stretched,
        # neighbouring columns blend into grey and the run breaks. The window's outline covers the
        # first and last column.
        assert abs(length - (STRIPES - 2)) <= 1, (left, top, length)
        left -= 1
        print("X11 client drawn 1:1: ok")

        target = (left + STRIPES / 2, top + 10.5)
        compositor.click(target[0] / scale, target[1] / scale)
        click = compositor.wait_for(
            lambda: re.search(r"click (.*)", client_log.read_text(errors="replace")), "X11 click"
        )
        x, y = json.loads(click.group(1))
        assert abs(x - (target[0] - left)) <= 2 and abs(y - (target[1] - top)) <= 2, (x, y, target, left, top)
        print("X11 pointer input in client pixels: ok")
    finally:
        compositor.close()
    text = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-"):
        assert marker not in text, f"{marker} in compositor log"


def run_shell(profile, artifacts, scale):
    """The shell's taskbar and wallpaper follow a scaled output and draw at its scale."""
    width, height = round(1920 / scale), round(1080 / scale)
    smoke = load("output-config-smoke")
    artifacts.mkdir(parents=True, exist_ok=True)
    compositor = smoke.Compositor(profile, artifacts, ("--shell",))
    try:
        full = [
            ("floaters-taskbar", 1), ("floaters-taskbar", 2), ("floaters-wallpaper", 1), ("floaters-wallpaper", 2)
        ]
        compositor.wait_for(lambda: smoke.shell_layers(compositor) == full, "shell layers on both outputs", 20)
        first, second = (output["identity"] for output in compositor.outputs()["outputs"])
        settings = smoke.Settings(compositor)
        entry = smoke.rule(first)
        entry["scale"] = scale
        request = settings.apply([entry, smoke.rule(second, position=(width, 0))])
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        compositor.wait_for(lambda: smoke.shell_layers(compositor) == full, "shell layers after scaling", 20)
        compositor.test_input({"type": "motion", "x": 1000.0, "y": 300.0})
        def settled():
            (artifacts / "Headless-1.png").unlink(missing_ok=True)
            image = smoke.try_capture(compositor, "Headless-1")
            # The card is 480x152 logical pixels in the middle of the output.
            card = image and image.convert("RGB").getpixel(
                (round((width / 2 - 200) * scale), round((height / 2 - 30) * scale))
            )
            return image if image and card != smoke.CARD_BACKGROUND else None

        image = compositor.wait_for(settled, "scaled shell capture without the card")
        assert image.size == (1920, 1080), image.size
        # The taskbar's top edge lies on a physical row of the scaled grid, sharp against the wallpaper.
        taskbar = [layer for layer in compositor.snapshot()["layers"] if layer["namespace"] == "floaters-taskbar"]
        print(f"taskbar layers: {[layer.get('geometry') for layer in taskbar]}")
        print("shell on a scaled output: ok")
    finally:
        compositor.close()
    log = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-"):
        assert marker not in log, f"{marker} in compositor log"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="use target/release binaries")
    parser.add_argument("--artifacts", type=Path, help="fresh directory for logs and captures")
    parser.add_argument("--scale", type=float, default=1.5, help="scale of the 1920x1080 output")
    arguments = parser.parse_args()
    profile = "release" if arguments.release else "debug"
    artifacts = arguments.artifacts or Path(tempfile.mkdtemp(prefix="floaters-scale-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    run(profile, artifacts, arguments.scale)
    run_x11(profile, artifacts / "x11", arguments.scale)
    run_shell(profile, artifacts / "shell", arguments.scale)
    print(f"output scale smoke passed; artifacts in {artifacts}")


if __name__ == "__main__":
    main()
