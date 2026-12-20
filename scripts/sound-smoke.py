#!/usr/bin/env python3
"""Exercise the shell's volume and microphone controls against a private PipeWire.

Starts PipeWire and its PulseAudio server in the isolated headless compositor's own runtime
directory, with a null output and a null microphone. Its WirePlumber has every hardware monitor
turned off, so nothing opens a real sound device, and the running desktop's server is never
reached. It checks that the status area shows the devices, that the icons follow changes other
programs make, that the volume keys and scrolling over the icons turn the devices up and down, that the volume slider comes and
goes with changes, and that the sound panel's sliders and mute buttons work. Captures land in the
artifacts directory.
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

from PIL import ImageChops

REPOSITORY = Path(__file__).resolve().parent.parent
KEY_ESCAPE = 1
KEY_T = 20
KEY_ENTER = 28
KEY_LEFT = 105
KEY_RIGHT = 106
KEY_END = 107
KEY_VOLUMEDOWN = 114
KEY_VOLUMEUP = 115
KEY_LEFTMETA = 125
# The panel's measures in the shell's sound.rs, at the default text size.
MARGIN = 24
PADDING = 8
ROW_GAP = 2
ROW = 28
# From the screen's right edge to the status area, past the clock and the show-desktop button.
STATUS_END = 96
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
    """Whether two captures differ by more than the one step the compositor's dithering may add."""
    return a.size != b.size or any(high > 1 for _, high in ImageChops.difference(a, b).getextrema())


def popup(compositor, namespace):
    """The geometry of the layer surface called `namespace` on the first output, or None."""
    return next(
        (
            layer["geometry"]
            for layer in compositor.snapshot()["layers"]
            if (layer["namespace"], layer["output"]) == (namespace, 1)
        ),
        None,
    )


def check_slider(compositor, sound):
    """The volume slider shows for a change and leaves by itself, but not from under the pointer."""

    def gone():
        return popup(compositor, "floaters-volume") is None

    compositor.wait_for(gone, "the slider leaves after the last key")
    sound.pactl("set-source-volume", "mic", "45%")
    time.sleep(0.5)
    assert gone(), "the microphone doesn't show the slider"
    sound.pactl("set-sink-volume", "out", "62%")
    x, y, width, height = compositor.wait_for(lambda: popup(compositor, "floaters-volume"), "slider for a change")
    shown = time.monotonic()
    time.sleep(0.4)
    compositor.capture("Headless-1", "slider.png")
    compositor.wait_for(gone, "the slider leaves")
    assert 1.0 < time.monotonic() - shown < 3.0, "the slider stays about 1.5 s"

    # At the top of the range a key moves nothing and still shows the slider.
    sound.pactl("set-sink-volume", "out", "100%")
    compositor.wait_for(lambda: not gone(), "slider at 100 %")
    compositor.wait_for(gone, "the slider leaves again")
    compositor.key(KEY_VOLUMEUP)
    compositor.wait_for(lambda: not gone(), "slider for a key at the limit")
    compositor.test_input({"type": "motion", "x": x + width / 2, "y": y + height / 2})
    time.sleep(2.5)
    assert not gone(), "the slider stays under the pointer"
    compositor.click(x + width / 2, y + height / 2)
    compositor.wait_for(lambda: 35 < sound.volume("sink", "out") < 65, "a click on the slider")
    compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
    compositor.wait_for(gone, "the slider leaves after the pointer")
    print("volume slider: ok")


def check_scrolling(compositor, sound):
    """Scrolling over an icon turns its device, one step per whole notch."""
    screen_width, screen_height = compositor.capture("Headless-1", "before-scroll.png").size
    # The speaker's middle is 16 px from the area's end, and the microphone's 24 px before it.
    speaker = screen_width - STATUS_END - 16
    sound.pactl("set-sink-volume", "out", "50%")
    sound.pactl("set-source-volume", "mic", "50%")
    sound.pactl("set-source-mute", "mic", "0")

    def wheel(x, *notches):
        compositor.test_input({"type": "motion", "x": x, "y": screen_height - 22})
        for notch in notches:
            compositor.test_input({"type": "wheel", "v120": notch})

    def volumes():
        return sound.volume("sink", "out"), sound.volume("source", "mic")

    compositor.wait_for(lambda: volumes() == (50, 50), "both at 50 %")
    compositor.wait_for(lambda: popup(compositor, "floaters-volume") is None, "no slider before scrolling")
    wheel(speaker - 24, -120, -120, -120)
    compositor.wait_for(lambda: volumes() == (50, 56), "microphone up")
    over_microphone = compositor.wait_for(lambda: popup(compositor, "floaters-volume"), "the microphone's slider")
    time.sleep(0.4)
    compositor.capture("Headless-1", "scroll-microphone.png")
    wheel(speaker - 24, 240)
    compositor.wait_for(lambda: volumes() == (50, 52), "microphone down")

    wheel(speaker, -120, -120)
    compositor.wait_for(lambda: volumes() == (54, 52), "output up")
    compositor.wait_for(
        lambda: popup(compositor, "floaters-volume") not in (None, over_microphone), "the slider moves to the output"
    )
    compositor.capture("Headless-1", "scroll-glide.png")
    # While the slider glides its surface covers both places, so its left edge moves at the end.
    compositor.wait_for(
        lambda: (popup(compositor, "floaters-volume") or [0])[0] > over_microphone[0], "the slider settles"
    )
    compositor.capture("Headless-1", "scroll-output.png")
    wheel(speaker, 30, 30, 30)
    time.sleep(0.5)
    assert volumes() == (54, 52), "part of a notch moves nothing"
    wheel(speaker, 30)
    compositor.wait_for(lambda: volumes() == (52, 52), "four quarters make a step")

    # Turning up unmutes the output and leaves the microphone muted.
    for kind, name in (("sink", "out"), ("source", "mic")):
        sound.pactl(f"set-{kind}-mute", name, "1")
    time.sleep(0.3)
    wheel(speaker, -120)
    wheel(speaker - 24, -120)
    compositor.wait_for(lambda: volumes() == (54, 54), "both up while muted")
    compositor.wait_for(lambda: not sound.muted("sink", "out"), "scrolling up unmutes the output")
    assert sound.muted("source", "mic")
    sound.pactl("set-source-mute", "mic", "0")
    compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
    compositor.wait_for(lambda: popup(compositor, "floaters-volume") is None, "the slider leaves")

    # The microphone's slider works like the output's.
    wheel(speaker - 24, -120)
    x, y, width, height = compositor.wait_for(lambda: popup(compositor, "floaters-volume"), "the slider again")
    compositor.click(x + width / 2 + 30, y + height / 2)
    compositor.wait_for(lambda: volumes()[1] > 60, "a click on the microphone's slider")
    assert volumes()[0] == 54, "the output stays"
    compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
    compositor.wait_for(lambda: popup(compositor, "floaters-volume") is None, "the slider leaves after the pointer")
    print("scrolling: ok")


def check_panel(compositor, sound):
    """Clicking the status area opens both sliders with their mute buttons."""
    screen_width, screen_height = compositor.capture("Headless-1", "before-panel.png").size
    status = (screen_width - 125, screen_height - 22)

    def panel():
        return popup(compositor, "floaters-sound")

    def open_panel():
        compositor.click(*status)
        return compositor.wait_for(panel, "the panel opens")

    x, y, _, _ = open_panel()
    time.sleep(0.5)
    compositor.capture("Headless-1", "panel.png")
    # The shadow margin is the same on the left, right and top.
    left, top = x + MARGIN, y + MARGIN
    rows = [("sink", "out", top + PADDING + ROW / 2), ("source", "mic", top + PADDING + ROW * 1.5 + ROW_GAP)]
    for kind, name, row in rows:
        before = sound.muted(kind, name)
        for expected in (not before, before):
            compositor.click(left + PADDING + ROW / 2, row)
            compositor.wait_for(lambda: sound.muted(kind, name) == expected, f"{name} mute button")
            time.sleep(0.3)
            compositor.capture("Headless-1", f"panel-{name}-{'muted' if expected else 'on'}.png")

        # A drag with many steps ends where the pointer does, with no reading pulling it back.
        sound.pactl(f"set-{kind}-mute", name, "1")
        time.sleep(0.3)
        start = left + PADDING + ROW + 24
        compositor.test_input({"type": "motion", "x": start, "y": row})
        compositor.test_input({"type": "button", "code": 0x110, "pressed": True})
        for step in range(40):
            compositor.test_input({"type": "motion", "x": start + step * 2, "y": row})
        time.sleep(0.5)
        held = sound.volume(kind, name)
        assert 50 < held < 100, f"{name} dragged to {held} %"
        compositor.test_input({"type": "motion", "x": start - 400, "y": row})
        compositor.wait_for(lambda: sound.volume(kind, name) == 0, f"{name} dragged to 0")
        compositor.test_input({"type": "motion", "x": start + 60, "y": row})
        compositor.test_input({"type": "button", "code": 0x110, "pressed": False})
        compositor.wait_for(lambda: 20 < sound.volume(kind, name) < 80, f"{name} dragged back")
        # Dragging unmutes the output and leaves the microphone muted.
        assert sound.muted(kind, name) == (kind == "source")
        assert popup(compositor, "floaters-volume") is None, "the panel already shows the change"
    time.sleep(0.5)
    compositor.capture("Headless-1", "panel-dragged.png")

    compositor.key(KEY_ESCAPE)
    compositor.wait_for(lambda: panel() is None, "Escape closes the panel")
    open_panel()
    compositor.click(*status)
    compositor.wait_for(lambda: panel() is None, "the status area closes the panel")
    open_panel()
    compositor.click(600.0, 300.0)
    compositor.wait_for(lambda: panel() is None, "a click elsewhere closes the panel")
    compositor.key(KEY_VOLUMEUP)
    compositor.wait_for(lambda: popup(compositor, "floaters-volume"), "slider before the panel")
    open_panel()
    compositor.wait_for(lambda: popup(compositor, "floaters-volume") is None, "the panel replaces the slider")
    compositor.key(KEY_ESCAPE)
    compositor.wait_for(lambda: panel() is None, "Escape closes the panel again")
    compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
    sound.pactl("set-source-mute", "mic", "0")
    print("sound panel: ok")


def check_keyboard(compositor, sound):
    """Super+T reaches the status area, and the panel's first slider takes the arrow keys."""
    sound.pactl("set-sink-volume", "out", "50%")
    compositor.chord(KEY_LEFTMETA, KEY_T)
    time.sleep(0.3)
    # Last comes the show-desktop button, then the status area before it.
    compositor.key(KEY_END)
    compositor.key(KEY_LEFT)
    compositor.key(KEY_ENTER)
    compositor.wait_for(lambda: popup(compositor, "floaters-sound"), "Enter opens the panel")
    time.sleep(0.7)
    compositor.key(KEY_RIGHT)
    compositor.wait_for(lambda: sound.volume("sink", "out") == 51, "an arrow key moves the slider")
    compositor.capture("Headless-1", "panel-keyboard.png")
    compositor.key(KEY_ESCAPE)
    compositor.wait_for(lambda: popup(compositor, "floaters-sound") is None, "Escape closes the panel")
    print("keyboard: ok")


def check_fullscreen(compositor, profile):
    """The slider shows over a fullscreen window, without the taskbar."""
    client = compositor.launch([str(REPOSITORY / "target" / profile / "examples" / "window")])
    window = compositor.wait_for(lambda: compositor.snapshot()["windows"], "a window")[0]["id"]
    response = compositor.request({"type": "action", "action": "fullscreen", "window": window})
    assert response["error"] is None, response
    compositor.wait_for(lambda: popup(compositor, "floaters-taskbar") is None, "the taskbar leaves")
    compositor.key(KEY_VOLUMEDOWN)
    compositor.wait_for(lambda: popup(compositor, "floaters-volume"), "slider over fullscreen")
    assert popup(compositor, "floaters-taskbar") is None
    time.sleep(0.5)
    compositor.capture("Headless-1", "slider-fullscreen.png")
    compositor.wait_for(lambda: popup(compositor, "floaters-volume") is None, "the slider leaves fullscreen")
    client.terminate()
    compositor.wait_for(lambda: not compositor.snapshot()["windows"], "the window closes")
    compositor.wait_for(lambda: popup(compositor, "floaters-taskbar"), "the taskbar comes back")
    print("fullscreen: ok")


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
        compositor.wait_for(lambda: sound.volume("sink", "out") == 58, "volume down")
        assert sound.muted("sink", "out")
        for _ in range(3):
            compositor.key(KEY_VOLUMEUP)
        compositor.wait_for(lambda: sound.volume("sink", "out") == 64, "three steps up")
        compositor.wait_for(lambda: not sound.muted("sink", "out"), "unmute")
        compositor.test_input({"type": "key", "code": KEY_VOLUMEUP, "pressed": True})
        compositor.wait_for(lambda: sound.volume("sink", "out") == 100, "a held key repeats")
        compositor.test_input({"type": "key", "code": KEY_VOLUMEUP, "pressed": False})
        print("volume keys: ok")

        check_fullscreen(compositor, profile)
        check_slider(compositor, sound)
        check_scrolling(compositor, sound)
        check_panel(compositor, sound)
        check_keyboard(compositor, sound)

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
