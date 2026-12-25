"""Floaters as a window of a headless Cage, which `grim` can capture."""
import os
from pathlib import Path
import subprocess
import time

from . import ipc, logs, process
from .bus import start_private_bus, without_system_bus
from .shell import app_x

DISPLAY = "wayland-floaters-test"


def cage_environment():
    """What makes Cage run without a screen and render with Vulkan."""
    env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
    render_nodes = sorted(Path("/dev/dri").glob("renderD*"))
    if render_nodes:
        env["WLR_RENDER_DRM_DEVICE"] = str(render_nodes[0])
    return env


class Session:
    """A private runtime directory, bus and environment, and the programs started in them.

    The first program launched is the one whose exit fails a wait: Cage, which exits with Floaters.
    Its log is `compositor.log`. `window_id` names the window that `window` and `action` mean."""

    def __init__(self, artifacts, private_bus=True):
        """`private_bus=False` is for tests that bring their own bus or none at all."""
        self.artifacts = artifacts
        self.runtime = artifacts / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.socket = self.runtime / f"{DISPLAY}.floaters-ipc"
        self.processes = []
        # Helpers outside the compositor's process tree, stopped after it.
        self.services = []
        self.logs = []
        # The user's own settings, such as a compact taskbar or a wallpaper, would change the pixels.
        self.env = dict(os.environ, XDG_RUNTIME_DIR=str(self.runtime),
                        XDG_CONFIG_HOME=str(artifacts / "config"), XDG_STATE_HOME=str(artifacts / "state"),
                        WAYLAND_DISPLAY=DISPLAY, GDK_BACKEND="wayland",
                        GTK_A11Y="none", VK_INSTANCE_LAYERS="VK_LAYER_KHRONOS_validation")
        self.env["VK_LOADER_LAYERS_DISABLE"] = "~implicit~"
        self.env.pop("WAYLAND_DEBUG", None)
        self.env.pop("XDG_ACTIVATION_TOKEN", None)
        # Chromium and Electron name their windows after it, and an Electron terminal sets its own.
        self.env.pop("CHROME_DESKTOP", None)
        without_system_bus(self.runtime, self.env)
        self.window_id = None
        if private_bus:
            self.services.append(start_private_bus(artifacts, self.runtime, self.env))

    def launch(self, name, command, extra_env=None):
        """Starts a program whose output goes to `name`.log."""
        log = (self.artifacts / f"{name}.log").open("wb")
        self.logs.append(log)
        started = subprocess.Popen(command, env=self.env | (extra_env or {}), stdout=log, stderr=log,
                                   start_new_session=True)
        self.processes.append(started)
        return started

    def start_compositor(self, binary, *arguments, env=None):
        """Starts Floaters with synthetic input in Cage and waits until it answers."""
        started = self.launch("compositor", ["cage", "--", str(binary), "--wayland", "--socket", DISPLAY,
                                             "--test-input", *arguments], cage_environment() | (env or {}))
        self.wait_for(self.snapshot, "compositor IPC")
        return started

    def use_xwayland(self):
        """Waits for Xwayland and points programs launched from now on at it."""
        self.env["DISPLAY"] = self.wait_for(
            lambda: logs.xwayland_display(self.artifacts / "compositor.log"), "Xwayland readiness")

    def request(self, command, version=1):
        """The response to `command`. A refused version 1 command fails the test."""
        response = ipc.request(self.socket, command, version, timeout=3)
        if version == 1:
            assert response["error"] is None, response
        return response

    def snapshot(self):
        return self.request(dict(type="snapshot"))["snapshot"]

    def wait_for(self, predicate, description, timeout=10):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                value = predicate()
                if value:
                    return value
            except (ConnectionError, FileNotFoundError, StopIteration):
                pass
            if self.processes and self.processes[0].poll() is not None:
                raise AssertionError("Cage or Floaters exited during " + description)
            time.sleep(0.02)
        layers = [(layer["namespace"], layer["previews"]) for layer in self.snapshot()["layers"]]
        raise AssertionError(f"Timed out waiting for {description}; mapped layers: {layers}")

    def action(self, action):
        self.request(dict(type="action", action=action, window=self.window_id))

    def input(self, event_type, **fields):
        self.request(dict(type="test_input", event=dict(type=event_type, **fields)))

    def motion(self, x, y):
        self.input("motion", x=x, y=y)

    def button(self, pressed):
        self.input("button", code=272, pressed=pressed)

    def click(self, x, y, code=272):
        self.motion(x, y)
        self.input("button", code=code, pressed=True)
        self.input("button", code=code, pressed=False)

    def combination(self, *codes):
        """Presses the keys in order and releases them in reverse."""
        for code in codes:
            self.input("key", code=code, pressed=True)
        for code in reversed(codes):
            self.input("key", code=code, pressed=False)

    def window(self):
        return next(window for window in self.snapshot()["windows"] if window["id"] == self.window_id)

    def layer(self, namespace):
        return next(iter(self.layers_named(namespace)), None)

    def layers_named(self, namespace):
        return [layer for layer in self.snapshot()["layers"] if layer["namespace"] == namespace]

    def app_x(self, slot, count):
        return app_x(slot, count, self.layer("floaters-taskbar")["geometry"][2])

    def wait_for_animations(self):
        self.wait_for(lambda: not self.snapshot()["animating"], "window animations to finish")

    def capture(self, name):
        """Saves Cage's output as `name`.png once nothing moves."""
        self.wait_for_animations()
        # Popup fades run on the compositor's clock and do not count as window animations.
        if any(self.layer(namespace) for namespace in ("floaters-launcher", "floaters-menu", "floaters-picker")):
            time.sleep(0.25)
        subprocess.run(["grim", str(self.artifacts / f"{name}.png")],
                       env=self.env | dict(WAYLAND_DISPLAY="wayland-0"), check=True, timeout=10)

    def read_settings(self):
        """The shell's settings file."""
        return (self.artifacts / "config" / "floaters" / "shell.toml").read_text()

    def child_pid(self, name):
        """The process `name` below the first one launched."""
        pending = [self.processes[0].pid]
        while pending:
            pid = pending.pop()
            if Path(f"/proc/{pid}/comm").read_text().strip() == name:
                return pid
            children = Path(f"/proc/{pid}/task/{pid}/children").read_text().split()
            pending.extend(int(child) for child in children)
        raise AssertionError(f"owned {name} child is missing")

    def exit_with_shortcut(self):
        """Ends the compositor, the first process launched, with Ctrl+Alt+Delete and the prompt's Enter."""
        self.combination(29, 56, 111)
        self.capture("exit-prompt")
        assert self.processes[0].poll() is None, "Ctrl+Alt+Delete exited without asking"
        self.input("key", code=28, pressed=True)
        assert self.processes[0].wait(timeout=10) == 0, "Ctrl+Alt+Delete did not exit cleanly"

    def close(self):
        process.stop(self.processes)
        process.stop(self.services)
        for log in self.logs:
            log.close()
