#!/usr/bin/env python3
"""Check Super+Space keyboard layout switching, its shell popup and live layout configuration in Cage."""
import argparse
import importlib.util
from pathlib import Path
import shutil
import tempfile

from PIL import Image


CLIENT = '''
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk
window = Gtk.Window(title="Layout probe")
window.set_default_size(320, 200)
window.connect("key-press-event", lambda _, event: print("key", Gdk.keyval_name(event.keyval), flush=True))
window.connect("destroy", Gtk.main_quit)
window.show_all()
Gtk.main()
'''

KEY_ESC, KEY_2, KEY_LEFTSHIFT, KEY_SPACE, KEY_LEFTMETA = 1, 3, 42, 57, 125


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    for tool in ["cage", "grim"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="fkl-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    session.env.update(NO_COLOR="1", XDG_CONFIG_HOME=str(artifacts / "config"),
                       XDG_STATE_HOME=str(artifacts / "state"), GSK_RENDERER="cairo")
    config = artifacts / "config.toml"

    def configure(layouts):
        temporary = config.with_suffix(".tmp")
        quoted = ", ".join(f'"{layout}"' for layout in layouts)
        temporary.write_text(f"schema_version = 1\n[keyboard]\nlayouts = [{quoted}]\n")
        temporary.replace(config)

    def keyboard():
        return session.snapshot()["keyboard"]

    def key(code, pressed):
        session.input("key", code=code, pressed=pressed)

    def tap(code):
        key(code, True)
        key(code, False)

    def typed():
        # The client may log the modifiers of a layout switch only after the next key was sent.
        keys = [line.split()[1] for line in (artifacts / "client.log").read_text().splitlines()
                if line.startswith("key ")]
        return [key for key in keys if key not in ("Super_L", "Shift_L")]

    def type_two(expected):
        before = len(typed())
        tap(KEY_2)
        session.wait_for(lambda: typed()[before:] == [expected], f"client to receive {expected}")

    configure(["us", "cz"])
    binaries = repository / "target" / ("release" if args.release else "debug")
    client = artifacts / "client.py"
    client.write_text(CLIENT)
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        render_nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if render_nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(render_nodes[0])
        session.launch("compositor", ["cage", "--", str(binaries / "floaters"), "--wayland",
                       "--socket", "wayland-floaters-test", "--test-input", "--config", str(config),
                       "--shell"], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar")
        layouts = keyboard()["layouts"]
        assert [(entry["layout"], entry["variant"]) for entry in layouts] == [("us", ""), ("cz", "")], layouts
        assert keyboard()["active"] == 0 and keyboard()["switcher"] is None, keyboard()

        session.launch("client", ["python3", "-I", str(client)])
        session.wait_for(lambda: session.snapshot()["focused"] is not None, "focused client")
        type_two("2")

        # Holding Super after Super+Space shows the popup with the next layout selected.
        key(KEY_LEFTMETA, True)
        tap(KEY_SPACE)
        switcher = keyboard()["switcher"]
        assert switcher["order"] == [0, 1] and switcher["selected"] == 1, switcher
        layer = session.wait_for(lambda: session.layer("floaters-layouts"), "layout popup")
        output = session.snapshot()["outputs"][0]
        x, y, width, height = layer["geometry"]
        assert abs((x + width / 2) - (output["work_area"][0] + output["work_area"][2] / 2)) <= 1, layer
        session.capture("popup")
        with Image.open(artifacts / "popup.png") as image:
            crop = image.convert("RGB").crop((x, y, x + width, y + height))
            bright = sum(1 for column in range(crop.width) for row in range(crop.height)
                         if min(crop.getpixel((column, row))) > 200)
        assert bright > 50, f"popup shows no text: {bright} bright pixels"
        assert keyboard()["active"] == 0, "the layout changes only when Super is released"
        key(KEY_LEFTMETA, False)
        session.wait_for(lambda: keyboard()["active"] == 1, "Czech layout")
        session.wait_for(lambda: not session.layer("floaters-layouts"), "popup to close")
        type_two("ecaron")

        # A quick toggle returns; Escape cancels.
        session.combination(KEY_LEFTMETA, KEY_SPACE)
        session.wait_for(lambda: keyboard()["active"] == 0, "US layout again")
        type_two("2")
        key(KEY_LEFTMETA, True)
        tap(KEY_SPACE)
        tap(KEY_ESC)
        key(KEY_LEFTMETA, False)
        assert keyboard()["active"] == 0 and keyboard()["switcher"] is None, keyboard()
        leaked = {"space", "Escape"} & set(typed())
        assert not leaked, f"switcher keys reached the client: {leaked}"

        # Shift+Space steps backwards through a longer list after a live configuration change.
        configure(["us", "de", "cz(qwerty)"])
        session.wait_for(lambda: len(keyboard()["layouts"]) == 3, "reloaded layouts")
        assert keyboard()["layouts"][2]["variant"] == "qwerty", keyboard()
        key(KEY_LEFTMETA, True)
        key(KEY_LEFTSHIFT, True)
        tap(KEY_SPACE)
        key(KEY_LEFTSHIFT, False)
        assert keyboard()["switcher"]["selected"] == 2, keyboard()
        key(KEY_LEFTMETA, False)
        session.wait_for(lambda: keyboard()["active"] == 2, "Czech QWERTY layout")
        type_two("ecaron")

        for log in artifacts.glob("*.log"):
            text = log.read_text(errors="replace")
            for marker in ("Validation Error", "VUID-", "panicked"):
                assert marker not in text, f"{marker} in {log}"
        print(f"PASS Super+Space layout switching, popup, cancellation and live layouts. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
