#!/usr/bin/env python3
"""Check that a laptop's own screen follows its lid on headless Floaters.

A fake logind on a private bus moves the lid of a compositor whose simulated outputs include an
`eDP-1`. Asserts that closing the lid turns that output off, alone or beside a monitor, and hands
its windows to the monitor; that opening it restores the configured layout; that a display settings
change saved with the lid closed keeps the screen enabled; that a display trial can't hold it on;
that a lid closed before startup counts; and that a stranger on the bus can't move the lid.

It never touches the real system or session bus, the lid or the running desktop.
"""
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor, Settings, rule
from harness.logind import Logind

sys.dont_write_bytecode = True
PANEL, MONITOR = "eDP-1", "HDMI-A-1"
PANEL_OUTPUT = f"1920x1080@60;connector={PANEL}"
MONITOR_OUTPUT = f"1280x1024@60;connector={MONITOR}"
FOLLOWING = "following logind's Lock and Unlock"


class Laptop:
    """A compositor and the logind that moves its lid."""

    def __init__(self, binaries, artifacts, outputs, lid_closed=False):
        artifacts.mkdir(exist_ok=True)
        self.binaries = binaries
        self.logind = Logind(artifacts, lid_closed)
        try:
            self.compositor = Compositor(binaries, artifacts, ("--logind",), outputs=outputs, env=self.logind.env)
        except BaseException:
            self.logind.close()
            raise
        self.log = artifacts / "floaters.log"

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.compositor.close()
        self.logind.close()

    def wait_for_logind(self):
        self.compositor.wait_for(lambda: FOLLOWING in logs.read(self.log), "logind")

    def lid(self, state, layout):
        self.logind.tell(f"lid {state}")
        self.wait_for_layout(layout, f"the outputs with the lid {state}")

    def wait_for_layout(self, layout, what):
        self.compositor.wait_for(lambda: self.compositor.geometry() == layout, what)

    def launch_window(self):
        self.compositor.launch([str(self.binaries / "test-window")])
        return self.window()

    def window(self):
        windows = self.compositor.wait_for(lambda: self.compositor.snapshot()["windows"], "the window")
        names = {output["id"]: output["name"] for output in self.compositor.snapshot()["outputs"]}
        return names.get(windows[0]["output"]), windows[0]["geometry"]

    def configured(self):
        """What display settings show: each output's enablement and position."""
        return {output["identity"]["connector"]: (output["current"]["enabled"], tuple(output["current"]["position"]))
                for output in self.compositor.outputs()["outputs"]}


def run_docked(binaries, artifacts):
    both = {PANEL: [0, 0, 1920, 1080], MONITOR: [1920, 0, 1280, 1024]}
    with Laptop(binaries, artifacts, (PANEL_OUTPUT, MONITOR_OUTPUT)) as laptop:
        compositor = laptop.compositor
        laptop.wait_for_logind()
        settings = Settings(compositor)
        identities = {output["identity"]["connector"]: output["identity"]
                      for output in compositor.outputs()["outputs"]}

        def rules(monitor_position):
            return [rule(identities[PANEL]), rule(identities[MONITOR], position=monitor_position)]
        settings.wait(settings.apply(rules((1920, 0)), save=True), {"committed"})
        laptop.wait_for_layout(both, "the panel beside the monitor")
        compositor.test_input({"type": "motion", "x": 700.0, "y": 500.0})
        assert laptop.launch_window()[0] == PANEL

        monitor_alone = {MONITOR: both[MONITOR]}
        laptop.lid("closed", monitor_alone)
        name, geometry = laptop.window()
        assert name == MONITOR and geometry[0] >= 1920, (name, geometry)
        assert compositor.capture(MONITOR, "closed.png").size == (1280, 1024)
        assert laptop.configured() == {PANEL: (True, (0, 0)), MONITOR: (True, (1920, 0))}, laptop.configured()
        laptop.lid("open", both)
        compositor.wait_for(lambda: compositor.try_capture(PANEL), "a frame on the reopened panel")
        print("lid with a monitor: ok")

        laptop.lid("closed", monitor_alone)
        settings.wait(settings.apply(rules((1920, 56)), save=True), {"committed"})
        laptop.wait_for_layout({MONITOR: [1920, 56, 1280, 1024]}, "the moved monitor")
        assert "enabled = false" not in compositor.config.read_text(), compositor.config.read_text()
        laptop.lid("open", {PANEL: both[PANEL], MONITOR: [1920, 56, 1280, 1024]})
        print("settings saved with the lid closed: ok")

        portrait = [rule(identities[PANEL]), rule(identities[MONITOR], position=(1920, 56), transform="90")]
        request = settings.apply(portrait)
        settings.wait(request, {"trial"})
        # Like a hotplug, the lid takes back a layout nobody has confirmed, and the panel stays off.
        laptop.lid("closed", {MONITOR: [1920, 56, 1280, 1024]})
        settings.wait(request, {"reverted"})
        laptop.lid("open", {PANEL: both[PANEL], MONITOR: [1920, 56, 1280, 1024]})
        print("lid closed during a display trial: ok")

        laptop.logind.tell("forge lid")
        time.sleep(0.5)
        assert PANEL in compositor.geometry(), "a stranger closed the lid"
        print("forged lid signals: ok")


def run_alone(binaries, artifacts):
    panel = {PANEL: [0, 0, 1920, 1080]}
    with Laptop(binaries, artifacts, (PANEL_OUTPUT,)) as laptop:
        laptop.wait_for_logind()
        before = laptop.launch_window()
        for _ in range(3):
            laptop.lid("closed", {})
            assert len(laptop.compositor.snapshot()["windows"]) == 1
            laptop.lid("open", panel)
            assert laptop.window() == before, (laptop.window(), before)
        laptop.compositor.wait_for(lambda: laptop.compositor.try_capture(PANEL), "a frame on the reopened panel")
    print("lid of a laptop alone: ok")


def run_closed_at_startup(binaries, artifacts):
    with Laptop(binaries, artifacts, (PANEL_OUTPUT, MONITOR_OUTPUT), lid_closed=True) as laptop:
        laptop.compositor.wait_for(lambda: list(laptop.compositor.geometry()) == [MONITOR], "the panel to go dark")
        laptop.logind.tell("lid open")
        laptop.compositor.wait_for(lambda: PANEL in laptop.compositor.geometry(), "the panel to come on")
    print("lid closed before startup: ok")


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    binaries = arguments.binaries(args)
    arguments.require_binaries(parser, args, "floaters", "test-window")
    artifacts = arguments.artifacts(args, "floaters-lid-")
    for name, run in (("docked", run_docked), ("alone", run_alone), ("startup", run_closed_at_startup)):
        run(binaries, artifacts / name)
        logs.check(artifacts / name)
    print(f"PASS the laptop lid. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
