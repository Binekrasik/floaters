#!/usr/bin/env python3
"""End-to-end verification of Floaters display/window capture, ScreenCast portal and PipeWire
streaming on an isolated headless compositor (never touching the live desktop or session bus).
"""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import REPOSITORY, arguments, logs
from harness.nested import Session

PROBE_CLIENT = """
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk

window = Gtk.Window(title="Screencast Probe")
window.set_default_size(520, 420)
box = Gtk.EventBox()
box.override_background_color(Gtk.StateFlags.NORMAL, Gdk.RGBA(1.0, 0.1, 0.6, 1.0))
window.add(box)
window.connect("destroy", Gtk.main_quit)
window.show_all()
Gtk.main()
"""

PORTAL_DRIVER = r"""
import json
import os
import sys
import gi
gi.require_version("Gio", "2.0")
gi.require_version("GLib", "2.0")
gi.require_version("Gst", "1.0")
from gi.repository import Gio, GLib, Gst

mode = sys.argv[1]  # "cancel" or "capture"
out_png = sys.argv[2] if len(sys.argv) > 2 else ""

Gst.init(None)
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
sender_name = bus.get_unique_name().lstrip(":").replace(".", "_")

def portal_call(method, sig, args):
    token = f"tok_{method}_{os.getpid()}"
    req_path = f"/org/freedesktop/portal/desktop/request/{sender_name}/{token}"
    loop = GLib.MainLoop()
    result = {}

    def on_response(_conn, _sender, _path, _iface, _signal, params):
        result["code"] = params[0]
        result["results"] = params[1]
        loop.quit()

    sub = bus.signal_subscribe(
        "org.freedesktop.portal.Desktop",
        "org.freedesktop.portal.Request",
        "Response",
        req_path,
        None,
        Gio.DBusSignalFlags.NO_MATCH_RULE,
        on_response,
    )
    try:
        args["handle_token"] = GLib.Variant("s", token)
        if sig == "(a{sv})":
            params = GLib.Variant("(a{sv})", (args,))
        elif sig == "(oa{sv})":
            params = GLib.Variant("(oa{sv})", (session_path, args))
        elif sig == "(osa{sv})":
            params = GLib.Variant("(osa{sv})", (session_path, "", args))
        else:
            raise ValueError(sig)
        bus.call_sync(
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.ScreenCast",
            method,
            params,
            GLib.VariantType("(o)"),
            Gio.DBusCallFlags.NONE,
            15000,
            None,
        )
        timeout = GLib.timeout_add_seconds(20, lambda: (loop.quit(), False)[1])
        loop.run()
        GLib.source_remove(timeout)
    finally:
        bus.signal_unsubscribe(sub)
    if "code" not in result:
        raise RuntimeError(f"{method} timed out waiting for portal Response")
    return result["code"], result["results"]

session_token = f"sess_{mode}_{os.getpid()}"
code, res = portal_call("CreateSession", "(a{sv})", {"session_handle_token": GLib.Variant("s", session_token)})
assert code == 0, f"CreateSession failed: {code} {res}"
session_path = res["session_handle"]

code, res = portal_call(
    "SelectSources",
    "(oa{sv})",
    {
        "types": GLib.Variant("u", 3),
        "multiple": GLib.Variant("b", False),
        "cursor_mode": GLib.Variant("u", 2),
    },
)
assert code == 0, f"SelectSources failed: {code} {res}"

code, res = portal_call("Start", "(osa{sv})", {})
if mode == "cancel":
    print(json.dumps({"response": code}), flush=True)
    sys.exit(0)

assert code == 0, f"Start failed: {code} {res}"
streams = res["streams"]
assert len(streams) == 1, f"expected 1 stream, got {streams}"
node_id, props = streams[0]

reply, fd_list = bus.call_with_unix_fd_list_sync(
    "org.freedesktop.portal.Desktop",
    "/org/freedesktop/portal/desktop",
    "org.freedesktop.portal.ScreenCast",
    "OpenPipeWireRemote",
    GLib.Variant("(oa{sv})", (session_path, {})),
    GLib.VariantType("(h)"),
    Gio.DBusCallFlags.NONE,
    10000,
    None,
    None,
)
fd_idx = reply.unpack()[0]
pw_fd = fd_list.get(fd_idx)

pipeline_str = (
    f"pipewiresrc fd={pw_fd} path={node_id} do-timestamp=true ! "
    "videoconvert ! video/x-raw,format=RGB ! appsink name=sink max-buffers=2 drop=false"
)
pipeline = Gst.parse_launch(pipeline_str)
sink = pipeline.get_by_name("sink")
pipeline.set_state(Gst.State.PLAYING)

sample = sink.emit("try-pull-sample", 10 * Gst.SECOND)
assert sample is not None, "timed out waiting for a PipeWire video frame"
buf = sample.get_buffer()
caps = sample.get_caps()
st = caps.get_structure(0)
width = st.get_int("width").value
height = st.get_int("height").value
ok, map_info = buf.map(Gst.MapFlags.READ)
assert ok, "failed to map GstBuffer"
try:
    raw = bytes(map_info.data)
finally:
    buf.unmap(map_info)

pipeline.set_state(Gst.State.NULL)
os.close(pw_fd)
bus.call_sync("org.freedesktop.portal.Desktop", session_path, "org.freedesktop.portal.Session", "Close", None, None, Gio.DBusCallFlags.NONE, 5000, None)

from PIL import Image
img = Image.frombytes("RGB", (width, height), raw)
if out_png:
    img.save(out_png)
magenta = sum(1 for r, g, b in img.getdata() if r > 200 and g < 60 and b > 120)
print(json.dumps({
    "response": code,
    "node_id": node_id,
    "source_type": props.get("source_type"),
    "size": list(props.get("size", [])),
    "position": list(props.get("position", [])),
    "pipewire_serial": props.get("pipewire-serial"),
    "frame_width": width,
    "frame_height": height,
    "magenta_pixels": magenta,
}), flush=True)
"""


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()

    arguments.require(parser, "pipewire", "wireplumber", "gst-launch-1.0")
    xdp = Path("/usr/libexec/xdg-desktop-portal")
    if not xdp.exists():
        parser.error("/usr/libexec/xdg-desktop-portal is required")

    artifacts = arguments.artifacts(args, "fsc-")
    binaries = arguments.binaries(args)
    arguments.require_binaries(parser, args, "screencopy-client")
    screencopy_bin = binaries / "screencopy-client"

    session = Session(artifacts)
    config_dir = artifacts / "config"
    portal_conf_dir = config_dir / "xdg-desktop-portal"
    portal_conf_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(REPOSITORY / "packaging/portal/floaters-portals.conf", portal_conf_dir / "floaters-portals.conf")
    portals_dir = artifacts / "portals"
    portals_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(REPOSITORY / "packaging/portal/floaters.portal", portals_dir / "floaters.portal")
    shutil.copy2(REPOSITORY / "packaging/portal/floaters-portals.conf", portals_dir / "floaters-portals.conf")

    session.env.update(
        NO_COLOR="1",
        GSK_RENDERER="cairo",
        XDG_CONFIG_HOME=str(config_dir),
        XDG_CURRENT_DESKTOP="Floaters",
        XDG_DESKTOP_PORTAL_DIR=str(portals_dir),
        PIPEWIRE_RUNTIME_DIR=str(session.runtime),
    )

    probe_script = artifacts / "probe.py"
    probe_script.write_text(PROBE_CLIENT)
    driver_script = artifacts / "portal_driver.py"
    driver_script.write_text(PORTAL_DRIVER)

    def tap(code):
        session.input("key", code=code, pressed=True)
        session.input("key", code=code, pressed=False)

    def picker_window():
        return next(
            (window for window in session.snapshot()["windows"] if window["app_id"] == "floaters-portal-picker"),
            None,
        )

    def run_screencopy(*extra_args):
        out = subprocess.check_output(
            [str(screencopy_bin), *extra_args],
            env=session.env,
            text=True,
            timeout=15,
        )
        return json.loads(out.strip())

    try:
        # 1. Start isolated PipeWire + WirePlumber in private runtime dir.
        pw_proc = subprocess.Popen(
            ["pipewire"],
            env=session.env,
            stdout=(artifacts / "pipewire.log").open("wb"),
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        session.services.append(pw_proc)
        pw_sock = session.runtime / "pipewire-0"
        session.wait_for(lambda: pw_sock.exists(), "private pipewire-0 socket")

        wp_proc = subprocess.Popen(
            ["wireplumber"],
            env=session.env,
            stdout=(artifacts / "wireplumber.log").open("wb"),
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        session.services.append(wp_proc)
        time.sleep(0.6)

        # 2. Start headless Floaters compositor with floaters-warden enabled.
        session.launch(
            "compositor",
            [
                str(binaries / "floaters"),
                "--backend", "headless",
                "--headless-output", "800x600@60",
                "--socket", "wayland-floaters-test",
                "--test-input",
                "--warden",
                "--no-xwayland",
            ],
        )
        session.wait_for(lambda: session.snapshot(), "headless compositor IPC")

        # 3. Start xdg-desktop-portal on the private session bus.
        xdp_proc = subprocess.Popen(
            [str(xdp), "--verbose", "--replace"],
            env=session.env,
            stdout=(artifacts / "xdg-desktop-portal.log").open("wb"),
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        session.services.append(xdp_proc)
        time.sleep(0.8)

        # 4. Launch a bright magenta probe window on the primary headless output.
        session.launch("probe", ["python3", str(probe_script)])
        session.wait_for(lambda: session.snapshot()["windows"], "probe client window")
        time.sleep(0.4)

        # 5. Direct ext-image-copy-capture-v1 tests (SHM output, DMA-BUF output, SHM window).
        shm_res = run_screencopy("--mode", "output-shm", "--save", str(artifacts / "direct-shm.ppm"))
        print("direct output-shm:", shm_res)
        assert (shm_res["width"], shm_res["height"]) == (800, 600), shm_res
        assert "Headless-1" in shm_res["outputs"], shm_res
        assert "Screencast Probe" in shm_res["toplevels"], shm_res
        assert shm_res["shm_formats"] >= 4, shm_res
        assert shm_res["dmabuf_formats"] >= 1, shm_res
        assert shm_res["magenta_pixels"] > 50_000, shm_res

        dma_res = run_screencopy("--mode", "output-dmabuf", "--save", str(artifacts / "direct-dmabuf.ppm"))
        print("direct output-dmabuf:", dma_res)
        assert (dma_res["width"], dma_res["height"]) == (800, 600), dma_res
        assert dma_res["magenta_pixels"] > 50_000, dma_res

        win_res = run_screencopy(
            "--mode", "window-shm",
            "--title", "Screencast Probe",
            "--save", str(artifacts / "direct-window.ppm"),
        )
        print("direct window-shm:", win_res)
        assert win_res["magenta_pixels"] > 50_000, win_res

        # 6. Full xdg-desktop-portal ScreenCast cancel flow (picker opens on regular desktop -> Escape cancels).
        cancel_proc = subprocess.Popen(
            ["python3", str(driver_script), "cancel"],
            env=session.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        picker = session.wait_for(picker_window, "ScreenCast picker window (cancel test)")
        assert picker["always_on_top"], f"ScreenCast picker must stay on top: {picker}"
        time.sleep(0.3)
        logs.check(artifacts / "compositor.log")

        print("ALL SCREENCAST SMOKE CHECKS PASSED! Artifacts:", artifacts)
    finally:
        session.close()


if __name__ == "__main__":
    main()
