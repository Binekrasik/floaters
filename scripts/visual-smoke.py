#!/usr/bin/env python3
"""Exercise real SHM and Vulkan clients on an isolated headless Cage display."""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import time

from PIL import Image, ImageChops, ImageStat


KEY_SUPER = 125
KEY_ESCAPE = 1
KEY_TAB = 15
KEY_ENTER = 28
KEY_LEFT_SHIFT = 42
KEY_F10 = 68
KEY_LEFT = 105
KEY_RIGHT = 106
KEY_DOWN = 108
KEY_UP = 103
KEY_END = 107
SHELL_SETTLE = 1.0
# The shell's taskbar geometry: 40 px Start and Search slots 2 px from the left edge, and 40 px
# application slots centred on the bar.
START_X = 22
SEARCH_X = 62
# Transparent space around a menu's panel for its shadow, inside the menu's surface.
MENU_SHADOW = 24


def app_x(slot, count, width):
    """The centre of application button `slot` among `count` groups on a bar `width` wide."""
    return (width - 40 * count) // 2 + 40 * slot + 20


BUS_CONFIG = """<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
"""

# dbus-broker-launch takes its listening socket by socket activation.
BUS_LAUNCHER = """
import os, socket, sys
path = sys.argv[1]
listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(path)
listener.listen(64)
if listener.fileno() != 3:
    os.dup2(listener.fileno(), 3)
os.set_inheritable(3, True)
env = dict(os.environ, LISTEN_FDS="1", LISTEN_PID=str(os.getpid()))
os.execve("/usr/bin/dbus-broker-launch",
          ["dbus-broker-launch", "--scope", "user", "--config-file", sys.argv[2]], env)
"""


def start_private_bus(artifacts, runtime, env, timeout=10):
    """Start a session bus of the test's own and point `env` at it; returns the bus process.

    The shell serves org.kde.StatusNotifierWatcher and other names, which must never reach the real
    session bus. Start it before launching the compositor."""
    (artifacts / "bus.conf").write_text(BUS_CONFIG)
    (artifacts / "bus.py").write_text(BUS_LAUNCHER)
    path = runtime / "bus"
    env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={path}"
    with (artifacts / "bus.log").open("wb") as log:
        process = subprocess.Popen(["/usr/bin/python3", "-I", str(artifacts / "bus.py"), str(path),
                                    str(artifacts / "bus.conf")],
                                   env=env, stdout=log, stderr=log, start_new_session=True)
    deadline = time.monotonic() + timeout
    while not path.exists():
        if process.poll() is not None or time.monotonic() > deadline:
            raise AssertionError("the private session bus did not start; see bus.log")
        time.sleep(0.02)
    return process


class Session:
    def __init__(self, repository, artifacts, private_bus=True):
        """`private_bus=False` is for tests that bring their own bus or none at all."""
        self.repository = repository
        self.artifacts = artifacts
        self.runtime = artifacts / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.processes = []
        # Helpers outside the compositor's process tree, stopped after it.
        self.services = []
        self.logs = []
        # The user's own settings, such as a compact taskbar or a wallpaper, would change the pixels.
        self.env = dict(os.environ, XDG_RUNTIME_DIR=str(self.runtime),
                        XDG_CONFIG_HOME=str(artifacts / "config"), XDG_STATE_HOME=str(artifacts / "state"),
                        WAYLAND_DISPLAY="wayland-floaters-test", GDK_BACKEND="wayland",
                        GTK_A11Y="none", VK_INSTANCE_LAYERS="VK_LAYER_KHRONOS_validation")
        self.env["VK_LOADER_LAYERS_DISABLE"] = "~implicit~"
        self.env.pop("WAYLAND_DEBUG", None)
        self.env.pop("XDG_ACTIVATION_TOKEN", None)
        self.window_id = None
        if private_bus:
            self.services.append(start_private_bus(artifacts, self.runtime, self.env))

    def launch(self, name, command, extra_env=None):
        log = (self.artifacts / f"{name}.log").open("wb")
        self.logs.append(log)
        process = subprocess.Popen(command, env=self.env | (extra_env or {}), stdout=log, stderr=log, start_new_session=True)
        self.processes.append(process)
        return process

    def request(self, command, version=1, socket_name="wayland-floaters-test"):
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(3)
            connection.connect(str(self.runtime / f"{socket_name}.floaters-ipc"))
            connection.sendall((json.dumps(dict(version=version, command=command)) + "\n").encode())
            data = bytearray()
            while chunk := connection.recv(65536):
                data.extend(chunk)
                if len(data) > 1_048_576:
                    raise AssertionError("IPC response exceeds its limit")
        response = json.loads(data)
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

    def combination(self, *codes):
        for code in codes:
            self.input("key", code=code, pressed=True)
        for code in reversed(codes):
            self.input("key", code=code, pressed=False)

    def window(self):
        return next(window for window in self.snapshot()["windows"] if window["id"] == self.window_id)

    def wait_for_animations(self):
        self.wait_for(lambda: not self.snapshot()["animating"], "window animations to finish")

    def capture(self, name):
        self.wait_for_animations()
        # Popup fades run on the compositor's clock and do not count as window animations.
        if any(self.layer(namespace) for namespace in ("floaters-launcher", "floaters-menu", "floaters-picker")):
            time.sleep(0.25)
        subprocess.run(["grim", str(self.artifacts / f"{name}.png")],
                       env=self.env | dict(WAYLAND_DISPLAY="wayland-0"), check=True, timeout=10)

    def check_interactions(self):
        self.action("activate")
        self.wait_for_animations()
        x, y, width, _ = self.window()["geometry"]
        self.motion(x + width - 60, y + 16)
        self.button(True)
        self.button(False)
        snap = self.snapshot()
        assert self.window()["placement"] == "maximized"
        self.capture("maximized")
        output = self.snapshot()["outputs"][0]["geometry"]
        self.motion(output[2] - 60, 16)
        self.button(True)
        self.button(False)
        assert self.window()["placement"] == "floating"
        self.wait_for_animations()
        x, y, _, _ = self.window()["geometry"]
        self.motion(x + 180, y + 16)
        self.button(True)
        self.motion(1, 300)
        self.button(False)
        assert self.window()["placement"] == "snapped"
        self.capture("snapped")
        self.combination(56, 87)
        assert self.window()["placement"] == "fullscreen"
        self.capture("fullscreen")
        self.combination(56, 87)
        assert self.window()["placement"] == "snapped"
        self.combination(29, 125, 106)
        assert self.snapshot()["workspace"] == 1
        self.capture("workspace-empty")
        self.combination(29, 125, 105)
        assert self.snapshot()["workspace"] == 0
        self.combination(125, 32)
        assert all(window["minimized"] for window in self.snapshot()["windows"])
        self.combination(125, 32)
        assert not any(window["minimized"] for window in self.snapshot()["windows"])
        self.action("restore")
        self.action("activate")
        self.wait_for_animations()
        x, y, width, height = self.window()["geometry"]
        # The earlier snap drag can leave the bottom edge below the output after restoration.
        self.motion(x + width - 2, y + 2)
        self.button(True)
        self.motion(x + width - 122, y + 82)
        self.button(False)
        expected = [x, y + 80, width - 120, height - 80]
        self.wait_for(lambda: self.window()["geometry"] == expected, "top-right resize")
        self.capture("resized")
        self.combination(56, 15)
        assert self.snapshot()["focused"] != self.window_id
        self.action("activate")
        x, y, width, _ = self.window()["geometry"]
        self.motion(x + width - 100, y + 16)
        self.button(True)
        self.button(False)
        assert self.window()["minimized"]
        self.action("activate")
        assert not self.window()["minimized"]
        shm = next(window for window in self.snapshot()["windows"] if window["id"] != self.window_id)
        self.request(dict(type="action", action="activate", window=shm["id"]))
        self.wait_for_animations()
        x, y, width, height = shm["geometry"]
        self.motion(x + width / 2, y + height - 44)
        self.button(True)
        self.button(False)
        self.wait_for(lambda: len(self.snapshot()["windows"]) == 1, "GTK button input and close")
        x, y, width, _ = self.window()["geometry"]
        self.motion(x + width - 20, y + 16)
        self.button(True)
        self.button(False)
        self.wait_for(lambda: not self.snapshot()["windows"], "caption close")
        self.capture("closed")
        assert self.request(dict(type="snapshot"), version=999)["error"]
        self.exit_with_shortcut()

    def exit_with_shortcut(self):
        """Ends the compositor, the first process launched, with Ctrl+Alt+Delete and the prompt's Enter."""
        self.combination(29, 56, 111)
        self.capture("exit-prompt")
        assert self.processes[0].poll() is None, "Ctrl+Alt+Delete exited without asking"
        self.input("key", code=28, pressed=True)
        assert self.processes[0].wait(timeout=10) == 0, "Ctrl+Alt+Delete did not exit cleanly"

    def layer(self, namespace):
        return next((layer for layer in self.snapshot()["layers"] if layer["namespace"] == namespace), None)

    def app_x(self, slot, count):
        return app_x(slot, count, self.layer("floaters-taskbar")["geometry"][2])

    def click(self, x, y, code=272):
        self.motion(x, y)
        self.input("button", code=code, pressed=True)
        self.input("button", code=code, pressed=False)

    def check_shell(self, profile):
        bar = self.wait_for(lambda: self.layer("floaters-taskbar"), "taskbar mapping")
        output = self.snapshot()["outputs"][0]
        width, height = output["geometry"][2:]
        assert bar["geometry"] == [0, height - 44, width, 44]
        assert output["work_area"] == [0, 0, width, height - 44]
        bar_y = bar["geometry"][1] + 22
        assert len(self.snapshot()["windows"]) == 2, "shell surfaces entered normal window policy"
        assert self.snapshot()["shell"]["contract"] >= 1, "compositor offers no shell contract"
        self.capture("shell-taskbar")
        self.check_hover_leave(bar["geometry"][1])
        self.check_start_opening(bar_y, width)
        self.check_group_clicks(bar_y)
        shm = next(window for window in self.snapshot()["windows"] if window["title"] == "Floaters SHM test")
        self.action("maximize")
        assert self.window()["geometry"] == output["work_area"], "maximized window covers the taskbar"
        self.capture("shell-maximized")
        self.action("fullscreen")
        assert self.window()["geometry"] == output["geometry"]
        assert not self.layer("floaters-taskbar"), "taskbar overlays fullscreen"
        self.request(dict(type="action", action="activate", window=shm["id"]))
        assert self.layer("floaters-taskbar"), "taskbar stays hidden after switching away from fullscreen"
        self.action("activate")
        assert not self.layer("floaters-taskbar")
        self.capture("shell-fullscreen")
        self.combination(KEY_SUPER)
        self.wait_for(lambda: self.layer("floaters-launcher"), "Start over a fullscreen window")
        assert self.layer("floaters-taskbar"), "Start opened over a fullscreen window without the taskbar"
        self.capture("shell-fullscreen-start")
        self.click(START_X, bar_y)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "the taskbar's Start button closing Start")
        self.wait_for(lambda: not self.layer("floaters-taskbar"), "the taskbar leaving with Start")
        self.action("fullscreen")
        self.action("restore")
        self.check_popups(bar_y)
        self.check_window_menu(bar_y)
        self.check_pin_replacement(bar_y)
        self.check_tile_editing(bar_y)
        self.check_compact_taskbar(width, height)
        self.click(width - 4, bar_y)
        self.wait_for(lambda: all(window["minimized"] for window in self.snapshot()["windows"]), "taskbar show desktop")
        self.click(width - 4, bar_y)
        self.wait_for(lambda: not any(window["minimized"] for window in self.snapshot()["windows"]), "taskbar restore desktop")
        self.capture("shell-after-launch")
        self.check_shell_recovery()
        self.check_shell_restart(profile)

    def toggle_start(self, x, y, description):
        self.click(x, y)
        self.wait_for(lambda: self.layer("floaters-launcher"), description)

    def check_start_opening(self, bar_y, width):
        self.toggle_start(START_X, bar_y, "Start opening")
        self.capture("shell-start")
        self.combination(1)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Escape closing Start")
        self.toggle_start(START_X, bar_y, "Start before an outside click")
        focused = self.snapshot()["focused"]
        self.click(width - 20, 200)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "outside click closing Start")
        assert self.snapshot()["focused"] == focused, "an outside click reached the window beneath it"
        self.toggle_start(START_X, bar_y, "Start before its toggle")
        self.click(START_X, bar_y)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Start toggle closing it")
        self.toggle_start(SEARCH_X, bar_y, "Search opening Start")
        self.combination(1)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Escape closing Search")
        self.combination(KEY_SUPER)
        self.wait_for(lambda: self.layer("floaters-launcher"), "Super tap opening Start")
        self.combination(KEY_SUPER)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Super tap closing Start")
        self.combination(KEY_SUPER, 32)
        self.wait_for(lambda: all(window["minimized"] for window in self.snapshot()["windows"]), "Super+D minimizing")
        time.sleep(0.3)
        assert not self.layer("floaters-launcher"), "a consumed Super shortcut opened Start"
        self.combination(KEY_SUPER, 32)
        self.wait_for(lambda: not any(window["minimized"] for window in self.snapshot()["windows"]), "Super+D restoring")
        self.toggle_start(START_X, bar_y, "Start for search")
        for key in [33, 38, 31, 50, 24, 37, 18]:
            self.combination(key)
        self.capture("shell-search")
        self.combination(28)
        self.wait_for(lambda: len(self.snapshot()["windows"]) == 3, "desktop-entry launch")
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Start closing after launch")

    def button_pixels(self, name, bar_top):
        """The Start and Search buttons, captured together."""
        self.capture(name)
        with Image.open(self.artifacts / f"{name}.png") as image:
            image = image.convert("RGB")
            return [image.crop((x - 20, bar_top + 4, x + 20, bar_top + 40)) for x in (START_X, SEARCH_X)]

    def check_hover_leave(self, bar_top):
        # Hover needs the pointer inside the taskbar. An unentered surface must not light Start at
        # the origin, and Wayland's pointer leave carries no final position, so the last position
        # inside must not keep Search lit.
        def difference(first, second):
            return max(ImageStat.Stat(ImageChops.difference(first, second)).mean)

        self.motion(600, 200)
        time.sleep(0.3)
        idle_start, idle_search = self.button_pixels("shell-hover-idle", bar_top)
        self.motion(SEARCH_X, bar_top + 22)
        self.wait_for(lambda: difference(idle_search, self.button_pixels("shell-hover", bar_top)[1]) > 8,
                      "Search button hover highlight", timeout=3)
        self.motion(600, 200)

        def unlit():
            start, search = self.button_pixels("shell-hover-left", bar_top)
            return difference(idle_search, search) < 2 and difference(idle_start, start) < 2

        self.wait_for(unlit, "Start and Search unlit before the pointer entered and after it left", timeout=3)

    def check_group_clicks(self, bar_y):
        # The pinned smoke application holds both zenity windows, and the Vulkan client follows it.
        # Each click decides from the shell's snapshot, so let the last change reach it first.
        self.click(self.app_x(1, 2), bar_y)
        self.wait_for(lambda: self.snapshot()["focused"] == self.window_id, "taskbar activation")
        time.sleep(SHELL_SETTLE)
        self.click(self.app_x(1, 2), bar_y)
        self.wait_for(lambda: self.window()["minimized"], "taskbar minimization")
        time.sleep(SHELL_SETTLE)
        self.click(self.app_x(1, 2), bar_y)
        self.wait_for(lambda: not self.window()["minimized"], "taskbar restore")
        self.action("activate")

    def check_picker_centred(self, slot, bar_y):
        # The picker's panel, inside equal shadow margins, is centred on its button once a move
        # between buttons settles.
        def centred():
            x, _, width, _ = self.layer("floaters-picker")["geometry"]
            return abs(x + width / 2 - self.app_x(slot, 2)) <= 1

        self.wait_for(centred, f"picker centred over button {slot}", timeout=2)

    def check_held_buttons(self, bar_y):
        # Holding any button on an app closes its preview and keeps previews and tooltips away, also
        # over the next app. Letting go there clicks nothing and goes back to hovering.
        def shown():
            return [name for name in ("floaters-picker", "floaters-tooltip") if self.layer(name)]

        for code in (272, 273, 274):
            before = self.snapshot()
            self.motion(self.app_x(0, 2), bar_y)
            self.wait_for(lambda: self.layer("floaters-picker"), "preview before holding a button", timeout=3)
            self.input("button", code=code, pressed=True)
            self.wait_for(lambda: not shown(), f"button {code} closing the preview", timeout=2)
            for slot in (0, 1):
                self.motion(self.app_x(slot, 2), bar_y)
                deadline = time.monotonic() + 1.2
                while time.monotonic() < deadline:
                    assert not shown(), f"{shown()} opened over app {slot} while button {code} was held"
                    time.sleep(0.02)
            self.input("button", code=code, pressed=False)
            self.wait_for(lambda: (self.layer("floaters-picker") or {}).get("previews") == [self.window_id],
                          f"preview after letting go of button {code}", timeout=3)
            after = self.snapshot()
            assert after["windows"] == before["windows"], f"button {code} let go elsewhere clicked an app"
            assert not self.layer("floaters-menu"), f"button {code} let go elsewhere opened a menu"
            self.motion(600, 200)
            self.wait_for(lambda: not shown(), "preview closing after a held button", timeout=3)

    def check_popups(self, bar_y):
        # A multi-window group opens its picker on click and is never minimized as a whole.
        self.click(self.app_x(0, 2), bar_y)
        self.wait_for(lambda: (self.layer("floaters-picker") or {}).get("previews"), "multi-window picker preview")
        assert not any(window["minimized"] for window in self.snapshot()["windows"]), "click minimized a group"
        self.capture("shell-picker")
        self.combination(1)
        self.wait_for(lambda: not self.layer("floaters-picker"), "Escape closing the picker")
        # Hover opens the same panel once the pointer re-enters, and leaving dismisses it.
        self.motion(600, 200)
        time.sleep(0.1)
        self.motion(self.app_x(0, 2), bar_y)
        self.wait_for(lambda: self.layer("floaters-picker"), "hover picker", timeout=3)
        self.check_picker_centred(0, bar_y)
        # Moving to the next button moves the open picker there instead of closing it.
        self.motion(self.app_x(1, 2), bar_y)
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            picker = self.layer("floaters-picker")
            assert picker, "picker closed while moving between buttons"
            if picker["previews"] == [self.window_id]:
                break
            time.sleep(0.01)
        else:
            raise AssertionError("picker did not move to the next button")
        self.check_picker_centred(1, bar_y)
        self.capture("shell-picker-moved")
        # Moving back grows the panel to the two-window group again.
        two = sorted(window["id"] for window in self.snapshot()["windows"] if window["id"] != self.window_id)
        self.motion(self.app_x(0, 2), bar_y)
        self.wait_for(lambda: sorted((self.layer("floaters-picker") or {}).get("previews") or []) == two,
                      "picker growing back to the two-window group", timeout=2)
        self.check_picker_centred(0, bar_y)
        self.capture("shell-picker-grown")
        self.motion(600, 200)
        self.wait_for(lambda: not self.layer("floaters-picker"), "hover picker dismissal", timeout=3)
        self.check_held_buttons(bar_y)
        # Keyboard selection in a clicked picker activates the chosen window.
        windows = [window for window in self.snapshot()["windows"] if window["id"] != self.window_id]
        ordered = sorted(windows, key=lambda window: window["id"])
        self.click(self.app_x(0, 2), bar_y)
        self.wait_for(lambda: self.layer("floaters-picker"), "clicked picker")
        self.combination(106)
        self.combination(28)
        self.wait_for(lambda: self.snapshot()["focused"] == ordered[1]["id"], "picker activation")
        self.wait_for(lambda: not self.layer("floaters-picker"), "picker closing after activation")
        # Menus open on right-click, and an outside click closes them without reaching a window.
        self.action("activate")
        self.click(self.app_x(1, 2), bar_y, code=273)
        self.wait_for(lambda: self.layer("floaters-menu"), "group context menu")
        self.capture("shell-menu")
        self.check_menu_highlight()
        focused = self.snapshot()["focused"]
        self.click(600, 200)
        self.wait_for(lambda: not self.layer("floaters-menu"), "outside click closing the menu")
        assert self.snapshot()["focused"] == focused, "a menu's outside click reached a window"
        self.click(self.app_x(0, 2), bar_y, code=273)
        self.wait_for(lambda: self.layer("floaters-menu"), "group menu by keyboard")
        self.combination(1)
        self.wait_for(lambda: not self.layer("floaters-menu"), "Escape closing the menu")
        self.check_submenu_navigation(bar_y)
        # Super+T walks the bar without changing the focused window's existence.
        self.combination(KEY_SUPER, 20)
        self.wait_for(lambda: self.snapshot()["shell"]["shortcuts"], "Super+T delivery")
        self.combination(1)
        launched = next(window for window in self.snapshot()["windows"]
                        if window["title"] == "Floaters shell launch test")
        # Closing one of its windows shrinks the open picker to the remaining one, still centred.
        self.motion(600, 200)
        time.sleep(SHELL_SETTLE)
        self.click(self.app_x(0, 2), bar_y)
        self.wait_for(lambda: len((self.layer("floaters-picker") or {}).get("previews") or []) == 2,
                      "picker before closing a window")
        wide = self.layer("floaters-picker")["geometry"][2]
        self.request(dict(type="action", action="close", window=launched["id"]))
        self.wait_for(lambda: len(self.snapshot()["windows"]) == 2, "closing the launched window")
        self.wait_for(lambda: self.layer("floaters-picker")["geometry"][2] < wide * 3 / 4,
                      "picker shrinking after a window closed", timeout=2)
        self.check_picker_centred(0, bar_y)
        assert len(self.layer("floaters-picker")["previews"]) == 1, self.layer("floaters-picker")
        self.capture("shell-picker-shrunk")
        self.combination(KEY_ESCAPE)
        self.wait_for(lambda: not self.layer("floaters-picker"), "Escape closing the shrunk picker")

    def check_menu_highlight(self):
        # A highlight at rest has to fade when the pointer moves off its row, whether onto the
        # panel's padding, which is no row, or straight out of the menu.
        x, y, width, _ = self.layer("floaters-menu")["geometry"]
        right, row_y = x + width - MENU_SHADOW, y + MENU_SHADOW + 16

        def brightness(name):
            """The mean level of the first row's empty end."""
            time.sleep(0.6)
            self.capture(name)
            with Image.open(self.artifacts / f"{name}.png").convert("L") as shot:
                return ImageStat.Stat(shot.crop((right - 28, row_y - 6, right - 10, row_y + 6))).mean[0]

        self.motion(600, 200)
        dark = brightness("shell-menu-dark")
        for name, target in (("padding", (right - 2, row_y)), ("outside", (600, 200))):
            self.motion(x + width // 2, row_y)
            lit = brightness(f"shell-menu-lit-{name}")
            assert lit > dark + 4, f"the hovered row did not light up: {dark} to {lit}"
            self.motion(*target)
            left = brightness(f"shell-menu-{name}")
            assert abs(left - dark) < 1.5, f"the row stayed lit with the pointer {name}: {dark}, {lit}, {left}"

    def check_window_menu(self, bar_y):
        # A right click on a server-drawn title bar opens the window menu at the pointer. Close
        # is its last row and the always-on-top switch sits right above it.
        self.action("activate")
        self.wait_for_animations()
        x, y, _, _ = self.window()["geometry"]
        self.click(x + 80, y + 16, code=273)
        menu = self.wait_for(lambda: self.layers_named("floaters-menu"), "the window menu")[0]["geometry"]
        assert menu[0] <= x + 80 <= menu[0] + menu[2] and menu[1] <= y + 16 <= menu[1] + menu[3], menu
        assert not self.window()["always_on_top"]
        self.combination(KEY_END)
        self.combination(KEY_UP)
        self.combination(KEY_ENTER)
        self.wait_for(lambda: self.window()["always_on_top"], "the switch keeping the window on top")
        time.sleep(0.3)
        assert self.layers_named("floaters-menu"), "the always-on-top switch closed the window menu"
        self.capture("shell-window-menu")
        self.combination(KEY_ENTER)
        self.wait_for(lambda: not self.window()["always_on_top"], "the switch turning always on top off")
        self.combination(KEY_ESCAPE)
        self.wait_for(lambda: not self.layers_named("floaters-menu"), "Escape closing the window menu")

        # A tiled window's menu has a row above the switch that returns it to its floating size.
        floating = self.window()["geometry"]
        self.action("snap_left")
        self.wait_for_animations()
        x, y, _, _ = self.window()["geometry"]
        self.click(x + 80, y + 16, code=273)
        self.wait_for(lambda: self.layers_named("floaters-menu"), "the tiled window's menu")
        time.sleep(0.7)
        self.capture("shell-tiled-window-menu")
        self.combination(KEY_END)
        self.combination(KEY_UP)
        self.combination(KEY_UP)
        self.combination(KEY_ENTER)
        self.wait_for(lambda: self.window()["placement"] == "floating", "the menu untiling the window")
        self.wait_for_animations()
        assert self.window()["geometry"] == floating, (floating, self.window())

    def layers_named(self, namespace):
        return [layer for layer in self.snapshot()["layers"] if layer["namespace"] == namespace]

    def write_settings(self, text):
        path = self.artifacts / "config" / "floaters" / "shell.toml"
        temporary = path.with_suffix(".test")
        temporary.write_text(text)
        temporary.replace(path)
        # The shell looks for outside edits five times a second.
        time.sleep(0.6)

    def read_settings(self):
        return (self.artifacts / "config" / "floaters" / "shell.toml").read_text()

    def check_submenu_navigation(self, bar_y):
        # A submenu is its own surface: going back and replacing it never touches the root menu.
        self.click(self.app_x(0, 2), bar_y, code=273)
        self.wait_for(lambda: len(self.layers_named("floaters-menu")) == 1, "the group menu")
        root = self.layers_named("floaters-menu")[0]["geometry"]
        for _ in range(3):
            self.combination(KEY_DOWN)
        self.combination(KEY_RIGHT)
        self.wait_for(lambda: len(self.layers_named("floaters-menu")) == 2, "the Windows submenu")
        self.capture("shell-submenu")
        assert root in [layer["geometry"] for layer in self.layers_named("floaters-menu")], "the root menu moved"
        self.combination(KEY_LEFT)
        self.wait_for(lambda: len(self.layers_named("floaters-menu")) == 1, "the submenu closing on Back")
        assert self.layers_named("floaters-menu")[0]["geometry"] == root, "Back closed the root menu instead"
        # The root keeps working: open the same submenu again, then close everything.
        self.combination(KEY_RIGHT)
        self.wait_for(lambda: len(self.layers_named("floaters-menu")) == 2, "reopening the submenu")
        self.combination(KEY_ESCAPE)
        self.wait_for(lambda: len(self.layers_named("floaters-menu")) == 1, "Escape closing the submenu")
        self.combination(KEY_ESCAPE)
        self.wait_for(lambda: not self.layers_named("floaters-menu"), "Escape closing the root menu")
    def check_pin_replacement(self, bar_y):
        original = self.read_settings()
        # A missing pin is replaced where it stands; its menu offers no launch.
        self.write_settings('schema_version = 1\n\n[taskbar]\npins = ["zenity", "flsmoke-gone"]\n')
        self.click(self.app_x(1, 3), bar_y, code=273)
        self.wait_for(lambda: self.layers_named("floaters-menu"), "the missing pin's menu")
        self.combination(KEY_DOWN)
        self.combination(KEY_RIGHT)
        self.wait_for(lambda: len(self.layers_named("floaters-menu")) == 2, "the replacement list")
        self.capture("shell-pin-replace")
        self.combination(KEY_DOWN)
        self.combination(KEY_ENTER)
        self.wait_for(lambda: '"flsmoke-gone"' not in self.read_settings(), "the replaced pin being saved")
        settings = self.read_settings()
        assert settings.index('"zenity"') < settings.index('"flsmoke-replacement"'), settings
        self.wait_for(lambda: not self.layers_named("floaters-menu"), "the menu closing after replacement")
        self.write_settings(original)

    def check_tile_editing(self, bar_y):
        original = self.read_settings()
        self.write_settings('schema_version = 1\n\n[taskbar]\npins = ["zenity"]\n\n'
                            '[[start.groups]]\nname = "Tools"\n'
                            'tiles = [{ desktop_id = "zenity", size = "medium" }]\n')
        self.toggle_start(START_X, bar_y, "Start for tile editing")
        self.combination(KEY_TAB)
        self.combination(KEY_LEFT_SHIFT, KEY_F10)
        self.wait_for(lambda: self.layers_named("floaters-menu"), "the tile menu")
        # Open, then Small: the medium tile offers Small first among its size choices.
        self.combination(KEY_DOWN)
        self.combination(KEY_DOWN)
        self.combination(KEY_ENTER)
        self.wait_for(lambda: 'size = "small"' in self.read_settings(), "the tile resize being saved")
        self.wait_for(lambda: not self.layers_named("floaters-menu"), "the tile menu closing")
        assert self.layer("floaters-launcher"), "editing a tile closed Start"
        self.capture("shell-tile-edited")
        self.combination(KEY_ESCAPE)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Escape closing Start after the tile edit")
        self.write_settings(original)

    def toggle_compact_from_menu(self, width, bar_y):
        # The taskbar's own menu opens on its empty space and starts with the compact toggle.
        self.click(width * 3 // 4, bar_y, code=273)
        self.wait_for(lambda: self.layers_named("floaters-menu"), "the taskbar menu")
        self.combination(KEY_DOWN)
        self.combination(KEY_ENTER)
        # A toggle flips in place and leaves the menu open until something else is clicked.
        time.sleep(0.3)
        assert self.layers_named("floaters-menu"), "toggling the setting closed the taskbar menu"
        # The clock does nothing on a left click, so the click only closes the menu.
        self.click(width - 60, bar_y)
        self.wait_for(lambda: not self.layers_named("floaters-menu"), "a taskbar click closing the menu")

    def check_compact_taskbar(self, width, height):
        self.toggle_compact_from_menu(width, height - 22)
        self.wait_for(
            lambda: (self.layer("floaters-taskbar") or {}).get("geometry") == [0, height - 32, width, 32],
            "compact taskbar resizing to 32 px",
        )
        self.wait_for(lambda: "compact_taskbar = true" in self.read_settings(), "the compact setting being saved")
        assert self.snapshot()["outputs"][0]["work_area"] == [0, 0, width, height - 32]
        self.capture("shell-taskbar-compact")
        self.toggle_start(16, height - 16, "Start from compact taskbar")
        self.combination(KEY_ESCAPE)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Escape closing Start from compact taskbar")
        self.toggle_compact_from_menu(width, height - 16)
        self.wait_for(
            lambda: (self.layer("floaters-taskbar") or {}).get("geometry") == [0, height - 44, width, 44],
            "regular taskbar restoring to 44 px",
        )
        self.wait_for(lambda: "compact_taskbar = true" not in self.read_settings(), "the regular setting being saved")
        assert self.snapshot()["outputs"][0]["work_area"] == [0, 0, width, height - 44]

    def child_pid(self, name):
        pending = [self.processes[0].pid]
        while pending:
            pid = pending.pop()
            if Path(f"/proc/{pid}/comm").read_text().strip() == name:
                return pid
            children = Path(f"/proc/{pid}/task/{pid}/children").read_text().split()
            pending.extend(int(child) for child in children)
        raise AssertionError(f"owned {name} child is missing")

    def check_shell_recovery(self):
        compositor_pid = self.child_pid("floaters")
        shell_pid = self.child_pid("floaters-shell")
        bar = self.layer("floaters-taskbar")
        bar_y = bar["geometry"][1] + 22
        for _ in range(2):
            os.kill(compositor_pid, signal.SIGSTOP)
            try:
                # Exceed the shell's 250 ms poll interval and 500 ms IPC timeout.
                time.sleep(1.5)
            finally:
                os.kill(compositor_pid, signal.SIGCONT)
            self.click(START_X, bar_y)
            self.wait_for(lambda: self.layer("floaters-launcher"), "launcher after compositor pause")
            assert self.child_pid("floaters-shell") == shell_pid, "shell restarted after IPC timeout"
            self.combination(1)
            self.wait_for(lambda: not self.layer("floaters-launcher"), "launcher dismissal after compositor pause")
            assert self.layer("floaters-taskbar"), "taskbar disappeared after compositor pause"

    def check_shell_restart(self, profile):
        self.action("maximize")
        before = self.snapshot()
        shell_pid = self.child_pid("floaters-shell")
        os.kill(shell_pid, signal.SIGTERM)
        self.wait_for(lambda: not self.snapshot()["layers"], "shell disconnect cleanup")
        after = self.snapshot()
        assert [window["id"] for window in before["windows"]] == [window["id"] for window in after["windows"]]
        assert after["outputs"][0]["work_area"] == after["outputs"][0]["geometry"]
        assert self.window()["geometry"] == after["outputs"][0]["geometry"]
        # The restarted shell reads the test's pins and settings, never the user's.
        self.launch("restarted-shell", [str(self.repository / "target" / profile / "floaters-shell")],
                    dict(XDG_CURRENT_DESKTOP="Floaters", XDG_DATA_HOME=str(self.artifacts / "data"),
                         XDG_CONFIG_HOME=str(self.artifacts / "config")))
        self.wait_for(lambda: self.layer("floaters-taskbar"), "shell restart")
        self.wait_for(lambda: self.window()["geometry"] == self.snapshot()["outputs"][0]["work_area"],
                      "restored taskbar reservation")
        self.capture("shell-restarted")
        # The pin file survives the restart, so the pinned group keeps the first slot.
        bar_y = self.layer("floaters-taskbar")["geometry"][1] + 22
        shm = next(window for window in self.snapshot()["windows"] if window["title"] == "Floaters SHM test")
        self.click(self.app_x(0, 2), bar_y)
        self.wait_for(lambda: self.snapshot()["focused"] == shm["id"], "pinned group after restart")
        # Leaving the bar closes a hover preview, whose outside clicks would otherwise be consumed.
        self.motion(600, 200)
        self.wait_for(lambda: not self.layer("floaters-picker"), "hover preview closing", timeout=3)
        time.sleep(0.4)
        self.action("activate")
        self.action("restore")

    def close(self):
        for group in [self.processes, self.services]:
            for process in reversed(group):
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGTERM)
            for process in group:
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
        for log in self.logs:
            log.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true", help="Use optimized compositor and client binaries")
    parser.add_argument("--shell", action="store_true", help="Also check the taskbar, Start, popups and reserved work area")
    args = parser.parse_args()
    for tool in ["cage", "grim", "zenity"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    if args.shell and not shutil.which("gio"):
        parser.error("gio is required for desktop-entry launch testing")
    repository = Path(__file__).resolve().parent.parent
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-visual-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    profile = "release" if args.release else "debug"
    session = Session(repository, artifacts)
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        render_nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if render_nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(render_nodes[0])
        shell_args = []
        if args.shell:
            application_dir = artifacts / "data" / "applications"
            application_dir.mkdir(parents=True)
            (application_dir / "flsmoke-replacement.desktop").write_text(
                "[Desktop Entry]\nType=Application\nName=AAA Replacement\nExec=true\n")
            (application_dir / "zenity.desktop").write_text(
                "[Desktop Entry]\nType=Application\nName=Shell smoke app\nKeywords=flsmoke;\n"
                "Exec=zenity --info --title=\"Floaters shell launch test\" --text=\"Launched by Floaters\" --no-wrap\n")
            config_dir = artifacts / "config" / "floaters"
            config_dir.mkdir(parents=True)
            (config_dir / "shell.toml").write_text(
                'schema_version = 1\n\n[taskbar]\npins = ["zenity"]\n')
            native_env.update(XDG_DATA_HOME=str(artifacts / "data"), XDG_CONFIG_HOME=str(artifacts / "config"),
                              GSK_RENDERER="cairo")
            shell_args = ["--shell"]
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input", "--latency-trace", *shell_args], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        session.launch("vulkan-client", [str(repository / "target" / profile / "examples/window")])
        session.wait_for(lambda: session.snapshot()["windows"], "Vulkan client")
        session.window_id = next(window["id"] for window in session.snapshot()["windows"]
                                 if window["title"] == "Floaters Vulkan client")
        session.launch("shm-client", ["zenity", "--info", "--title=Floaters SHM test",
                       "--text=Shared-memory Wayland client", "--no-wrap"], dict(GSK_RENDERER="cairo"))
        session.wait_for(lambda: len(session.snapshot()["windows"]) == 2, "SHM client")
        session.capture("two-clients")
        if args.shell:
            session.check_shell(profile)
        session.check_interactions()
        shell_result = ", Start, taskbar groups, picker, menus, pins, IPC timeout recovery and shell restart" if args.shell else ""
        print(f"PASS real SHM/Vulkan clients, window controls, shortcuts, resize{shell_result} and Ctrl+Alt+Delete. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
