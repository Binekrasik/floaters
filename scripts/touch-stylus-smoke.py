#!/usr/bin/env python3
"""Headless Cage smoke test for multi-touch, artist-mode stylus, mixed inputs, touch trails and stylus dot cursor."""
import argparse
import importlib.util
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time

from PIL import Image, ImageChops


CANVAS_CLIENT = '''
import cairo
import gi
import sys
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk

title = sys.argv[1]
mode = sys.argv[2]

window = Gtk.Window(title=title)
window.set_default_size(420, 320)
window.connect("destroy", Gtk.main_quit)

area = Gtk.DrawingArea()
area.add_events(
    Gdk.EventMask.POINTER_MOTION_MASK
    | Gdk.EventMask.BUTTON_PRESS_MASK
    | Gdk.EventMask.BUTTON_RELEASE_MASK
    | Gdk.EventMask.TOUCH_MASK
)

def on_draw(widget, cr):
    alloc = widget.get_allocation()
    w, h = alloc.width, alloc.height
    if mode == "checker":
        tile = 8
        for y in range(0, h, tile):
            for x in range(0, w, tile):
                if ((x // tile) + (y // tile)) % 2 == 0:
                    cr.set_source_rgb(0.85, 0.88, 0.92)
                else:
                    cr.set_source_rgb(0.10, 0.14, 0.20)
                cr.rectangle(x, y, tile, tile)
                cr.fill()
    else:
        cr.set_source_rgb(0.08, 0.10, 0.14)
        cr.rectangle(0, 0, w, h)
        cr.fill()
    return False

area.connect("draw", on_draw)
window.add(area)
window.show_all()
Gtk.main()
'''


def capture_raw(session, name, artifacts):
    """Capture immediately without waiting for timers so transient touch trails are caught live."""
    import subprocess
    out = artifacts / f"{name}.png"
    subprocess.run(
        ["grim", str(out)],
        env=session.env | dict(WAYLAND_DISPLAY="wayland-0"),
        check=True,
        timeout=10,
    )
    with Image.open(out) as img:
        return img.convert("RGB")


def read_log(path, offset=0):
    return path.read_text(errors="replace")[offset:]


def bright_pixels_in_box(image, cx, cy, half=14, threshold=140):
    count = 0
    for y in range(max(0, cy - half), min(image.height, cy + half + 1)):
        for x in range(max(0, cx - half), min(image.width, cx + half + 1)):
            r, g, b = image.getpixel((x, y))
            if (r + g + b) // 3 >= threshold:
                count += 1
    return count


def diff_pixels_in_box(img_a, img_b, x0, y0, x1, y1, tolerance=6):
    changed = 0
    for y in range(max(0, y0), min(img_a.height, y1)):
        for x in range(max(0, x0), min(img_a.width, x1)):
            pa = img_a.getpixel((x, y))
            pb = img_b.getpixel((x, y))
            if any(abs(a - b) > tolerance for a, b in zip(pa, pb)):
                changed += 1
    return changed


def place_window(session, window_id, target_x, target_y):
    session.window_id = window_id
    session.action("activate")
    session.wait_for_animations()
    x, y, w, _ = session.window()["geometry"]
    start = (x + w // 2, y + 16)
    session.motion(*start)
    session.button(True)
    for step in range(1, 5):
        session.motion(
            start[0] + (target_x - x) * step / 4,
            start[1] + (target_y - y) * step / 4,
        )
        time.sleep(0.02)
    session.button(False)
    session.wait_for_animations()
    return session.window()["geometry"]


def test_multitouch(session, win_a, log_a, win_b, log_b):
    ax, ay, aw, ah = win_a
    bx, by, bw, bh = win_b
    a0 = (ax + 90, ay + 120)
    a1 = (ax + 220, ay + 120)
    b0 = (bx + 120, by + 140)

    # 1. Two fingers on Window A, move both, lift slot 0 while slot 1 keeps moving.
    off_a = len(log_a.read_text(errors="replace"))
    session.input("touch_down", slot=0, x=a0[0], y=a0[1])
    session.input("touch_down", slot=1, x=a1[0], y=a1[1])
    session.input("touch_frame")
    session.input("touch_motion", slot=0, x=a0[0] + 25, y=a0[1] + 10)
    session.input("touch_motion", slot=1, x=a1[0] - 25, y=a1[1] + 20)
    session.input("touch_frame")
    session.input("touch_up", slot=0)
    session.input("touch_frame")
    session.input("touch_motion", slot=1, x=a1[0] - 45, y=a1[1] + 35)
    session.input("touch_frame")
    session.input("touch_up", slot=1)
    session.input("touch_frame")

    def got_two_finger():
        text = read_log(log_a, off_a)
        downs = re.findall(r"wl_touch#\d+\.down\([^,]+,\s*\d+,\s*wl_surface#\d+,\s*(\d+),", text)
        motions = re.findall(r"wl_touch#\d+\.motion\(\d+,\s*(\d+),", text)
        ups = re.findall(r"wl_touch#\d+\.up\(\d+,\s*\d+,\s*(\d+)\)", text)
        return (
            downs.count("0") >= 1
            and downs.count("1") >= 1
            and motions.count("0") >= 1
            and motions.count("1") >= 2
            and ups.count("0") >= 1
            and ups.count("1") >= 1
        )

    session.wait_for(got_two_finger, "multi-touch two fingers on one window")
    print("PASS: multi-touch two fingers and independent lift on single window", flush=True)

    # 2. Simultaneous touch on two different windows + touch cancel after frame.
    off_a = len(log_a.read_text(errors="replace"))
    off_b = len(log_b.read_text(errors="replace"))
    session.input("touch_down", slot=0, x=a0[0], y=a0[1])
    session.input("touch_down", slot=1, x=b0[0], y=b0[1])
    session.input("touch_frame")
    session.input("touch_motion", slot=0, x=a0[0] + 18, y=a0[1] + 18)
    session.input("touch_motion", slot=1, x=b0[0] + 18, y=b0[1] - 12)
    session.input("touch_frame")
    session.input("touch_cancel")

    def got_split_and_cancel():
        ta = read_log(log_a, off_a)
        tb = read_log(log_b, off_b)
        a_ok = (
            re.search(r"wl_touch#\d+\.down\([^,]+,\s*\d+,\s*wl_surface#\d+,\s*0,", ta)
            and re.search(r"wl_touch#\d+\.motion\(\d+,\s*0,", ta)
            and re.search(r"wl_touch#\d+\.cancel\(\)", ta)
        )
        b_ok = (
            re.search(r"wl_touch#\d+\.down\([^,]+,\s*\d+,\s*wl_surface#\d+,\s*1,", tb)
            and re.search(r"wl_touch#\d+\.motion\(\d+,\s*1,", tb)
            and re.search(r"wl_touch#\d+\.cancel\(\)", tb)
        )
        return bool(a_ok and b_ok)

    session.wait_for(got_split_and_cancel, "multi-touch across two windows and touch_cancel")
    # Ensure slot 1 never leaked to window A and slot 0 never leaked to window B.
    assert not re.search(r"wl_touch#\d+\.motion\(\d+,\s*1,", read_log(log_a, off_a))
    assert not re.search(r"wl_touch#\d+\.motion\(\d+,\s*0,", read_log(log_b, off_b))
    print("PASS: multi-touch across two windows and touch_cancel", flush=True)


def test_mixed_inputs(session, win_a, log_a, win_b, log_b):
    ax, ay, aw, ah = win_a
    bx, by, bw, bh = win_b
    a_pt = (ax + 120, ay + 150)
    b_pt = (bx + 160, by + 160)

    # 1. Touch on Window A + Artist-mode Stylus on Window B simultaneously (including drag outside B).
    off_a = len(log_a.read_text(errors="replace"))
    off_b = len(log_b.read_text(errors="replace"))
    session.input("touch_down", slot=0, x=a_pt[0], y=a_pt[1])
    session.input("touch_frame")
    session.input("stylus_proximity", x=b_pt[0], y=b_pt[1], in_proximity=True)
    session.input("stylus_tip", x=b_pt[0], y=b_pt[1], down=True, pressure=0.65)
    # Interleave touch motion on A with stylus stroke (pressure + tilt) on B, extending past B's edge.
    for step in range(1, 5):
        session.input("touch_motion", slot=0, x=a_pt[0] + step * 12, y=a_pt[1] + step * 5)
        session.input("touch_frame")
        session.input(
            "stylus_motion",
            x=b_pt[0] + step * 80,
            y=b_pt[1] + step * 10,
            pressure=0.5 + 0.1 * step,
            tilt_x=12.0 + step,
            tilt_y=-8.0,
        )
    session.input("stylus_tip", x=b_pt[0] + 320, y=b_pt[1] + 40, down=False, pressure=0.0)
    session.input("stylus_proximity", x=b_pt[0] + 320, y=b_pt[1] + 40, in_proximity=False)
    session.input("touch_up", slot=0)
    session.input("touch_frame")

    def got_touch_plus_stylus():
        ta = read_log(log_a, off_a)
        tb = read_log(log_b, off_b)
        touch_motions = re.findall(r"wl_touch#\d+\.motion\(\d+,\s*0,", ta)
        has_prox_in = re.search(r"zwp_tablet_tool_v2#\d+\.proximity_in\(", tb)
        has_down = re.search(r"zwp_tablet_tool_v2#\d+\.down\(", tb)
        has_pressure = re.search(r"zwp_tablet_tool_v2#\d+\.pressure\(", tb)
        has_tilt = re.search(r"zwp_tablet_tool_v2#\d+\.tilt\(", tb)
        has_up = re.search(r"zwp_tablet_tool_v2#\d+\.up\(\)", tb)
        has_prox_out = re.search(r"zwp_tablet_tool_v2#\d+\.proximity_out\(\)", tb)
        stylus_motions = re.findall(r"zwp_tablet_tool_v2#\d+\.motion\(", tb)
        return (
            len(touch_motions) >= 4
            and has_prox_in
            and has_down
            and has_pressure
            and has_tilt
            and has_up
            and has_prox_out
            and len(stylus_motions) >= 5
        )

    session.wait_for(got_touch_plus_stylus, "simultaneous touch + stylus streams")
    print("PASS: simultaneous touch + artist-mode stylus (with tip grab beyond edge)", flush=True)

    # 2. Mouse on Window A + Stylus on Window B at the same time.
    session.motion(a_pt[0], a_pt[1])
    time.sleep(0.04)
    off_a = len(log_a.read_text(errors="replace"))
    off_b = len(log_b.read_text(errors="replace"))
    session.input("stylus_proximity", x=b_pt[0], y=b_pt[1], in_proximity=True)
    session.motion(a_pt[0] + 20, a_pt[1] + 10)
    session.input("stylus_button", code=0x14B, pressed=True)
    session.input("stylus_motion", x=b_pt[0] + 30, y=b_pt[1] + 20, pressure=0.0, distance=0.25)
    session.motion(a_pt[0] + 45, a_pt[1] + 15)
    session.input("stylus_button", code=0x14B, pressed=False)
    session.input("stylus_proximity", x=b_pt[0] + 30, y=b_pt[1] + 20, in_proximity=False)

    def got_mouse_plus_stylus():
        ta = read_log(log_a, off_a)
        tb = read_log(log_b, off_b)
        ptr_motions = re.findall(r"wl_pointer#\d+\.motion\(", ta)
        btn_down = re.search(r"zwp_tablet_tool_v2#\d+\.button\(\d+,\s*331,\s*1\)", tb)
        btn_up = re.search(r"zwp_tablet_tool_v2#\d+\.button\(\d+,\s*331,\s*0\)", tb)
        return len(ptr_motions) >= 2 and btn_down and btn_up

    session.wait_for(got_mouse_plus_stylus, "simultaneous mouse + stylus streams")
    # Stylus on Window B must NOT have moved wl_pointer onto Window B.
    assert not re.search(r"wl_pointer#\d+\.(enter|motion)\(", read_log(log_b, off_b))
    print("PASS: simultaneous mouse + stylus without cross-clobbering", flush=True)


def test_touch_trail_visual(session, win_a, artifacts):
    ax, ay, aw, ah = win_a
    # Place mouse cursor right along the touch path so we verify the trail stays BEHIND the cursor.
    cursor_x = ax + 190
    cursor_y = ay + 180
    session.motion(cursor_x, cursor_y)
    time.sleep(0.08)
    baseline = capture_raw(session, "touch-trail-baseline", artifacts)
    cursor_patch_before = baseline.crop((cursor_x, cursor_y, cursor_x + 12, cursor_y + 18))

    # Drag quickly across the checkerboard window and right past the mouse cursor.
    start_x = ax + 80
    end_x = ax + 320
    y = cursor_y
    session.input("touch_down", slot=0, x=start_x, y=y)
    session.input("touch_frame")
    for step in range(1, 13):
        px = start_x + (end_x - start_x) * step / 12
        session.input("touch_motion", slot=0, x=px, y=y)
        session.input("touch_frame")
    active = capture_raw(session, "touch-trail-active", artifacts)
    session.input("touch_up", slot=0)
    session.input("touch_frame")

    # Verify trail pixels changed along the path behind the leading touch point.
    trail_changed = diff_pixels_in_box(baseline, active, ax + 100, y - 14, ax + 310, y + 14, tolerance=4)
    assert trail_changed >= 80, f"expected visible blurred touch trail along path, changed={trail_changed}"

    # Verify the trail is behind the mouse cursor: opaque arrow pixels at (cursor_x, cursor_y..+7)
    # and the dark arrow interior (cursor_x+1, cursor_y+3..+7) must stay intact while surrounding
    # checkerboard pixels change strongly from the blurred trail.
    opaque_cursor_changes = 0
    for px, py in [(0, 0), (0, 3), (0, 4), (0, 5), (0, 6), (1, 3), (1, 4), (1, 5), (1, 6)]:
        orig = baseline.getpixel((cursor_x + px, cursor_y + py))
        cur = active.getpixel((cursor_x + px, cursor_y + py))
        if any(abs(a - b) > 4 for a, b in zip(orig, cur)):
            opaque_cursor_changes += 1
    assert opaque_cursor_changes == 0, f"touch trail overwrote opaque cursor pixels: {opaque_cursor_changes}"

    # Wait past TRAIL_LIFETIME (160ms) and verify trail fades away completely.
    time.sleep(0.32)
    faded = capture_raw(session, "touch-trail-faded", artifacts)
    leftover = diff_pixels_in_box(baseline, faded, ax + 80, y - 18, ax + 340, y + 18, tolerance=4)
    assert leftover == 0, f"touch trail did not fade cleanly back to baseline, leftover={leftover}"
    print(f"PASS: blurred touch trail visible ({trail_changed} px), behind cursor, and fades cleanly", flush=True)


def test_stylus_cursor_visual(session, win_b, artifacts):
    bx, by, bw, bh = win_b
    cx = bx + bw // 2
    cy = by + bh // 2
    # Move mouse cursor far away from Window B.
    session.motion(20, 20)
    time.sleep(0.08)
    absent = capture_raw(session, "stylus-absent", artifacts)
    absent_bright = bright_pixels_in_box(absent, cx, cy)
    assert absent_bright == 0, f"expected clean dark canvas before stylus, bright={absent_bright}"

    # 1. Hover in proximity: dot cursor appears.
    session.input("stylus_proximity", x=cx, y=cy, in_proximity=True)
    time.sleep(0.06)
    hover = capture_raw(session, "stylus-hover", artifacts)
    hover_bright = bright_pixels_in_box(hover, cx, cy)
    assert hover_bright >= 35, f"expected stylus hover dot cursor, bright={hover_bright}"

    # 2. Tip landing (stationary!): dot visibly compresses.
    session.input("stylus_tip", x=cx, y=cy, down=True, pressure=0.75)
    time.sleep(0.08)
    tip_down = capture_raw(session, "stylus-tip-down", artifacts)
    tip_bright = bright_pixels_in_box(tip_down, cx, cy)
    assert 12 <= tip_bright < hover_bright - 10, (
        f"expected compressed stylus dot on tip landing: hover={hover_bright}, tip={tip_bright}"
    )

    # 3. Tip lift: dot expands back to hover size.
    session.input("stylus_tip", x=cx, y=cy, down=False, pressure=0.0)
    time.sleep(0.09)
    tip_up = capture_raw(session, "stylus-tip-up", artifacts)
    tip_up_bright = bright_pixels_in_box(tip_up, cx, cy)
    assert abs(tip_up_bright - hover_bright) <= 2, (
        f"expected stylus dot to expand back on tip lift: hover={hover_bright}, after={tip_up_bright}"
    )

    # 4. Stylus barrel button press while hovering: dot also compresses!
    session.input("stylus_button", code=0x14B, pressed=True)
    time.sleep(0.08)
    btn_down = capture_raw(session, "stylus-button-down", artifacts)
    btn_bright = bright_pixels_in_box(btn_down, cx, cy)
    assert 12 <= btn_bright < hover_bright - 10, (
        f"expected compressed stylus dot on barrel press: hover={hover_bright}, button={btn_bright}"
    )

    # 5. Release button and leave proximity: dot disappears cleanly.
    session.input("stylus_button", code=0x14B, pressed=False)
    session.input("stylus_proximity", x=cx, y=cy, in_proximity=False)
    time.sleep(0.08)
    gone = capture_raw(session, "stylus-gone", artifacts)
    gone_bright = bright_pixels_in_box(gone, cx, cy)
    assert gone_bright == 0, f"expected stylus dot to vanish on proximity_out, bright={gone_bright}"
    print(
        f"PASS: stylus dot cursor hover={hover_bright}px, tip_down={tip_bright}px, "
        f"button_down={btn_bright}px, restored={tip_up_bright}px, gone=0px",
        flush=True,
    )


def test_input_latency(session, win_a, log_a):
    ax, ay, _, _ = win_a
    x, y = ax + 140, ay + 140
    session.input("touch_down", slot=0, x=x, y=y)
    session.input("touch_frame")
    samples_ms = []
    for step in range(1, 6):
        offset = len(log_a.read_text(errors="replace"))
        t0 = time.monotonic()
        session.input("touch_motion", slot=0, x=x + step * 5, y=y)
        session.input("touch_frame")
        session.wait_for(
            lambda: re.search(r"wl_touch#\d+\.motion\(", read_log(log_a, offset)),
            "low-latency touch motion",
            timeout=2,
        )
        samples_ms.append((time.monotonic() - t0) * 1000.0)
    session.input("touch_up", slot=0)
    session.input("touch_frame")
    median = sorted(samples_ms)[len(samples_ms) // 2]
    print(f"PASS: IPC->Wayland touch dispatch median={median:.1f}ms (samples={[round(s, 1) for s in samples_ms]})", flush=True)
    assert median < 100.0, f"touch delivery latency too high: {median:.1f}ms"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)

    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-touch-stylus-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    client_path = artifacts / "canvas-client.py"
    client_path.write_text(CANVAS_CLIENT)
    session = smoke.Session(repository, artifacts)
    profile = "release" if args.release else "debug"
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch(
            "compositor",
            [
                "cage",
                "--",
                str(repository / "target" / profile / "floaters"),
                "--wayland",
                "--socket",
                "wayland-floaters-test",
                "--test-input",
                "--no-xwayland",
            ],
            native_env,
        )
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        compositor_log = artifacts / "compositor.log"

        # Launch two Wayland GTK3 clients: checker (Window A) and solid dark canvas (Window B).
        session.launch(
            "client-a",
            ["/usr/bin/python3", str(client_path), "TouchCanvasA", "checker"],
            dict(GDK_BACKEND="wayland", WAYLAND_DEBUG="client"),
        )
        win_a_info = session.wait_for(
            lambda: next((w for w in session.snapshot()["windows"] if w["title"] == "TouchCanvasA"), None),
            "TouchCanvasA",
        )
        session.launch(
            "client-b",
            ["/usr/bin/python3", str(client_path), "StylusCanvasB", "dark"],
            dict(GDK_BACKEND="wayland", WAYLAND_DEBUG="client"),
        )
        win_b_info = session.wait_for(
            lambda: next((w for w in session.snapshot()["windows"] if w["title"] == "StylusCanvasB"), None),
            "StylusCanvasB",
        )
        session.window_id = win_a_info["id"]
        session.action("activate")
        session.action("snap_left")
        session.wait_for_animations()
        win_a = session.window()["geometry"]

        session.window_id = win_b_info["id"]
        session.action("activate")
        session.action("snap_right")
        session.wait_for_animations()
        win_b = session.window()["geometry"]
        assert win_a[0] + win_a[2] <= win_b[0], f"windows overlap: A={win_a}, B={win_b}"
        log_a = artifacts / "client-a.log"
        log_b = artifacts / "client-b.log"

        test_multitouch(session, win_a, log_a, win_b, log_b)
        test_mixed_inputs(session, win_a, log_a, win_b, log_b)
        test_touch_trail_visual(session, win_a, artifacts)
        test_stylus_cursor_visual(session, win_b, artifacts)
        test_input_latency(session, win_a, log_a)

        comp_log = compositor_log.read_text(errors="replace")
        assert not re.search(r"Validation Error|VUID-|panicked at", comp_log), (
            f"Vulkan validation error or panic in compositor log: {artifacts}"
        )
        print(f"PASS touch and stylus smoke suite: {artifacts}", flush=True)
    finally:
        session.close()


if __name__ == "__main__":
    main()
