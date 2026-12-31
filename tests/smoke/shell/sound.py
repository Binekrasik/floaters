#!/usr/bin/env python3
"""Exercise the shell's volume and microphone controls against a private PipeWire.

Starts PipeWire and its PulseAudio server in the isolated headless compositor's own runtime
directory, with a null output and a null microphone. Its WirePlumber has every hardware monitor
turned off, so nothing opens a real sound device, and the running desktop's server is never
reached. It checks that the status area shows the devices, that the icons follow changes other
programs make, that the volume keys and scrolling over the icons turn the devices up and down, that the mute keys work, that the volume slider comes and
goes with changes, that the sound panel's sliders and mute buttons work, and that its lists of
applications follow them, set their volume and show the icons their windows send. Captures land in the artifacts directory.
"""
import os
from pathlib import Path
import re
import signal
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor
from harness.keys import (
    KEY_END, KEY_ENTER, KEY_ESC, KEY_LEFT, KEY_LEFTMETA, KEY_MICMUTE, KEY_MUTE, KEY_RIGHT, KEY_T, KEY_VOLUMEDOWN,
    KEY_VOLUMEUP,
)
from harness.pixels import differs
from harness.sound import PROGRAMS, Sound

# The panel's measures in the shell's sound.rs, at the default text size.
MARGIN = 24
PADDING = 6
ROW_PADDING = 6
ROW = 40
BUTTON = 28
PANEL_WIDTH = 308
# From the screen's right edge to the status area, past the clock and the show-desktop button.
STATUS_END = 96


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


def check_touch(compositor, sound, slider, row):
    """A finger takes the output's handle along from above the track, and a tap brings it over."""

    def touch(kind, **fields):
        compositor.test_input({"type": f"touch_{kind}", **fields})
        compositor.test_input({"type": "touch_frame"})

    # The slider starts 6 px after the button and is 180 px wide.
    middle = slider + 6 + 90
    sound.pactl("set-sink-volume", "out", "50%")
    time.sleep(0.5)
    edge = row - ROW / 2 + 1
    touch("down", slot=0, x=middle + 5, y=edge)
    time.sleep(0.4)
    assert sound.volume("sink", "out") == 50, "taking hold of the handle leaves the volume alone"
    for step in range(1, 11):
        touch("motion", slot=0, x=middle + 5 + step * 5, y=edge)
    compositor.wait_for(lambda: 75 < sound.volume("sink", "out") < 85, "a finger drags the handle")
    time.sleep(0.3)
    compositor.capture("Headless-1", "panel-touch-held.png")
    touch("up", slot=0)
    touch("down", slot=0, x=middle - 45, y=row)
    touch("up", slot=0)
    compositor.wait_for(lambda: 20 < sound.volume("sink", "out") < 30, "a tap on the track")
    time.sleep(0.5)
    compositor.capture("Headless-1", "panel-touch-released.png")
    print("touch: ok")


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
    rows = [("sink", "out", top + ROW_PADDING + ROW / 2), ("source", "mic", top + ROW_PADDING + ROW * 1.5)]
    for kind, name, row in rows:
        before = sound.muted(kind, name)
        for expected in (not before, before):
            compositor.click(left + PADDING + BUTTON / 2, row)
            compositor.wait_for(lambda: sound.muted(kind, name) == expected, f"{name} mute button")
            time.sleep(0.3)
            compositor.capture("Headless-1", f"panel-{name}-{'muted' if expected else 'on'}.png")

        # A drag with many steps ends where the pointer does, with no reading pulling it back.
        sound.pactl(f"set-{kind}-mute", name, "1")
        time.sleep(0.3)
        start = left + PADDING + BUTTON + 24
        compositor.test_input({"type": "motion", "x": start, "y": row})
        compositor.test_input({"type": "button", "code": 0x110, "pressed": True})
        for step in range(40):
            compositor.test_input({"type": "motion", "x": start + step * 3, "y": row})
        time.sleep(0.5)
        compositor.capture("Headless-1", f"panel-{name}-held.png")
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
    check_touch(compositor, sound, left + PADDING + BUTTON, rows[0][2])

    compositor.key(KEY_ESC)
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
    compositor.key(KEY_ESC)
    compositor.wait_for(lambda: panel() is None, "Escape closes the panel again")
    compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
    sound.pactl("set-source-mute", "mic", "0")
    print("sound panel: ok")


def check_apps(compositor, sound):
    """The arrow beside a slider lists the applications on that device, with volumes of their own."""
    screen_width, screen_height = compositor.capture("Headless-1", "before-apps.png").size

    def panel():
        return popup(compositor, "floaters-sound")

    def place():
        x, y, _, _ = panel()
        return x + MARGIN, y + MARGIN

    def click_button(row, end=False):
        """Clicks the first or last button of the panel's row numbered `row`."""
        left, top = place()
        x = left + PANEL_WIDTH - PADDING - BUTTON / 2 if end else left + PADDING + BUTTON / 2
        compositor.click(x, top + ROW_PADDING + ROW * (row + 0.5))

    def settled(rows):
        """Waits until the panel has `rows` rows and stands still."""
        height = rows * ROW + 2 * ROW_PADDING
        compositor.wait_for(lambda: panel() and MARGIN < panel()[3] - height <= 2 * MARGIN, f"{rows} rows")
        time.sleep(0.4)

    def capture(name):
        return compositor.capture("Headless-1", f"apps-{name}.png")

    sound.pactl("load-module", "module-null-sink", "sink_name=other")
    sound.pactl("set-default-sink", "out")
    browser = [sound.stream("Browser", "firefox") for _ in range(2)]
    player = sound.stream("Player", "player")
    sound.stream("Elsewhere", "elsewhere", device="other")
    compositor.wait_for(lambda: len(sound.streams("sink-input")) == 4, "four streams")

    compositor.click(screen_width - 125, screen_height - 22)
    compositor.wait_for(panel, "the panel opens")
    settled(2)
    capture("devices")
    click_button(1, end=True)
    time.sleep(0.4)
    capture("nothing-records")
    assert panel()[3] - 2 * ROW - 2 * ROW_PADDING <= 2 * MARGIN, "nothing records, so the arrow does nothing"

    click_button(0, end=True)
    settled(3)
    capture("playing")

    # Both of the browser's streams follow its slider, to 160 % at the end, and unmute.
    def playing(name):
        return [stream[1:] for stream in sound.streams("sink-input") if stream[0] == name]

    click_button(1)
    compositor.wait_for(lambda: playing("Browser") == [(100, True)] * 2, "the browser is muted")
    assert playing("Player") == [(100, False)]
    time.sleep(0.4)
    capture("muted")
    left, top = place()
    row = top + ROW_PADDING + ROW * 1.5
    start = left + PADDING + BUTTON + PADDING
    compositor.test_input({"type": "motion", "x": start + 60, "y": row})
    compositor.test_input({"type": "button", "code": 0x110, "pressed": True})
    for step in range(40):
        compositor.test_input({"type": "motion", "x": start + 60 + step * 2, "y": row})
    compositor.test_input({"type": "motion", "x": left + PANEL_WIDTH, "y": row})
    compositor.wait_for(lambda: playing("Browser") == [(160, False)] * 2, "dragged to the end")
    time.sleep(0.3)
    capture("loudest")
    compositor.test_input({"type": "motion", "x": left, "y": row})
    compositor.wait_for(lambda: playing("Browser") == [(0, False)] * 2, "dragged to the start")
    compositor.test_input({"type": "button", "code": 0x110, "pressed": False})
    assert playing("Elsewhere") == [(100, False)] and sound.volume("sink", "out") > 0
    click_button(1)
    compositor.wait_for(lambda: playing("Browser") == [(0, True)] * 2, "muted again")
    click_button(1)
    compositor.wait_for(lambda: playing("Browser") == [(0, False)] * 2, "and not")

    # Its name shows above the icon.
    compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
    compositor.test_input({"type": "motion", "x": left + PADDING + BUTTON / 2, "y": row + ROW})
    tooltip = compositor.wait_for(lambda: popup(compositor, "floaters-tooltip"), "the tooltip")
    assert tooltip[1] + tooltip[3] <= row + ROW - BUTTON / 2, "it is above the icon"
    time.sleep(0.3)
    capture("tooltip")
    compositor.test_input({"type": "motion", "x": left + 150, "y": row + ROW})
    compositor.wait_for(lambda: popup(compositor, "floaters-tooltip") is None, "the tooltip leaves")

    # Applications come and go while they are listed.
    more = [sound.stream(f"Song {index}", f"song{index}") for index in range(7)]
    settled(7.5)
    capture("many")
    for process in (*browser, player, *more):
        process.terminate()
    settled(2)
    capture("none-left")

    recorder = sound.stream("Recorder", "recorder", record=True)
    compositor.wait_for(lambda: len(sound.streams("source-output")) == 1, "the recorder")
    click_button(0)
    settled(2)
    capture("back")
    click_button(1, end=True)
    settled(2)
    capture("recording")
    click_button(1)
    compositor.wait_for(lambda: sound.streams("source-output") == [("Recorder", 100, True)], "the recorder is muted")
    compositor.click(start + 60, place()[1] + ROW_PADDING + ROW * 1.5)
    compositor.wait_for(lambda: 20 < sound.streams("source-output")[0][1] < 80, "the recorder is turned down")
    assert sound.streams("source-output")[0][2], "it stays muted"

    # Escape goes back first, and the arrow keeps the keyboard.
    compositor.key(KEY_ESC)
    time.sleep(0.5)
    assert panel(), "Escape returns to the devices"
    capture("escape")
    compositor.key(KEY_ENTER)
    time.sleep(0.5)
    capture("keyboard")
    compositor.key(KEY_ENTER)
    time.sleep(0.5)
    compositor.key(KEY_ESC)
    compositor.wait_for(lambda: panel() is None, "Escape closes the panel")
    recorder.terminate()
    compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
    print("applications: ok")


# A window whose icon is red, and green once its process gets a signal.
ICON_CLIENT = """
import signal
import gi
gi.require_version("Gtk", "4.0")
from gi.repository import Gdk, GLib, Gtk
GLib.set_prgname("smoke.icon.window")
Gtk.init()
window = Gtk.Window(title="Own icon")
def show_icon(*color):
    pixels = GLib.Bytes.new(bytes((*color, 255)) * 64 * 64)
    texture = Gdk.MemoryTexture.new(64, 64, Gdk.MemoryFormat.R8G8B8A8, pixels, 64 * 4)
    window.get_surface().set_icon_list([texture])
    window.queue_draw()
    return True
window.set_child(Gtk.Label(label="Own icon"))
window.present()
show_icon(255, 0, 0)
GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, show_icon, 0, 255, 0)
GLib.MainLoop().run()
"""


def check_own_icon(compositor, sound):
    """An application is listed with the icon its window sends, also when that changes while the list is open."""
    screen_width, screen_height = compositor.capture("Headless-1", "before-icon.png").size
    client = compositor.launch(["/usr/bin/python3", "-c", ICON_CLIENT])

    def sent_icon():
        windows = compositor.snapshot()["windows"]
        return next((window.get("icon_path") for window in windows if window["app_id"] == "smoke.icon.window"), None)

    red = compositor.wait_for(sent_icon, "a window with an icon")
    # Neither name leads to the window, as with a game that runs in Java. Only its process does.
    player = sound.stream("Some game", "java", pid=client.pid)
    compositor.wait_for(lambda: len(sound.streams("sink-input")) == 1, "the game's stream")
    compositor.click(screen_width - 125, screen_height - 22)
    x, y, _, _ = compositor.wait_for(lambda: popup(compositor, "floaters-sound"), "the panel opens")
    time.sleep(0.5)
    right = x + MARGIN + PANEL_WIDTH - PADDING - BUTTON / 2
    compositor.click(right, y + MARGIN + ROW_PADDING + ROW / 2)
    time.sleep(0.6)
    # With one application, its row is where the microphone's was.
    icon = (int(x + MARGIN + PADDING + BUTTON / 2), int(y + MARGIN + ROW_PADDING + ROW * 1.5))

    def shows(color, name):
        return compositor.capture("Headless-1", f"own-icon-{name}.png").getpixel(icon) == color

    compositor.wait_for(lambda: shows((255, 0, 0), "red"), "the window's icon")
    client.send_signal(signal.SIGUSR1)
    compositor.wait_for(lambda: sent_icon() not in (None, red), "another icon")
    compositor.wait_for(lambda: shows((0, 255, 0), "green"), "the changed icon in the open list")
    compositor.key(KEY_ESC)
    time.sleep(0.5)
    compositor.key(KEY_ESC)
    compositor.wait_for(lambda: popup(compositor, "floaters-sound") is None, "Escape closes the panel")
    for process in (player, client):
        process.terminate()
    compositor.wait_for(lambda: not compositor.snapshot()["windows"], "the window closes")
    compositor.test_input({"type": "motion", "x": 600.0, "y": 300.0})
    print("own icon: ok")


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
    compositor.key(KEY_ESC)
    compositor.wait_for(lambda: popup(compositor, "floaters-sound") is None, "Escape closes the panel")
    print("keyboard: ok")


def check_mute_keys(compositor, sound):
    """The mute keys toggle their device and bring up its slider."""
    for key, kind, name in ((KEY_MUTE, "sink", "out"), (KEY_MICMUTE, "source", "mic")):
        for muted in (True, False):
            compositor.wait_for(lambda: popup(compositor, "floaters-volume") is None, "no slider before the key")
            compositor.key(key)
            compositor.wait_for(lambda: sound.muted(kind, name) == muted, f"{name} muted: {muted}")
            compositor.wait_for(lambda: popup(compositor, "floaters-volume"), f"{name}'s slider")
    print("mute keys: ok")


def check_fullscreen(compositor, binaries):
    """The slider shows over a fullscreen window, without the taskbar."""
    client = compositor.launch([str(binaries / "test-window")])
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


def run(binaries, artifacts):
    os.environ.pop("PULSE_SERVER", None)
    compositor = Compositor(binaries, artifacts, ("--shell",))
    sound = None
    try:
        compositor.wait_for(lambda: ("floaters-taskbar", 1) in compositor.shell_layers(), "taskbar", 20)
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

        check_fullscreen(compositor, binaries)
        check_slider(compositor, sound)
        check_scrolling(compositor, sound)
        check_panel(compositor, sound)
        check_apps(compositor, sound)
        check_own_icon(compositor, sound)
        check_keyboard(compositor, sound)
        check_mute_keys(compositor, sound)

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
    logs.check(artifacts)


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    arguments.require(parser, *PROGRAMS)
    binaries = arguments.binaries(args)
    artifacts = arguments.artifacts(args, "floaters-sound-")
    run(binaries, artifacts)
    print(f"sound smoke passed; artifacts in {artifacts}")


if __name__ == "__main__":
    main()
