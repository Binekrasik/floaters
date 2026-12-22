#!/usr/bin/env python3
"""Check secure mode with floaters-warden's test prompt on an isolated headless Cage display.

Asserts that while the prompt is active no client pixels show sharply, typed keys and Alt+Tab
never reach the client, the prompt moves when its header is dragged with the pointer, a finger or
a stylus, its layout switcher selects
the next keyboard layout, it takes a password and moves to its next step, Escape gives the desktop
and focus back, a non-prompter client can't see floaters_prompt_manager_v1, and a killed warden is
restarted and shows its prompt again, centered, over a blurred snapshot of the desktop that stays
still while the client keeps changing, and its close button cancels it.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import struct
import tempfile
import time

from PIL import Image, ImageChops, ImageStat


CLIENT = '''
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk, GLib
window = Gtk.Window(title="Secure probe")
window.set_default_size(1200, 900)
box = Gtk.EventBox()
box.override_background_color(Gtk.StateFlags.NORMAL, Gdk.RGBA(1.0, 0.1, 0.6, 1.0))
window.add(box)
shades = [Gdk.RGBA(1.0, 0.1, 0.6, 1.0), Gdk.RGBA(0.9, 0.1, 0.6, 1.0)]
def flip():
    shades.reverse()
    box.override_background_color(Gtk.StateFlags.NORMAL, shades[0])
    return True
# The client keeps changing, so a backdrop that showed it live would differ between frames.
GLib.timeout_add(150, flip)
window.connect("key-press-event", lambda _, event: print("key", Gdk.keyval_name(event.keyval), flush=True))
window.connect("destroy", Gtk.main_quit)
window.show_all()
Gtk.main()
'''

KEY_ESC, KEY_TAB, KEY_ENTER, KEY_LEFTALT, KEY_LEFTMETA = 1, 15, 28, 56, 125
KEY_A, KEY_S, KEY_D, KEY_2 = 30, 31, 32, 3
PROBE_PINK = (255, 26, 153)
# Where the dialog's parts sit in the prompt surface of the test prompt: the header's empty
# right side, and the layout switcher at the end of the password field.
HEADER = (380, 64)
SWITCHER = (412, 257)
CLOSE = (445, 46)


def registry_interfaces(path):
    """The global interfaces a fresh client sees, by speaking the wire protocol directly."""
    def message(object_id, opcode, payload):
        return struct.pack("<II", object_id, (len(payload) + 8) << 16 | opcode) + payload

    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(3)
        connection.connect(str(path))
        connection.sendall(message(1, 1, struct.pack("<I", 2)) + message(1, 0, struct.pack("<I", 3)))
        data, interfaces = b"", []
        while True:
            data += connection.recv(65536)
            while len(data) >= 8:
                object_id, header = struct.unpack_from("<II", data)
                size, opcode = header >> 16, header & 0xFFFF
                if len(data) < size:
                    break
                body, data = data[8:size], data[size:]
                if object_id == 3:
                    return interfaces
                if object_id == 2 and opcode == 0:
                    length = struct.unpack_from("<I", body, 4)[0]
                    interfaces.append(body[8:8 + length - 1].decode())


def pink_fraction(path):
    data = Image.open(path).convert("RGB").tobytes()
    pixels = [data[index:index + 3] for index in range(0, len(data), 3)]
    pink = sum(1 for pixel in pixels if all(abs(a - b) < 40 for a, b in zip(pixel, PROBE_PINK)))
    return pink / len(pixels)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="fsp-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    session.env.update(NO_COLOR="1", GSK_RENDERER="cairo", XDG_CONFIG_HOME=str(artifacts / "config"))
    binaries = repository / "target" / ("release" if args.release else "debug")
    client = artifacts / "client.py"
    client.write_text(CLIENT)
    warden_log = artifacts / "compositor.log"

    def key(code, pressed):
        session.input("key", code=code, pressed=pressed)

    def tap(*codes):
        for code in codes:
            key(code, True)
        for code in reversed(codes):
            key(code, False)

    def typed():
        return [line.split()[1] for line in (artifacts / "client.log").read_text().splitlines()
                if line.startswith("key ")]

    def log_text():
        return re.sub(r"\x1b\[[0-9;]*m", "", warden_log.read_text(errors="replace"))

    def log_has(text, after=0):
        return text in log_text()[after:]

    def prompt_layer():
        return next((layer for layer in session.snapshot()["layers"]
                     if layer["namespace"] == "floaters-warden"), None)

    def grab(name):
        time.sleep(0.4)
        session.capture(name)
        return artifacts / f"{name}.png"

    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        render_nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if render_nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(render_nodes[0])
        session.launch("compositor", ["cage", "--", str(binaries / "floaters"), "--wayland",
                       "--socket", "wayland-floaters-test", "--test-input", "--test-prompt"], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        session.launch("client", ["python3", str(client)])
        session.wait_for(lambda: session.snapshot()["windows"], "probe client window")
        session.wait_for(prompt_layer, "the warden's prompt surface")
        session.wait_for(lambda: log_has("secure mode on"), "secure mode")

        interfaces = registry_interfaces(session.runtime / "wayland-floaters-test")
        assert "zwlr_layer_shell_v1" in interfaces, interfaces
        assert "floaters_prompt_manager_v1" not in interfaces, "an ordinary client sees the prompt manager"

        secure = grab("secure")
        assert pink_fraction(secure) < 0.001, "client pixels show during secure mode"
        layer = prompt_layer()
        x, y, width, height = layer["geometry"]
        dialog = Image.open(secure).convert("RGB").crop((x, y, x + width, y + height))
        assert ImageStat.Stat(dialog).stddev[0] > 5, "the prompt surface drew nothing"

        # Dragging the header moves the prompt; the move starts once the pointer passed the
        # drag threshold, so the prompt follows from there.
        x, y, width, height = prompt_layer()["geometry"]
        start = (x + HEADER[0], y + HEADER[1])
        session.motion(*start)
        session.button(True)
        session.motion(start[0] + 12, start[1])
        time.sleep(0.3)
        session.motion(start[0] + 162, start[1] + 80)
        session.button(False)
        session.wait_for(lambda: prompt_layer()["geometry"][:2] == [x + 150, y + 80],
                         "the prompt to follow the header drag", timeout=3)
        # A finger and a stylus move it the same way.
        x, y, width, height = prompt_layer()["geometry"]
        start = (x + HEADER[0], y + HEADER[1])
        session.input("touch_down", slot=0, x=start[0], y=start[1])
        session.input("touch_frame")
        session.input("touch_motion", slot=0, x=start[0] - 12, y=start[1])
        session.input("touch_frame")
        time.sleep(0.3)
        session.input("touch_motion", slot=0, x=start[0] - 112, y=start[1] - 40)
        session.input("touch_frame")
        session.input("touch_up", slot=0)
        session.input("touch_frame")
        session.wait_for(lambda: prompt_layer()["geometry"][:2] == [x - 100, y - 40],
                         "the prompt to follow a finger dragging the header", timeout=3)
        x, y, width, height = prompt_layer()["geometry"]
        start = (x + HEADER[0], y + HEADER[1])
        session.input("stylus_proximity", x=start[0], y=start[1], in_proximity=True)
        session.input("stylus_tip", x=start[0], y=start[1], down=True, pressure=0.6)
        session.input("stylus_motion", x=start[0] + 12, y=start[1], pressure=0.6)
        time.sleep(0.3)
        session.input("stylus_motion", x=start[0] + 72, y=start[1] + 30, pressure=0.6)
        session.input("stylus_tip", x=start[0] + 72, y=start[1] + 30, down=False, pressure=0.0)
        session.input("stylus_proximity", x=start[0] + 72, y=start[1] + 30, in_proximity=False)
        session.wait_for(lambda: prompt_layer()["geometry"][:2] == [x + 60, y + 30],
                         "the prompt to follow a stylus dragging the header", timeout=3)
        moved = grab("moved")
        assert pink_fraction(moved) < 0.001, "client pixels show after moving the prompt"
        # The layout switcher selects the next layout.
        x, y, width, height = prompt_layer()["geometry"]
        layouts = session.snapshot()["keyboard"]
        assert len(layouts["layouts"]) > 1, "the test session needs two keyboard layouts"
        session.click(x + SWITCHER[0], y + SWITCHER[1])
        following = (layouts["active"] + 1) % len(layouts["layouts"])
        session.wait_for(lambda: session.snapshot()["keyboard"]["active"] == following,
                         "the layout switcher to select the next layout", timeout=3)

        before = len(typed())
        tap(KEY_A)
        tap(KEY_LEFTMETA)
        tap(KEY_S)
        tap(KEY_D)
        time.sleep(0.6)
        assert len(typed()) == before, f"keys reached the client during secure mode: {typed()[before:]}"
        tap(KEY_ENTER)
        session.wait_for(lambda: log_has("test prompt received a password"), "the password step to submit")
        assert log_has("length=3"), "the password field did not receive exactly a, s and d"
        second = grab("second-step")
        assert pink_fraction(second) < 0.001, "client pixels show between prompt steps"
        # The grant button turns on 500 ms after the step appears, so the dialog has to draw again.
        time.sleep(0.8)
        armed = grab("second-step-armed")
        x, y, width, height = prompt_layer()["geometry"]
        crop = (x, y, x + width, y + height)
        before_arm = Image.open(second).convert("RGB").crop(crop)
        after_arm = Image.open(armed).convert("RGB").crop(crop)
        assert ImageChops.difference(before_arm, after_arm).getbbox(), "the second step stopped redrawing"
        # Tab only moves focus between the dialog's buttons; Alt+Tab must not open the switcher.
        key(KEY_LEFTALT, True)
        tap(KEY_TAB)
        time.sleep(0.3)
        assert session.snapshot()["switcher"] is None, "Alt+Tab opened the switcher over a prompt"
        key(KEY_LEFTALT, False)
        assert len(typed()) == before, f"keys reached the client during secure mode: {typed()[before:]}"

        tap(KEY_ESC)
        session.wait_for(lambda: log_has("test prompt denied"), "Escape to deny the second step")
        session.wait_for(lambda: log_has("secure mode off"), "secure mode to end")
        after = grab("after")
        assert pink_fraction(after) > 0.05, "the client did not come back after secure mode"
        before = len(typed())
        tap(KEY_2)
        # The first configured layout decides the character, so any key counts.
        session.wait_for(lambda: len(typed()) > before, "focus to return to the client")

        mark = len(log_text())
        warden = int(next(line for line in log_text().splitlines()[::-1]
                          if "floaters-warden started" in line).split("pid=")[1].split()[0])
        os.kill(warden, signal.SIGKILL)
        session.wait_for(lambda: log_has("floaters-warden started", mark), "the warden to restart", timeout=6)
        session.wait_for(lambda: log_has("secure mode on", mark), "the restarted warden's prompt", timeout=10)
        restarted = grab("restarted")
        assert pink_fraction(restarted) < 0.001, "client pixels show sharply under the restarted prompt"
        x, y, width, height = prompt_layer()["geometry"]
        output = session.snapshot()["outputs"][0]["geometry"]
        assert abs(x + width / 2 - output[2] / 2) <= 1, "the prompt kept its place into a new secure session"
        # The backdrop is a snapshot: the client changes every 150 ms, the backdrop doesn't.
        time.sleep(0.5)
        later = grab("restarted-later")
        def backdrop(path):
            image = Image.open(path).convert("RGB")
            image.paste((0, 0, 0), (x, y, x + width, y + height))
            image.paste((0, 0, 0), (0, 0, 48, 48))
            return image
        assert not ImageChops.difference(backdrop(restarted), backdrop(later)).getbbox(), \
            "the backdrop changed with the client during secure mode"
        red, green, _ = ImageStat.Stat(backdrop(restarted)).mean
        assert red > green + 10, "the backdrop doesn't show the desktop behind the prompt"
        # The close button in the corner cancels like Escape.
        time.sleep(0.4)
        session.click(x + CLOSE[0], y + CLOSE[1])
        session.wait_for(lambda: log_has("test prompt cancelled at the password", mark),
                         "the close button to cancel the prompt", timeout=3)

        problems = [line for path in artifacts.glob("*.log") for line in path.read_text(errors="replace").splitlines()
                    if "Validation Error" in line or "VUID-" in line or "panicked" in line]
        assert not problems, problems[:5]
        print(f"PASS secure mode hides clients, grabs input, survives prompt steps, restores focus, "
              f"hides the manager from ordinary clients and restarts the warden. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
