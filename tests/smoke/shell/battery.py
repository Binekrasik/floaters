#!/usr/bin/env python3
"""Exercise the taskbar's battery indicator against a fake UPower on headless Floaters.

Starts a private bus that stands in for the system bus, serves UPower's display device and the
power profiles on it from a GIO helper, and runs output_config.py's isolated headless
compositor with the shell. It checks that the indicator appears between the clock and the
application buttons at the regular and compact taskbar heights, follows charge and power profile
changes, and leaves when the device goes away, as on a desktop. Captures of the taskbar's end land
in the artifacts directory. It never touches the
real system or session bus or the running desktop.
"""
import os
from pathlib import Path
import signal
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.battery import Battery
from harness.bus import start_private_bus
from harness.headless import Compositor
from harness.pixels import differs


def bar_end(image, height):
    """The taskbar's right half up to the clock, so the minute turning doesn't count as a change."""
    width, total = image.size
    return image.crop((width // 2, total - height, width - 100, total))


def run(binaries, artifacts):
    runtime = Path(tempfile.mkdtemp(prefix="fb-", dir=f"/run/user/{os.getuid()}"))
    system_env = dict(os.environ)
    (artifacts / "system").mkdir(exist_ok=True)
    system_bus = start_private_bus(artifacts / "system", runtime, system_env)
    address = system_env["DBUS_SESSION_BUS_ADDRESS"]
    battery = Battery(artifacts, address)
    os.environ["DBUS_SYSTEM_BUS_ADDRESS"] = address
    compositor = Compositor(binaries, artifacts, ("--shell",))
    try:
        compositor.wait_for(lambda: ("floaters-taskbar", 1) in compositor.shell_layers(), "taskbar", 20)
        compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})

        def capture(name):
            (artifacts / f"{name}.png").unlink(missing_ok=True)
            return compositor.capture("Headless-1", f"{name}.png").convert("RGB")

        def settle(name, height, previous=None):
            """The bar's end once two captures agree, and differs from `previous` when given."""
            last = None
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                image = bar_end(capture(name), height)
                if last is not None and not differs(image, last, tolerance=2) and (previous is None or differs(image, previous, tolerance=2)):
                    image.save(artifacts / f"{name}-bar.png")
                    return image
                last = image
                time.sleep(0.4)
            raise TimeoutError(name)

        regular = settle("regular-85", 44)
        battery.set(True, 23, 1)
        settle("regular-23-charging", 44, regular)
        battery.set(False, 0, 0)
        absent = settle("regular-absent", 44)
        battery.set(True, 85, 2)
        back = settle("regular-85-again", 44, absent)
        assert not differs(back, regular, tolerance=2), "the indicator came back different"
        battery.profile("power-saver")
        saver = settle("regular-85-saver", 44, regular)
        battery.profile("performance")
        performance = settle("regular-85-performance", 44, saver)
        assert differs(performance, regular, tolerance=2), "the performance profile looks balanced"
        battery.set(True, 85, 1)
        charging = settle("regular-85-charging", 44, performance)
        battery.profile("balanced")
        time.sleep(1)
        assert not differs(settle("regular-85-charging-balanced", 44), charging, tolerance=2), "charging hides the profile"
        battery.set(True, 85, 2)
        assert not differs(settle("regular-85-balanced", 44, charging), regular, tolerance=2), "balanced shows no badge"
        print("regular taskbar: ok")

        config = Path(compositor.env["XDG_CONFIG_HOME"]) / "floaters" / "shell.toml"
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text("schema_version = 1\n\n[experimental]\ncompact_taskbar = true\n")
        compositor.wait_for(
            lambda: next(
                (layer["geometry"][3] for layer in compositor.snapshot()["layers"]
                 if layer["namespace"] == "floaters-taskbar" and layer["output"] == 1), None
            ) == 32,
            "compact taskbar",
        )
        compact = settle("compact-85", 32)
        battery.set(True, 100, 4)
        settle("compact-full", 32, compact)
        print("compact taskbar: ok")
    finally:
        compositor.close()
        os.environ.pop("DBUS_SYSTEM_BUS_ADDRESS", None)
        battery.close()
        if system_bus.poll() is None:
            os.killpg(system_bus.pid, signal.SIGTERM)
            system_bus.wait(timeout=5)
    logs.check(artifacts)


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    binaries = arguments.binaries(args)
    artifacts = arguments.artifacts(args, "floaters-battery-")
    run(binaries, artifacts)
    print(f"battery smoke passed; artifacts in {artifacts}")


if __name__ == "__main__":
    main()
