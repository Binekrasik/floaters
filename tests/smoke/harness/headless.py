"""Floaters on its headless backend, with simulated outputs and captures of its own."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from PIL import Image

from . import ipc, logs, process
from .bus import start_private_bus, without_system_bus
from .keys import KEY_ENTER, KEY_LEFTMETA

DISPLAY = "wl-smoke"
OUTPUTS = ("1920x1080@60,1280x720@60;edid=MSI:G2712:SN-1", "1280x1024@75;vrr")
# The confirmation card of an output change, in logical pixels in the middle of each output.
CARD_SIZE = (480, 160)


class Compositor:
    """A compositor with its own runtime, XDG directories and configuration file, which never
    touches the running desktop. Its log is `floaters.log`."""

    def __init__(self, binaries, artifacts, extra_arguments=(), xwayland=False, outputs=OUTPUTS, env=None,
                 preexec_fn=None):
        """`env` adds to the environment, and `preexec_fn` runs in the compositor's process before it
        starts."""
        self.artifacts = artifacts
        self.runtime = Path(tempfile.mkdtemp(prefix="fo-", dir=f"/run/user/{os.getuid()}"))
        self.home = artifacts / "home"
        for name in ("config", "state", "data"):
            (self.home / name).mkdir(parents=True, exist_ok=True)
        self.config = self.home / "config" / "floaters" / "config.toml"
        self.config.parent.mkdir(parents=True, exist_ok=True)
        self.env = {
            key: value for key, value in os.environ.items() if key not in ("WAYLAND_DISPLAY", "DISPLAY")
        }
        self.env.update(
            XDG_RUNTIME_DIR=str(self.runtime),
            XDG_CONFIG_HOME=str(self.home / "config"),
            XDG_STATE_HOME=str(self.home / "state"),
            XDG_DATA_HOME=str(self.home / "data"),
        )
        without_system_bus(self.runtime, self.env)
        self.env.update(env or {})
        self.clients = []
        self.services = [start_private_bus(artifacts, self.runtime, self.env)]
        self.log = open(artifacts / "floaters.log", "wb")
        self.process = subprocess.Popen(
            [
                str(binaries / "floaters"), "--backend", "headless", "--socket", DISPLAY,
                *(() if xwayland else ("--no-xwayland",)),
                "--test-input", "--config", str(self.config),
                *(argument for output in outputs for argument in ("--headless-output", output)),
                *extra_arguments,
            ],
            env=self.env,
            stdout=self.log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            preexec_fn=preexec_fn,
        )
        self.socket = self.runtime / f"{DISPLAY}.floaters-ipc"
        try:
            self.wait_for(self.socket.exists, "IPC socket")
        except BaseException:
            self.close()
            raise

    def use_xwayland(self):
        """Waits for Xwayland and points programs launched from now on at it."""
        self.env["DISPLAY"] = self.wait_for(
            lambda: logs.xwayland_display(self.artifacts / "floaters.log"), "Xwayland readiness")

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
        """The whole response to `command`, refused or not."""
        return ipc.request(self.socket, command, version)

    def snapshot(self):
        return self.request({"type": "snapshot"})["snapshot"]

    def geometry(self):
        """Every output's logical geometry by name."""
        return {output["name"]: output["geometry"] for output in self.snapshot()["outputs"]}

    def shell_layers(self):
        """The taskbars and wallpapers with their outputs."""
        return sorted(
            (layer["namespace"], layer["output"])
            for layer in self.snapshot()["layers"]
            if layer["namespace"] in ("floaters-taskbar", "floaters-wallpaper")
        )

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

    def try_capture(self, output):
        """The output's pixels, or None while it hasn't presented a frame yet."""
        path = self.artifacts / f"{output}.png"
        response = self.request({"type": "capture", "output": output, "path": str(path)})
        if response["error"]:
            if "presented" in response["error"]:
                return None
            raise AssertionError(response)
        return Image.open(path)

    def launch(self, arguments):
        """Starts a client whose output goes to a log named after its program."""
        log = open(self.artifacts / f"{Path(arguments[0]).name}.log", "wb")
        client = subprocess.Popen(arguments, env=dict(self.env, WAYLAND_DISPLAY=DISPLAY), stdout=log,
                                  stderr=subprocess.STDOUT, start_new_session=True)
        self.clients.append(client)
        return client

    def close(self):
        process.stop([self.process, *self.clients])
        # The bus goes last, after everything that might still talk to it.
        process.stop(self.services)
        self.log.close()
        shutil.rmtree(self.runtime, ignore_errors=True)


class Settings(ipc.Subscription):
    """A subscription that owns its transactions, as a settings app's would."""

    def __init__(self, compositor):
        super().__init__(compositor.socket)
        self.compositor = compositor

    def apply(self, rules, primary=None, save=False):
        self.drain()
        state = self.compositor.request({"type": "config.get"}, version=2)["result"]
        request_id = self.identity()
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

    def confirm(self, rules):
        """Applies `rules` as a trial and accepts it with Enter once its card shows."""
        request = self.apply(rules)
        result = self.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        self.compositor.wait_for(lambda: not self.status(request)["awaiting_presentation"], "card presented")
        self.compositor.key(KEY_ENTER)
        result = self.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed", result


def rule(identity, enabled=True, mode=None, position=(0, 0), transform=None, overscan=None, vrr=None, profile=None):
    """An output rule, with only the optional fields given."""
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
