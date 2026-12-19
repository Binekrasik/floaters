#!/usr/bin/env python3
"""Exercise the shell's volume and microphone controls against a private PipeWire.

Starts PipeWire and its PulseAudio server in the isolated headless compositor's own runtime
directory, with a null output and a null microphone. Its WirePlumber has every hardware monitor
turned off, so nothing opens a real sound device, and the running desktop's server is never
reached. It checks that the status
area shows the devices, that the icons follow changes other programs make, and that the volume
keys turn the output up and down. Captures of the taskbar's end land in the artifacts directory.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time

REPOSITORY = Path(__file__).resolve().parent.parent
KEY_VOLUMEDOWN = 114
KEY_VOLUMEUP = 115
NO_HARDWARE = """
wireplumber.profiles = {
  main = {
    hardware.audio = disabled
    hardware.bluetooth = disabled
    hardware.video-capture = disabled
  }
}
"""


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), REPOSITORY / "scripts" / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Sound:
    """PipeWire, WirePlumber and the PulseAudio server in `runtime`, with one null device each way."""

    def __init__(self, runtime, env, artifacts):
        self.env = {key: value for key, value in env.items() if not key.startswith(("PULSE_", "PIPEWIRE_"))}
        self.env["PULSE_SERVER"] = f"unix:{runtime}/pulse/native"
        self.processes = []
        rules = Path(env["XDG_CONFIG_HOME"]) / "wireplumber" / "wireplumber.conf.d" / "no-hardware.conf"
        rules.parent.mkdir(parents=True, exist_ok=True)
        rules.write_text(NO_HARDWARE)
        for command, ready in (("pipewire", "pipewire-0"), ("wireplumber", None), ("pipewire-pulse", "pulse/native")):
            with open(artifacts / f"{command}.log", "wb") as log:
                self.processes.append(subprocess.Popen(
                    [command], env=self.env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
                ))
            deadline = time.monotonic() + 10
            while ready and not (runtime / ready).exists():
                assert time.monotonic() < deadline, f"{command} did not start"
                time.sleep(0.05)
        self.pactl("load-module", "module-null-sink", "sink_name=out")
        self.pactl(
            "load-module", "module-null-sink", "media.class=Audio/Source/Virtual", "sink_name=mic", "channel_map=mono"
        )
        deadline = time.monotonic() + 10
        while re.findall(r"Default (?:Sink|Source): (.*)", self.pactl("info")) != ["out", "mic"]:
            assert time.monotonic() < deadline, self.pactl("info")
            time.sleep(0.1)
        devices = [line.split()[1] for line in self.pactl("list", "short", "sinks").splitlines()]
        assert devices == ["out"], f"unexpected outputs: {devices}"
        for process in self.processes:
            opened = [os.readlink(path) for path in Path(f"/proc/{process.pid}/fd").iterdir()]
            assert not any(path.startswith("/dev/snd/pcm") for path in opened), "a real sound device is open"

    def pactl(self, *arguments):
        return subprocess.check_output(
            ["pactl", *arguments], env=dict(self.env, LC_ALL="C"), text=True, timeout=10
        )

    def volume(self, kind, name):
        return int(re.search(r"(\d+)%", self.pactl(f"get-{kind}-volume", name)).group(1))

    def muted(self, kind, name):
        return "yes" in self.pactl(f"get-{kind}-mute", name)

    def close(self):
        for process in reversed(self.processes):
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=5)


def differs(a, b):
    return a.size != b.size or a.tobytes() != b.tobytes()


def run(profile, artifacts):
    smoke = load("output-config-smoke")
    os.environ.pop("PULSE_SERVER", None)
    compositor = smoke.Compositor(profile, artifacts, ("--shell",))
    sound = None
    try:
        compositor.wait_for(lambda: ("floaters-taskbar", 1) in smoke.shell_layers(compositor), "taskbar", 20)
        compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})

        def capture(name):
            (artifacts / f"{name}.png").unlink(missing_ok=True)
            return compositor.capture("Headless-1", f"{name}.png").convert("RGB")

        def settle(name, previous=None):
            """The taskbar's end once two captures agree, and differs from `previous` when given."""
            last = None
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                image = capture(name)
                width, height = image.size
                # Left of the clock, so the minute turning doesn't count as a change.
                image = image.crop((width - 260, height - 44, width - 92, height))
                if last is not None and not differs(image, last) and (previous is None or differs(image, previous)):
                    image.save(artifacts / f"{name}-bar.png")
                    return image
                last = image
                time.sleep(0.2)
            raise TimeoutError(name)

        silent = settle("no-server")
        sound = Sound(compositor.runtime, compositor.env, artifacts)
        icons = {}
        last = silent
        sound.pactl("set-sink-volume", "out", "90%")
        for volume in (100, 60, 20, 0):
            sound.pactl("set-sink-volume", "out", f"{volume}%")
            last = icons[volume] = settle(f"volume-{volume}", last)
        sound.pactl("set-sink-volume", "out", "60%")
        assert not differs(settle("volume-60-again", last), icons[60]), "the icon came back different"
        sound.pactl("set-sink-mute", "out", "1")
        assert not differs(settle("volume-muted", icons[60]), icons[0]), "muted shows as 0 %"
        sound.pactl("set-source-mute", "mic", "1")
        settle("microphone-muted", icons[0])
        sound.pactl("set-source-mute", "mic", "0")
        print("indicators: ok")

        # Turning down keeps the output muted; turning up unmutes it.
        compositor.key(KEY_VOLUMEDOWN)
        compositor.wait_for(lambda: sound.volume("sink", "out") == 55, "volume down")
        assert sound.muted("sink", "out")
        for _ in range(3):
            compositor.key(KEY_VOLUMEUP)
        compositor.wait_for(lambda: sound.volume("sink", "out") == 70, "three steps up")
        compositor.wait_for(lambda: not sound.muted("sink", "out"), "unmute")
        compositor.test_input({"type": "key", "code": KEY_VOLUMEUP, "pressed": True})
        compositor.wait_for(lambda: sound.volume("sink", "out") == 100, "a held key repeats")
        compositor.test_input({"type": "key", "code": KEY_VOLUMEUP, "pressed": False})
        print("volume keys: ok")

        last = settle("before-restart")
        sound.close()
        sound = None
        settle("server-gone", last)
        sound = Sound(compositor.runtime, compositor.env, artifacts)
        settle("server-back", silent)
        print("server restart: ok")
    finally:
        if sound:
            sound.close()
        compositor.close()
    log = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-"):
        assert marker not in log, f"{marker} in compositor log"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="use target/release binaries")
    parser.add_argument("--artifacts", type=Path, help="fresh directory for logs and captures")
    arguments = parser.parse_args()
    for tool in ("pipewire", "wireplumber", "pipewire-pulse", "pactl"):
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    profile = "release" if arguments.release else "debug"
    artifacts = arguments.artifacts or Path(tempfile.mkdtemp(prefix="floaters-sound-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    run(profile, artifacts)
    print(f"sound smoke passed; artifacts in {artifacts}")


if __name__ == "__main__":
    main()
