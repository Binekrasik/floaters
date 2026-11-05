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
    panel_width = count * 395 + 10
    left = (width - panel_width) // 2 + 10
    top = (height - 279) // 2 + 10
    return [(left + index * 395, top) for index in range(count)]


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
        key(session, 56, True)
        tab(session)
        assert session.snapshot()["focused"] == x11["id"]
        assert not session.snapshot()["animating"]
        positions = cards(session, 3)
        panel_x, panel_y = positions[0][0] - 10, positions[0][1] - 10
        def presented_switcher():
            image = capture(session, "switcher")
            return image if image.getpixel((panel_x + 100, panel_y)) == (80, 80, 80) else None
        image = session.wait_for(presented_switcher, "switcher presentation")
        assert image.getpixel((panel_x, panel_y)) == background.getpixel((panel_x, panel_y)), "panel corner is not rounded"
        assert image.getpixel((panel_x + 100, panel_y)) == (80, 80, 80), "missing panel border"
        for index, (x, y) in enumerate(positions):
            assert image.getpixel((x + 5, y + 5)) == ((43,) * 3 if index == 1 else (32,) * 3)
            assert image.getpixel((x + 26, y + 26)) == [(30, 220, 100), (240, 80, 30), (230, 230, 230)][index]
            title = image.crop((x + 49, y + 10, x + 289, y + 42))
            assert any(min(title.getpixel((px, py))) > 150 for py in range(title.height)
                       for px in range(title.width)), "missing title text"
            preview = image.crop((x + 10, y + 49, x + 375, y + 249))
            assert len(preview.getcolors(100_000)) > 3, "missing live preview"
            _, _, source_width, source_height = [x11, native, vulkan][index]["geometry"]
            scale = min(365 / source_width, 200 / source_height)
            preview_x = int(x + 10 + (365 - source_width * scale) / 2 + 0.5)
            preview_y = int(y + 49 + (200 - source_height * scale) / 2 + 0.5)
            assert image.getpixel((preview_x, preview_y)) == ((43,) * 3 if index == 1 else (32,) * 3), "preview corner is not rounded"
        later = capture(session, "switcher-stable")
        for x, y in positions:
            assert ImageChops.difference(image.crop((x, y, x + 385, y + 49)),
                                         later.crop((x, y, x + 385, y + 49))).getbbox() is None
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
        session.motion(x + 359, y + 26)
        session.wait_for(lambda: capture(session, "close-hover").getpixel((x + 349, y + 16)) == (255, 0, 0),
                         "close hover presentation")
        session.button(True)
        session.button(False)
        session.wait_for(lambda: len(session.snapshot()["windows"]) == 3, "close from switcher")
        x, y = cards(session, 2)[1]
        session.motion(x + 359, y + 26)
        session.wait_for(lambda: capture(session, "switcher-two-windows").getpixel((x + 349, y + 16)) == (255, 0, 0),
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
        print(f"PASS Alt+Tab titles, PNG/SVG icons, Wayland/X11/minimized previews, workspace filtering, keyboard, mouse, close and immediate activation. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
