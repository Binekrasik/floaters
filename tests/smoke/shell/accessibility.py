#!/usr/bin/env python3
"""Drive the shell through a real AT-SPI session on isolated D-Bus and Cage instances.

The session bus, accessibility bus and registry are private to this run. Its assistive client is
libatspi, the library screen readers use. Orca itself is not exercised: this proves the tree and
actions reach AT-SPI, not how a particular screen reader announces them.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

BROKER = "/usr/bin/dbus-broker-launch"
SESSION_CONFIG = "/usr/share/dbus-1/session.conf"
BUS_LAUNCHER = "/usr/libexec/at-spi-bus-launcher"
REGISTRY = "/usr/libexec/at-spi2-registryd"


class PrivateBuses:
    """A session bus and accessibility stack owned by this process."""

    def __init__(self, artifacts):
        self.processes = []
        self.logs = []
        self.artifacts = artifacts
        self.path = artifacts / "session-bus"
        self.address = f"unix:path={self.path}"
        self.env = dict(os.environ, DBUS_SESSION_BUS_ADDRESS=self.address, GSETTINGS_BACKEND="memory")
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(self.path))
        listener.listen(128)
        fd = listener.fileno()
        script = f'exec 3<&{fd}; LISTEN_PID=$$ LISTEN_FDS=1 exec {BROKER} --scope user --config-file={SESSION_CONFIG}'
        self.spawn("session-bus", ["sh", "-c", script], pass_fds=(fd,))
        listener.close()
        self.wait_for_bus()
        self.spawn("a11y-bus-launcher", [BUS_LAUNCHER, "--launch-immediately"])
        self.wait_for_name("org.a11y.Bus")
        self.spawn("a11y-registry", [REGISTRY])
        subprocess.run(
            ["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
             "--method", "org.freedesktop.DBus.Properties.Set", "org.a11y.Status", "IsEnabled", "<true>"],
            env=self.env, check=True, capture_output=True, timeout=5)

    def spawn(self, name, command, **options):
        log = (self.artifacts / f"{name}.log").open("wb")
        self.logs.append(log)
        self.processes.append(subprocess.Popen(
            command, env=self.env, stdout=log, stderr=log, start_new_session=True, **options))

    def call_names(self):
        return subprocess.run(["gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
                               "--object-path", "/org/freedesktop/DBus", "--method",
                               "org.freedesktop.DBus.ListNames"], env=self.env, capture_output=True,
                              text=True, timeout=5)

    def wait_for_bus(self):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if self.call_names().returncode == 0:
                return
            time.sleep(0.05)
        raise AssertionError("the private session bus did not start; see session-bus.log")

    def wait_for_name(self, name):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if name in self.call_names().stdout:
                return
            time.sleep(0.05)
        raise AssertionError(f"{name} did not appear on the private session bus")

    def close(self):
        for process in reversed(self.processes):
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
        for process in self.processes:
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
        for log in self.logs:
            log.close()


class AssistiveClient:
    """A libatspi client, looking at the shell the way a screen reader would."""

    def __init__(self):
        import gi
        gi.require_version("Atspi", "2.0")
        from gi.repository import Atspi
        Atspi.init()
        self.atspi = Atspi

    def shell_application(self):
        desktop = self.atspi.get_desktop(0)
        for index in range(desktop.get_child_count()):
            application = desktop.get_child_at_index(index)
            if application is not None and application.get_name() == "floaters-shell":
                return application
        return None

    def walk(self, node, depth=0):
        yield node
        for index in range(node.get_child_count()):
            child = node.get_child_at_index(index)
            if child is not None:
                yield from self.walk(child, depth + 1)

    def nodes(self):
        application = self.shell_application()
        if application is None:
            return []
        return [node for node in self.walk(application) if node is not None]

    def find(self, name, role=None):
        for node in self.nodes():
            if node.get_name() == name and (role is None or node.get_role_name() == role):
                return node
        return None

    def click(self, node):
        action = node.get_action_iface()
        assert action.get_n_actions() >= 1, f"{node.get_name()} exposes no action"
        assert action.get_action_name(0) == "click", action.get_action_name(0)
        assert action.do_action(0), f"AT-SPI refused the click on {node.get_name()}"

    def has_state(self, node, state):
        return node.get_state_set().contains(getattr(self.atspi.StateType, state))


def wait_for(description, predicate, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {description}")


def describe(assistive):
    desktop = assistive.atspi.get_desktop(0)
    names = [desktop.get_child_at_index(index).get_name() for index in range(desktop.get_child_count())
             if desktop.get_child_at_index(index) is not None]
    return f"apps: {names}, shell nodes: {[(node.get_role_name(), node.get_name()) for node in assistive.nodes()]}"


def exercise(session, assistive, artifacts):
    settings = artifacts / "config" / "floaters" / "shell.toml"
    try:
        start = wait_for("the Start button in AT-SPI", lambda: assistive.find("Start", "button"))
    except AssertionError as error:
        raise AssertionError(f"{error}; {describe(assistive)}") from error
    assert start.get_role_name() == "button"
    taskbar = wait_for("the Taskbar frame", lambda: assistive.find("Taskbar"))
    print(f"found {start.get_name()} ({start.get_role_name()}) in {taskbar.get_name()}", flush=True)
    assert assistive.find("Search", "button"), "Search button is missing"
    assert assistive.find("Show desktop", "button"), "Show desktop button is missing"

    assistive.click(start)
    session.wait_for(lambda: session.layer("floaters-launcher"), "AT-SPI click opening Start")
    wait_for("the Start tree", lambda: assistive.find("Applications", "list"))
    item = wait_for("an application row", lambda: next(
        (node for node in assistive.nodes() if node.get_role_name() == "list item"), None))
    assert assistive.has_state(item, "SELECTABLE"), "application rows must be selectable"
    selected = [node for node in assistive.nodes()
                if node.get_role_name() == "list item" and assistive.has_state(node, "SELECTED")]
    assert len(selected) == 1, "exactly one application row reports selection"
    print(f"selected row: {selected[0].get_name()}", flush=True)
    session.combination(1)
    session.wait_for(lambda: not session.layer("floaters-launcher"), "Escape closing Start")

    # Menus: a real row runs its action through AT-SPI, and the pin change persists.
    bar_y = session.layer("floaters-taskbar")["geometry"][1] + 22
    pins_before = settings.read_text()
    session.click(session.app_x(0, 1), bar_y, code=273)
    wait_for("the Context menu", lambda: assistive.find("Context menu", "menu"))
    wait_for("the menu's rows", lambda: assistive.find("Unpin from taskbar", "menu item"))
    assert assistive.find("Pin to taskbar", "menu item") is None, "the menu names the current pin state"
    assistive.click(assistive.find("Unpin from taskbar", "menu item"))
    session.wait_for(lambda: not session.layer("floaters-menu"), "the menu closing after its action")
    wait_for("the saved pin change", lambda: settings.read_text() != pins_before)
    assert '"zenity"' not in settings.read_text(), settings.read_text()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--artifacts", type=Path)
    args = parser.parse_args()
    missing = [tool for tool in [BROKER, BUS_LAUNCHER, REGISTRY] if not Path(tool).exists()]
    if missing:
        parser.error(f"not installed: {missing}")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = (args.artifacts or Path(tempfile.mkdtemp(prefix="flat-spi-"))).resolve()
    artifacts.mkdir(parents=True, exist_ok=True)
    runtime = artifacts / "runtime"
    buses = PrivateBuses(artifacts)
    os.environ["DBUS_SESSION_BUS_ADDRESS"] = buses.address
    os.environ["XDG_RUNTIME_DIR"] = str(runtime)
    config = artifacts / "config" / "floaters"
    config.mkdir(parents=True)
    (config / "shell.toml").write_text('schema_version = 1\n\n[taskbar]\npins = ["zenity"]\n')
    data = artifacts / "data" / "applications"
    data.mkdir(parents=True)
    (data / "zenity.desktop").write_text("[Desktop Entry]\nType=Application\nName=Smoke app\nExec=true\n")
    session = smoke.Session(repository, artifacts, private_bus=False)
    session.env.update(DBUS_SESSION_BUS_ADDRESS=buses.address, NO_COLOR="1")
    profile = "release" if args.release else "debug"
    environment = dict(
        WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1",
        XDG_DATA_HOME=str(artifacts / "data"), XDG_CONFIG_HOME=str(artifacts / "config"),
        GSK_RENDERER="cairo", GTK_A11Y="none",
    )
    render_nodes = sorted(Path("/dev/dri").glob("renderD*"))
    if render_nodes:
        environment["WLR_RENDER_DRM_DEVICE"] = str(render_nodes[0])
    try:
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input", "--shell"], environment)
        session.wait_for(session.snapshot, "compositor IPC")
        session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar mapping")
        exercise(session, AssistiveClient(), artifacts)
        print(f"PASS real AT-SPI tree, names, roles, selection and click actions. Artifacts: {artifacts}")
    finally:
        session.close()
        buses.close()


if __name__ == "__main__":
    main()
