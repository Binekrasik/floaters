#!/usr/bin/env python3
"""Check Chromium tab moves and reinsertion in an isolated headless Wayland session."""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", default="helium-browser-bin")
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--shell", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim", args.browser]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = (args.artifacts or Path(tempfile.mkdtemp(prefix="ftabs-"))).resolve()
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    profile = "release" if args.release else "debug"

    def windows():
        return session.snapshot()["windows"]

    def window(window_id):
        return next(window for window in windows() if window["id"] == window_id)

    def count(expected):
        return session.wait_for(lambda: len(windows()) == expected, f"{expected} browser windows")

    def begin_tab(window_id):
        x, y, _, _ = window(window_id)["geometry"]
        session.motion(x + 110, y + 18)
        session.button(True)
        for step in range(1, 11):
            session.motion(x + 110 + step * 12, y + 18 + step * 12)
            time.sleep(0.04)

    def reinsert(window_id, expected):
        x, y, _, _ = window(window_id)["geometry"]
        for step in range(5):
            session.motion(x + 180 + step * 4, y + 18)
            time.sleep(0.03)
        count(expected)
        session.button(False)
        session.wait_for_animations()
        # Chromium's tab-strip animation outlasts the compositor's window transition.
        time.sleep(0.4)

    def move_title(window_id, destination):
        session.window_id = window_id
        session.action("activate")
        session.wait_for_animations()
        x, y, width, _ = window(window_id)["geometry"]
        session.motion(x + width - 180, y + 18)
        session.button(True)
        time.sleep(0.1)
        session.motion(destination[0] + width - 180, destination[1] + 18)
        session.wait_for(lambda: window(window_id)["geometry"][:2] == list(destination), "title-bar move")
        session.button(False)
        session.wait_for_animations()

    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        command = ["cage", "--", str(repository / "target" / profile / "floaters"),
                   "--wayland", "--socket", "wayland-floaters-test", "--test-input"]
        if args.shell:
            command.append("--shell")
        session.launch("compositor", command, native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        if args.shell:
            session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar")
        session.launch("browser", [args.browser, "--no-sandbox", "--ozone-platform=wayland",
                       f"--user-data-dir={artifacts / 'profile'}", "--no-first-run",
                       "--no-default-browser-check", "--disable-background-networking",
                       "--disable-component-update", "--disable-sync", "about:blank"],
                       dict(WAYLAND_DEBUG="1", XDG_SESSION_TYPE="wayland"))
        session.wait_for(lambda: windows(), "browser")
        source = windows()[0]["id"]
        session.wait_for_animations()
        original = window(source)["geometry"]
        begin_tab(source)
        session.wait_for(lambda: window(source)["geometry"][:2] == [original[0] + 120, original[1] + 120],
                         "single-tab window follows the cursor")
        session.capture("single-tab-moving")
        session.button(False)
        assert len(windows()) == 1 and windows()[0]["id"] == source, "single tab was unmapped"
        settled = window(source)["geometry"]
        session.motion(1100, 500)
        assert window(source)["geometry"] == settled, "window kept moving after release"
        move_title(source, (48, 64))

        session.combination(29, 20)  # Ctrl+T
        time.sleep(0.3)
        for iteration in range(4):
            begin_tab(source)
            count(2)
            detached = next(window for window in windows() if window["id"] != source)
            first = detached["geometry"]
            session.motion(350, 250)
            session.wait_for(lambda: window(detached["id"])["geometry"] != first, "detached tab moves")
            session.capture(f"detached-{iteration}")
            reinsert(source, 1)
            assert windows()[0]["id"] == source
        session.capture("reinserted-in-source")

        session.combination(29, 49)  # Ctrl+N
        count(2)
        target = next(window["id"] for window in windows() if window["id"] != source)
        move_title(target, (398, 14))
        session.window_id = source
        session.action("activate")
        session.wait_for_animations()
        begin_tab(source)
        count(3)
        reinsert(target, 2)
        session.capture("reinserted-in-other-window")

        # Moving the source's last tab into the target removes the drag's origin window.
        session.window_id = source
        session.action("activate")
        session.wait_for_animations()
        begin_tab(source)
        assert len(windows()) == 2, "dragging the last tab created a replacement window"
        reinsert(target, 1)
        assert windows()[0]["id"] == target
        session.capture("last-tab-merged")
        session.combination(29, 20)
        time.sleep(0.3)
        session.combination(29, 17)  # Ctrl+W verifies keyboard input after all drops.
        session.wait_for(lambda: len(windows()) == 1, "browser input after drop")

        if args.shell:
            shell_pid = session.child_pid("floaters-shell")
            bar = session.layer("floaters-taskbar")["geometry"]
            session.click(32, bar[1] + 22)
            session.wait_for(lambda: session.layer("floaters-launcher"), "shell input after drop")
            assert session.child_pid("floaters-shell") == shell_pid
            session.combination(1)
        (artifacts / "snapshot.json").write_text(json.dumps(session.snapshot(), indent=2) + "\n")
        protocol = (artifacts / "browser.log").read_text(errors="replace")
        assert "xdg_toplevel_drag_v1" in protocol and ".attach(" in protocol
        assert not re.search(r"error \d+:|Error \d+.*protocol", protocol), "browser protocol error"
    finally:
        session.close()
    for path in artifacts.glob("*.log"):
        assert not re.search(r"Validation Error|VUID-|panicked at", path.read_text(errors="replace")), path
    print(f"PASS single-tab moves, repeated detachment, reinsertion, last-tab merge and input recovery. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
