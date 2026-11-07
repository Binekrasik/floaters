#!/usr/bin/env python3
"""Check Alt+Tab pixels, modal input, minimized previews and close on Wayland and X11 in Cage."""
import argparse
import importlib.util
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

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
window.set_default_size(420, 240)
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


def blend(background, foreground, alpha):
    return tuple(front * alpha / 255 + back * (1 - alpha / 255)
                 for back, front in zip(background, foreground))


def composite(background, foreground, alpha):
    return tuple(round(value) for value in blend(background, foreground, alpha))


def matches(actual, expected):
    return max(abs(a - b) for a, b in zip(actual, expected)) <= 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--shell", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim", "Xwayland"]:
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
                       XDG_STATE_HOME=str(artifacts / "state"))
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
    profile = "release" if args.release else "debug"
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
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input",
                       "--config", str(config),
                       *(["--shell"] if args.shell else [])], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        session.wait_for(lambda: "Xwayland ready display=" in (artifacts / "compositor.log").read_text(), "Xwayland")
        display = re.search(r"Xwayland ready display=(:\d+)", (artifacts / "compositor.log").read_text())[1]
        session.request(dict(type="workspace", index=1))
        session.launch("other-workspace", [sys.executable, str(client), "switcher-other", "Other workspace"])
        session.wait_for(lambda: len(session.snapshot()["windows"]) == 1, "other workspace client")
        session.request(dict(type="workspace", index=0))
        session.launch("vulkan", [str(repository / "target" / profile / "examples/window")])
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
        background = capture(session, "before-switcher")

        def card_pixel(point, selected):
            # Round once: rounding the panel tint before the selection tint can move the
            # expected value a full step from the compositor's output.
            color = blend(background.getpixel(point), (32,) * 3, 64)
            return composite(color, (255,) * 3, 38) if selected else tuple(map(round, color))

        key(session, 56, True)
        tab(session)
        assert session.snapshot()["focused"] == x11["id"]
        assert not session.snapshot()["animating"]
        positions = cards(session, 3)
        container_height = preview_height(session)
        panel_x, panel_y = positions[0][0] - 5, positions[0][1] - 5
        # Sample over the desktop so GTK focus styling cannot change the corner comparison.
        panel_corner = (positions[-1][0] + 284 + 5 - 1, panel_y)

        def selected_card(index, name):
            image = capture(session, name)
            return image if all(
                matches(image.getpixel((x + 5, y + 5)), card_pixel((x + 5, y + 5), candidate == index))
                for candidate, (x, y) in enumerate(positions)
            ) else None

        def presented_switcher():
            return selected_card(1, "switcher")
        image = session.wait_for(presented_switcher, "switcher presentation")
        assert all(back * 0.75 - 1 <= actual <= back + 1 for actual, back in
                   zip(image.getpixel(panel_corner), background.getpixel(panel_corner))), "panel corner is not rounded"
        border_point = (panel_x + 100, panel_y)
        assert matches(image.getpixel(border_point), composite(card_pixel(border_point, False), (96,) * 3, 128)), "missing translucent panel border"
        shadow_point = (panel_x + 100, panel_y - 8)
        assert image.getpixel(shadow_point)[0] < background.getpixel(shadow_point)[0] - 5, "missing panel shadow"
        for index, (x, y) in enumerate(positions):
            assert matches(image.getpixel((x + 5, y + 5)), card_pixel((x + 5, y + 5), index == 1))
            assert image.getpixel((x + 21, y + 21)) == [(30, 220, 100), (240, 80, 30), (230, 230, 230)][index]
            title = image.crop((x + 44, y + 5, x + 239, y + 37))
            assert any(min(title.getpixel((px, py))) > 150 for py in range(title.height)
                       for px in range(title.width)), "missing title text"
            preview = image.crop((x + 5, y + 42, x + 279, y + 42 + container_height))
            assert len(preview.getcolors(100_000)) > 3, "missing live preview"
            _, _, source_width, source_height = [x11, native, vulkan][index]["geometry"]
            scale = min(274 / source_width, container_height / source_height)
            preview_x = int(x + 5 + (274 - source_width * scale) / 2 + 0.5)
            preview_y = int(y + 42 + (container_height - source_height * scale) / 2 + 0.5)
            corner = (preview_x, preview_y)
            base = card_pixel(corner, index == 1)
            assert all(expected * 0.75 - 1 <= actual <= expected + 1 for actual, expected in
                       zip(image.getpixel(corner), base)), "preview corner is not rounded"
            if preview_x > x + 15:
                gutter = [(x + 7, y + offset) for offset in range(55, 79)]
                assert all(matches(image.getpixel(point), card_pixel(point, index == 1))
                           for point in gutter), "preview gutter should have no pattern"
                if index < 2:
                    shadow_point = (preview_x - 1, y + 42 + container_height // 2)
                    assert image.getpixel(shadow_point)[0] < card_pixel(shadow_point, index == 1)[0] - 2, "missing preview shadow"
        later = capture(session, "switcher-stable")
        for x, y in positions:
            assert ImageChops.difference(image.crop((x, y, x + 284, y + 37)),
                                         later.crop((x, y, x + 284, y + 37))).getbbox() is None

        configure_blur(True, [0.5, 0.0, 0.0])
        point = (positions[2][0] + 240, positions[2][1] + 5)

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
        session.wait_for(lambda: selected_card(0, "hover-selection"), "single mouse selection")
        tab(session)
        session.wait_for(lambda: selected_card(1, "tab-after-hover"), "single keyboard selection after hover")
        x, y = positions[2]
        session.motion(x + 263, y + 21)
        image = session.wait_for(lambda: selected_card(2, "close-selection"), "single close-button selection")
        for point in [(246, 11), (279, 11), (263, 4), (253, 37)]:
            position = (x + point[0], y + point[1])
            assert matches(image.getpixel(position), card_pixel(position, True)), "close button exceeds its inset"
        for point in [(247, 11), (278, 11), (263, 5), (253, 36)]:
            assert image.getpixel((x + point[0], y + point[1])) == (255, 0, 0), "missing 32 px close button"
        tab(session, backwards=True)
        session.wait_for(lambda: selected_card(1, "shift-tab-after-hover"), "single reverse keyboard selection")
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
