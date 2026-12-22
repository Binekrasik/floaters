#!/usr/bin/env python3
"""Check the Arabic shell's mirrored taskbar, Start and menus at 200% text in isolated Cage."""
import argparse
import importlib.util
from pathlib import Path
import tempfile

KEY_ESCAPE = 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--artifacts", type=Path)
    args = parser.parse_args()
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    artifacts = (args.artifacts or Path(tempfile.mkdtemp(prefix="floaters-locale-"))).resolve()
    artifacts.mkdir(parents=True, exist_ok=True)
    config = artifacts / "config" / "floaters"
    config.mkdir(parents=True)
    (config / "shell.toml").write_text(
        'schema_version = 1\n\n[appearance]\nlanguage = "ar"\ntext_percent = 200\n'
    )
    applications = artifacts / "data" / "applications"
    applications.mkdir(parents=True)
    (applications / "zenity.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Locale smoke app\nExec=true\n"
    )
    session = smoke.Session(repository, artifacts)
    profile = "release" if args.release else "debug"
    environment = dict(
        WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1",
        XDG_DATA_HOME=str(artifacts / "data"), XDG_CONFIG_HOME=str(artifacts / "config"),
        GSK_RENDERER="cairo",
    )
    render_nodes = sorted(Path("/dev/dri").glob("renderD*"))
    if render_nodes:
        environment["WLR_RENDER_DRM_DEVICE"] = str(render_nodes[0])
    try:
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input", "--shell"], environment)
        session.wait_for(session.snapshot, "compositor IPC")
        bar = session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar mapping")
        output = session.snapshot()["outputs"][0]
        width = output["geometry"][2]
        bar_y = bar["geometry"][1] + 22
        session.capture("rtl-taskbar")
        # Mirrored, Start sits at the right screen edge and Show desktop at the left one.
        session.click(width - 22, bar_y)
        launcher = session.wait_for(lambda: session.layer("floaters-launcher"), "Start from the right edge")
        x, _, panel_width, _ = launcher["geometry"]
        # A shaped Start surface carries up to 24 px of shadow margin beyond the 8 px output margin.
        assert x + panel_width >= width - 8, f"Start does not reach the right margin: {launcher}"
        assert x + panel_width <= width, f"Start leaves the output: {launcher}"
        assert x > width / 3, f"Start stayed left: {launcher}"
        session.capture("rtl-start")
        session.combination(KEY_ESCAPE)
        session.wait_for(lambda: not session.layer("floaters-launcher"), "Escape closing Start")
        # A left-edge click would be Start in English; here it is Show desktop and opens nothing.
        session.click(3, bar_y)
        session.combination(smoke.KEY_SUPER)
        session.wait_for(lambda: session.layer("floaters-launcher"), "Super opening mirrored Start")
        session.capture("rtl-start-super")
        print(f"PASS mirrored Arabic taskbar and Start at 200% text. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
