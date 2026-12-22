#!/usr/bin/env python3
"""Check game-style pointer locking and raw motion through two nested Floaters seats."""
import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import socket
import sys
import tempfile
import time


CLIENT = r'''
import ctypes as C
import ctypes.util
import json
import struct
import sys
import time

sdl = C.CDLL(ctypes.util.find_library("SDL2-2.0"))
def function(name, result, *arguments):
    call = getattr(sdl, name)
    call.restype = result
    call.argtypes = list(arguments)
    return call

init = function("SDL_Init", C.c_int, C.c_uint32)
error = function("SDL_GetError", C.c_char_p)
create_window = function("SDL_CreateWindow", C.c_void_p, C.c_char_p, C.c_int, C.c_int, C.c_int, C.c_int, C.c_uint32)
create_renderer = function("SDL_CreateRenderer", C.c_void_p, C.c_void_p, C.c_int, C.c_uint32)
set_color = function("SDL_SetRenderDrawColor", C.c_int, C.c_void_p, C.c_uint8, C.c_uint8, C.c_uint8, C.c_uint8)
clear = function("SDL_RenderClear", C.c_int, C.c_void_p)
present = function("SDL_RenderPresent", None, C.c_void_p)
poll = function("SDL_PollEvent", C.c_int, C.c_void_p)
relative = function("SDL_SetRelativeMouseMode", C.c_int, C.c_int)
is_relative = function("SDL_GetRelativeMouseMode", C.c_int)
set_rect = function("SDL_SetWindowMouseRect", C.c_int, C.c_void_p, C.c_void_p)
grab = function("SDL_SetWindowMouseGrab", None, C.c_void_p, C.c_int)
quit_sdl = function("SDL_Quit", None)
assert init(0x20) == 0, error()
window = create_window(sys.argv[1].encode(), 0x2FFF0000, 0x2FFF0000, 480, 320, 4)
assert window, error()
renderer = create_renderer(window, -1, 1)
assert renderer, error()
assert set_color(renderer, 32, 39, 51, 255) == 0, error()
assert clear(renderer) == 0, error()
present(renderer)
event = (C.c_uint64 * 7)()
rect = (C.c_int * 4)(20, 20, 160, 120)
confined = False
print("ready", flush=True)
try:
    while True:
        while poll(C.byref(event)):
            data = bytes(event)
            kind, = struct.unpack_from("=I", data)
            if kind == 0x100:
                sys.exit(0)
            if kind == 0x400:
                x, y, dx, dy = struct.unpack_from("=iiii", data, 20)
                print("move " + json.dumps([dx, dy, x, y, bool(is_relative())]), flush=True)
            if kind == 0x401 and not is_relative():
                assert relative(1) == 0, error()
                print("lock true", flush=True)
            if kind == 0x300:
                key, = struct.unpack_from("=i", data, 20)
                if key == ord("r"):
                    assert relative(1) == 0, error()
                    print("lock true", flush=True)
                if key == 27:
                    assert relative(0) == 0, error()
                    print("lock false", flush=True)
                if key == ord("c"):
                    confined = not confined
                    assert set_rect(window, C.byref(rect) if confined else None) == 0, error()
                    grab(window, int(confined))
                    print("confine " + str(confined).lower(), flush=True)
        time.sleep(0.001)
finally:
    quit_sdl()
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "Xwayland"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-pointer-lock-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    (artifacts / "client.py").write_text(CLIENT)
    session = smoke.Session(repository, artifacts)
    binary = repository / "target" / ("release" if args.release else "debug") / "floaters"

    def parent_request(command):
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(3)
            connection.connect(str(session.runtime / "wayland-floaters-parent.floaters-ipc"))
            connection.sendall((json.dumps(dict(version=1, command=command)) + "\n").encode())
            data = bytearray()
            while chunk := connection.recv(65536):
                data.extend(chunk)
                assert len(data) <= 1_048_576
        response = json.loads(data)
        assert response["error"] is None, response
        return response

    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch("parent", ["cage", "--", str(binary), "--wayland", "--no-xwayland",
                       "--socket", "wayland-floaters-parent", "--test-input"], native_env)
        session.wait_for(lambda: parent_request(dict(type="snapshot")), "parent compositor")
        session.launch("compositor", [str(binary), "--wayland", "--socket", "wayland-floaters-test",
                       "--test-input"], dict(WAYLAND_DISPLAY="wayland-floaters-parent"))
        session.wait_for(lambda: session.snapshot(), "inner compositor")
        parent_window = session.wait_for(lambda: next(iter(parent_request(dict(type="snapshot"))["snapshot"]["windows"]), None),
                                         "inner compositor window")
        parent_request(dict(type="action", action="maximize", window=parent_window["id"]))
        parent_request(dict(type="test_input", event=dict(type="motion", x=200, y=200)))
        match = session.wait_for(lambda: re.search(r"Xwayland ready.*?:(\d+)", (artifacts / "compositor.log").read_text()),
                                 "Xwayland readiness")
        session.env["DISPLAY"] = ":" + match.group(1)
        for backend in ["wayland", "x11"]:
            log = artifacts / f"{backend}.log"
            title = "Floaters SDL pointer lock " + backend
            process = session.launch(backend, [sys.executable, str(artifacts / "client.py"), title],
                                     dict(SDL_VIDEODRIVER=backend, SDL_MOUSE_RELATIVE_MODE_WARP="0",
                                          WAYLAND_DEBUG="client"))
            window = session.wait_for(lambda: next((window for window in session.snapshot()["windows"]
                                                    if window["title"] == title), None), title)
            session.window_id = window["id"]
            session.wait_for(lambda: "ready" in log.read_text(), "local page")
            session.action("activate")
            x, y, _, _ = session.window()["geometry"]
            session.motion(x + 100, y + 100)
            session.combination(19)
            session.wait_for(lambda: "lock true" in log.read_text(), backend + " pointer lock")
            if backend == "wayland":
                session.wait_for(lambda: re.search(r"zwp_locked_pointer_v1#\d+\.locked\(\)", log.read_text()),
                                 "Wayland client pointer lock activation")
            offset = len(log.read_text())
            parent_request(dict(type="test_input", event=dict(type="relative_motion", dx=12, dy=8, dx_unaccel=3, dy_unaccel=2)))
            session.wait_for(lambda: any(json.loads(match)[:2] == [3, 2] for match in re.findall(r"move (\[.*\])", log.read_text()[offset:])),
                             backend + " unaccelerated motion through parent backend")
            offset = len(log.read_text())
            session.input("relative_motion", dx=24, dy=16, dx_unaccel=6, dy_unaccel=4)
            session.wait_for(lambda: any(json.loads(match)[:2] == [6, 4] for match in re.findall(r"move (\[.*\])", log.read_text()[offset:])),
                             backend + " raw deltas distinct from cursor acceleration")
            offset = len(log.read_text())
            session.motion(1200, 650)
            time.sleep(0.15)
            assert "move " not in log.read_text()[offset:], "absolute motion escaped the lock"
            for _ in range(3):
                parent_request(dict(type="test_input", event=dict(type="relative_motion", dx=5000, dy=0, dx_unaccel=50, dy_unaccel=0)))
            session.wait_for(lambda: len(re.findall(r"move (\[.*\])", log.read_text()[offset:])) >= 1, backend + " continued relative input")
            assert "lock false" not in log.read_text(), "motion released pointer capture"
            offset = len(log.read_text())
            session.combination(1)
            session.wait_for(lambda: "lock false" in log.read_text()[offset:], backend + " Escape unlock")
            offset = len(log.read_text())
            session.motion(x + 140, y + 140)
            session.wait_for(lambda: "move " in log.read_text()[offset:], backend + " absolute motion after unlock")
            session.motion(x + 60, y + 80)
            session.combination(46)
            session.wait_for(lambda: "confine true" in log.read_text(), backend + " confinement request")
            if backend == "wayland":
                session.wait_for(lambda: ".confined()" in log.read_text(), "Wayland confinement activation")
            offset = len(log.read_text())
            session.motion(1200, 650)
            session.wait_for(lambda: "move " in log.read_text()[offset:], backend + " confined movement")
            confined = json.loads(re.findall(r"move (\[.*\])", log.read_text()[offset:])[-1])
            assert 20 <= confined[2] < 180 and 20 <= confined[3] < 140, confined
            session.combination(46)
            session.wait_for(lambda: "confine false" in log.read_text(), backend + " confinement release")
            offset = len(log.read_text())
            session.motion(x + 220, y + 220)
            session.wait_for(lambda: "move " in log.read_text()[offset:], backend + " motion after confinement")
            process.terminate()
            process.wait(timeout=5)
            session.wait_for(lambda: not session.snapshot()["windows"], backend + " client cleanup")
            print(f"PASS {backend} raw pointer lock, nested relative input, confinement and release", flush=True)
        time.sleep(0.15)
        for log in artifacts.glob("*.log"):
            assert not re.search(r"Validation Error|VUID-|panicked at", log.read_text()), log
        print(f"Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
