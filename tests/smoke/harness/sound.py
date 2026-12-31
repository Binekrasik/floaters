"""A sound server of a test's own, with one null device each way."""
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time

PROGRAMS = ("pipewire", "wireplumber", "pipewire-pulse", "pactl", "pacat")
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

    def stream(self, name, binary, record=False, device=None, pid=None):
        """An application called `name` that plays silence or records, until its process ends. It says that it is the
        process `pid` if that is given."""
        command = ["pacat", "--record" if record else "--playback", "--raw", f"--client-name={name}",
                   f"--property=application.name={name}", f"--property=application.process.binary={binary}"]
        if device:
            command.append(f"--device={device}")
        if pid:
            command.append(f"--property=application.process.id={pid}")
        command.append("/dev/null" if record else "/dev/zero")
        process = subprocess.Popen(command, env=self.env, start_new_session=True)
        self.processes.append(process)
        return process

    def streams(self, kind):
        """The volume in percent and whether it is muted for each `sink-input` or `source-output`, as a sorted list
        of (application, percent, muted)."""
        listed = json.loads(self.pactl("--format=json", "list", f"{kind}s"))
        return sorted(
            (
                stream["properties"].get("application.name", ""),
                max(int(channel["value_percent"].rstrip("%")) for channel in stream["volume"].values()),
                stream["mute"],
            )
            for stream in listed
        )

    def close(self):
        for process in reversed(self.processes):
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=5)
