#!/usr/bin/env python3
"""Capture headless Floaters through wlr-screencopy and compare it with ext-image-copy-capture.

Starts output-config-smoke.py's isolated headless compositor and checks whole outputs, regions,
`copy_with_damage`, pacing, the cursor, and the buffer orientation of scaled and rotated outputs.
It never touches the running desktop.
"""
import argparse
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import time

from PIL import Image, ImageChops

REPOSITORY = Path(__file__).resolve().parent.parent
KEY_ENTER = 28
# Four different corners and an off-centre mark, so any wrong turn or offset shows.
PROBE = '''
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
window = Gtk.Window(title="Screencopy probe")
window.set_default_size(700, 420)
area = Gtk.DrawingArea()
window.add(area)
def draw(widget, context):
    width, height = widget.get_allocated_width(), widget.get_allocated_height()
    for x, y, colour in ((0, 0, (1, 0, 1)), (1, 0, (0, 1, 0)), (0, 1, (0, 0, 1)), (1, 1, (1, 1, 0))):
        context.set_source_rgb(*colour)
        context.rectangle(x * width // 2, y * height // 2, width, height)
        context.fill()
    context.set_source_rgb(0, 0, 0)
    context.rectangle(40, 30, 90, 50)
    context.fill()
area.connect("draw", draw)
window.show_all()
Gtk.main()
'''


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), REPOSITORY / "scripts" / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def assert_same(image, expected, what):
    assert image.size == expected.size, f"{what}: {image.size} instead of {expected.size}"
    assert len(expected.getcolors(1 << 24)) > 5, f"{what}: the reference shows no probe"
    # Composition may dither by a step or two.
    worst = max(high for _, high in ImageChops.difference(image, expected).getextrema())
    assert worst <= 3, f"{what}: differs by up to {worst}"


class Test:
    def __init__(self, profile, artifacts):
        self.artifacts = artifacts
        self.binaries = REPOSITORY / "target" / profile / "examples"
        self.smoke = load("output-config-smoke")
        self.compositor = self.smoke.Compositor(profile, artifacts)
        self.env = dict(self.compositor.env, WAYLAND_DISPLAY="wl-smoke")

    def start(self, client, *arguments):
        return subprocess.Popen([str(self.binaries / client), *arguments], env=self.env,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def finish(self, process):
        output, errors = process.communicate(timeout=15)
        assert process.returncode == 0, errors
        return [json.loads(line) for line in output.splitlines()]

    def wlr(self, name, *arguments):
        path = self.artifacts / f"{name}.ppm"
        self.finish(self.start("wlr-screencopy-client", "--output", "Headless-1", "--save", str(path), *arguments))
        return Image.open(path).convert("RGB")

    def reference(self, name, *arguments):
        """The first output upright, through ext-image-copy-capture."""
        path = self.artifacts / f"{name}-reference.ppm"
        self.finish(self.start("screencopy-client", "--mode", "output-shm", "--save", str(path), *arguments))
        return Image.open(path).convert("RGB")

    def configure(self, **first):
        compositor, settings = self.compositor, self.smoke.Settings(self.compositor)
        identities = [output["identity"] for output in compositor.outputs()["outputs"]]
        scale = first.pop("scale", None)
        rule = self.smoke.rule(identities[0], **first)
        if scale:
            rule["scale"] = scale
        turned = first.get("transform") in ("90", "270")
        width = round((1080 if turned else 1920) / (scale or 1))

        def applied():
            request = settings.apply([rule, self.smoke.rule(identities[1], position=(width, 0))])
            result = settings.wait(request, {"trial", "committed", "rejected"})
            if (result.get("error") or {}).get("code") == "busy":
                return None
            assert result["state"] != "rejected", result
            return request, result["state"]
        request, state = compositor.wait_for(applied, "the display settings")
        if state == "trial":
            compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "the card")
            compositor.key(KEY_ENTER)
            settings.wait(request, {"committed"})
        # The card is gone and the window has settled once two captures agree.
        last = [None]

        def settled():
            image = self.reference("settled")
            same = last[0] is not None and image.size == last[0].size and not any(
                high > 3 for _, high in ImageChops.difference(image, last[0]).getextrema())
            last[0] = image
            time.sleep(0.2)
            return same
        compositor.wait_for(settled, "a still desktop")

    def run(self):
        compositor = self.compositor
        compositor.test_input({"type": "motion", "x": 2500.0, "y": 900.0})
        compositor.launch(["python3", "-c", PROBE])
        window = compositor.wait_for(lambda: compositor.snapshot()["windows"], "the probe window")[0]
        x, y, width, height = window["geometry"]
        self.configure()

        assert_same(self.wlr("whole"), self.reference("whole"), "a whole output")
        box = (x + 20, y - 10, x + 20 + width, y - 10 + height // 2)
        region = f"{box[0]},{box[1]},{box[2] - box[0]},{box[3] - box[1]}"
        assert_same(self.wlr("region", "--region", region), self.reference("region").crop(box), "a region")
        second = self.artifacts / "second.ppm"
        self.finish(self.start("wlr-screencopy-client", "--output", "Headless-2", "--save", str(second)))
        assert Image.open(second).size == (1280, 1024)
        print("whole outputs and regions: ok")

        # A second client's pointer motion isn't needed for `copy`, which never waits for damage.
        frames = self.finish(self.start("wlr-screencopy-client", "--output", "Headless-1", "--frames", "30"))
        elapsed = (frames[-1]["time_ns"] - frames[0]["time_ns"]) / 1e9
        assert elapsed > 29 / 60 * 0.9, f"30 copies within {elapsed:.3f} s aren't paced"
        assert frames[0]["dmabuf"][1:] == [1920, 1080], frames[0]
        print("repeated copies: ok")

        # copy_with_damage returns once at once and then only when something changed.
        for cursor in (False, True):
            log = self.artifacts / f"damage-{cursor}.log"
            with log.open("w") as output:
                process = subprocess.Popen(
                    [str(self.binaries / "wlr-screencopy-client"), "--output", "Headless-1", "--frames", "1000",
                     "--damage", *(["--cursor"] if cursor else [])], env=self.env, stdout=output)

            def frames():
                return log.read_text().count("\n")

            def quiet():
                before = frames()
                time.sleep(1)
                return before and frames() == before
            compositor.wait_for(quiet, "copies to stop on a still desktop")
            assert json.loads(log.read_text().splitlines()[0])["damage"] == [[0, 0, 1920, 1080]]
            before = frames()
            if cursor:
                compositor.test_input({"type": "motion", "x": 200.0, "y": 200.0})
            else:
                compositor.launch(["python3", "-c", PROBE])
            compositor.wait_for(lambda: frames() > before, "a copy of the change")
            assert process.poll() is None
            process.kill()
            process.wait()
        print("copy_with_damage: ok")

        # Clients that vanish in the middle of a copy leave the compositor idle.
        for index in range(20):
            process = self.start("wlr-screencopy-client", "--output", "Headless-1", "--frames", "1000")
            process.stdout.readline()
            time.sleep(index / 1000)
            process.kill()
            process.communicate()

        def cpu_ticks():
            fields = Path(f"/proc/{compositor.process.pid}/stat").read_text().rsplit(")", 1)[1].split()
            return int(fields[11]) + int(fields[12])
        time.sleep(0.5)
        before = cpu_ticks()
        time.sleep(1)
        assert cpu_ticks() - before < 50, f"{cpu_ticks() - before} ticks in an idle second"
        print("vanished clients: ok")

        compositor.wait_for(lambda: len(compositor.snapshot()["windows"]) == 2, "the second probe")
        self.configure()
        hidden, shown = self.wlr("no-cursor"), self.wlr("cursor", "--cursor")
        assert_same(hidden, self.reference("no-cursor"), "without the cursor")
        assert_same(shown, self.reference("cursor", "--paint-cursors"), "with the cursor")
        box = ImageChops.difference(hidden, shown).point(lambda value: 255 * (value > 8)).getbbox()
        assert box and abs(box[0] - 200) < 64 and abs(box[1] - 200) < 64 and box[2] - box[0] < 128, box
        print("the cursor: ok")

        # A region that waits for damage has another size in pixels at a new scale.
        process = self.start("wlr-screencopy-client", "--output", "Headless-1", "--damage", "--frames", "1000",
                             "--region", "0,0,300,200")
        self.configure()
        self.configure(scale=1.5)
        _, errors = process.communicate(timeout=15)
        assert process.returncode and "the copy failed" in errors, errors
        print("a scale change during a copy: ok")

        # Buffers keep the mode's orientation. wl_output.transform N means the picture was turned
        # N degrees counter-clockwise, so turning the buffer clockwise makes it upright.
        turns = {"normal": None, "90": Image.Transpose.ROTATE_270, "180": Image.Transpose.ROTATE_180,
                 "270": Image.Transpose.ROTATE_90}
        for transform, scale in (("90", None), ("180", None), ("270", None), ("normal", 1.5), ("90", 1.5)):
            name = f"{transform}-{scale or 1}"
            self.configure(transform=transform, **({"scale": scale} if scale else {}))
            reference = self.reference(name)
            raw = self.wlr(name)
            assert raw.size == (1920, 1080), raw.size
            upright = raw if turns[transform] is None else raw.transpose(turns[transform])
            assert_same(upright, reference, name)
            factor = scale or 1
            # Around the window's corner, at even positions that are whole pixels at 1.5 too.
            x, y, _, _ = compositor.snapshot()["windows"][0]["geometry"]
            left, top = max(x - 20, 0) // 2 * 2, max(y - 20, 0) // 2 * 2
            part = (left, top, left + 300, top + 240)
            raw = self.wlr(f"{name}-region", "--region", f"{part[0]},{part[1]},{part[2] - part[0]},{part[3] - part[1]}")
            upright = raw if turns[transform] is None else raw.transpose(turns[transform])
            assert_same(upright, reference.crop([round(edge * factor) for edge in part]), f"{name} region")
        print("rotated and scaled outputs: ok")

    def close(self):
        self.compositor.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    profile = "release" if args.release else "debug"
    for name in ("screencopy-client", "wlr-screencopy-client"):
        if not (REPOSITORY / "target" / profile / "examples" / name).exists():
            parser.error(f"missing {name}; build with cargo build --workspace --bins --examples")
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-wlr-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    test = Test(profile, artifacts)
    try:
        test.run()
    finally:
        test.close()
    log = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-", "screen capture submission failed"):
        assert marker not in log, f"{marker} in the compositor log"
    print(f"PASS wlr-screencopy. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
