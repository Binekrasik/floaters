#!/usr/bin/env python3
"""Check Super+Shift+S screenshots and the open-file warning on the headless backend.

The screenshot run selects a rectangle over a Vulkan client, then compares the saved PNG with the
output as presented and with what a Wayland client pastes. It also checks that Escape cancels and
that a click without a drag takes the whole output, and that Start and the Alt+Tab switcher stay
open while a screenshot freezes them. The warning run starts the compositor under a
small hard open-file limit, connects idle clients until it comes within its reserve, and checks
that the dialog shows and that Enter dismisses it.
"""
import os
from pathlib import Path
import resource
import socket
import subprocess
import sys
import time

from PIL import Image, ImageChops

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, headless
from harness.keys import (
    BTN_LEFT, KEY_ENTER, KEY_ESC, KEY_LEFTALT, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_S, KEY_TAB,
)

WIDTH, HEIGHT = 1280, 720


class Compositor(headless.Compositor):
    """A headless compositor with one output, a scratch HOME and an optional open-file limit."""

    def __init__(self, binaries, artifacts, file_limit=None, shell=False):
        def limit():
            if file_limit is not None:
                resource.setrlimit(resource.RLIMIT_NOFILE, (file_limit, file_limit))

        super().__init__(binaries, artifacts, ("--shell",) if shell else (), outputs=(f"{WIDTH}x{HEIGHT}@60",),
                         env=dict(HOME=str(artifacts / "home")), preexec_fn=limit)

    def press(self, *codes):
        for code in codes:
            self.test_input({"type": "key", "code": code, "pressed": True})
        for code in reversed(codes):
            self.test_input({"type": "key", "code": code, "pressed": False})

    def motion(self, x, y):
        self.test_input({"type": "motion", "x": float(x), "y": float(y)})

    def button(self, code, pressed):
        self.test_input({"type": "button", "code": code, "pressed": pressed})

    def shot(self, name):
        return self.capture("Headless-1", f"{name}.png")

    def screenshots(self):
        directory = self.home / "Pictures" / "Screenshots"
        return sorted(directory.glob("*.png")) if directory.exists() else []


def dimmed(frozen, reference, point):
    """Whether `point` is clearly darker than in `reference`, judged on its bright channels."""
    pairs = [(f, r) for f, r in zip(frozen.getpixel(point), reference.getpixel(point)) if r > 60]
    return bool(pairs) and all(f < r - 20 for f, r in pairs)


def check_screenshots(binaries, artifacts):
    compositor = Compositor(binaries, artifacts)
    try:
        compositor.launch([str(binaries / "test-window")])
        compositor.wait_for(lambda: compositor.snapshot()["windows"], "Vulkan client")
        x, y, width, height = compositor.snapshot()["windows"][0]["geometry"]
        # The pointer rests outside the selection, so the presented frame matches the frozen one.
        compositor.motion(5, 5)
        time.sleep(1.0)
        reference = compositor.shot("reference")

        # A drag selects a rectangle and saves exactly those pixels.
        compositor.press(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_S)
        frozen = compositor.wait_for(
            lambda: (image := compositor.shot("frozen")) and dimmed(image, reference, (x + 100, y + 100)) and image,
            "dimmed frozen outputs")
        left, top, right, bottom = x + 40, y + 60, x + width - 50, y + height - 30
        compositor.motion(left, top)
        compositor.button(BTN_LEFT, True)
        compositor.motion(right, bottom)
        selecting = compositor.wait_for(
            lambda: (image := compositor.shot("selecting")).getpixel((left + 20, top + 20)) == reference.getpixel(
                (left + 20, top + 20)) and image, "undimmed selection")
        # The client's blue quadrant starts left of the selection.
        assert dimmed(selecting, reference, (left - 8, top + 40)), "the outside of the selection stays dim"
        assert min(selecting.getpixel((left, top + 20))) > 200, "missing selection outline"
        compositor.button(BTN_LEFT, False)
        saved = compositor.wait_for(lambda: compositor.screenshots(), "saved screenshot")[0]
        with Image.open(saved) as image:
            picture = image.convert("RGB")
        assert picture.size == (right - left, bottom - top), picture.size
        expected = reference.crop((left, top, right, bottom))
        difference = ImageChops.difference(picture, expected).getbbox()
        assert difference is None, f"saved pixels differ from the presented frame in {difference}"
        print("drag selection: ok")
        time.sleep(0.3)
        after = compositor.shot("after")
        assert after.getpixel((x + 100, y + 100)) == reference.getpixel((x + 100, y + 100)), "the desktop stayed frozen"

        # A Wayland client pastes the same PNG.
        env = dict(compositor.env, WAYLAND_DISPLAY="wl-smoke")
        types = subprocess.run(["wl-paste", "--list-types"], env=env, capture_output=True, timeout=10, check=True)
        assert types.stdout.decode().split() == ["image/png"], types.stdout
        pasted = subprocess.run(["wl-paste", "--type", "image/png"], env=env, capture_output=True, timeout=10,
                                check=True).stdout
        assert pasted == saved.read_bytes(), "the clipboard holds another picture"
        print("clipboard: ok")

        # Escape cancels without saving.
        compositor.press(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_S)
        compositor.wait_for(lambda: dimmed(compositor.shot("cancelling"), reference, (x + 100, y + 100)), "freeze")
        compositor.press(KEY_ESC)
        compositor.wait_for(
            lambda: compositor.shot("cancelled").getpixel((x + 100, y + 100)) == reference.getpixel((x + 100, y + 100)),
            "Escape ending the screenshot")
        time.sleep(0.5)
        assert len(compositor.screenshots()) == 1, compositor.screenshots()
        print("escape: ok")

        # A click takes the whole output.
        compositor.press(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_S)
        compositor.wait_for(lambda: dimmed(compositor.shot("clicking"), reference, (x + 100, y + 100)), "freeze")
        compositor.button(BTN_LEFT, True)
        compositor.button(BTN_LEFT, False)
        compositor.wait_for(lambda: len(compositor.screenshots()) == 2, "whole-output screenshot")
        newest = max(compositor.screenshots(), key=lambda path: path.stat().st_mtime_ns)
        with Image.open(newest) as image:
            assert image.size == (WIDTH, HEIGHT), image.size
        print("click: ok")

        # Releasing a primary button already held before Super+Shift+S keeps the tool open.
        compositor.motion(5, 5)
        compositor.button(BTN_LEFT, True)
        compositor.press(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_S)
        compositor.wait_for(lambda: dimmed(compositor.shot("held-freeze"), reference, (x + 100, y + 100)), "freeze while held")
        compositor.button(BTN_LEFT, False)
        time.sleep(0.25)
        still_frozen = compositor.shot("held-released")
        assert dimmed(still_frozen, reference, (x + 100, y + 100)), "releasing an already-held button dismissed the screenshot tool"
        assert len(compositor.screenshots()) == 2, compositor.screenshots()
        compositor.press(KEY_ESC)
        compositor.wait_for(
            lambda: compositor.shot("held-cancelled").getpixel((x + 100, y + 100)) == reference.getpixel((x + 100, y + 100)),
            "Escape ending the held-button screenshot")
        print("held button: ok")
    finally:
        compositor.close()


def check_open_popups(binaries, artifacts):
    """Start and the Alt+Tab switcher stay open while a screenshot freezes them."""
    compositor = Compositor(binaries, artifacts, shell=True)
    try:
        for _ in range(2):
            compositor.launch([str(binaries / "test-window")])
        compositor.wait_for(lambda: len(compositor.snapshot()["windows"]) == 2, "Vulkan clients")
        layer = lambda namespace: any(layer["namespace"] == namespace for layer in compositor.snapshot()["layers"])
        compositor.wait_for(lambda: layer("floaters-taskbar"), "taskbar")
        time.sleep(0.5)
        compositor.press(KEY_LEFTMETA)
        compositor.wait_for(lambda: layer("floaters-launcher"), "Start")
        time.sleep(0.4)
        compositor.press(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_S)
        time.sleep(0.6)
        assert layer("floaters-launcher"), "Start closed when the screenshot began"
        compositor.press(KEY_ESC)
        time.sleep(0.3)
        assert layer("floaters-launcher"), "the screenshot's Escape reached Start"
        compositor.press(KEY_LEFTMETA)
        compositor.wait_for(lambda: not layer("floaters-launcher"), "Start closing")
        print("Start: ok")

        compositor.test_input({"type": "key", "code": KEY_LEFTALT, "pressed": True})
        compositor.press(KEY_TAB)
        compositor.wait_for(lambda: compositor.snapshot().get("switcher"), "Alt+Tab")
        compositor.press(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_S)
        time.sleep(0.6)
        assert compositor.snapshot().get("switcher"), "Alt+Tab closed when the screenshot began"
        compositor.press(KEY_ESC)
        time.sleep(0.3)
        assert compositor.snapshot().get("switcher"), "the screenshot's Escape closed Alt+Tab"
        compositor.test_input({"type": "key", "code": KEY_LEFTALT, "pressed": False})
        compositor.wait_for(lambda: not compositor.snapshot().get("switcher"), "Alt+Tab closing")
        print("Alt+Tab: ok")
    finally:
        compositor.close()


def check_file_limit(binaries, artifacts):
    compositor = Compositor(binaries, artifacts, file_limit=384)
    connections = []
    try:
        time.sleep(1.0)
        blank = compositor.shot("before-warning")
        centre = (WIDTH // 2, HEIGHT // 2)
        pid = compositor.process.pid
        # Idle connections each hold a descriptor in the compositor until it nears its limit.
        while len(os.listdir(f"/proc/{pid}/fd")) < 384 - 20:
            connection = socket.socket(socket.AF_UNIX)
            connection.connect(str(compositor.runtime / "wl-smoke"))
            connections.append(connection)
            time.sleep(0.002)
        warning = compositor.wait_for(
            lambda: (image := compositor.shot("warning")).getpixel(centre) != blank.getpixel(centre) and image,
            "open-file warning", timeout=5)
        assert "out of open files" in (artifacts / "floaters.log").read_text(errors="replace")
        for connection in connections:
            connection.close()
        connections.clear()
        compositor.press(KEY_ENTER)
        compositor.wait_for(lambda: compositor.shot("dismissed").getpixel(centre) == blank.getpixel(centre),
                            "Enter dismissing the warning")
        print("open-file warning: ok")
        return warning
    finally:
        for connection in connections:
            connection.close()
        compositor.close()


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    binaries = arguments.binaries(args)
    artifacts = arguments.artifacts(args, "fss-")
    for name in ("screenshot", "popups", "file-limit"):
        (artifacts / name).mkdir(parents=True, exist_ok=True)
    check_screenshots(binaries, artifacts / "screenshot")
    check_open_popups(binaries, artifacts / "popups")
    check_file_limit(binaries, artifacts / "file-limit")
    print(f"PASS screenshots, clipboard, frozen popups and the open-file warning. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
