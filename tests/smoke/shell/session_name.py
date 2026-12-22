#!/usr/bin/env python3
"""Run the session-name window lifecycle test against a real floaters compositor in headless Cage.

The test binary is `cargo test -p floaters-shell --no-run`'s output; an AddressSanitizer build covers
the shell's live Wayland connection path. Miri cannot run it, because it calls into libwayland.
"""
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import REPOSITORY, arguments
from harness.nested import Session

TEST = "runtime::surface_protocols::tests::a_name_is_bound_to_its_live_window_across_removal_and_replacement"


def main():
    parser = arguments.parser(__doc__)
    parser.add_argument("test_binary", type=Path)
    parser.add_argument("--compositor", type=Path, help="floaters binary (default target/release/floaters)")
    args = parser.parse_args()
    arguments.require(parser, "cage")
    artifacts = arguments.artifacts(args, "fsn-")
    session = Session(artifacts)
    compositor = args.compositor or REPOSITORY / "target/release/floaters"
    try:
        session.start_compositor(compositor)
        test = session.launch("lifecycle", [str(args.test_binary), "--ignored", "--exact", TEST, "--nocapture",
                              "--test-threads=1"], dict(RUST_BACKTRACE="1"))
        deadline = time.monotonic() + 120
        while test.poll() is None and time.monotonic() < deadline:
            time.sleep(0.2)
        log = (artifacts / "lifecycle.log").read_text(errors="replace")
        if test.poll() is None:
            test.kill()
            sys.exit(f"the lifecycle test timed out; log in {artifacts}")
        assert test.returncode == 0, log
        assert "AddressSanitizer" not in log, log
        assert "test result: ok. 1 passed" in log, log
        session.request(dict(type="exit"))
        print(f"PASS session-name window lifecycle on a real connection. Artifacts: {artifacts}")
    finally:
        session.close()


if __name__ == "__main__":
    main()
