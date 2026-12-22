#!/usr/bin/env python3
"""Check the Arabic shell's mirrored taskbar, Start and menus at 200% text in isolated Cage."""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments
from harness.keys import KEY_ESC, KEY_LEFTMETA
from harness.nested import Session


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    artifacts = arguments.artifacts(args, "floaters-locale-")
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
    session = Session(artifacts)
    binaries = arguments.binaries(args)
    try:
        session.start_compositor(binaries / "floaters", "--shell",
                                 env=dict(XDG_DATA_HOME=str(artifacts / "data"), GSK_RENDERER="cairo"))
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
        session.combination(KEY_ESC)
        session.wait_for(lambda: not session.layer("floaters-launcher"), "Escape closing Start")
        # A left-edge click would be Start in English; here it is Show desktop and opens nothing.
        session.click(3, bar_y)
        session.combination(KEY_LEFTMETA)
        session.wait_for(lambda: session.layer("floaters-launcher"), "Super opening mirrored Start")
        session.capture("rtl-start-super")
        print(f"PASS mirrored Arabic taskbar and Start at 200% text. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
