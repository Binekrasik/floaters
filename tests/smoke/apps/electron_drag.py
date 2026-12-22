#!/usr/bin/env python3
"""Check Electron CSS title-bar dragging with a blank app and isolated profiles in Cage."""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time


MAIN = '''
const { app, BrowserWindow, screen } = require('electron');
const path = require('node:path');
const backend = process.env.FLOATERS_TEST_BACKEND;
app.setPath('userData', path.join(__dirname, 'profile-' + backend));
app.whenReady().then(() => {
  const window = new BrowserWindow({
    title: 'Floaters Electron ' + backend, width: 480, height: 320,
    frame: false, webPreferences: { sandbox: true, contextIsolation: true }
  });
  window.webContents.on('console-message', event => console.log(event.message));
  window.webContents.on('page-title-updated', event => event.preventDefault());
  window.loadFile(path.join(__dirname, 'index.html'));
  window.webContents.on('did-finish-load', () => {
    window.setTitle('Floaters Electron ' + backend);
    console.log('ready');
  });
  const timer = setInterval(() => {
    console.log('pointer ' + JSON.stringify(screen.getCursorScreenPoint()));
    console.log('bounds ' + JSON.stringify(window.getBounds()));
  }, 50);
  window.on('closed', () => { clearInterval(timer); app.quit(); });
});
'''

PAGE = '''<!doctype html>
<html><head><title>Floaters Electron</title><style>
body { margin: 0; background: #202733; color: white; font-family: sans-serif; }
header { height: 40px; background: #536680; -webkit-app-region: drag; user-select: none; }
button { float: right; height: 32px; margin: 4px 8px; -webkit-app-region: no-drag; }
p { margin: 20px; }
</style></head><body>
<header>Drag this title bar<button onclick="console.log('clicked')">Test button</button></header>
<p>Isolated Electron window-drag test.</p>
</body></html>
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--electron", type=Path, default=shutil.which("electron"))
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    if not args.electron or not args.electron.is_file():
        parser.error("--electron must name an Electron runtime executable")
    for tool in ["cage", "Xwayland"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-electron-drag-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    (artifacts / "main.cjs").write_text(MAIN)
    (artifacts / "index.html").write_text(PAGE)
    session = smoke.Session(repository, artifacts)
    session.env.pop("ELECTRON_RUN_AS_NODE", None)
    profile = "release" if args.release else "debug"
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input"], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        compositor_log = artifacts / "compositor.log"
        match = session.wait_for(lambda: re.search(r"Xwayland ready.*?:(\d+)", compositor_log.read_text()),
                                 "Xwayland readiness")
        session.env["DISPLAY"] = ":" + match.group(1)
        failures = []
        for backend in ["x11", "wayland"]:
            title = "Floaters Electron " + backend
            client_log = artifacts / f"{backend}.log"
            process = session.launch(backend, [str(args.electron.resolve()), "--ozone-platform=" + backend,
                                     "--disable-background-networking", str(artifacts / "main.cjs")],
                                     dict(GDK_BACKEND=backend, FLOATERS_TEST_BACKEND=backend,
                                          XDG_CONFIG_HOME=str(artifacts / "config"),
                                          XDG_CACHE_HOME=str(artifacts / "cache")))
            try:
                window = session.wait_for(lambda: next((window for window in session.snapshot()["windows"]
                                                        if window["title"] == title), None), title)
            except AssertionError as error:
                raise AssertionError(f"{error}; snapshot: {session.snapshot()}") from error
            session.wait_for(lambda: "ready" in client_log.read_text(), "Electron local page")
            session.window_id = window["id"]
            session.action("activate")
            def content_top(geometry):
                samples = session.wait_for(lambda: re.findall(r"bounds (\{.*\})", client_log.read_text()),
                                           "Electron client bounds")
                bounds = json.loads(samples[-1])
                return geometry[1] + geometry[3] - bounds["height"]
            # A tile stays in place while it is dragged and floats once released outside its pull.
            for placement, action, distance in [("floating", None, 60), ("maximized", "maximize", 60),
                                                ("snapped", "snap_left", 240)]:
                if action:
                    session.action(action)
                    time.sleep(0.2)
                before = session.window()["geometry"]
                x, y = before[0] + before[2] // 2, content_top(before) + 20
                dropped = dict(x=x + distance, y=y + distance)
                session.motion(x, y)
                session.button(True)
                for step in range(1, 7):
                    session.motion(x + step * distance // 6, y + step * distance // 6)
                    time.sleep(0.05)
                during = session.window()
                time.sleep(0.15)
                samples = re.findall(r"pointer (\{.*\})", client_log.read_text())
                pointer_during = json.loads(samples[-1]) if samples else None
                session.button(False)
                time.sleep(0.15)
                samples = re.findall(r"pointer (\{.*\})", client_log.read_text())
                pointer_after = json.loads(samples[-1]) if samples else None
                after = session.window()
                print(json.dumps(dict(backend=backend, placement=placement, before=before,
                                      during=during["geometry"], after=after["geometry"],
                                      pointer_during=pointer_during, pointer_after=pointer_after)), flush=True)
                if placement == "snapped" and during["geometry"] != before:
                    failures.append(f"{backend} tile left its place before the release")
                dragged = after if placement == "snapped" else during
                if dragged["geometry"][:2] == before[:2]:
                    failures.append(f"{backend} {placement} title bar did not move")
                if dragged["geometry"][2:] != window["geometry"][2:] or after["placement"] != "floating":
                    failures.append(f"{backend} {placement} drag did not retain floating size")
                if backend == "x11" and pointer_during == dropped:
                    failures.append(f"X11 pointer updated during drag: {pointer_during}")
                if backend == "x11" and pointer_after != dropped:
                    failures.append(f"X11 pointer after release is {pointer_after}, expected {dropped}")
                session.motion(x + distance + 20, y + distance + 20)
                assert session.window()["geometry"] == after["geometry"], "window follows the pointer after release"
            session.wait_for_animations()
            before = session.window()["geometry"]
            x, y = before[0] + before[2] - 2, before[1] + before[3] - 2
            session.motion(x, y)
            session.button(True)
            session.motion(x + 40, y - 30)
            try:
                session.wait_for(lambda: session.window()["geometry"][2:] == [before[2] + 40, before[3] - 30],
                                 "Electron resize request")
            finally:
                session.button(False)
            time.sleep(0.15)
            geometry = session.window()["geometry"]
            session.click(geometry[0] + geometry[2] - 65, content_top(geometry) + 20)
            session.wait_for(lambda: "clicked" in client_log.read_text(), "Electron no-drag title-bar button")
            session.action("close")
            assert process.wait(timeout=10) == 0, client_log.read_text()
        assert not re.search(r"Validation Error|VUID-|panicked at", compositor_log.read_text()), "validation error or panic"
        assert not failures, "; ".join(failures)
        print(f"PASS: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
