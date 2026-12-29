#!/usr/bin/env python3
"""Check that headless Floaters survives a thousand windows and keeps answering.

One crowd of windows in shared memory and one in GPU buffers, each in a session of its own: they
open over a few connections, show in Alt+Tab from the first page to the last and in the overview,
which pans and zooms until all are in view, redraw there, and go away together when their program dies. Throughout, the compositor
has to answer its IPC well before its supervisor would take it for stuck and kill it. Prints how
long each step took.
"""
from concurrent.futures import ThreadPoolExecutor
import os
import signal
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, ipc, logs, process
from harness.headless import Compositor
from harness.keys import KEY_DOWN, KEY_ESC, KEY_LEFTALT, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_TAB

# The supervisor kills the compositor after five seconds without a turn of its event loop.
SLOWEST_ANSWER = 4.0
# Closing everything at once must not stop the desktop. It took a second when every window that went
# away had all others arranged anew.
SLOWEST_WHILE_CLOSING = 0.4
# Seconds without a new window that count as stuck, and for all of them to open.
STALLED, OPENING = 15.0, 120.0
CONNECTIONS = 8
# Far more pointer events than fit in a client's socket and libwayland's own buffer of 4 KiB.
MOTIONS = 2000
CROWDS = {"shared memory": (), "GPU buffers": ("--dmabuf",)}


class Crowd:
    def __init__(self, binaries, artifacts, count, options, shell):
        self.count = count
        self.compositor = Compositor(binaries, artifacts, outputs=("1920x1080@60",),
                                     extra_arguments=("--shell",) if shell else ())
        self.program = [str(binaries / "window-crowd"), str(count), str(CONNECTIONS), *options]
        self.slowest = 0.0
        self.report = []

    def request(self, command):
        """The answer to `command`, which has to come in time."""
        assert self.compositor.process.poll() is None, (
            f"the compositor exited with {self.compositor.process.returncode}")
        started = time.monotonic()
        response = ipc.request(self.compositor.socket, command, timeout=SLOWEST_ANSWER)
        self.slowest = max(self.slowest, time.monotonic() - started)
        assert response["error"] is None, response
        return response["snapshot"]

    def snapshot(self):
        return self.request({"type": "snapshot"})

    def key(self, code, pressed):
        self.request({"type": "test_input", "event": {"type": "key", "code": code, "pressed": pressed}})

    def tap(self, code):
        self.key(code, True)
        self.key(code, False)

    def hold(self, seconds):
        """Lets the compositor draw for a while and checks that it keeps answering."""
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.snapshot()
            time.sleep(0.05)

    def step(self, name, action):
        self.slowest = 0.0
        started = time.monotonic()
        action()
        self.report.append(
            f"  {name}: {time.monotonic() - started:.1f} s, slowest answer {self.slowest * 1000:.0f} ms")

    def open(self):
        self.client = self.compositor.launch(self.program)
        started = progressed = time.monotonic()
        opened = 0
        while opened < self.count:
            now = time.monotonic()
            assert self.client.poll() is None, "the client exited while opening windows"
            assert now - progressed < STALLED, f"no new window after {opened} for {STALLED} s"
            assert now - started < OPENING, f"only {opened} windows after {OPENING} s"
            count = len(self.snapshot()["windows"])
            if count != opened:
                opened, progressed = count, now
            time.sleep(0.05)

    def freeze(self):
        """The program stops for a moment while the pointer moves over one of its windows. The events
        it misses have to wait for it, as a client that loses its connection loses every window."""
        desktop = self.snapshot()
        x, y, width, height = next(
            window["geometry"] for window in desktop["windows"] if window["id"] == desktop["focused"])
        os.killpg(self.client.pid, signal.SIGSTOP)
        try:
            for step in range(MOTIONS):
                self.request({"type": "test_input", "event": {
                    "type": "motion", "x": x + width / 2 + step % 40, "y": y + height / 2}})
        finally:
            os.killpg(self.client.pid, signal.SIGCONT)
        self.hold(0.5)
        assert self.client.poll() is None, "the program lost its connection while it was busy"
        assert len(self.snapshot()["windows"]) == self.count, "windows vanished with their connection"

    def switch(self):
        """Alt+Tab, a row at a time from the first page to the last, and then to a window there."""
        self.key(KEY_LEFTALT, True)
        self.tap(KEY_TAB)
        cards = self.snapshot()["switcher"]["cards"]
        columns = sum(card["geometry"][1] == cards[0]["geometry"][1] for card in cards)
        for _ in range(self.count // columns - 1):
            self.tap(KEY_DOWN)
        self.hold(0.5)
        chosen = self.snapshot()["switcher"]["selected"]
        self.key(KEY_LEFTALT, False)
        assert self.snapshot()["focused"] == chosen, "Alt+Tab activates the window it chose"

    def overview(self):
        """Every window at once, for longer than the cards take to arrive."""
        for code in (KEY_LEFTMETA, KEY_LEFTSHIFT):
            self.key(code, True)
        self.tap(KEY_TAB)
        for code in (KEY_LEFTSHIFT, KEY_LEFTMETA):
            self.key(code, False)
        self.hold(2.0)
        assert self.snapshot()["overview"], "the overview is open"
        self.compositor.capture("Headless-1", "overview.png")
        self.request({"type": "test_input", "event": {"type": "motion", "x": 960, "y": 440}})
        for _ in range(60):
            self.request({"type": "test_input", "event": {"type": "touchpad_scroll", "dx": 30, "dy": 20}})
            time.sleep(0.008)
        self.request({"type": "test_input", "event": {"type": "touchpad_scroll", "dx": 0, "dy": 0}})
        self.hold(1.0)
        for _ in range(20):
            self.request({"type": "test_input", "event": {"type": "wheel", "v120": 120}})
        self.hold(1.5)
        self.compositor.capture("Headless-1", "overview-zoomed-out.png")
        self.tap(KEY_ESC)
        self.hold(1.0)
        assert not self.snapshot()["overview"], "Escape closes the overview"

    def leave(self):
        """The program dies, and every window with it."""
        process.stop([self.client])
        deadline = time.monotonic() + STALLED
        while self.snapshot()["windows"]:
            assert time.monotonic() < deadline, "windows stay behind their program"
            time.sleep(0.05)
        self.hold(0.5)
        assert self.slowest < SLOWEST_WHILE_CLOSING, f"closing blocked for {self.slowest:.2f} s"

    def run(self):
        self.step(f"open {self.count} windows", self.open)
        self.step("frozen program", self.freeze)
        self.step("Alt+Tab", self.switch)
        self.step("overview", self.overview)
        self.step("close all", self.leave)


def check(name, binaries, artifacts, count, options, shell):
    artifacts.mkdir()
    crowd = Crowd(binaries, artifacts, count, options, shell)
    try:
        crowd.run()
    except Exception as error:
        steps = "\n".join(crowd.report)
        raise AssertionError(f"{name}, after\n{steps}\n{logs.read(artifacts / 'floaters.log')[-600:]}") from error
    finally:
        crowd.compositor.close()
    logs.check(artifacts)
    return "\n".join([f"{name}:", *crowd.report])


def main():
    parser = arguments.parser(__doc__.splitlines()[0])
    parser.add_argument("--windows", type=int, default=1000, help="windows in each crowd")
    parser.add_argument("--shell", action="store_true", help="run the taskbar as well")
    args = parser.parse_args()
    if args.windows < 100:
        parser.error("fewer than 100 windows make no crowd")
    arguments.require_binaries(parser, args, "floaters", "window-crowd", *(("floaters-shell",) if args.shell else ()))
    binaries, artifacts = arguments.binaries(args), arguments.artifacts(args, "many-")
    with ThreadPoolExecutor() as pool:
        crowds = [
            pool.submit(check, name, binaries, artifacts / str(index), args.windows, options, args.shell)
            for index, (name, options) in enumerate(CROWDS.items())
        ]
        for crowd in crowds:
            print(crowd.result(), flush=True)
    print(f"many windows passed; artifacts: {artifacts}")


if __name__ == "__main__":
    main()
