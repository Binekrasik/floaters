#!/usr/bin/env python3
"""Check Super+Shift+S screenshots and the open-file warning on the headless backend.

The screenshot run selects a rectangle over a Vulkan client, then compares the saved PNG with the
output as presented and with what a Wayland client pastes. It also checks that Escape cancels and
that a click without a drag takes the whole output, and that Start and the Alt+Tab switcher stay
open while a screenshot freezes them. The warning run starts the compositor under a
small hard open-file limit, connects idle clients until it comes within its reserve, and checks
that the dialog shows and that Enter dismisses it.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import resource
import socket
import subprocess
import tempfile
import time

from PIL import Image, ImageChops

REPOSITORY = Path(__file__).resolve().parent.parent
KEY_ESC, KEY_TAB, KEY_ENTER, KEY_S, KEY_LEFTSHIFT, KEY_LEFTALT, KEY_LEFTMETA = 1, 15, 28, 31, 42, 56, 125
LEFT, RIGHT = 0x110, 0x111
WIDTH, HEIGHT = 1280, 720


def output_smoke():
    spec = importlib.util.spec_from_file_location("output_smoke", REPOSITORY / "scripts/output-config-smoke.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Compositor(output_smoke().Compositor):
    """A headless compositor with one output, a scratch HOME and an optional open-file limit."""

    def __init__(self, profile, artifacts, file_limit=None, shell=False):
        self.artifacts = artifacts
        self.runtime = Path(tempfile.mkdtemp(prefix="fs-", dir=f"/run/user/{os.getuid()}"))
        os.chmod(self.runtime, 0o700)
        self.home = artifacts / "home"
        for name in ("config", "state", "data"):
            (self.home / name).mkdir(parents=True, exist_ok=True)
        self.env = {key: value for key, value in os.environ.items() if key not in ("WAYLAND_DISPLAY", "DISPLAY")}
        self.env.update(HOME=str(self.home), XDG_RUNTIME_DIR=str(self.runtime),
                        XDG_CONFIG_HOME=str(self.home / "config"), XDG_STATE_HOME=str(self.home / "state"),
                        XDG_DATA_HOME=str(self.home / "data"))

        def limit():
            if file_limit is not None:
                resource.setrlimit(resource.RLIMIT_NOFILE, (file_limit, file_limit))

        self.services = [output_smoke().start_private_bus(artifacts, self.runtime, self.env)]
        self.log = open(artifacts / "floaters.log", "wb")
        self.process = subprocess.Popen(
            [str(REPOSITORY / "target" / profile / "floaters"), "--backend", "headless", "--socket", "wl-smoke",
             "--no-xwayland", "--test-input", "--headless-output", f"{WIDTH}x{HEIGHT}@60",
             *(["--shell"] if shell else [])],
            env=self.env, stdout=self.log, stderr=subprocess.STDOUT, start_new_session=True, preexec_fn=limit)
        self.socket = self.runtime / "wl-smoke.floaters-ipc"
        self.wait_for(lambda: self.socket.exists(), "IPC socket")
        self.clients = []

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


def check_screenshots(profile, artifacts):
    compositor = Compositor(profile, artifacts)
    try:
        compositor.launch([str(REPOSITORY / "target" / profile / "examples/window")])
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
        compositor.button(LEFT, True)
        compositor.motion(right, bottom)
        selecting = compositor.wait_for(
            lambda: (image := compositor.shot("selecting")).getpixel((left + 20, top + 20)) == reference.getpixel(
                (left + 20, top + 20)) and image, "undimmed selection")
        # The client's blue quadrant starts left of the selection.
        assert dimmed(selecting, reference, (left - 8, top + 40)), "the outside of the selection stays dim"
        assert min(selecting.getpixel((left, top + 20))) > 200, "missing selection outline"
        compositor.button(LEFT, False)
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
        compositor.button(LEFT, True)
        compositor.button(LEFT, False)
        compositor.wait_for(lambda: len(compositor.screenshots()) == 2, "whole-output screenshot")
        newest = max(compositor.screenshots(), key=lambda path: path.stat().st_mtime_ns)
        with Image.open(newest) as image:
            assert image.size == (WIDTH, HEIGHT), image.size
        print("click: ok")

        # Releasing a primary button already held before Super+Shift+S keeps the tool open.
        compositor.motion(5, 5)
        compositor.button(LEFT, True)
        compositor.press(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_S)
        compositor.wait_for(lambda: dimmed(compositor.shot("held-freeze"), reference, (x + 100, y + 100)), "freeze while held")
        compositor.button(LEFT, False)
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


def check_open_popups(profile, artifacts):
    """Start and the Alt+Tab switcher stay open while a screenshot freezes them."""
    compositor = Compositor(profile, artifacts, shell=True)
    try:
        for _ in range(2):
            compositor.launch([str(REPOSITORY / "target" / profile / "examples/window")])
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


def check_file_limit(profile, artifacts):
    compositor = Compositor(profile, artifacts, file_limit=384)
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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    profile = "release" if args.release else "debug"
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="fss-"))
    for name in ("screenshot", "popups", "file-limit"):
        (artifacts / name).mkdir(parents=True, exist_ok=True)
    check_screenshots(profile, artifacts / "screenshot")
    check_open_popups(profile, artifacts / "popups")
    check_file_limit(profile, artifacts / "file-limit")
    print(f"PASS screenshots, clipboard, frozen popups and the open-file warning. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
