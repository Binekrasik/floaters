#!/usr/bin/env python3
"""Exercise output descriptions, live layout, display trials and captures on headless Floaters.

Starts an isolated headless compositor with two simulated outputs and `--test-input`, then checks
`config.outputs`, moves an output with a window on it, confirms a mode change on the card with a
synthetic click, lets a disable trial time out, snaps on a rotated output, drags a window across
two outputs, and captures every output to PNG. A second compositor runs the shell and checks that
an output turned off and on again gets its taskbar and wallpaper back. It never
touches the running desktop: the compositor gets its own runtime directory, XDG directories and
configuration file, and runs in its own process group.
"""
from pathlib import Path
import sys
import time

from PIL import ImageCms

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import CARD_SIZE, Compositor, Settings, rule
from harness.keys import KEY_DOWN, KEY_ENTER, KEY_LEFT, KEY_LEFTMETA, KEY_RIGHT

CLEAR = (9, 11, 17)


def is_clear(pixel):
    """Compute composition dithers the clear colour by up to one step per channel."""
    return all(abs(a - b) <= 1 for a, b in zip(pixel, CLEAR))


def card_visible(image):
    width, height = image.size
    left = (width - CARD_SIZE[0]) // 2
    top = (height - CARD_SIZE[1]) // 2
    # Inside the card, away from text and buttons: grained acrylic over the dark desktop.
    acrylic = image.crop((left + 40, top + 100, left + 140, top + 140))
    return all(24 <= low and high <= 48 for low, high in acrylic.getextrema())


def run(binaries, artifacts):
    icc = artifacts / "home" / "data" / "icc"
    icc.mkdir(parents=True, exist_ok=True)
    (icc / "smoke-srgb.icc").write_bytes(ImageCms.ImageCmsProfile(ImageCms.createProfile("sRGB")).tobytes())
    compositor = Compositor(binaries, artifacts)
    try:
        described = compositor.outputs()["outputs"]
        names = [output["identity"]["connector"] for output in described]
        assert names == ["Headless-1", "Headless-2"], names
        first, second = described
        assert first["label"] == "G2712" and first["identity"]["serial"] == "SN-1", first
        assert [mode["id"] for mode in first["modes"]] == ["1920x1080@60000", "1280x720@60000"], first
        assert first["primary"] and not second["primary"]
        assert first["supports"]["position"] == {"kind": "live"}
        assert first["supports"]["mode"] == {"kind": "confirm"}
        assert second["supports"]["vrr"] == {"kind": "confirm"}, second
        assert first["supports"]["vrr"]["kind"] == "unsupported", first
        assert first["supports"]["hdr"] == {"kind": "unsupported", "reason": "This display doesn't support HDR"}
        print("config.outputs: ok")

        for output, size in (("Headless-1", (1920, 1080)), ("Headless-2", (1280, 1024))):
            image = compositor.wait_for(lambda: compositor.try_capture(output), f"{output} capture")
            assert image.size == size, (output, image.size)
        print("captures: ok")

        settings = Settings(compositor)
        identity1, identity2 = first["identity"], second["identity"]
        # New windows open on the pointer's output; put the window on the output that moves.
        compositor.test_input({"type": "motion", "x": 2400.0, "y": 500.0})
        client = compositor.launch([str(binaries / "test-window")])
        window = compositor.wait_for(lambda: compositor.snapshot()["windows"], "client window")[0]
        before = window["geometry"]
        moved_from = compositor.geometry()[[o["name"] for o in compositor.snapshot()["outputs"] if o["id"] == window["output"]][0]]
        request = settings.apply([rule(identity1), rule(identity2, position=(-1280, 200))])
        result = settings.wait(request, {"committed", "rejected"})
        assert result["state"] == "committed", result
        layout = compositor.geometry()
        assert layout["Headless-2"] == [-1280, 200, 1280, 1024], layout
        window = compositor.snapshot()["windows"][0]
        moved_to = compositor.geometry()[[o["name"] for o in compositor.snapshot()["outputs"] if o["id"] == window["output"]][0]]
        delta = (moved_to[0] - moved_from[0], moved_to[1] - moved_from[1])
        expected = [before[0] + delta[0], before[1] + delta[1], before[2], before[3]]
        assert window["geometry"] == expected, (window, expected)
        print("live layout: ok")

        request = settings.apply([rule(identity1), rule(identity2, position=(100, 100))])
        result = settings.wait(request, {"committed", "rejected"})
        assert result["state"] == "rejected" and result["error"]["code"] == "invalid_layout", result
        print("layout validation: ok")

        request = settings.apply(
            [rule(identity1, mode="1280x720@60000"), rule(identity2, position=(-1280, 200))], save=True
        )
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        assert compositor.geometry()["Headless-1"] == [0, 0, 1280, 720]
        compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
        for output in ("Headless-1", "Headless-2"):
            image = compositor.capture(output, f"trial-{output}.png")
            assert card_visible(image), output
        # Keep changes sits at x 330..456 and y 100..136 of the card.
        compositor.click((1280 - CARD_SIZE[0]) // 2 + 410, (720 - CARD_SIZE[1]) // 2 + 120)
        result = settings.wait(request, {"committed", "reverted"})
        assert result["state"] == "committed" and result["durability"] == "saved", result
        assert "1280x720@60000" in compositor.config.read_text()
        compositor.wait_for(
            lambda: not card_visible(compositor.capture("Headless-1", "confirmed-Headless-1.png")), "card removed"
        )
        print("trial confirmed by click: ok")

        request = settings.apply(
            [rule(identity1, mode="1280x720@60000"), rule(identity2, enabled=False, position=(-1280, 200))]
        )
        result = settings.wait(request, {"trial", "rejected"})
        assert result["state"] == "trial", result
        assert "Headless-2" not in compositor.geometry()
        started = time.monotonic()
        result = settings.wait(request, {"committed", "reverted"}, timeout=25)
        assert result["state"] == "reverted" and result["error"]["code"] == "timeout", result
        assert time.monotonic() - started >= 14, "trial ended early"
        compositor.wait_for(lambda: "Headless-2" in compositor.geometry(), "reverted output")
        assert compositor.geometry()["Headless-2"] == [-1280, 200, 1280, 1024]
        print("trial timeout revert: ok")

        settings.confirm([rule(identity1), rule(identity2, position=(-1280, 200))])
        print("trial confirmed by Enter: ok")

        # Rotation: the logical area swaps its sides and the capture keeps the mode's size.
        settings.confirm([rule(identity1), rule(identity2, position=(-1024, 0), transform="90")])
        assert compositor.geometry()["Headless-2"] == [-1024, 0, 1024, 1280], compositor.geometry()
        compositor.test_input({"type": "motion", "x": -900.0, "y": 1200.0})
        image = compositor.wait_for(
            lambda: (i := compositor.capture("Headless-2", "rotated-Headless-2.png")) and not card_visible(i) and i,
            "rotated capture",
        )
        assert image.size == (1280, 1024), image.size
        # The cursor still redraws below the unrotated mode's height.
        compositor.test_input({"type": "motion", "x": -600.0, "y": 1150.0})
        moved = compositor.wait_for(
            lambda: (i := compositor.capture("Headless-2", "rotated-cursor.png")).tobytes() != image.tobytes() and i,
            "cursor redraw in the rotated output's lower half",
        )
        assert moved.size == image.size
        print("rotation: ok")

        # A portrait output's halves are its top and bottom.
        window_id = compositor.snapshot()["windows"][0]["id"]
        def window_geometry():
            return next(w for w in compositor.snapshot()["windows"] if w["id"] == window_id)["geometry"]
        x, y, w, h = window_geometry()
        compositor.drag((x + w / 2, y + h / 2), (-512.0, 500.0))
        compositor.wait_for(lambda: window_geometry()[0] < -w / 2, "window on the portrait output")
        for key, half in ((KEY_LEFT, [-1024, 0, 1024, 640]), (KEY_RIGHT, [-1024, 640, 1024, 640])):
            compositor.chord(KEY_LEFTMETA, key)
            compositor.wait_for(lambda: window_geometry() == half, f"portrait half {half}")
        compositor.chord(KEY_LEFTMETA, KEY_DOWN)
        compositor.wait_for(lambda: window_geometry()[2] < 1024, "restored window")
        # A drag that starts mid-animation takes over the animated size.
        compositor.wait_for(lambda: not compositor.snapshot()["animating"], "restore animation")
        print("portrait snapping: ok")

        # A window crossing into the next output shows on both.
        x, y, w, h = window_geometry()
        before = compositor.capture("Headless-1", "span-before.png")
        assert is_clear(before.getpixel((100, y + h // 2)))
        grab = (x + w / 2, y + h / 2)
        compositor.drag(grab, (grab[0] + 200 - (x + w), grab[1]))
        compositor.wait_for(lambda: window_geometry()[0] + window_geometry()[2] == 200, "window across the edge")
        compositor.test_input({"type": "motion", "x": 1500.0, "y": 900.0})
        compositor.wait_for(
            lambda: not is_clear(compositor.capture("Headless-1", "span-after.png").getpixel((100, y + h // 2))),
            "the window's part on the neighbouring output",
        )
        print("window across outputs: ok")

        # Overscan: the desktop shrinks by the inset and the inset shows the clear colour.
        settings.confirm(
            [rule(identity1, overscan=10), rule(identity2, position=(-1024, 0), transform="90")]
        )
        assert compositor.geometry()["Headless-1"] == [0, 0, 1536, 864], compositor.geometry()
        image = compositor.wait_for(
            lambda: (i := compositor.capture("Headless-1", "overscan-Headless-1.png")) and i,
            "overscan capture",
        )
        assert image.size == (1920, 1080), image.size
        assert is_clear(image.getpixel((40, 40))), image.getpixel((40, 40))
        assert is_clear(image.getpixel((1880, 1040))), image.getpixel((1880, 1040))
        print("overscan: ok")

        settings.confirm(
            [rule(identity1, overscan=10), rule(identity2, position=(-1024, 0), transform="90", vrr=True)]
        )
        assert compositor.outputs()["outputs"][1]["current"]["vrr"] is True
        print("variable refresh rate: ok")

        profiles = compositor.outputs()["outputs"][0]["supports"]["color_profiles"]
        installed = str(icc / "smoke-srgb.icc")
        assert any(p["path"] == installed for p in profiles), profiles
        rotated = rule(identity2, position=(-1024, 0), transform="90", vrr=True)
        request = settings.apply([rule(identity1, overscan=10, profile=str(icc / "missing.icc")), rotated])
        result = settings.wait(request, {"rejected", "trial", "committed"})
        assert result["state"] == "rejected" and result["error"]["field"] == "outputs.rules.color_profile", result
        settings.confirm([rule(identity1, overscan=10, profile=installed), rotated])
        assert compositor.outputs()["outputs"][0]["current"]["color_profile"] == installed
        print("colour profile: ok")
        client.terminate()
    finally:
        compositor.close()
    logs.check(artifacts)
    print(f"output configuration smoke passed; artifacts in {artifacts}")


def run_shell(binaries, artifacts):
    """The shell reopens its layers on an output that is turned off and on again.

    The output comes back under its old wl_output global name, so a shell that still counted the
    removed output as served would leave it bare.
    """
    artifacts.mkdir(parents=True, exist_ok=True)
    compositor = Compositor(binaries, artifacts, ("--shell",))
    try:
        full = [
            ("floaters-taskbar", 1), ("floaters-taskbar", 2), ("floaters-wallpaper", 1), ("floaters-wallpaper", 2)
        ]
        compositor.wait_for(lambda: compositor.shell_layers() == full, "shell layers on both outputs", 20)
        first, second = (output["identity"] for output in compositor.outputs()["outputs"])
        settings = Settings(compositor)
        for enabled, expected in ((False, full[::2]), (True, full)):
            request = settings.apply([rule(first), rule(second, enabled=enabled, position=(1920, 0))])
            result = settings.wait(request, {"trial", "rejected"})
            assert result["state"] == "trial", result
            compositor.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
            compositor.key(KEY_ENTER)
            result = settings.wait(request, {"committed", "reverted"})
            assert result["state"] == "committed", result
            compositor.wait_for(lambda: compositor.shell_layers() == expected, f"shell layers {expected}")
        print("shell follows an output turned off and on again: ok")
    finally:
        compositor.close()
    logs.check(artifacts)


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    binaries = arguments.binaries(args)
    artifacts = arguments.artifacts(args, "floaters-outputs-")
    run(binaries, artifacts)
    run_shell(binaries, artifacts / "shell")


if __name__ == "__main__":
    main()
