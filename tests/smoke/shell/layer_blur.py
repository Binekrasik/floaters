#!/usr/bin/env python3
"""Verify layer blur config reload and translucent shell presentation in isolated Cage."""
from pathlib import Path
import sys

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.nested import Session


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    artifacts = arguments.artifacts(args, "floaters-blur-")
    session = Session(artifacts)
    source = artifacts / "config.toml"
    source.write_text("schema_version = 1\n")
    session.env.update(NO_COLOR="1", XDG_CONFIG_HOME=str(artifacts / "config"), XDG_STATE_HOME=str(artifacts / "state"))
    binaries = arguments.binaries(args)

    def effective():
        response = session.request(dict(type="config.get"), version=2)
        assert response["error"] is None, response
        return response["result"]["effective"]["layer_blur"]

    def configure(enabled, namespaces, bias):
        temporary = source.with_suffix(".tmp")
        temporary.write_text(f'''schema_version = 1
[layer_blur]
enabled = {str(enabled).lower()}
namespaces = {namespaces!r}
color_bias = {bias!r}
''')
        temporary.replace(source)
        session.wait_for(lambda: effective()["enabled"] == enabled and effective()["namespaces"] == namespaces
                         and effective()["color_bias"] == bias, "blur config reload")

    def sample(name, point, presented):
        def capture_presented_pixel():
            session.capture(name)
            with Image.open(artifacts / f"{name}.png") as image:
                pixel = image.convert("RGB").getpixel(point)
            return pixel if presented(pixel) else None

        # Mapping and config publication can precede the GPU and parent compositor's presentation.
        return session.wait_for(capture_presented_pixel, f"{name} presentation at {point}")

    try:
        session.start_compositor(binaries / "floaters", "--no-xwayland", "--shell", "--config", str(source))
        bar = session.wait_for(lambda: session.layer("floaters-taskbar"), "translucent taskbar")
        x, y, width, _ = bar["geometry"]
        point = (x + width // 2, y + 5)
        # The wallpaper surface maps after the taskbar; sampling first would compare two backdrops.
        sample("wallpaper", (x + width // 2, y // 2), lambda pixel: pixel[2] > 30)
        neutral = sample("neutral", point, lambda pixel: min(pixel) > 18)
        # The shell's acrylic tint lets about a fifth of the backdrop through, so use the full bias.
        configure(True, ["floaters-taskbar", "floaters-launcher"], [1.0, 0.0, 0.0])
        red = sample("red-bias", point, lambda pixel: pixel[0] > neutral[0] + 25)
        assert red[0] > neutral[0] + 25, (neutral, red)
        assert abs(red[1] - neutral[1]) <= 2 and abs(red[2] - neutral[2]) <= 2, (neutral, red)
        shell_settings = artifacts / "config" / "floaters" / "shell.toml"
        shell_settings.parent.mkdir(parents=True, exist_ok=True)
        shell_settings.write_text('schema_version = 1\n[appearance]\ntransparency = "opaque"\n')
        session.wait_for(lambda: not session.layer("floaters-taskbar")["blurred"], "opaque taskbar disabling blur")
        opaque = sample("taskbar-opaque", point, lambda pixel: max(abs(channel - 32) for channel in pixel) <= 2)
        shell_settings.write_text('schema_version = 1\n[appearance]\ntransparency = "translucent"\n')
        session.wait_for(lambda: session.layer("floaters-taskbar")["blurred"], "translucent taskbar restoring blur")
        restored = sample("taskbar-restored", point, lambda pixel: pixel[0] > opaque[0] + 25)
        assert max(abs(a-b) for a, b in zip(red, restored)) <= 2, (red, restored)
        configure(True, ["floaters-launcher"], [1.0, 0.0, 0.0])
        session.wait_for(lambda: not session.layer("floaters-taskbar")["blurred"], "excluded taskbar disabling blur")
        excluded = sample("namespace-excluded", point, lambda pixel: max(abs(channel - 32) for channel in pixel) <= 2)
        assert max(abs(a-b) for a, b in zip(opaque, excluded)) <= 2, (opaque, excluded)
        session.click(32, y + 22)
        launcher = session.wait_for(lambda: session.layer("floaters-launcher"), "translucent launcher")
        lx, ly, lw, _ = launcher["geometry"]
        # Start's surface can carry a transparent shadow margin outside its blurred panel.
        launcher_point = (lx + lw - 40, ly + 40)
        launcher_red = sample("launcher-red", launcher_point, lambda pixel: pixel[0] > 45)
        configure(False, ["floaters-launcher"], [1.0, 0.0, 0.0])
        launcher_plain = sample("launcher-disabled", launcher_point, lambda pixel: min(pixel) > 18 and pixel[0] < launcher_red[0] - 15)
        assert launcher_red[0] > launcher_plain[0] + 15, (launcher_red, launcher_plain)
        session.combination(1)
        session.wait_for(lambda: not session.layer("floaters-launcher"), "launcher unmap")
        session.request(dict(type="exit"))
    finally:
        session.close()
    logs.check(artifacts)
    print(f"PASS blur reload, RGB bias, namespace selection, disable, shell transparency and validation. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
