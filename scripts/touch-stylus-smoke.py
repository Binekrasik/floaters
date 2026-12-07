#!/usr/bin/env python3
"""Headless Cage smoke test for multi-touch, artist-mode stylus, mixed inputs and the stylus dot cursor."""
import argparse
import importlib.util
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time

from PIL import Image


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
    """Capture immediately without waiting for timers so transient cursor states are caught live."""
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


def touch_drag(session, start, delta, steps=6):
    session.input("touch_down", slot=0, x=start[0], y=start[1])
    session.input("touch_frame")
    for step in range(1, steps + 1):
        session.input(
            "touch_motion",
            slot=0,
            x=start[0] + delta[0] * step / steps,
            y=start[1] + delta[1] * step / steps,
        )
        session.input("touch_frame")
        time.sleep(0.02)
    session.input("touch_up", slot=0)
    session.input("touch_frame")


def float_window(session, window_id):
    session.window_id = window_id
    session.action("restore")
    session.action("activate")
    session.wait_for_animations()
    window = session.window()
    assert window["placement"] == "floating", window
    return window["geometry"]


def test_touch_window_management(session, window_id, log):
    x, y, w, h = float_window(session, window_id)

    # A finger dragging a client-side title bar moves the window through xdg_toplevel.move.
    offset = len(log.read_text(errors="replace"))
    touch_drag(session, (x + w // 2, y + 14), (120, 60))

    def moved():
        gx, gy, gw, gh = session.window()["geometry"]
        return 80 <= gx - x <= 121 and 40 <= gy - y <= 61 and (gw, gh) == (w, h)

    session.wait_for(moved, "touch move of a client-side decorated window")
    assert re.search(r"xdg_toplevel#\d+\.move\(", read_log(log, offset)), "client did not request a move"
    assert re.search(r"wl_touch#\d+\.up\(", read_log(log, offset)), "client never saw its touch point lift"
    print(f"PASS: touch title bar drag moved the CSD window to {session.window()['geometry']}", flush=True)

    # A finger landing in the invisible band just outside an edge resizes from that edge.
    x, y, w, h = session.window()["geometry"]
    offset = len(log.read_text(errors="replace"))
    touch_drag(session, (x + w + 9, y + h // 2), (60, 0))
    session.wait_for(lambda: session.window()["geometry"] == [x, y, w + 60, h], "touch resize from the right band")
    assert not re.search(r"wl_touch#\d+\.down\(", read_log(log, offset)), "band touch leaked to the client"

    # Corners reach further along each edge than the mouse border does.
    x, y, w, h = session.window()["geometry"]
    touch_drag(session, (x - 6, y + 18), (-30, -20))
    expected = [x - 30, y - 20, w + 30, h + 20]
    try:
        session.wait_for(lambda: session.window()["geometry"] == expected, "touch resize from the top-left corner band")
    except AssertionError as error:
        raise AssertionError(f"{error}; geometry {session.window()['geometry']}, expected {expected}") from None
    print(f"PASS: touch resize from edge and corner bands, now {session.window()['geometry']}", flush=True)


def stylus_drag(session, start, delta, steps=6):
    session.input("stylus_proximity", x=start[0], y=start[1], in_proximity=True)
    session.input("stylus_tip", x=start[0], y=start[1], down=True, pressure=0.6)
    end = start
    for step in range(1, steps + 1):
        end = (start[0] + delta[0] * step / steps, start[1] + delta[1] * step / steps)
        session.input("stylus_motion", x=end[0], y=end[1], pressure=0.6)
        time.sleep(0.02)
    session.input("stylus_tip", x=end[0], y=end[1], down=False, pressure=0.0)
    session.input("stylus_proximity", x=end[0], y=end[1], in_proximity=False)


def wait_geometry(session, expected, description):
    try:
        session.wait_for(lambda: session.window()["geometry"] == expected, description)
    except AssertionError as error:
        raise AssertionError(f"{error}; geometry {session.window()['geometry']}, expected {expected}") from None


def test_stylus_shell(session):
    bar = session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar mapping")
    bar_y = bar["geometry"][1] + 22
    start_x = 22
    session.input("stylus_proximity", x=start_x, y=bar_y, in_proximity=True)
    session.input("stylus_tip", x=start_x, y=bar_y, down=True, pressure=0.5)
    session.input("stylus_tip", x=start_x, y=bar_y, down=False, pressure=0.0)
    session.wait_for(lambda: session.layer("floaters-launcher"), "stylus tap opening Start")
    session.input("stylus_proximity", x=start_x, y=bar_y, in_proximity=False)
    session.combination(1)
    session.wait_for(lambda: not session.layer("floaters-launcher"), "Escape closing Start")
    print("PASS: stylus tap on the taskbar opened Start through pointer emulation", flush=True)


def test_stylus_window_management(session, csd_id, csd_log, ssd_id, artifacts):
    # Server-side title bar on a client without tablet support: the stylus drags it through the pointer.
    x, y, w, h = float_window(session, ssd_id)
    stylus_drag(session, (x + 60, y + 16), (-50, 40))
    wait_geometry(session, [x - 50, y + 40, w, h], "stylus drag of a server-side title bar")
    # Its resize band reaches past the window edge.
    x, y, w, h = session.window()["geometry"]
    stylus_drag(session, (x + w + 10, y + h // 2), (-40, 0))
    wait_geometry(session, [x, y, w - 40, h], "stylus resize from the right band")
    print(f"PASS: stylus moved and resized the SSD window, now {session.window()['geometry']}", flush=True)

    # Driving the pointer, the stylus shows only its dot; the mouse brings the arrow back.
    x, y, w, h = session.window()["geometry"]
    cx, cy = x + w // 2, y + h // 2
    session.motion(cx, cy)
    time.sleep(0.08)
    with_arrow = capture_raw(session, "pointer-arrow", artifacts)
    session.input("stylus_proximity", x=cx, y=cy, in_proximity=True)
    time.sleep(0.08)
    with_dot = capture_raw(session, "stylus-over-pointer-client", artifacts)
    session.input("stylus_proximity", x=cx, y=cy, in_proximity=False)
    time.sleep(0.08)
    hidden = capture_raw(session, "pointer-hidden", artifacts)
    session.motion(cx + 1, cy)
    time.sleep(0.08)
    revealed = capture_raw(session, "pointer-revealed", artifacts)

    def arrow_pixels(image):
        # The arrow extends down and right of its hotspot, beyond the 6 px stylus dot radius.
        return sum(
            1
            for py in range(cy + 8, cy + 18)
            for px in range(cx, cx + 6)
            if image.getpixel((px, py)) != hidden.getpixel((px, py))
        )

    assert arrow_pixels(with_arrow) > 0, "mouse arrow missing from the capture"
    assert arrow_pixels(with_dot) == 0, "the pointer arrow showed under the stylus dot"
    assert arrow_pixels(revealed) > 0, "mouse motion did not bring the arrow back"
    print("PASS: the stylus hides the pointer arrow while driving the pointer", flush=True)

    # Client-side title bar on a tablet-aware client: GTK asks for a move with the tablet serial.
    x, y, w, h = float_window(session, csd_id)
    offset = len(csd_log.read_text(errors="replace"))
    stylus_drag(session, (x + w // 2, y + 14), (-90, 50))

    def moved():
        gx, gy, gw, gh = session.window()["geometry"]
        return -91 <= gx - x <= -60 and 30 <= gy - y <= 51 and (gw, gh) == (w, h)

    session.wait_for(moved, "stylus move of a client-side decorated window")
    text = read_log(csd_log, offset)
    assert re.search(r"zwp_tablet_tool_v2#\d+\.down\(", text), "tablet-aware client did not get the tip"
    assert re.search(r"xdg_toplevel#\d+\.move\(", text), "client did not request a move"
    x, y, w, h = session.window()["geometry"]
    stylus_drag(session, (x + w + 8, y + h // 2), (30, 0))
    wait_geometry(session, [x, y, w + 30, h], "stylus resize of a CSD window from the right band")
    # The mouse brings its own cursor back after the stylus hid it.
    session.motion(x + w // 2, y + h // 2)
    print(f"PASS: stylus moved and resized the CSD window, now {session.window()['geometry']}", flush=True)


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
        # Keep the shell away from the user's own configuration and applications.
        (artifacts / "config" / "floaters").mkdir(parents=True)
        (artifacts / "data").mkdir()
        native_env.update(XDG_DATA_HOME=str(artifacts / "data"), XDG_CONFIG_HOME=str(artifacts / "config"))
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
                "--shell",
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
        test_stylus_cursor_visual(session, win_b, artifacts)
        test_input_latency(session, win_a, log_a)
        test_touch_window_management(session, win_a_info["id"], log_a)
        test_stylus_shell(session)
        session.launch("ssd-client", [str(repository / "target" / profile / "examples/window")])
        ssd = session.wait_for(
            lambda: next((w for w in session.snapshot()["windows"] if w["title"] == "Floaters Vulkan client"), None),
            "Floaters Vulkan client",
        )
        test_stylus_window_management(session, win_a_info["id"], log_a, ssd["id"], artifacts)

        comp_log = compositor_log.read_text(errors="replace")
        assert not re.search(r"Validation Error|VUID-|panicked at", comp_log), (
            f"Vulkan validation error or panic in compositor log: {artifacts}"
        )
        print(f"PASS touch and stylus smoke suite: {artifacts}", flush=True)
    finally:
        session.close()


if __name__ == "__main__":
    main()
