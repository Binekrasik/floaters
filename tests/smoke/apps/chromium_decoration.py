#!/usr/bin/env python3
"""Launch Chromium from a VT-style parent environment and check Wayland client decorations."""
import json
from pathlib import Path
import re
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.nested import Session

CLIENT = '''import json
import os
from pathlib import Path

root = Path(__file__).parent
keys = {"WAYLAND_DISPLAY", "DISPLAY", "XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP"}
(root / "client-env.json").write_text(json.dumps({key: value for key, value in os.environ.items() if key in keys}))
log = os.open(root / "chromium.log", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
os.dup2(log, 1)
os.dup2(log, 2)
os.environ["WAYLAND_DEBUG"] = "1"
os.execvp("chromium-browser", ["chromium-browser", "--user-data-dir=" + str(root / "profile"),
          "--no-first-run", "--no-default-browser-check", "--disable-background-networking",
          "--disable-component-update", "about:blank"])
'''


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    arguments.require(parser, "cage", "grim", "gio", "gsettings", "chromium-browser", "/usr/bin/python3")
    artifacts = arguments.artifacts(args, "fdecor-")
    applications = artifacts / "data" / "applications"
    applications.mkdir(parents=True)
    client = artifacts / "launch.py"
    client.write_text(CLIENT)
    (applications / "floaters-decoration-probe.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=fdecprobe\n"
        f'Exec=/usr/bin/python3 "{client}"\n')
    binaries = arguments.binaries(args)
    session = Session(artifacts, private_bus=False)
    session.env.update(XDG_SESSION_TYPE="tty", XDG_DATA_HOME=str(artifacts / "data"),
                       XDG_CONFIG_HOME=str(artifacts / "config"), XDG_CACHE_HOME=str(artifacts / "cache"),
                       GSETTINGS_BACKEND="keyfile", DBUS_SESSION_BUS_ADDRESS=f"unix:path={artifacts / 'no-bus'}")
    session.env.pop("GDK_BACKEND", None)
    try:
        subprocess.run(["gsettings", "set", "org.gnome.desktop.wm.preferences", "button-layout",
                        ":minimize,maximize,close"], env=session.env, check=True, timeout=10)
        session.start_compositor(binaries / "floaters", "--shell")
        session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar")
        bar = session.layer("floaters-taskbar")["geometry"]
        session.click(32, bar[1] + 22)
        session.wait_for(lambda: session.layer("floaters-launcher"), "launcher")
        for key in [33, 32, 18, 46, 25, 19, 24, 48, 18]:  # fdecprobe
            session.combination(key)
        session.combination(28)
        window = session.wait_for(
            lambda: next((window for window in session.snapshot()["windows"]
                          if window["title"] == "about:blank - Chromium"), None),
            "Chromium from the launcher")
        session.window_id = window["id"]
        environment = json.loads((artifacts / "client-env.json").read_text())
        assert environment["XDG_SESSION_TYPE"] == "wayland", environment
        assert environment["WAYLAND_DISPLAY"] == "wayland-floaters-test", environment
        assert environment["XDG_CURRENT_DESKTOP"] == "Floaters", environment

        def decoration_events():
            return [line for line in (artifacts / "chromium.log").read_text(errors="replace").splitlines()
                    if re.search(r"zxdg_toplevel_decoration_v1.*(?:set_mode|configure)", line)]

        session.wait_for(lambda: any(".configure(1)" in line for line in decoration_events()),
                         "accepted client decoration request")
        events = decoration_events()
        assert any(".set_mode(1)" in line for line in events), events
        assert ".configure(1)" in events[-1], events
        session.capture("chromium-client-decorations")
        for placement, capture in [("maximized", "maximized"), ("floating", "restored")]:
            x, y, width, _ = session.window()["geometry"]
            session.click(x + width - 62, y + 19)
            session.wait_for(lambda: session.window()["placement"] == placement, f"client button {capture}")
            session.capture(capture)
        (artifacts / "snapshot.json").write_text(json.dumps(session.snapshot(), indent=2) + "\n")
        logs.check(artifacts / "compositor.log")
        print("PASS VT launcher environment, Chromium Wayland client decorations and maximize/restore. "
              f"Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
