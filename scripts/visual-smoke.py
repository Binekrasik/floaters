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


class Session:
    def __init__(self, repository, artifacts):
        self.repository = repository
        self.artifacts = artifacts
        self.runtime = artifacts / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.processes = []
        self.logs = []
        self.env = dict(os.environ, XDG_RUNTIME_DIR=str(self.runtime),
                        WAYLAND_DISPLAY="wayland-floaters-test", GDK_BACKEND="wayland",
                        GTK_A11Y="none", VK_INSTANCE_LAYERS="VK_LAYER_KHRONOS_validation")
        self.env["VK_LOADER_LAYERS_DISABLE"] = "~implicit~"
        self.env.pop("WAYLAND_DEBUG", None)
        self.env.pop("XDG_ACTIVATION_TOKEN", None)
        self.window_id = None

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

    def wait_for(self, predicate, description):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            try:
                value = predicate()
                if value:
                    return value
            except (ConnectionError, FileNotFoundError, StopIteration):
                pass
            if self.processes[0].poll() is not None:
                raise AssertionError("Cage or Floaters exited during " + description)
            time.sleep(0.02)
        raise AssertionError("Timed out waiting for " + description)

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
        subprocess.run(["grim", str(self.artifacts / f"{name}.png")],
                       env=self.env | dict(WAYLAND_DISPLAY="wayland-0"), check=True, timeout=10)

    def check_interactions(self):
        self.action("activate")
        self.wait_for_animations()
        x, y, width, _ = self.window()["geometry"]
        self.motion(x + width - 60, y + 16)
        self.button(True)
        self.button(False)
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
        self.input("key", code=29, pressed=True)
        self.input("key", code=56, pressed=True)
        self.input("key", code=111, pressed=True)
        assert self.processes[0].wait(timeout=10) == 0, "Ctrl+Alt+Delete did not exit cleanly"

    def layer(self, namespace):
        return next((layer for layer in self.snapshot()["layers"] if layer["namespace"] == namespace), None)

    def click(self, x, y, code=272):
        self.motion(x, y)
        self.input("button", code=code, pressed=True)
        self.input("button", code=code, pressed=False)

    def check_shell(self, profile):
        bar = self.wait_for(lambda: self.layer("floaters-taskbar"), "taskbar mapping")
        output = self.snapshot()["outputs"][0]
        assert bar["geometry"] == [0, output["geometry"][3] - 44, output["geometry"][2], 44]
        assert output["work_area"] == [0, 0, output["geometry"][2], output["geometry"][3] - 44]
        bar_y = bar["geometry"][1] + 22
        assert len(self.snapshot()["windows"]) == 2, "shell surfaces entered normal window policy"
        self.capture("shell-taskbar")
        self.click(32, bar_y)
        self.wait_for(lambda: self.layer("floaters-launcher"), "launcher mapping")
        for key in [33, 38, 31, 50, 24, 37, 18]:
            self.combination(key)
        self.capture("shell-search")
        self.combination(28)
        self.wait_for(lambda: len(self.snapshot()["windows"]) == 3, "desktop-entry launch")
        self.wait_for(lambda: not self.layer("floaters-launcher"), "launcher dismissal after launch")
        launched = next(window for window in self.snapshot()["windows"]
                        if window["title"] == "Floaters shell launch test")
        self.click(150, bar_y)
        self.wait_for(lambda: self.snapshot()["focused"] == self.window_id, "taskbar activation")
        self.click(150, bar_y)
        self.wait_for(lambda: self.window()["minimized"], "taskbar minimization")
        self.click(150, bar_y)
        self.wait_for(lambda: not self.window()["minimized"], "taskbar restore")
        self.action("maximize")
        assert self.window()["geometry"] == output["work_area"], "maximized window covers the taskbar"
        self.capture("shell-maximized")
        self.action("fullscreen")
        assert self.window()["geometry"] == output["geometry"]
        assert not self.layer("floaters-taskbar"), "taskbar overlays fullscreen"
        self.request(dict(type="action", action="activate", window=launched["id"]))
        assert self.layer("floaters-taskbar"), "taskbar stays hidden after switching away from fullscreen"
        self.action("activate")
        assert not self.layer("floaters-taskbar")
        self.capture("shell-fullscreen")
        self.action("fullscreen")
        self.action("restore")
        self.click(32, bar_y)
        self.wait_for(lambda: self.layer("floaters-launcher"), "launcher reopen")
        self.combination(1)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Escape dismissal")
        self.click(32, bar_y)
        self.wait_for(lambda: self.layer("floaters-launcher"), "launcher reopen for outside click")
        self.click(output["geometry"][2] - 20, 200)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "outside-click dismissal")
        self.click(32, bar_y)
        self.wait_for(lambda: self.layer("floaters-launcher"), "launcher reopen for Start toggle")
        self.click(32, bar_y)
        self.wait_for(lambda: not self.layer("floaters-launcher"), "Start toggle dismissal")
        self.click(output["geometry"][2] - 44, bar_y)
        self.wait_for(lambda: all(window["minimized"] for window in self.snapshot()["windows"]), "taskbar show desktop")
        self.click(output["geometry"][2] - 44, bar_y)
        self.wait_for(lambda: not any(window["minimized"] for window in self.snapshot()["windows"]), "taskbar restore desktop")
        width = min(180, (output["geometry"][2] - 180) // 3)
        ordered = sorted(self.snapshot()["windows"], key=lambda window: window["id"])
        index = next(index for index, window in enumerate(ordered) if window["id"] == launched["id"])
        self.click(80 + index * width + width / 2, bar_y, code=273)
        self.wait_for(lambda: len(self.snapshot()["windows"]) == 2, "taskbar close")
        self.capture("shell-after-launch")
        self.check_shell_recovery()
        self.check_shell_restart(profile)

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
            self.click(32, bar_y)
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
        self.launch("restarted-shell", [str(self.repository / "target" / profile / "floaters-shell")],
                    dict(XDG_CURRENT_DESKTOP="Floaters"))
        self.wait_for(lambda: self.layer("floaters-taskbar"), "shell restart")
        self.wait_for(lambda: self.window()["geometry"] == self.snapshot()["outputs"][0]["work_area"],
                      "restored taskbar reservation")
        self.capture("shell-restarted")
        self.action("restore")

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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true", help="Use optimized compositor and client binaries")
    parser.add_argument("--shell", action="store_true", help="Also check the taskbar, launcher and reserved work area")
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
            (application_dir / "floaters-shell-test.desktop").write_text(
                "[Desktop Entry]\nType=Application\nName=Shell smoke app\nKeywords=flsmoke;\n"
                "Exec=zenity --info --title=\"Floaters shell launch test\" --text=\"Launched by Floaters\" --no-wrap\n")
            native_env.update(XDG_DATA_HOME=str(artifacts / "data"), GSK_RENDERER="cairo")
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
        shell_result = ", launcher, taskbar, IPC timeout recovery and shell restart" if args.shell else ""
        print(f"PASS real SHM/Vulkan clients, window controls, shortcuts, resize{shell_result} and Ctrl+Alt+Delete. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
