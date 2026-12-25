"""A sound server of a test's own, with one null device each way."""
import os
from pathlib import Path
import re
import signal
import subprocess
import time

PROGRAMS = ("pipewire", "wireplumber", "pipewire-pulse", "pactl")
NO_HARDWARE = """
wireplumber.profiles = {
  main = {
    hardware.audio = disabled
    hardware.bluetooth = disabled
    hardware.video-capture = disabled
  }
}
"""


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
