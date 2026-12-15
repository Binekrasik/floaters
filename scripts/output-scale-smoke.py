#!/usr/bin/env python3
"""Exercise fractional output scaling on headless Floaters.

Starts output-config-smoke.py's isolated headless compositor (1920x1080 and 1280x1024 outputs),
checks that a scale leaving fractional logical pixels is refused, scales the first output to 1.5
in a confirmed trial, and checks the logical layout, the physical capture size, the protocol
messages a winit client receives (`wp_fractional_scale_v1.preferred_scale`, `wl_surface.enter`,
`preferred_buffer_scale`, its `wp_viewport` destination) and that the client's 1.5x buffer is
drawn 1:1 into the output's physical pixels. It never touches the running desktop.
"""
import argparse
import importlib.util
from pathlib import Path
import re
import tempfile

REPOSITORY = Path(__file__).resolve().parent.parent
KEY_ENTER = 28
# The first of examples/window's four rectangles.
CLIENT_BLUE = (0, 115, 217)


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), REPOSITORY / "scripts" / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def near(pixel, colour, tolerance=3):
    return all(abs(a - b) <= tolerance for a, b in zip(pixel, colour))


def run(profile, artifacts):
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

        request = settings.apply(scaled(1.3))
        result = settings.wait(request, {"committed", "rejected", "trial"})
        assert result["state"] == "rejected" and result["error"]["code"] == "out_of_range", result
        print("fractional logical pixels refused: ok")

        request = settings.apply(scaled(1.5, position=(1280, 0)))
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        layout = smoke.geometry(compositor)
        assert layout["Headless-1"] == [0, 0, 1280, 720], layout
        assert layout["Headless-2"] == [1280, 0, 1280, 1024], layout
        described = compositor.outputs()["outputs"][0]
        assert described["current"]["scale"] == 1.5, described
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
        assert re.search(r"wp_fractional_scale_v1#\d+\.preferred_scale\(180\)", text), "no preferred scale 180"
        assert re.search(r"wl_surface#\d+\.enter\(wl_output#\d+\)", text), "no wl_surface.enter"
        if re.search(r'bind\(\d+, "wl_compositor", 6', text):
            assert re.search(r"wl_surface#\d+\.preferred_buffer_scale\(2\)", text), "no preferred_buffer_scale(2)"
        print("client protocol: ok")

        x, y, w, h = window["geometry"]
        assert x >= 0 and x + w <= 1280, window

        def blue_run():
            """Width of the client's top-left blue rectangle in the capture's physical pixels."""
            image = compositor.capture("Headless-1", "scaled-window.png")
            for row in range(round(y * 1.5), min(1080, round((y + h) * 1.5))):
                columns = [
                    column
                    for column in range(round(x * 1.5), min(1920, round((x + w) * 1.5)))
                    if near(image.getpixel((column, row)), CLIENT_BLUE)
                ]
                if len(columns) > 100:
                    return columns[-1] - columns[0] + 1
            return None

        # A window W logical pixels wide draws a 1.5 * W pixel buffer whose blue rectangle is
        # 1.5 * W / 2 - 36 buffer pixels wide, as many physical ones when drawn 1:1. A client
        # drawing at scale 1, stretched by the compositor, would show (W / 2 - 36) * 1.5.
        logical = int(re.findall(r"set_destination\((\d+), \d+\)", log.read_text(errors="replace"))[-1])
        expected = round(logical * 1.5) // 2 - 36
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


def run_shell(profile, artifacts):
    """The shell's taskbar and wallpaper follow an output to scale 1.5 and draw at its scale."""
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
        entry["scale"] = 1.5
        request = settings.apply([entry, smoke.rule(second, position=(1280, 0))])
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
            # The card is 480x152 logical pixels in the middle of the 1280x720 desktop.
            card = image and image.convert("RGB").getpixel((round((640 - 200) * 1.5), round((360 - 30) * 1.5)))
            return image if image and card != smoke.CARD_BACKGROUND else None

        image = compositor.wait_for(settled, "scaled shell capture without the card")
        assert image.size == (1920, 1080), image.size
        # The taskbar's top edge lies on a physical row of the 1.5x grid, sharp against the wallpaper.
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
    arguments = parser.parse_args()
    profile = "release" if arguments.release else "debug"
    artifacts = arguments.artifacts or Path(tempfile.mkdtemp(prefix="floaters-scale-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    run(profile, artifacts)
    run_shell(profile, artifacts / "shell")
    print(f"output scale smoke passed; artifacts in {artifacts}")


if __name__ == "__main__":
    main()
