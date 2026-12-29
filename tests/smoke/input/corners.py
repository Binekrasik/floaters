#!/usr/bin/env python3
"""Move a mouse between two outputs of an isolated headless Floaters, near and away from corners.

The corners of a screen stop a mouse from slipping onto the next one, along 30 pixels of its
edges; the rest of the edge lets it through, and so do positions a device sets outright.
"""
from pathlib import Path
import sys

from PIL import ImageChops

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor

FIRST, SECOND = "Headless-1", "Headless-2"


def run(binaries, artifacts):
    compositor = Compositor(binaries, artifacts, outputs=("1280x720@60", "1280x720@60"))
    try:
        compositor.wait_for(lambda: compositor.try_capture(SECOND), "the first frames")

        def place(x, y):
            compositor.test_input({"type": "motion", "x": float(x), "y": float(y)})

        def push(dx):
            compositor.test_input({"type": "relative_motion", "dx": float(dx), "dy": 0.0,
                                   "dx_unaccel": float(dx), "dy_unaccel": 0.0})

        def cursor_on(output, y):
            """Whether the rows around `y` show the cursor on `output`, next to the shared edge."""
            image = compositor.capture(output, f"{output}.png")
            left = image.width - 40 if output == FIRST else 0
            rows = image.crop((left, max(y - 20, 0), left + 40, min(y + 20, image.height)))
            flat = ImageChops.difference(rows, rows.transpose(0))
            return max(high for _, high in flat.getextrema()) > 60

        # The cursor hangs down and right of its tip, so the top corners show it best.
        for y, crosses in ((5, False), (29, False), (30, True), (360, True), (689, True), (695, False)):
            for start, dx, target in ((1270, 15, SECOND), (1290, -15, FIRST)):
                place(640, 360)
                compositor.wait_for(lambda: not cursor_on(FIRST, y) and not cursor_on(SECOND, y), "a clear edge")
                place(start, y)
                push(dx)
                origin = FIRST if target == SECOND else SECOND
                wanted = target if crosses else origin
                # On the first output's last column only a sliver of the cursor shows.
                if wanted == SECOND:
                    compositor.wait_for(lambda: cursor_on(SECOND, y), f"the cursor on {SECOND} at {y}")
                elif target == SECOND:
                    push(-20)
                    compositor.wait_for(lambda: cursor_on(FIRST, y), f"the cursor held on {FIRST} at {y}")
                else:
                    compositor.wait_for(lambda: cursor_on(FIRST, y), f"the cursor on {FIRST} at {y}")
        # A tablet's or a test's absolute position isn't held back.
        place(1270, 5)
        place(1285, 5)
        compositor.wait_for(lambda: cursor_on(SECOND, 5), "an absolute motion past a corner")
        print("corners: ok")
    finally:
        compositor.close()


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    binaries = arguments.binaries(args)
    arguments.require_binaries(parser, args, "floaters")
    artifacts = arguments.artifacts(args, "floaters-corners-")
    run(binaries, artifacts)
    logs.check(artifacts)
    print(f"PASS the corners. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
