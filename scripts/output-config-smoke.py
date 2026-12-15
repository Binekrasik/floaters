#!/usr/bin/env python3
"""Exercise output descriptions, live layout, display trials and captures on headless Floaters.

Starts an isolated headless compositor with two simulated outputs and `--test-input`, then checks
`config.outputs`, moves an output with a window on it, confirms a mode change on the card with a
synthetic click, lets a disable trial time out, snaps on a rotated output, drags a window across
two outputs, and captures every output to PNG. A second compositor runs the shell and checks that
an output turned off and on again gets its taskbar and wallpaper back. It never
touches the running desktop: the compositor gets its own runtime directory, XDG directories and
configuration file, and runs in its own process group.
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import subprocess
import tempfile
import time

from PIL import Image, ImageCms

REPOSITORY = Path(__file__).resolve().parent.parent
CARD_BACKGROUND = (24, 29, 35)
CARD_SIZE = (480, 152)
KEY_ENTER = 28
KEY_LEFTMETA = 125
KEY_LEFT = 105
KEY_RIGHT = 106
KEY_DOWN = 108
CLEAR = (9, 11, 17)


def is_clear(pixel):
    """Compute composition dithers the clear colour by up to one step per channel."""
    return all(abs(a - b) <= 1 for a, b in zip(pixel, CLEAR))


def start_private_bus(artifacts, runtime, env):
    """visual-smoke.py's private session bus, so the shell never reaches the real one."""
    spec = importlib.util.spec_from_file_location("visual_smoke", REPOSITORY / "scripts/visual-smoke.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.start_private_bus(artifacts, runtime, env)


class Compositor:
    def __init__(self, profile, artifacts, extra_arguments=(), xwayland=False):
        self.artifacts = artifacts
        self.runtime = Path(tempfile.mkdtemp(prefix="fo-", dir=f"/run/user/{os.getuid()}"))
        os.chmod(self.runtime, 0o700)
        home = artifacts / "home"
        for name in ("config", "state", "data"):
            (home / name).mkdir(parents=True, exist_ok=True)
        self.config = home / "config" / "floaters" / "config.toml"
        self.config.parent.mkdir(parents=True, exist_ok=True)
        self.env = {
            key: value for key, value in os.environ.items() if key not in ("WAYLAND_DISPLAY", "DISPLAY")
        }
        self.env.update(
            XDG_RUNTIME_DIR=str(self.runtime),
            XDG_CONFIG_HOME=str(home / "config"),
            XDG_STATE_HOME=str(home / "state"),
            XDG_DATA_HOME=str(home / "data"),
        )
        self.services = [start_private_bus(artifacts, self.runtime, self.env)]
        self.log = open(artifacts / "floaters.log", "wb")
        binary = REPOSITORY / "target" / profile / "floaters"
        self.process = subprocess.Popen(
            [
                str(binary), "--backend", "headless", "--socket", "wl-smoke",
                *(() if xwayland else ("--no-xwayland",)),
                "--test-input", "--config", str(self.config),
                "--headless-output", "1920x1080@60,1280x720@60;edid=MSI:G2712:SN-1",
                "--headless-output", "1280x1024@75;vrr",
                *extra_arguments,
            ],
            env=self.env,
            stdout=self.log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self.socket = self.runtime / "wl-smoke.floaters-ipc"
        self.wait_for(lambda: self.socket.exists(), "IPC socket")
        self.clients = []

    def wait_for(self, check, what, timeout=10.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError(f"compositor exited while waiting for {what}")
            value = check()
            if value:
                return value
            time.sleep(0.05)
        raise TimeoutError(what)

    def request(self, command, version=1):
        connection = socket.socket(socket.AF_UNIX)
        connection.settimeout(6)
        connection.connect(str(self.socket))
        connection.sendall(json.dumps({"version": version, "command": command}).encode() + b"\n")
        data = bytearray()
        while not data.endswith(b"\n"):
            chunk = connection.recv(1 << 20)
            if not chunk:
                break
            data.extend(chunk)
        connection.close()
        return json.loads(data)

    def snapshot(self):
        return self.request({"type": "snapshot"})["snapshot"]

    def outputs(self):
        response = self.request({"type": "config.outputs"}, version=2)
        assert response["error"] is None, response
        return response["result"]

    def test_input(self, event):
        response = self.request({"type": "test_input", "event": event})
        assert response["error"] is None, response

    def click(self, x, y):
        self.test_input({"type": "motion", "x": x, "y": y})
        for pressed in (True, False):
            self.test_input({"type": "button", "code": 0x110, "pressed": pressed})

    def key(self, code):
        for pressed in (True, False):
            self.test_input({"type": "key", "code": code, "pressed": pressed})

    def drag(self, start, end, steps=10):
        """Moves a window with Super and the left button from `start` to `end`."""
        self.test_input({"type": "key", "code": KEY_LEFTMETA, "pressed": True})
        self.test_input({"type": "motion", "x": start[0], "y": start[1]})
        self.test_input({"type": "button", "code": 0x110, "pressed": True})
        for step in range(1, steps + 1):
            t = step / steps
            self.test_input(
                {"type": "motion", "x": start[0] + (end[0] - start[0]) * t, "y": start[1] + (end[1] - start[1]) * t}
            )
        self.test_input({"type": "button", "code": 0x110, "pressed": False})
        self.test_input({"type": "key", "code": KEY_LEFTMETA, "pressed": False})

    def chord(self, modifier, code):
        self.test_input({"type": "key", "code": modifier, "pressed": True})
        self.key(code)
        self.test_input({"type": "key", "code": modifier, "pressed": False})

    def capture(self, output, name):
        path = self.artifacts / name
        path.unlink(missing_ok=True)
        response = self.request({"type": "capture", "output": output, "path": str(path)})
        assert response["error"] is None, response
        return Image.open(path).convert("RGB")

    def launch(self, arguments):
        env = dict(self.env, WAYLAND_DISPLAY="wl-smoke")
        log = open(self.artifacts / f"{Path(arguments[0]).name}.log", "wb")
        client = subprocess.Popen(arguments, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        self.clients.append(client)
        return client

    def close(self):
        # The bus goes last, after everything that might still talk to it.
        for group in [self.clients + [self.process], self.services]:
            for process in group:
                if process.poll() is None:
                    try:
                        os.killpg(process.pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
            for process in group:
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
        self.log.close()
        shutil.rmtree(self.runtime, ignore_errors=True)


class Settings:
    """A subscription that owns its transactions, as a settings app's would."""

    def __init__(self, compositor):
        self.compositor = compositor
        self.connection = socket.socket(socket.AF_UNIX)
        self.connection.settimeout(3)
        self.connection.connect(str(compositor.socket))
        self.connection.sendall(b'{"version":2,"command":{"type":"config.subscribe"}}\n')
        self.buffer = bytearray()
        while b"\n" not in self.buffer:
            self.buffer.extend(self.connection.recv(65536))
        line, _, self.buffer = self.buffer.partition(b"\n")
        result = json.loads(line)["result"]
        self.epoch = result["client_epoch"]
        self.sequence = 0

    def drain(self):
        while select.select([self.connection], [], [], 0)[0]:
            chunk = self.connection.recv(65536)
            assert chunk, "subscription disconnected"
            self.buffer.extend(chunk)
        self.buffer.clear()

    def apply(self, rules, primary=None, save=False):
        self.drain()
        state = self.compositor.request({"type": "config.get"}, version=2)["result"]
        self.sequence += 1
        request_id = {"epoch": self.epoch, "sequence": self.sequence}
        fields = {"outputs.rules": rules}
        if primary is not None:
            fields["outputs.primary"] = primary
        receipt = self.compositor.request(
            {
                "type": "config.apply",
                "request_id": request_id,
                "expected": state["identities"],
                "edit": {"kind": "patch", "fields": fields},
                "save": save,
            },
            version=2,
        )
        assert receipt["error"] is None, receipt
        return request_id

    def status(self, request_id):
        self.drain()
        return self.compositor.request({"type": "config.status", "request_id": request_id}, version=2)["result"]

    def wait(self, request_id, states, timeout=25.0):
        return self.compositor.wait_for(
            lambda: (result := self.status(request_id))["state"] in states and result, f"state in {states}", timeout
        )


def rule(identity, enabled=True, mode=None, position=(0, 0), transform=None, overscan=None, vrr=None, profile=None):
    entry = {"identity": identity, "enabled": enabled, "position": list(position)}
    if profile is not None:
        entry["color_profile"] = profile
    if vrr is not None:
        entry["vrr"] = vrr
    if mode is not None:
        entry["mode"] = mode
    if transform is not None:
        entry["transform"] = transform
    if overscan is not None:
        entry["overscan"] = overscan
    return entry


def geometry(compositor):
    return {output["name"]: output["geometry"] for output in compositor.snapshot()["outputs"]}


def card_visible(image):
    width, height = image.size
    left = (width - CARD_SIZE[0]) // 2
    top = (height - CARD_SIZE[1]) // 2
    # Sample inside the card, away from text and buttons.
    return image.getpixel((left + 40, top + 85)) == CARD_BACKGROUND


def run(profile, artifacts):
    icc = artifacts / "home" / "data" / "icc"
    icc.mkdir(parents=True, exist_ok=True)
    (icc / "smoke-srgb.icc").write_bytes(ImageCms.ImageCmsProfile(ImageCms.createProfile("sRGB")).tobytes())
    compositor = Compositor(profile, artifacts)
    try:
        described = compositor.outputs()["outputs"]
        names = [output["identity"]["connector"] for output in described]
        assert names == ["Headless-1", "Headless-2"], names
        first, second = described
        assert first["label"] == "G2712" and first["identity"]["serial"] == "SN-1", first
        assert [mode["id"] for mode in first["modes"]] == ["1920x1080@60000", "1280x720@60000"], first
        assert first["primary"] and not second["primary"]
        assert first["supports"]["position"] == {"kind": "live"}
        assert first["supports"]["mode"] == {"kind": "confirm"}
        assert second["supports"]["vrr"] == {"kind": "confirm"}, second
        assert first["supports"]["vrr"]["kind"] == "unsupported", first
        assert first["supports"]["hdr"] == {"kind": "unsupported", "reason": "This display doesn't support HDR"}
        print("config.outputs: ok")

        for output, size in (("Headless-1", (1920, 1080)), ("Headless-2", (1280, 1024))):
            image = compositor.wait_for(lambda: try_capture(compositor, output), f"{output} capture")
            assert image.size == size, (output, image.size)
        print("captures: ok")

        settings = Settings(compositor)
        identity1, identity2 = first["identity"], second["identity"]
        # New windows open on the pointer's output; put the window on the output that moves.
        compositor.test_input({"type": "motion", "x": 2400.0, "y": 500.0})
        client = compositor.launch([str(REPOSITORY / "target" / profile / "examples/window")])
        window = compositor.wait_for(lambda: compositor.snapshot()["windows"], "client window")[0]
        before = window["geometry"]
        moved_from = geometry(compositor)[[o["name"] for o in compositor.snapshot()["outputs"] if o["id"] == window["output"]][0]]
        request = settings.apply([rule(identity1), rule(identity2, position=(-1280, 200))])
        result = settings.wait(request, {"committed", "rejected"})
        assert result["state"] == "committed", result
        layout = geometry(compositor)
        assert layout["Headless-2"] == [-1280, 200, 1280, 1024], layout
        window = compositor.snapshot()["windows"][0]
        moved_to = geometry(compositor)[[o["name"] for o in compositor.snapshot()["outputs"] if o["id"] == window["output"]][0]]
        delta = (moved_to[0] - moved_from[0], moved_to[1] - moved_from[1])
        expected = [before[0] + delta[0], before[1] + delta[1], before[2], before[3]]
        assert window["geometry"] == expected, (window, expected)
        print("live layout: ok")

        request = settings.apply([rule(identity1), rule(identity2, position=(100, 100))])
        result = settings.wait(request, {"committed", "rejected"})
        assert result["state"] == "rejected" and result["error"]["code"] == "invalid_layout", result
        print("layout validation: ok")

        request = settings.apply(
            [rule(identity1, mode="1280x720@60000"), rule(identity2, position=(-1280, 200))], save=True
        )
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        assert geometry(compositor)["Headless-1"] == [0, 0, 1280, 720]
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        for output in ("Headless-1", "Headless-2"):
            image = compositor.capture(output, f"trial-{output}.png")
            assert card_visible(image), output
        # Keep changes sits at x 352..468 and y 100..140 of the card.
        compositor.click((1280 - CARD_SIZE[0]) // 2 + 410, (720 - CARD_SIZE[1]) // 2 + 120)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed" and result["durability"] == "saved", result
        assert "1280x720@60000" in compositor.config.read_text()
        compositor.wait_for(
            lambda: not card_visible(compositor.capture("Headless-1", "confirmed-Headless-1.png")), "card removed"
        )
        print("trial confirmed by click: ok")

        request = settings.apply(
            [rule(identity1, mode="1280x720@60000"), rule(identity2, enabled=False, position=(-1280, 200))]
        )
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        assert "Headless-2" not in geometry(compositor)
        started = time.monotonic()
        result = settings.wait(request, {"committed", "reverted"}, timeout=25)
        assert result["state"] == "reverted" and result["error"]["code"] == "timeout", result
        assert time.monotonic() - started >= 14, "trial ended early"
        compositor.wait_for(lambda: "Headless-2" in geometry(compositor), "reverted output")
        assert geometry(compositor)["Headless-2"] == [-1280, 200, 1280, 1024]
        print("trial timeout revert: ok")

        request = settings.apply([rule(identity1), rule(identity2, position=(-1280, 200))])
        result = settings.wait(request, {"trial", "rejected"})
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        print("trial confirmed by Enter: ok")

        # Rotation: the logical area swaps its sides and the capture keeps the mode's size.
        request = settings.apply([rule(identity1), rule(identity2, position=(-1024, 0), transform="90")])
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        assert geometry(compositor)["Headless-2"] == [-1024, 0, 1024, 1280], geometry(compositor)
        compositor.test_input({"type": "motion", "x": -900.0, "y": 1200.0})
        image = compositor.wait_for(
            lambda: (i := compositor.capture("Headless-2", "rotated-Headless-2.png")) and not card_visible(i) and i,
            "rotated capture",
        )
        assert image.size == (1280, 1024), image.size
        # The cursor still redraws below the unrotated mode's height.
        compositor.test_input({"type": "motion", "x": -600.0, "y": 1150.0})
        moved = compositor.wait_for(
            lambda: (i := compositor.capture("Headless-2", "rotated-cursor.png")).tobytes() != image.tobytes() and i,
            "cursor redraw in the rotated output's lower half",
        )
        assert moved.size == image.size
        print("rotation: ok")

        # A portrait output's halves are its top and bottom.
        window_id = compositor.snapshot()["windows"][0]["id"]
        def window_geometry():
            return next(w for w in compositor.snapshot()["windows"] if w["id"] == window_id)["geometry"]
        x, y, w, h = window_geometry()
        compositor.drag((x + w / 2, y + h / 2), (-512.0, 500.0))
        compositor.wait_for(lambda: window_geometry()[0] < -w / 2, "window on the portrait output")
        for key, half in ((KEY_LEFT, [-1024, 0, 1024, 640]), (KEY_RIGHT, [-1024, 640, 1024, 640])):
            compositor.chord(KEY_LEFTMETA, key)
            compositor.wait_for(lambda: window_geometry() == half, f"portrait half {half}")
        compositor.chord(KEY_LEFTMETA, KEY_DOWN)
        compositor.wait_for(lambda: window_geometry()[2] < 1024, "restored window")
        # A drag that starts mid-animation takes over the animated size.
        compositor.wait_for(lambda: not compositor.snapshot()["animating"], "restore animation")
        print("portrait snapping: ok")

        # A window crossing into the next output shows on both.
        x, y, w, h = window_geometry()
        before = compositor.capture("Headless-1", "span-before.png")
        assert is_clear(before.getpixel((100, y + h // 2)))
        grab = (x + w / 2, y + h / 2)
        compositor.drag(grab, (grab[0] + 200 - (x + w), grab[1]))
        compositor.wait_for(lambda: window_geometry()[0] + window_geometry()[2] == 200, "window across the edge")
        compositor.test_input({"type": "motion", "x": 1500.0, "y": 900.0})
        compositor.wait_for(
            lambda: not is_clear(compositor.capture("Headless-1", "span-after.png").getpixel((100, y + h // 2))),
            "the window's part on the neighbouring output",
        )
        print("window across outputs: ok")

        # Overscan: the desktop shrinks by the inset and the inset shows the clear colour.
        request = settings.apply(
            [rule(identity1, overscan=10), rule(identity2, position=(-1024, 0), transform="90")]
        )
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        assert geometry(compositor)["Headless-1"] == [0, 0, 1536, 864], geometry(compositor)
        image = compositor.wait_for(
            lambda: (i := compositor.capture("Headless-1", "overscan-Headless-1.png")) and i,
            "overscan capture",
        )
        assert image.size == (1920, 1080), image.size
        assert is_clear(image.getpixel((40, 40))), image.getpixel((40, 40))
        assert is_clear(image.getpixel((1880, 1040))), image.getpixel((1880, 1040))
        print("overscan: ok")

        request = settings.apply(
            [rule(identity1, overscan=10), rule(identity2, position=(-1024, 0), transform="90", vrr=True)]
        )
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        assert compositor.outputs()["outputs"][1]["current"]["vrr"] is True
        print("variable refresh rate: ok")

        profiles = compositor.outputs()["outputs"][0]["supports"]["color_profiles"]
        installed = str(icc / "smoke-srgb.icc")
        assert any(p["path"] == installed for p in profiles), profiles
        rotated = rule(identity2, position=(-1024, 0), transform="90", vrr=True)
        request = settings.apply([rule(identity1, overscan=10, profile=str(icc / "missing.icc")), rotated])
        result = settings.wait(request, {"rejected", "trial", "committed"})
        assert result["state"] == "rejected" and result["error"]["field"] == "outputs.rules.color_profile", result
        request = settings.apply([rule(identity1, overscan=10, profile=installed), rotated])
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        compositor.key(KEY_ENTER)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result
        assert compositor.outputs()["outputs"][0]["current"]["color_profile"] == installed
        print("colour profile: ok")
        client.terminate()
    finally:
        compositor.close()
    log = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-"):
        assert marker not in log, f"{marker} in compositor log"
    print(f"output configuration smoke passed; artifacts in {artifacts}")


def shell_layers(compositor):
    return sorted(
        (layer["namespace"], layer["output"])
        for layer in compositor.snapshot()["layers"]
        if layer["namespace"] in ("floaters-taskbar", "floaters-wallpaper")
    )


def run_shell(profile, artifacts):
    """The shell reopens its layers on an output that is turned off and on again.

    The output comes back under its old wl_output global name, so a shell that still counted the
    removed output as served would leave it bare.
    """
    artifacts.mkdir(parents=True, exist_ok=True)
    compositor = Compositor(profile, artifacts, ("--shell",))
    try:
        full = [
            ("floaters-taskbar", 1), ("floaters-taskbar", 2), ("floaters-wallpaper", 1), ("floaters-wallpaper", 2)
        ]
        compositor.wait_for(lambda: shell_layers(compositor) == full, "shell layers on both outputs", 20)
        first, second = (output["identity"] for output in compositor.outputs()["outputs"])
        settings = Settings(compositor)
        for enabled, expected in ((False, full[::2]), (True, full)):
            request = settings.apply([rule(first), rule(second, enabled=enabled, position=(1920, 0))])
            result = settings.wait(request, {"trial", "rejected"})
            assert result["state"] == "trial", result
            compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
            compositor.key(KEY_ENTER)
            result = settings.wait(request, {"committed", "reverted"})
            assert result["state"] == "committed", result
            compositor.wait_for(lambda: shell_layers(compositor) == expected, f"shell layers {expected}")
        print("shell follows an output turned off and on again: ok")
    finally:
        compositor.close()
    log = (artifacts / "floaters.log").read_text(errors="replace")
    for marker in ("panicked", "Validation Error", "VUID-"):
        assert marker not in log, f"{marker} in compositor log"


def try_capture(compositor, output):
    response = compositor.request(
        {"type": "capture", "output": output, "path": str(compositor.artifacts / f"{output}.png")}
    )
    if response["error"]:
        if "presented" in response["error"]:
            return None
        raise AssertionError(response)
    return Image.open(compositor.artifacts / f"{output}.png")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="use target/release binaries")
    parser.add_argument("--artifacts", type=Path, help="fresh directory for logs and captures")
    arguments = parser.parse_args()
    profile = "release" if arguments.release else "debug"
    artifacts = arguments.artifacts or Path(tempfile.mkdtemp(prefix="floaters-outputs-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    run(profile, artifacts)
    run_shell(profile, artifacts / "shell")


if __name__ == "__main__":
    main()
