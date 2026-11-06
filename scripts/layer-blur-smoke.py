#!/usr/bin/env python3
"""Verify layer blur config reload and translucent shell presentation in isolated Cage."""
import argparse
import importlib.util
from pathlib import Path
import tempfile

from PIL import Image


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--artifacts", type=Path)
    args = parser.parse_args()
    repository = Path(__file__).resolve().parent.parent
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "scripts/visual-smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    artifacts = (args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-blur-"))).resolve()
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    source = artifacts / "config.toml"
    source.write_text("schema_version = 1\n")
    session.env.update(NO_COLOR="1", XDG_CONFIG_HOME=str(artifacts / "config"), XDG_STATE_HOME=str(artifacts / "state"))
    binaries = repository / "target" / ("release" if args.release else "debug")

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
        native = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch("compositor", ["cage", "--", str(binaries / "floaters"), "--wayland",
                       "--socket", "wayland-floaters-test", "--test-input", "--no-xwayland", "--shell",
                       "--config", str(source)], native)
        bar = session.wait_for(lambda: session.layer("floaters-taskbar"), "translucent taskbar")
        x, y, width, _ = bar["geometry"]
        point = (x + width // 2, y + 5)
        neutral = sample("neutral", point, lambda pixel: min(pixel) > 18)
        configure(True, ["floaters-taskbar", "floaters-launcher"], [0.5, 0.0, 0.0])
        red = sample("red-bias", point, lambda pixel: pixel[0] > neutral[0] + 25)
        assert red[0] > neutral[0] + 25, (neutral, red)
        assert abs(red[1] - neutral[1]) <= 2 and abs(red[2] - neutral[2]) <= 2, (neutral, red)
        configure(True, ["floaters-launcher"], [0.5, 0.0, 0.0])
        excluded = sample("namespace-excluded", point, lambda pixel: max(abs(a-b) for a, b in zip(neutral, pixel)) <= 2)
        assert max(abs(a-b) for a, b in zip(neutral, excluded)) <= 2, (neutral, excluded)
        session.click(32, y + 22)
        launcher = session.wait_for(lambda: session.layer("floaters-launcher"), "translucent launcher")
        lx, ly, lw, _ = launcher["geometry"]
        launcher_point = (lx + lw - 5, ly + 5)
        launcher_red = sample("launcher-red", launcher_point, lambda pixel: pixel[0] > 45)
        configure(False, ["floaters-launcher"], [0.5, 0.0, 0.0])
        launcher_plain = sample("launcher-disabled", launcher_point, lambda pixel: min(pixel) > 18 and pixel[0] < launcher_red[0] - 15)
        assert launcher_red[0] > launcher_plain[0] + 15, (launcher_red, launcher_plain)
        session.combination(1)
        session.wait_for(lambda: not session.layer("floaters-launcher"), "launcher unmap")
        session.request(dict(type="exit"))
    finally:
        session.close()
    for log in artifacts.glob("*.log"):
        text = log.read_text(errors="replace")
        assert not any(marker in text for marker in ["Validation Error", "VUID-", "panicked at"]), log
    print(f"PASS blur reload, RGB bias, namespace selection, disable, shell transparency and validation. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
