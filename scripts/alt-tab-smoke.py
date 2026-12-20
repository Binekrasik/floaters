#!/usr/bin/env python3
"""Check Alt+Tab pixels, modal input, minimized previews and close on Wayland and X11 in Cage."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageChops


CLIENT = '''
import gi
import sys
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk, GLib
identity, title = sys.argv[1:]
GLib.set_prgname(identity)
Gdk.set_program_class(identity)
window = Gtk.Window(title=title)
# The Wayland windows reach under the panel's edge, where its shadow is sampled.
window.set_default_size(*(420, 240) if identity == "SwitcherX11" else (800, 600))
button = Gtk.Button(label="Window preview: " + title)
button.connect("clicked", lambda *args: print("clicked", flush=True))
window.add(button)
window.connect("destroy", Gtk.main_quit)
window.show_all()
Gtk.main()
'''


def key(session, code, pressed):
    session.input("key", code=code, pressed=pressed)


def tab(session, backwards=False):
    if backwards:
        key(session, 42, True)
    key(session, 15, True)
    key(session, 15, False)
    if backwards:
        key(session, 42, False)


def window_action(session, window, action):
    session.request(dict(type="action", window=window["id"], action=action))


def capture(session, name):
    session.capture(name)
    with Image.open(session.artifacts / f"{name}.png") as image:
        return image.convert("RGB")


def cards(session, count):
    _, _, width, height = session.snapshot()["outputs"][0]["geometry"]
    panel_width = count * 284 + (count - 1) * 5 + 10
    left = (width - panel_width) // 2 + 5
    top = (height - (47 + preview_height(session) + 10)) // 2 + 5
    return [(left + index * 289, top) for index in range(count)]


def preview_height(session):
    _, _, width, height = session.snapshot()["outputs"][0]["geometry"]
    return (274 * height + width // 2) // width


def process_stopped(pid):
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] == "T"
    except FileNotFoundError:
        return False


def process_gone(pid):
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] == "Z"
    except FileNotFoundError:
        return True


def blend(background, foreground, alpha):
    return tuple(front * alpha / 255 + back * (1 - alpha / 255)
                 for back, front in zip(background, foreground))


def composite(background, foreground, alpha):
    return tuple(round(value) for value in blend(background, foreground, alpha))


def matches(actual, expected, tolerance=1):
    return max(abs(a - b) for a, b in zip(actual, expected)) <= tolerance


# How far the shell's grain moves a chrome pixel from the panel's mean color.
GRAIN = 5


# Default accent of the shell, which outlines the selected card.
ACCENT = (0xe1, 0xa0, 0x42)


def outlined(image, x, y):
    """Whether the 2 px accent outline surrounds the card at `x`, `y`, sampled above its top edge."""
    return all(matches(image.getpixel((x + 60, y - offset)), ACCENT, 2) for offset in (1, 2))


def chrome_surface(hovered):
    """Premultiplied (rgb, alpha) of the shell's 8-bit card surface, each blend rounded to a whole value."""
    rgb, alpha = round(32 * 64 / 255), 64
    if hovered:
        rgb, alpha = round(38 + rgb * (255 - 38) / 255), round(38 + alpha * (255 - 38) / 255)
    return rgb, alpha


def ellipsis_gap(title, card):
    """Blank columns between a title's last glyph and its ellipsis dots.

    Ink is what stands out above `card`, the title area's expected color without text. Any fixed
    brightness cutoff fails once a light window shows through the panel behind the title."""
    columns = [any(min(ink - plain for ink, plain in zip(title.getpixel((column, row)), card(column, row))) > 25
                   for row in range(title.height)) for column in range(title.width)]
    runs = []
    for column, inked in enumerate(columns):
        if inked:
            if runs and runs[-1][1] == column - 1:
                runs[-1][1] = column
            else:
                runs.append([column, column])
    dots = runs[-3:]
    assert len(runs) >= 4 and all(end - start < 3 for start, end in dots), runs
    assert all(following[0] - preceding[1] == 2 for preceding, following in zip(dots, dots[1:])), dots
    return dots[0][0] - runs[-4][1] - 1


def percentile(values, ratio):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(ratio * len(ordered)))]


def chrome_frames(artifacts):
    """Parse the compositor's per-frame Alt+Tab trace: one dict per drawn session frame, in order."""
    pattern = re.compile(r"floaters::switcher_chrome: decision=(\w+) overlay_mapped=(\w+) "
                         r"chrome_current=(\w+) selection_current=(\w+) since_open_us=(\d+) since_selection_us=(\d+)")
    frames = []
    for match in pattern.finditer((artifacts / "compositor.log").read_text(errors="replace")):
        decision, mapped, chrome, selection, since_open, since_selection = match.groups()
        frames.append(dict(decision=decision, mapped=mapped == "true", chrome_current=chrome == "true",
                           selection_current=selection == "true", since_open_us=int(since_open),
                           since_selection_us=int(since_selection)))
    return frames


def frame_sessions(artifacts, start):
    """Group frames logged since `start` into sessions, oldest first."""
    sessions = []
    for frame in chrome_frames(artifacts)[start:]:
        if not sessions or frame["since_open_us"] < sessions[-1][-1]["since_open_us"]:
            sessions.append([])
        sessions[-1].append(frame)
    return sessions


def timing_summary(artifacts, start):
    """Summarize frames logged since `start`: first frame of each session, and selection presentation lag."""
    sessions = frame_sessions(artifacts, start)
    first = [session[0] for session in sessions]
    selection_lags, held_frames = [], 0
    for session in sessions:
        held_frames += sum(frame["decision"] == "Held" for frame in session)
        for index, (previous, frame) in enumerate(zip(session, session[1:])):
            if frame["since_selection_us"] < previous["since_selection_us"]:
                presented = next((later for later in session[index + 1:] if later["selection_current"]), None)
                selection_lags.append(presented["since_selection_us"] / 1000 if presented else None)
    return dict(sessions=len(sessions), first_frame_shown=sum(frame["decision"] == "Shown" for frame in first),
                first_frame_chrome_current=sum(frame["chrome_current"] for frame in first),
                first_frame_selection_current=sum(frame["selection_current"] for frame in first),
                first_frame_decisions=sorted(set(frame["decision"] for frame in first)),
                first_frame_since_open_ms=[round(frame["since_open_us"] / 1000, 2) for frame in first],
                held_frames=held_frames, selection_lag_ms=[round(lag, 2) for lag in selection_lags if lag is not None],
                selection_lag_unpresented=sum(lag is None for lag in selection_lags))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--shell", action="store_true")
    parser.add_argument("--bin-dir", type=Path, help="directory holding floaters, floaters-shell and examples/window")
    args = parser.parse_args()
    for tool in ["cage", "grim", "Xwayland", "/usr/bin/dbus-broker-launch", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="fat-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    session.env.update(NO_COLOR="1", XDG_CONFIG_HOME=str(artifacts / "config"),
                       XDG_STATE_HOME=str(artifacts / "state"),
                       RUST_LOG="info,floaters::switcher_chrome=debug")
    config = artifacts / "config.toml"

    def configure_blur(enabled, bias):
        temporary = config.with_suffix(".tmp")
        temporary.write_text(f'''schema_version = 1
[layer_blur]
enabled = {str(enabled).lower()}
size = 13.0
passes = 4
color_bias = {bias!r}
''')
        temporary.replace(config)
        if session.processes:
            def reloaded():
                effective = session.request(dict(type="config.get"), version=2)["result"]["effective"]["layer_blur"]
                return effective["enabled"] == enabled and effective["color_bias"] == bias
            session.wait_for(reloaded, "switcher blur config reload")

    configure_blur(False, [0.0, 0.0, 0.0])
    binaries = args.bin_dir or repository / "target" / ("release" if args.release else "debug")
    client = artifacts / "client.py"
    client.write_text(CLIENT)
    applications = artifacts / "data/applications"
    applications.mkdir(parents=True)
    png = artifacts / "native.png"
    Image.new("RGBA", (24, 24), (240, 80, 30, 255)).save(png)
    svg = artifacts / "x11.svg"
    svg.write_text('<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24">'
                   '<rect width="24" height="24" fill="#1edc64"/></svg>')
    for identity, icon in [("switcher-native", png), ("SwitcherX11", svg)]:
        (applications / f"{identity}.desktop").write_text(
            f"[Desktop Entry]\nType=Application\nName={identity}\nIcon={icon}\nStartupWMClass={identity}\n")
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1",
                          XDG_DATA_HOME=str(artifacts / "data"))
        render_nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if render_nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(render_nodes[0])
        session.launch("compositor", ["cage", "--", str(binaries / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input",
                       "--config", str(config),
                       *(["--shell"] if args.shell else [])], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        session.wait_for(lambda: session.child_pid("floaters-shell"), "shell at compositor startup")
        session.wait_for(lambda: "Xwayland ready display=" in (artifacts / "compositor.log").read_text(), "Xwayland")
        arguments = Path(f"/proc/{session.child_pid('floaters-shell')}/cmdline").read_text().split("\0")
        assert args.shell != ("--switcher-only" in arguments), arguments
        if not args.shell:
            status = session.snapshot()
            assert not status["layers"], "a switcher-only shell maps no panels"
            for output in status["outputs"]:
                assert output["work_area"] == output["geometry"], "a switcher-only shell reserves no space"
        display = re.search(r"Xwayland ready display=(:\d+)", (artifacts / "compositor.log").read_text())[1]
        session.request(dict(type="workspace", index=1))
        session.launch("other-workspace", [sys.executable, str(client), "switcher-other", "Other workspace"])
        session.wait_for(lambda: len(session.snapshot()["windows"]) == 1, "other workspace client")
        session.request(dict(type="workspace", index=0))
        session.launch("vulkan", [str(binaries / "examples/window")])
        native_title = "Native preview with a title that is too long for the switcher card"
        session.launch("native", [sys.executable, str(client), "switcher-native", native_title])
        session.launch("x11", [sys.executable, str(client), "SwitcherX11", "X11 preview"],
                       dict(GDK_BACKEND="x11", DISPLAY=display))
        session.wait_for(lambda: len(session.snapshot()["windows"]) == 4, "Wayland and X11 clients")
        windows = session.snapshot()["windows"]
        native = next(window for window in windows if window["title"] == native_title)
        x11 = next(window for window in windows if window["title"] == "X11 preview")
        vulkan = next(window for window in windows if window["title"] == "Floaters Vulkan client")
        window_action(session, vulkan, "minimize")
        window_action(session, native, "activate")
        window_action(session, x11, "activate")
        session.wait_for_animations()
        session.motion(5, 5)
        if args.shell:
            # Comparing against a capture from before the wallpaper's first frame reports the
            # wallpaper itself as a failed corner, so wait for it to reach the output.
            width = session.snapshot()["outputs"][0]["geometry"][2]
            session.wait_for(lambda: session.layer("floaters-wallpaper"), "wallpaper mapping")
            session.wait_for(lambda: capture(session, "wallpaper").getpixel((width - 10, 10))[2] > 30,
                             "wallpaper presentation")
        background = capture(session, "before-switcher")
        # Later phases compare chrome against their own desktop capture.
        backdrop = [background]

        def card_pixel(point, hovered=False):
            rgb, alpha = chrome_surface(hovered)
            return tuple(round(rgb + back * (255 - alpha) / 255) for back in backdrop[0].getpixel(point))

        key(session, 56, True)
        tab(session)
        assert session.snapshot()["focused"] == x11["id"]
        assert not session.snapshot()["animating"]
        positions = cards(session, 3)
        container_height = preview_height(session)
        panel_x, panel_y = positions[0][0] - 5, positions[0][1] - 5
        # Sample over the desktop so GTK focus styling cannot change the corner comparison.
        panel_corner = (positions[-1][0] + 284 + 5 - 1, panel_y)

        def selected_card(index, name, close_hover=False, hover=None):
            """The capture, once only card `index` is outlined and only card `hover` is filled."""
            image = capture(session, name)
            if not all(
                matches(image.getpixel((x + 5, y + 5)), card_pixel((x + 5, y + 5), candidate == hover), GRAIN)
                and outlined(image, x, y) == (candidate == index)
                for candidate, (x, y) in enumerate(positions)
            ):
                return None
            if close_hover:
                x, y = positions[hover]
                if image.getpixel((x + 253, y + 11)) != (255, 0, 0):
                    return None
            return image

        def presented_switcher():
            return selected_card(1, "switcher")
        image = session.wait_for(presented_switcher, "switcher presentation")
        corner_pixels = (image.getpixel(panel_corner), background.getpixel(panel_corner))
        assert all(back * 0.75 - 1 <= actual <= back + 1 for actual, back in zip(*corner_pixels)), \
            f"panel corner is not rounded: {corner_pixels} at {panel_corner}"
        border_point = (panel_x + 100, panel_y)
        assert matches(image.getpixel(border_point), composite(card_pixel(border_point), (96,) * 3, 128), GRAIN), "missing translucent panel border"
        shadow_point = (panel_x + 100, panel_y - 8)
        assert image.getpixel(shadow_point)[0] < background.getpixel(shadow_point)[0] - 5, "missing panel shadow"
        for index, (x, y) in enumerate(positions):
            assert matches(image.getpixel((x + 5, y + 5)), card_pixel((x + 5, y + 5)), GRAIN)
            assert image.getpixel((x + 21, y + 21)) == [(30, 220, 100), (240, 80, 30), (230, 230, 230)][index]
            title = image.crop((x + 44, y + 5, x + 239, y + 37))
            assert any(min(title.getpixel((px, py))) > 150 for py in range(title.height)
                       for px in range(title.width)), "missing title text"
            if index == 1:
                assert ellipsis_gap(title, lambda column, row: card_pixel((x + 44 + column, y + 5 + row))) >= 3, \
                    "the space before the ellipsis must stay"
            preview = image.crop((x + 5, y + 42, x + 279, y + 42 + container_height))
            assert len(preview.getcolors(100_000)) > 3, "missing live preview"
            _, _, source_width, source_height = [x11, native, vulkan][index]["geometry"]
            scale = min(274 / source_width, container_height / source_height)
            preview_x = int(x + 5 + (274 - source_width * scale) / 2 + 0.5)
            preview_y = int(y + 42 + (container_height - source_height * scale) / 2 + 0.5)
            corner = (preview_x, preview_y)
            base = card_pixel(corner)
            assert all(expected * 0.75 - GRAIN <= actual <= expected + GRAIN for actual, expected in
                       zip(image.getpixel(corner), base)), "preview corner is not rounded"
            if preview_x > x + 15:
                gutter = [(x + 7, y + offset) for offset in range(55, 79)]
                assert all(matches(image.getpixel(point), card_pixel(point), GRAIN)
                           for point in gutter), "preview gutter should have no pattern"
                if index < 2:
                    # Grain hides the faint shadow in single pixels, so compare column means beside
                    # the preview and in the gutter, out of the shadow's reach. Over a dark desktop
                    # the shadow takes only ~2 levels off, about 12% of the panel.
                    rows = range(y + 42 + 10, y + 42 + container_height - 10)

                    def column_mean(column):
                        return sum(sum(image.getpixel((column, row))) for row in rows) / len(rows) / 3

                    assert column_mean(preview_x - 1) < column_mean(x + 7) * 0.94, "missing preview shadow"
        later = capture(session, "switcher-stable")
        for x, y in positions:
            assert ImageChops.difference(image.crop((x, y, x + 284, y + 37)),
                                         later.crop((x, y, x + 284, y + 37))).getbbox() is None

        configure_blur(True, [0.5, 0.0, 0.0])
        # The red bias needs a dark backdrop to show. Window placement varies between runs, so take
        # the darkest point in the panel's side margins, beside the outer cards.
        margins = [(column, row) for column in (positions[0][0] - 3, positions[2][0] + 281)
                   for row in range(positions[0][1] + 45, positions[0][1] + 180, 5)]
        point = min(margins, key=lambda candidate: image.getpixel(candidate)[0])

        def presented_blur():
            blurred = capture(session, "switcher-blurred")
            return blurred if blurred.getpixel(point)[0] > image.getpixel(point)[0] + 25 else None

        blurred = session.wait_for(presented_blur, "native switcher blur")
        for x, y in positions[:2]:
            assert blurred.getpixel((x + 21, y + 21)) == image.getpixel((x + 21, y + 21)), "background blur changed an icon"
            assert blurred.getpixel((x + 147, y + 100)) == image.getpixel((x + 147, y + 100)), "background blur changed a live thumbnail"
        assert blurred.getpixel(panel_corner) == image.getpixel(panel_corner), "blur escaped the rounded panel"
        configure_blur(False, [0.0, 0.0, 0.0])
        session.wait_for(lambda: selected_card(1, "switcher-blur-disabled"), "switcher blur disabled live")

        x, y = positions[0]
        session.motion(x + 60, y + 60)
        session.wait_for(lambda: selected_card(1, "hover-selection", hover=0), "hovering keeps the keyboard selection")
        tab(session)
        session.wait_for(lambda: selected_card(2, "tab-after-hover", hover=0), "single keyboard selection after hover")

        # A held card shrinks by 4% with its preview, and comes back when the pointer leaves it.
        def pressed_card():
            image = capture(session, "pressed-card")
            edge = (x + 2, y + 60)
            inside = (x + 8, y + 60)
            return image if matches(image.getpixel(edge), card_pixel(edge), GRAIN) \
                and matches(image.getpixel(inside), card_pixel(inside, True), GRAIN) else None

        session.button(True)
        session.wait_for(pressed_card, "pressed card shrinks")
        _, _, source_width, source_height = x11["geometry"]
        scale = min(274 / source_width, container_height / source_height)
        # The X11 icon marks the header: at rest its outermost row is 8 px below the card's top.
        pressed = capture(session, "pressed-card")
        assert pressed.getpixel((x + 21, y + 9)) != (30, 220, 100), "the icon moved in with its card"
        preview_left = x + 5 + (274 - source_width * scale) / 2
        centre = x + 142
        shrunk_left = round(centre + (preview_left - centre) * 0.96)
        row = y + 42 + container_height // 2
        assert pressed.getpixel((shrunk_left + 1, row)) == image.getpixel((round(preview_left) + 1, row)), \
            "the preview shrinks with its card"
        assert session.snapshot()["switcher"]["pressed"] == x11["id"]
        session.motion(5, 5)
        session.wait_for(lambda: selected_card(2, "press-left"), "card back at rest after the pointer left")
        session.button(False)
        assert session.snapshot()["switcher"], "a release off the card switches nothing"
        x, y = positions[2]
        session.motion(x + 263, y + 21)
        image = session.wait_for(lambda: selected_card(2, "close-selection", close_hover=True, hover=2),
                                 "single close-button selection and hover")
        for point in [(246, 11), (279, 11), (263, 4), (253, 37)]:
            position = (x + point[0], y + point[1])
            assert matches(image.getpixel(position), card_pixel(position, True), GRAIN), "close button exceeds its inset"
        for point in [(247, 11), (278, 11), (263, 5), (253, 36)]:
            assert image.getpixel((x + point[0], y + point[1])) == (255, 0, 0), "missing 32 px close button"
        tab(session, backwards=True)
        session.wait_for(lambda: selected_card(1, "shift-tab-after-hover", hover=2), "single reverse keyboard selection")
        session.motion(5, 5)
        session.wait_for(lambda: selected_card(1, "pointer-outside"), "selection retained outside switcher")
        tab(session)
        assert session.snapshot()["focused"] == x11["id"]
        key(session, 56, False)
        assert session.snapshot()["focused"] == vulkan["id"]
        assert not session.snapshot()["animating"]
        assert not next(window for window in session.snapshot()["windows"] if window["id"] == vulkan["id"])["minimized"]
        capture(session, "accepted-minimized")

        key(session, 56, True)
        tab(session, backwards=True)
        key(session, 1, True)
        key(session, 1, False)
        key(session, 56, False)
        assert session.snapshot()["focused"] == vulkan["id"]
        key(session, 56, True)
        tab(session, backwards=True)
        key(session, 56, False)
        assert session.snapshot()["focused"] == native["id"]

        key(session, 56, True)
        tab(session)
        x, y = cards(session, 3)[0]
        session.motion(x + 60, y + 60)
        session.button(True)
        session.button(False)
        key(session, 56, False)
        assert session.snapshot()["focused"] == native["id"]
        key(session, 56, True)
        tab(session)
        x, y = cards(session, 3)[2]
        session.motion(x + 263, y + 21)
        session.wait_for(lambda: capture(session, "close-hover").getpixel((x + 253, y + 11)) == (255, 0, 0),
                         "close hover presentation")
        session.button(True)
        session.button(False)
        session.wait_for(lambda: len(session.snapshot()["windows"]) == 3, "close from switcher")
        x, y = cards(session, 2)[1]
        session.motion(x + 263, y + 21)
        session.wait_for(lambda: capture(session, "switcher-two-windows").getpixel((x + 253, y + 11)) == (255, 0, 0),
                         "two-window switcher presentation")
        key(session, 1, True)
        key(session, 1, False)
        key(session, 56, False)
        capture(session, "closed")

        def bare_card(index, name):
            image = capture(session, name)
            return image if all(
                matches(image.getpixel((x + 5, y + 5)),
                        composite(backdrop[0].getpixel((x + 5, y + 5)), (255,) * 3, 38) if candidate == index
                        else backdrop[0].getpixel((x + 5, y + 5)))
                for candidate, (x, y) in enumerate(positions)
            ) else None

        # A stopped shell loses the chrome after the stall limit while Tab and Escape keep working.
        session.motion(5, 5)
        # GTK fades the hovered button out after the pointer leaves; use the desktop once it holds
        # still for half a second.
        settling = []

        def settled_desktop():
            image = capture(session, "before-shell-stall")
            if settling and ImageChops.difference(image, settling[0][1]).getbbox() is None:
                return image if time.monotonic() - settling[0][0] >= 0.5 else None
            settling[:] = [(time.monotonic(), image)]
            return None

        backdrop[0] = session.wait_for(settled_desktop, "desktop before the shell stalls")
        key(session, 56, True)
        tab(session)
        positions = cards(session, 2)
        session.wait_for(lambda: selected_card(1, "stall-before"), "chrome before the shell stalls")
        stall_focus = session.snapshot()["focused"]
        stalled_pid = session.child_pid("floaters-shell")
        os.kill(stalled_pid, signal.SIGSTOP)
        try:
            session.wait_for(lambda: process_stopped(stalled_pid), "shell stop")
            tab(session)
            session.wait_for(lambda: bare_card(0, "stalled-selection"), "plain tint for a stalled shell")
            tab(session)
            # The frozen overlay is current again when the selection returns to what it last presented.
            session.wait_for(lambda: selected_card(1, "stalled-selection-returned"), "selection tracked while stopped")
            key(session, 1, True)
            key(session, 1, False)
            key(session, 56, False)
            assert session.snapshot()["focused"] == stall_focus, "escape cancels while the shell is stopped"
        finally:
            os.kill(stalled_pid, signal.SIGCONT)
        key(session, 56, True)
        tab(session)
        session.wait_for(lambda: selected_card(1, "resumed-chrome"), "chrome after the shell resumes")
        key(session, 1, True)
        key(session, 1, False)
        key(session, 56, False)
        session.wait_for_animations()

        # Warm sessions must show chrome and live previews together on their first frame, in either direction.
        cycles = 20
        cycle_stats = len(chrome_frames(artifacts))
        for cycle in range(cycles):
            time.sleep(0.25)
            key(session, 56, True)
            tab(session, backwards=cycle % 2 == 1)
            time.sleep(0.1)
            tab(session, backwards=cycle % 2 == 0)
            time.sleep(0.1)
            key(session, 1, True)
            key(session, 1, False)
            key(session, 56, False)
        time.sleep(0.1)
        timing = timing_summary(artifacts, cycle_stats)
        (artifacts / "timing.json").write_text(json.dumps(timing, indent=2) + "\n")
        print("timing", json.dumps(timing))
        assert timing["sessions"] == cycles, timing["sessions"]
        assert timing["first_frame_shown"] == cycles, timing["first_frame_decisions"]
        assert timing["first_frame_chrome_current"] == cycles
        assert timing["first_frame_selection_current"] == cycles
        assert timing["selection_lag_unpresented"] == 0, "every selection reached the shell"
        assert percentile(timing["selection_lag_ms"], 0.95) < 100, timing["selection_lag_ms"]
        first_session = chrome_frames(artifacts)[0]
        assert first_session["chrome_current"], "the first Alt+Tab of the session found its chrome ready"
        assert first_session["selection_current"], "the first Alt+Tab of the session found its highlight ready"

        # Switching keeps working when the shell dies mid-session, and the next session gets a shell back.
        survivor_focus = session.snapshot()["focused"]
        backdrop[0] = capture(session, "before-shell-death")
        key(session, 56, True)
        tab(session)
        shell_pid = session.child_pid("floaters-shell")
        os.kill(shell_pid, signal.SIGKILL)
        session.wait_for(lambda: process_gone(shell_pid), "shell death")
        key(session, 56, False)
        session.wait_for(lambda: session.snapshot()["focused"] != survivor_focus,
                         "switch after shell death")
        # The compositor starts at most one replacement shell every two seconds.
        time.sleep(2.1)
        backdrop[0] = capture(session, "before-restored-chrome")
        key(session, 56, True)
        tab(session)
        restored = cards(session, 2)
        positions = restored
        session.wait_for(lambda: selected_card(1, "restored-chrome"), "switcher chrome after shell restart")
        key(session, 1, True)
        key(session, 1, False)
        key(session, 56, False)
        def workspace_windows():
            snapshot = session.snapshot()
            return [window for window in snapshot["windows"] if window["workspace"] == snapshot["workspace"]]

        # Seventeen windows include a middle page distinct from both prepared opening pages.
        for index in range(17 - len(workspace_windows())):
            session.launch(f"paged-{index}", [sys.executable, str(client), f"paged-{index}", f"Paged window {index}"])
        session.wait_for(lambda: len(workspace_windows()) == 17, "paged clients")
        session.wait_for_animations()
        session.motion(5, 5)
        time.sleep(0.4)
        backdrop[0] = capture(session, "before-paged")

        def open_switcher(backwards=False):
            key(session, 56, True)
            tab(session, backwards=backwards)

        def close_switcher():
            key(session, 1, True)
            key(session, 1, False)
            key(session, 56, False)

        def active_session():
            return session.snapshot()["switcher"]

        def geometry_cards(switcher, name):
            """The capture, once every card's highlight matches the session's selection."""
            image = capture(session, name)
            return image if all(
                outlined(image, *card["geometry"][:2]) == (card["window"] == switcher["selected"])
                for card in switcher["cards"]
            ) else None

        def card_center(card):
            x, y, width, height = card["geometry"]
            return x + width // 2, y + height // 2

        def with_stopped_shell(action):
            pid = session.child_pid("floaters-shell")
            os.kill(pid, signal.SIGSTOP)
            try:
                session.wait_for(lambda: process_stopped(pid), "shell stop")
                return action()
            finally:
                os.kill(pid, signal.SIGCONT)

        # A forward first open finds the page the shell drew ahead of time.
        forward_mark = len(chrome_frames(artifacts))
        open_switcher()
        forward = active_session()
        assert forward["page"], "17 windows must page the grid"
        session.wait_for(lambda: geometry_cards(forward, "paged-forward"), "paged forward chrome")
        close_switcher()
        first_forward = frame_sessions(artifacts, forward_mark)[0][0]
        assert first_forward["decision"] == "Shown", first_forward
        assert first_forward["chrome_current"] and first_forward["selection_current"], first_forward

        # A backward first open lands on the last page, which the shell also drew ahead of time.
        time.sleep(0.4)
        backward_mark = len(chrome_frames(artifacts))
        open_switcher(backwards=True)
        backward = active_session()
        assert backward["chrome"] != forward["chrome"]
        assert {card["window"] for card in backward["cards"]} != {card["window"] for card in forward["cards"]}
        image = session.wait_for(lambda: geometry_cards(backward, "paged-backward"), "paged backward chrome")
        for card in backward["cards"]:
            x, y, width, height = card["preview"]
            preview = image.crop((x, y, x + width, y + height))
            assert len(preview.getcolors(100_000)) > 3, "the backward page's previews must be live"
        close_switcher()
        first_backward = frame_sessions(artifacts, backward_mark)[0][0]
        assert first_backward["decision"] == "Shown", first_backward
        assert first_backward["chrome_current"] and first_backward["selection_current"], first_backward

        def page_flip_while_stopped():
            """Opens on the first page, tabs to its last card, then stops the shell and tabs to the next page."""
            time.sleep(0.4)
            open_switcher()
            first = active_session()
            while first["selected"] != first["cards"][-1]["window"]:
                tab(session)
                first = active_session()
            session.wait_for(lambda: geometry_cards(first, "paged-before-flip"), "chrome before the page flip")
            turned = {}

            def flip():
                tab(session)
                turned["switcher"] = active_session()

            return first, turned, flip

        # A click during the held window activates the card on screen, not the card the session moved to.
        first, turned, flip = page_flip_while_stopped()
        target = first["cards"][0]

        def click_held():
            flip()
            x, y = card_center(target)
            session.motion(x, y)
            session.button(True)
            session.button(False)

        with_stopped_shell(click_held)
        key(session, 56, False)
        moved = turned["switcher"]
        assert moved["cards"][0]["window"] != target["window"], "the Tab must reach another page"
        assert session.snapshot()["focused"] == target["window"], "a held click activates the visible card"
        session.wait_for_animations()

        # Past the stall limit the frame shows the session's current page, so the same point hits that page.
        first, turned, flip = page_flip_while_stopped()
        point_card = first["cards"][0]

        def click_stalled():
            flip()
            time.sleep(0.35)
            x, y = card_center(point_card)
            session.motion(x, y)
            session.button(True)
            session.button(False)

        with_stopped_shell(click_stalled)
        key(session, 56, False)
        moved = turned["switcher"]
        assert session.snapshot()["focused"] == moved["cards"][0]["window"], "a stalled click follows the bare page"
        session.wait_for_animations()

        # Closing a card during the held window closes the card on screen.
        first, turned, flip = page_flip_while_stopped()
        doomed = first["cards"][1]

        def close_held():
            flip()
            x, y, _, _ = doomed["close"]
            session.motion(x + 12, y + 12)
            session.button(True)
            session.button(False)

        with_stopped_shell(close_held)
        close_switcher()
        session.wait_for(lambda: all(window["id"] != doomed["window"] for window in session.snapshot()["windows"]),
                         "held close reaches the visible card")
        assert len(workspace_windows()) == 16
        while len(workspace_windows()) > 12:
            count = len(workspace_windows())
            window_action(session, workspace_windows()[-1], "close")
            session.wait_for(lambda: len(workspace_windows()) < count, "close to a single page")
        session.wait_for_animations()

        # On one page both directions share a layout and differ only in the highlight.
        for backwards in (False, True):
            time.sleep(0.4)
            mark = len(chrome_frames(artifacts))
            open_switcher(backwards=backwards)
            close_switcher()
            first_frame = frame_sessions(artifacts, mark)[0][0]
            assert first_frame["decision"] == "Shown", (backwards, first_frame)
            assert first_frame["chrome_current"] and first_frame["selection_current"], (backwards, first_frame)

        held_frames = [frame for sessions in frame_sessions(artifacts, 0) for frame in sessions if frame["decision"] == "Held"]
        assert held_frames, "a page flip behind a stopped shell must hold the visible layout"

        assert "clicked" not in (artifacts / "native.log").read_text()
        assert "clicked" not in (artifacts / "x11.log").read_text()
        for log in artifacts.glob("*.log"):
            text = log.read_text(errors="replace")
            assert not re.search(r"Validation Error|VUID-|panicked at", text), log
        session.request(dict(type="exit"))
        print(f"PASS Alt+Tab transparency, native blur reload, rounded sharp previews, titles, icons, workspace filtering, keyboard, mouse, close and immediate activation. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
