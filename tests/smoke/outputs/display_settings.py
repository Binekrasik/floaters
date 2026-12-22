#!/usr/bin/env python3
"""End-to-end smoke test of floaters-display-settings against headless Floaters.

Starts `floaters --backend headless --test-input` with two simulated outputs in a private runtime
directory with scratch XDG directories and its own --config file, runs the display settings app as
its client, and drives the app with synthetic pointer input:

1. Drag output 2 below output 1 and Apply: the position applies live and is saved.
2. Drag it again and Cancel: the window closes and nothing changes.
3. Make output 2 the main display and press OK: the window closes once the change commits.
4. When the compositor offers a setting that needs confirmation (enabling an output), disable
   output 2 and keep the change on the compositor's card, let a second change time out and revert,
   revert a third with Escape, and check that the last enabled output can't be turned off.
   Without such a setting, the trial steps are reported as skipped.

Widget positions come from the app's fixed layout at scale 1 with the default theme: a 44 px
title bar, 18 px of padding, a 260 px arrangement canvas and the button row at the bottom.
Every log is checked for panics, "Validation Error" and "VUID-".
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[3]
APP_ID = "floaters-display-settings"
BTN_LEFT = 272
KEY_ENTER = 28
KEY_ESC = 1
OUTPUTS = ["1920x1080@60,1280x720@60", "1280x1024@60"]

# The app's layout at scale 1, from apps/display-settings/src/app.rs.
BORDER = 1  # around the whole window
TITLE_BAR = 44
PADDING = 18
CANVAS_HEIGHT = 260
CANVAS_INSET = 20
BUTTON_ROW_CENTRE = 34  # from the window's bottom edge
APPLY_CENTRE = 54  # from the window's right edge
CANCEL_CENTRE = 136
OK_CENTRE = 215
HEADER_TOGGLES = CANVAS_HEIGHT + 122  # from the window's top edge
SWITCH_X = 38
MAIN_CHECKBOX_X = 203
FIELD_X = 326  # the middle of the dropdown buttons
RESOLUTION_Y = CANVAS_HEIGHT + 220
LIST_FIRST_ROW = 45  # from the dropdown's middle to the middle of its list's first row
LIST_ROW = 36


class Failure(Exception):
    pass


def start_private_bus(artifacts, runtime, env):
    """visual.py's private session bus, so the compositor's warden and activation environment
    never reach the real one."""
    spec = importlib.util.spec_from_file_location("visual_smoke", Path(__file__).resolve().parents[1] / "windows/visual.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.start_private_bus(artifacts, runtime, env)


class Session:
    def __init__(self, args):
        self.args = args
        self.artifacts = Path(args.artifacts or tempfile.mkdtemp(prefix="fda-smoke-"))
        self.artifacts.mkdir(parents=True, exist_ok=True)
        base = Path(f"/run/user/{os.getuid()}")
        self.runtime = Path(tempfile.mkdtemp(prefix="fda-", dir=base if base.is_dir() else None))
        os.chmod(self.runtime, 0o700)
        self.display = "wayland-fda"
        self.ipc_socket = self.runtime / f"{self.display}.floaters-ipc"
        self.config_path = self.artifacts / "config.toml"
        for name in ["config", "state", "data"]:
            (self.artifacts / "xdg" / name).mkdir(parents=True, exist_ok=True)
        self.env = {k: v for k, v in os.environ.items() if k not in ("WAYLAND_DISPLAY", "DISPLAY", "WAYLAND_SOCKET")}
        self.env.update(
            XDG_RUNTIME_DIR=str(self.runtime),
            XDG_CONFIG_HOME=str(self.artifacts / "xdg" / "config"),
            XDG_STATE_HOME=str(self.artifacts / "xdg" / "state"),
            XDG_DATA_HOME=str(self.artifacts / "xdg" / "data"),
            RUST_LOG="info",
            NO_COLOR="1",
        )
        self.processes = {}
        self.logs = []
        self.app_runs = 0
        self.bus = start_private_bus(self.artifacts, self.runtime, self.env)

    # Processes.

    def launch(self, name, command, env=None):
        log = (self.artifacts / f"{name}.log").open("ab")
        self.logs.append(self.artifacts / f"{name}.log")
        process = subprocess.Popen(command, env=env or self.env, stdout=log, stderr=log,
                                   stdin=subprocess.DEVNULL, start_new_session=True)
        log.close()
        self.processes[name] = process
        return process

    def stop(self, name):
        process = self.processes.pop(name, None)
        if process is None:
            return
        if process.poll() is None:
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)
        else:
            # The process exited; its group may still hold children.
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

    def close(self):
        for name in list(self.processes):
            self.stop(name)
        self.processes["bus"] = self.bus
        self.stop("bus")
        shutil.rmtree(self.runtime, ignore_errors=True)

    def wait(self, predicate, description, timeout=15.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            compositor = self.processes.get("compositor")
            if compositor is not None and compositor.poll() is not None:
                raise Failure(f"floaters exited with {compositor.returncode} while waiting for {description}")
            value = predicate()
            if value:
                return value
            time.sleep(0.05)
        raise Failure(f"timed out waiting for {description}")

    # IPC.

    def exchange(self, payload):
        raw = (json.dumps(payload) + "\n").encode()
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(3)
            connection.connect(str(self.ipc_socket))
            connection.sendall(raw)
            chunks = bytearray()
            while chunk := connection.recv(65536):
                chunks.extend(chunk)
                if b"\n" in chunks or len(chunks) > 1_048_576:
                    break
        response = json.loads(chunks.split(b"\n")[0])
        if response.get("error"):
            raise Failure(f"IPC {payload['command']['type']} failed: {response['error']}")
        return response

    def snapshot(self):
        return self.exchange(dict(version=1, command=dict(type="snapshot")))["snapshot"]

    def config(self, kind):
        return self.exchange(dict(version=2, command=dict(type=kind)))["result"]

    def outputs(self):
        return {o["identity"]["connector"]: o for o in self.config("config.outputs")["outputs"]}

    def input(self, event):
        self.exchange(dict(version=1, command=dict(type="test_input", event=event)))

    def move(self, x, y):
        self.input(dict(type="motion", x=float(x), y=float(y)))

    def button(self, pressed):
        self.input(dict(type="button", code=BTN_LEFT, pressed=pressed))

    def key(self, code):
        for pressed in (True, False):
            self.input(dict(type="key", code=code, pressed=pressed))

    def click(self, x, y):
        self.move(x, y)
        time.sleep(0.08)
        self.button(True)
        time.sleep(0.05)
        self.button(False)
        time.sleep(0.25)

    def drag(self, start, end, steps=12):
        self.move(*start)
        time.sleep(0.08)
        self.button(True)
        time.sleep(0.05)
        for step in range(1, steps + 1):
            t = step / steps
            self.move(start[0] + (end[0] - start[0]) * t, start[1] + (end[1] - start[1]) * t)
            time.sleep(0.02)
        time.sleep(0.05)
        self.button(False)
        time.sleep(0.4)

    # The app.

    def start_app(self):
        self.app_runs += 1
        env = dict(self.env, WAYLAND_DISPLAY=self.display, FLOATERS_SOCKET=str(self.ipc_socket))
        self.launch("app", [str(self.args.app)], env=env)
        window = self.wait(lambda: next((w for w in self.snapshot()["windows"] if w["app_id"] == APP_ID), None),
                           "the display settings window")
        # The window shows outputs once its worker has subscribed and fetched them.
        self.wait(lambda: "subscribed to the compositor" in (self.artifacts / "app.log").read_text(errors="replace"),
                  "the app's subscription")
        time.sleep(1.0)
        return Window(self, window)

    def app_running(self):
        process = self.processes.get("app")
        return process is not None and process.poll() is None

    def wait_app_exit(self, description, timeout=6.0):
        self.wait(lambda: not self.app_running(), description, timeout)
        self.stop("app")


class Window:
    """The app's window. Its place is read again before each use, since moving an output moves
    the windows on it."""

    def __init__(self, session, info):
        self.session = session
        self.id = info["id"]
        self.refresh()

    def refresh(self):
        info = next((w for w in self.session.snapshot()["windows"] if w["id"] == self.id), None)
        if info is None:
            raise Failure("the display settings window disappeared")
        self.x, self.y, self.width, self.height = info["geometry"]
        self.output = info["output"]
        return self

    def capture(self, name):
        """Writes the output showing the window to `name`.png in the artifacts."""
        self.refresh()
        outputs = {o["id"]: o["name"] for o in self.session.snapshot()["outputs"]}
        path = self.session.artifacts / f"{name}.png"
        path.unlink(missing_ok=True)
        self.session.exchange(dict(version=1, command=dict(type="capture", output=outputs[self.output], path=str(path))))
        self.session.wait(lambda: path.exists() and path.stat().st_size > 0, f"the {name} capture", timeout=5)

    def canvas(self):
        inset = BORDER + PADDING
        return (self.x + inset, self.y + TITLE_BAR + inset, self.width - 2 * inset, CANVAS_HEIGHT)

    def fit(self, rects):
        cx, cy, cw, ch = self.canvas()
        left = min(r[0] for r in rects)
        top = min(r[1] for r in rects)
        right = max(r[0] + r[2] for r in rects)
        bottom = max(r[1] + r[3] for r in rects)
        span_w, span_h = max(right - left, 1), max(bottom - top, 1)
        scale = min((cw - 2 * CANVAS_INSET) / span_w, (ch - 2 * CANVAS_INSET) / span_h)
        origin = (cx + (cw - span_w * scale) / 2, cy + (ch - span_h * scale) / 2)
        return lambda x, y: (origin[0] + (x - left) * scale, origin[1] + (y - top) * scale)

    def rects(self, outputs):
        """Each output's rectangle on the canvas in logical pixels, as the app places them:
        enabled outputs where they are, disabled ones parked in a column to the right."""
        def size(output):
            mode = next(m for m in output["modes"] if m["id"] == output["current"]["mode"])
            return mode["width"], mode["height"]
        rects = {}
        for name, output in outputs.items():
            if output["current"]["enabled"]:
                x, y = output["current"]["position"]
                rects[name] = (x, y, *size(output))
        if rects:
            left = min(r[0] for r in rects.values())
            top = min(r[1] for r in rects.values())
            right = max(r[0] + r[2] for r in rects.values())
            bottom = max(r[1] + r[3] for r in rects.values())
            gap = max(max(right - left, bottom - top) // 10, 200)
            parked_x, parked_y = right + gap, top
        else:
            gap, parked_x, parked_y = 200, 0, 0
        for name, output in outputs.items():
            if not output["current"]["enabled"]:
                width, height = size(output)
                rects[name] = (parked_x, parked_y, width, height)
                parked_y += height + gap
        return rects

    def centre_of(self, outputs, name):
        self.refresh()
        rects = self.rects(outputs)
        to_screen = self.fit(list(rects.values()))
        x, y, w, h = rects[name]
        return to_screen(x + w / 2, y + h / 2)

    def point_for(self, outputs, logical):
        self.refresh()
        return self.fit(list(self.rects(outputs).values()))(*logical)

    def apply(self):
        self.refresh()
        self.session.click(self.x + self.width - APPLY_CENTRE, self.y + self.height - BUTTON_ROW_CENTRE)

    def cancel(self):
        self.refresh()
        self.session.click(self.x + self.width - CANCEL_CENTRE, self.y + self.height - BUTTON_ROW_CENTRE)

    def ok(self):
        self.refresh()
        self.session.click(self.x + self.width - OK_CENTRE, self.y + self.height - BUTTON_ROW_CENTRE)

    def toggle_enabled(self):
        self.refresh()
        self.session.click(self.x + SWITCH_X, self.y + HEADER_TOGGLES)

    def toggle_main(self):
        self.refresh()
        self.session.click(self.x + MAIN_CHECKBOX_X, self.y + HEADER_TOGGLES)

    def pick_resolution(self, row):
        """Opens the resolution dropdown and picks its `row`th entry, from 0."""
        self.refresh()
        self.session.click(self.x + FIELD_X, self.y + RESOLUTION_Y)
        time.sleep(0.3)
        self.session.click(self.x + FIELD_X, self.y + RESOLUTION_Y + LIST_FIRST_ROW + row * LIST_ROW)


def expect(condition, message):
    if not condition:
        raise Failure(message)


def run(session):
    session.launch("compositor", [
        str(session.args.floaters), "--backend", "headless",
        *[arg for output in OUTPUTS for arg in ("--headless-output", output)],
        "--socket", session.display, "--test-input", "--no-xwayland",
        "--config", str(session.config_path),
    ])
    session.wait(lambda: session.ipc_socket.exists(), "the compositor's IPC socket")
    outputs = session.wait(lambda: len(session.outputs()) == 2 and session.outputs(), "two described outputs")
    names = sorted(outputs, key=lambda n: outputs[n]["current"]["position"][0])
    first, second = names
    print(f"outputs: {first} {outputs[first]['current']['position']}, {second} {outputs[second]['current']['position']}")
    results = {}

    # 1. Drag output 2 below output 1 and apply.
    window = session.start_app()
    start = window.centre_of(outputs, second)
    target = window.point_for(outputs, (300 + 640, 1100 + 512))
    session.drag(start, target)
    window.capture("01-dragged")
    window.apply()
    moved = session.wait(lambda: session.outputs()[second]["current"]["position"] == [300, 1080] and session.outputs(),
                         "output 2 below output 1", timeout=8)
    expect(moved[first]["current"]["position"] == [0, 0], f"output 1 moved: {moved[first]['current']}")
    expect(session.app_running(), "Apply closed the window")
    session.wait(lambda: session.config_path.exists() and "300" in session.config_path.read_text(), "the saved rules")
    results["apply"] = "ok"
    print("apply: output 2 moved to [300, 1080] and saved")

    # 2. Drag again and cancel: nothing changes.
    outputs = session.outputs()
    session.drag(window.centre_of(outputs, second), window.point_for(outputs, (1920 + 640, 512)))
    window.cancel()
    session.wait_app_exit("Cancel to close the window")
    time.sleep(0.5)
    expect(session.outputs()[second]["current"]["position"] == [300, 1080], "Cancel changed the layout")
    results["cancel"] = "ok"
    print("cancel: window closed, layout unchanged")

    # 3. Make output 2 the main display and press OK.
    window = session.start_app()
    outputs = session.outputs()
    session.click(*window.centre_of(outputs, second))
    window.toggle_main()
    window.capture("02-main-display")
    window.ok()
    session.wait_app_exit("OK to close the window after the commit", timeout=8)
    outputs = session.outputs()
    expect(outputs[second]["primary"], f"{second} isn't primary: {outputs[second]}")
    expect(outputs[second]["current"]["position"] == [0, 0], f"the primary isn't at the origin: {outputs[second]}")
    expect(outputs[first]["current"]["position"] == [-300, -1080], f"output 1 didn't follow: {outputs[first]}")
    results["ok"] = "ok"
    print("ok: output 2 is the main display at the origin")

    # 4. Trials, when enabling an output or changing its mode needs confirmation.
    if outputs[first]["supports"]["enable"].get("kind") != "confirm":
        results["trial"] = "skipped: the compositor can't enable or disable simulated outputs"
        print(results["trial"])
        return results

    def confirming():
        trial = session.config("config.get").get("trial")
        return trial and trial.get("state") == "confirming"

    # A smaller mode for output 1, kept with Enter. Output 1 shrinks away from the main display,
    # so the app moves it back against it.
    window = session.start_app()
    session.click(*window.centre_of(outputs, first))
    window.pick_resolution(1)
    window.apply()
    session.wait(confirming, "the mode trial's card on every output", timeout=8)
    time.sleep(0.3)
    window.capture("03-mode-trial")
    session.key(KEY_ENTER)
    resized = session.wait(lambda: session.outputs()[first]["current"]["mode"] == "1280x720@60000" and session.outputs(),
                           "the kept mode", timeout=8)
    expect(resized[first]["current"]["position"] == [-300, -720], f"output 1 wasn't moved back: {resized[first]['current']}")
    results["trial_mode"] = "ok"
    print("trial: 1280x720 kept with Enter, output 1 moved to [-300, -720]")
    session.stop("app")

    window = session.start_app()
    outputs = session.outputs()
    session.click(*window.centre_of(outputs, first))
    window.toggle_enabled()
    window.apply()
    session.wait(confirming, "the trial card on every output", timeout=8)
    session.key(KEY_ENTER)
    session.wait(lambda: not session.outputs()[first]["current"]["enabled"], "the kept change", timeout=8)
    expect(session.app_running(), "keeping the change closed the window")
    results["trial_keep"] = "ok"
    print("trial: kept on the card with Enter")
    session.stop("app")

    # The last enabled output can't be turned off.
    window = session.start_app()
    generation = session.config("config.get")["identities"]["generation"]
    outputs = session.outputs()
    session.click(*window.centre_of(outputs, second))
    window.toggle_enabled()
    window.apply()
    time.sleep(1.0)
    expect(session.config("config.get")["identities"]["generation"] == generation,
           "the last enabled output's switch changed something")
    expect(session.outputs()[second]["current"]["enabled"], "the last output was disabled")
    results["last_output"] = "ok"
    print("the last enabled output's switch is insensitive")

    # A change nobody keeps reverts after the countdown, and the window says so.
    session.click(*window.centre_of(outputs, first))
    window.toggle_enabled()
    window.apply()
    session.wait(confirming, "the second trial", timeout=8)
    session.wait(lambda: not session.config("config.get").get("trial"), "the countdown to end", timeout=25)
    expect(not session.outputs()[first]["current"]["enabled"], "the timed-out change stayed")
    expect(session.app_running(), "a revert closed the window")
    time.sleep(0.5)
    window.capture("04-reverted")
    results["trial_timeout"] = "ok"
    print("trial: reverted after the countdown")

    # Escape on the card reverts at once. The revert notice moved the header down, so start over.
    session.stop("app")
    window = session.start_app()
    session.click(*window.centre_of(outputs, first))
    window.toggle_enabled()
    window.apply()
    session.wait(confirming, "the third trial", timeout=8)
    session.key(KEY_ESC)
    session.wait(lambda: not session.config("config.get").get("trial"), "Escape to revert", timeout=5)
    expect(not session.outputs()[first]["current"]["enabled"], "the reverted change stayed")
    results["trial_escape"] = "ok"
    print("trial: Escape reverted")
    session.stop("app")
    return results


def check_logs(session):
    problems = []
    for log in sorted(set(session.logs)):
        text = log.read_text(errors="replace")
        for marker in ("panicked", "Validation Error", "VUID-"):
            if marker in text:
                problems.append(f"{log.name}: {marker}")
    return problems


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--release", action="store_true", help="use release binaries")
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target")
    parser.add_argument("--floaters", type=Path, help="the floaters binary")
    parser.add_argument("--app", type=Path, help="the floaters-display-settings binary")
    parser.add_argument("--artifacts", type=Path, help="where logs and the config go")
    args = parser.parse_args()
    profile = "release" if args.release else "debug"
    args.floaters = args.floaters or args.target_dir / profile / "floaters"
    args.app = args.app or args.target_dir / profile / "floaters-display-settings"
    for binary in (args.floaters, args.app):
        if not binary.exists():
            sys.exit(f"missing {binary}; build it first")
    session = Session(args)
    print(f"artifacts: {session.artifacts}")
    try:
        results = run(session)
    except Failure as error:
        print(f"FAIL: {error}")
        for problem in check_logs(session):
            print(f"log: {problem}")
        return 1
    finally:
        session.close()
    problems = check_logs(session)
    for problem in problems:
        print(f"log: {problem}")
    print(json.dumps(results, indent=2))
    if problems:
        print("FAIL: problems in the logs")
        return 1
    print("PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
