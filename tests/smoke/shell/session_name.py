#!/usr/bin/env python3
"""Run the session-name window lifecycle test against a real floaters compositor in headless Cage.

The test binary is `cargo test -p floaters-shell --no-run`'s output; an AddressSanitizer build covers
the shell's live Wayland connection path. Miri cannot run it, because it calls into libwayland.
"""
import argparse
import importlib.util
from pathlib import Path
import shutil
import sys
import tempfile
import time

TEST = "runtime::surface_protocols::tests::a_name_is_bound_to_its_live_window_across_removal_and_replacement"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_binary", type=Path)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--compositor", type=Path, help="floaters binary (default target/release/floaters)")
    args = parser.parse_args()
    for tool in ["cage"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="fsn-"))
    artifacts.mkdir(parents=True, exist_ok=True)
    session = smoke.Session(repository, artifacts)
    compositor = args.compositor or repository / "target/release/floaters"
    try:
        native_env = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        render_nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if render_nodes:
            native_env["WLR_RENDER_DRM_DEVICE"] = str(render_nodes[0])
        session.launch("compositor", ["cage", "--", str(compositor), "--wayland", "--socket", "wayland-floaters-test",
                       "--test-input"], native_env)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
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
