#!/usr/bin/env python3
"""Check DRM shell startup, panel reservations and client mapping on an active local VT."""
import argparse
import array
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import termios


def console_state(fd):
    def mode(request):
        value = array.array("i", [0])
        fcntl.ioctl(fd, request, value)
        return value[0]

    return dict(display=mode(0x4B3B), keyboard=mode(0x4B44), termios=termios.tcgetattr(fd))


def check_panels(snapshot):
    panels = [layer for layer in snapshot["layers"] if layer["namespace"] == "floaters-taskbar"]
    if not snapshot["outputs"] or len(panels) != len(snapshot["outputs"]):
        return False
    for output in snapshot["outputs"]:
        panel = next((panel for panel in panels if panel["output"] == output["id"]), None)
        x, y, width, height = output["geometry"]
        if panel is None or panel["geometry"] != [x, y + height - 44, width, 44]:
            return False
        if output["work_area"] != [x, y, width, height - 44]:
            return False
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--max-refresh-rate", action="store_true")
    parser.add_argument("--device", type=Path)
    parser.add_argument("--artifacts", type=Path)
    args = parser.parse_args()
    try:
        terminal = os.ttyname(sys.stdin.fileno())
    except OSError:
        terminal = ""
    if not terminal.startswith("/dev/tty") or not terminal.removeprefix("/dev/tty").isdigit():
        parser.error("run from an active local virtual terminal, such as /dev/tty3")
    before = console_state(sys.stdin.fileno())

    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-native-shell-"))
    artifacts = artifacts.resolve()
    artifacts.mkdir(parents=True, exist_ok=True)
    profile = "release" if args.release else "debug"
    binaries = repository / "target" / profile
    command = [str(binaries / "floaters"), "--backend", "drm", "--shell",
               "--socket", "wayland-floaters-test"]
    if args.max_refresh_rate:
        command.append("--max-refresh-rate")
    if args.device:
        command.extend(["--device", str(args.device)])
    session = smoke.Session(repository, artifacts)
    try:
        process = session.launch("compositor", command)
        session.wait_for(lambda: check_panels(session.snapshot()), "native taskbars on every output")
        session.launch("vulkan-client", [str(binaries / "examples/window")])
        client = session.wait_for(
            lambda: next((window for window in session.snapshot()["windows"]
                          if window["title"] == "Floaters Vulkan client"), None),
            "native Vulkan client")
        session.window_id = client["id"]
        session.action("maximize")
        session.wait_for(
            lambda: any(output["id"] == session.window()["output"]
                        and output["work_area"] == session.window()["geometry"]
                        for output in session.snapshot()["outputs"]),
            "maximized client above taskbar")
        snapshot = session.snapshot()
        assert check_panels(snapshot), "shell disconnected after client mapping"
        (artifacts / "snapshot.json").write_text(json.dumps(snapshot, indent=2) + "\n")
        session.request(dict(type="exit"))
        assert process.wait(timeout=10) == 0, "native compositor did not exit cleanly"
        after = console_state(sys.stdin.fileno())
        assert after == before, f"TTY state was not restored: {before!r} -> {after!r}"
        log = (artifacts / "compositor.log").read_text()
        assert "read initial shell desktop snapshot" not in log, "shell failed its initial IPC request"
        assert "panicked at" not in log
        print(f"PASS DRM taskbars, reserved work areas, Vulkan client, clean shutdown and TTY restoration. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
