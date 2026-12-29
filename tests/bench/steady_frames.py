#!/usr/bin/env python3
"""Measure how evenly a game that draws faster than the display is shown, and how evenly it gets its input.

`latency-game` covers a simulated output, draws with an unlocked frame rate and keeps the pointer locked while a
1000 Hz mouse moves. Every refresh should show the newest frame the GPU had finished, all of them equally old, and
every motion should arrive at once. `late` counts the refreshes that showed an older frame although a newer one had been
finished in time."""
import argparse
import bisect
import json
import os
from pathlib import Path
import resource
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import NamedTuple

sys.path[:0] = [str(Path(__file__).resolve().parent), str(Path(__file__).resolve().parents[1] / "smoke")]
from baseline_165hz import percentile
from cursor_cadence import REALTIMEKIT, Pointer, burn, enable_vrr, spread
from harness import REPOSITORY
from harness.headless import DISPLAY, Compositor

RATE = 1000
# The real session bus, where systemd-run finds the user's service manager.
USER_BUS = {"XDG_RUNTIME_DIR": f"/run/user/{os.getuid()}"}
# How long before a refresh real KMS needs a commit. On an amdgpu laptop panel (DCN 3.1.4) commits made it from 0.72 ms
# and missed up to 0.57 ms before, once 0.89 ms before with a busy GPU.
COMMIT_DEADLINE_US = 850
# A frame that was done this long before a refresh could have been shown on it.
READY_MARGIN_MS = 3.0


class Scenario(NamedTuple):
    path: str = "direct"
    passes: int = 1
    """The GPU cost of a game frame."""
    cpu: float = 0.0
    """Busy processes per CPU beside the game."""
    vrr: bool = False
    mode: str = "mailbox"
    fps: float | None = None
    desktop: bool = False
    """The shell, and a client that draws on every refresh of a second monitor."""


SCENARIOS = {
    "light": Scenario(),
    "gpu": Scenario(passes=12),
    "gpu-cpu": Scenario(passes=12, cpu=1.5),
    "composited": Scenario(path="composited", passes=12),
    "composited-cpu": Scenario(path="composited", passes=12, cpu=1.5),
    "vrr": Scenario(passes=12, vrr=True),
    "desktop": Scenario(passes=12, desktop=True),
    "fifo": Scenario(passes=1, mode="fifo"),
}


class Mouse(Pointer):
    """Relative motion at `RATE`; each step's distance names its injection."""

    def sweep(self, seconds):
        make_realtime(os.getpid(), threading.get_native_id(), 4)
        start = time.monotonic()
        for step in range(int(seconds * RATE)):
            now = time.monotonic_ns()
            self.send({"type": "relative_motion", "dx": 1.0 + step % 64, "dy": 0.0, "sent_ns": now})
            self.times.append(now)
            time.sleep(max(0.0, start + (step + 1) / RATE - time.monotonic()))


def make_realtime(process, thread, priority):
    """Schedules a thread in real time. The mouse and the thread that receives the game's events run so. Otherwise a
    busy CPU delays both more than the compositor, and hides what the compositor adds. RealtimeKit wants the process to
    limit the CPU time of its real-time threads."""
    realtime = ["busctl", "--system", "call", "org.freedesktop.RealtimeKit1", "/org/freedesktop/RealtimeKit1",
                "org.freedesktop.RealtimeKit1", "MakeThreadRealtimeWithPID", "ttu", str(process), str(thread),
                str(priority)]
    subprocess.run(realtime, check=True, stdout=subprocess.DEVNULL)


def summarize(result, sent, interval_ms):
    """The figures of one run from the game's `result` line and the injection times of its motions."""
    start, end = result["from_ns"] / 1e6, result["to_ns"] / 1e6
    frames = [[value / 1e6 for value in frame[:2]] + [frame[2] / 1e6 if frame[2] else None] for frame in result["frames"]]
    shown = sorted((frame for frame in frames if frame[2] and start <= frame[2] <= end), key=lambda frame: frame[2])
    ready = sorted((frame[1], frame[0]) for frame in frames)
    ready_at = [at for at, _ in ready]
    # The newest commit among all frames finished up to each one.
    newest = []
    for _, committed in ready:
        newest.append(max(committed, newest[-1]) if newest else committed)
    refreshes = late = 0
    for frame, following in zip(shown, shown[1:]):
        # The refresh that showed the frame first, and those it stayed on screen for.
        for step in range(max(1, round((following[2] - frame[2]) / interval_ms))):
            refreshes += 1
            index = bisect.bisect_right(ready_at, frame[2] + step * interval_ms - READY_MARGIN_MS) - 1
            late += index >= 0 and newest[index] > frame[0]
    ages = [frame[2] - frame[1] for frame in shown]
    # How far the game's clock moved between two refreshes, against how far the display's did.
    uneven = [abs((b[0] - a[0]) - (b[2] - a[2])) for a, b in zip(shown, shown[1:])]
    # Each motion's distance names its place in the sweep, so that a lost one doesn't shift the others.
    delays, lost, motions = [], 0, iter(result["motions"])
    received = next(motions, None)
    for step, injected in enumerate(sent):
        if injected / 1e6 > end - 50:
            break
        if received is None or received[1] != 1.0 + step % 64:
            lost += 1
            continue
        delays.append((received[0] - injected) / 1e6)
        received = next(motions, None)
    return {
        "fps": len(frames) / ((end - start) / 1e3),
        "shown_hz": len(shown) / ((end - start) / 1e3),
        "late": late,
        "late_percent": 100 * late / refreshes,
        "age_ms": statistics.median(ages),
        "age_spread_ms": spread(ages),
        "age_worst_ms": max(ages),
        "uneven_ms": percentile(uneven, 0.5),
        "uneven_p99_ms": percentile(uneven, 0.99),
        "input_ms": statistics.median(delays),
        "input_p99_ms": percentile(delays, 0.99),
        "input_p999_ms": percentile(delays, 0.999),
        "input_worst_ms": max(delays),
        "input_lost": lost,
    }


def run(floaters, artifacts, scenario, hz, seconds, extra):
    settings = SCENARIOS[scenario]
    tools = REPOSITORY / "target/release"
    socket_path = Path(tempfile.mkdtemp(prefix="fg-", dir=f"/run/user/{os.getuid()}")) / "input"
    outputs = [f"1920x1080@{hz};vrr;cursor-plane;direct-scanout;commit-deadline={COMMIT_DEADLINE_US}"] + ["1920x1080@60;cursor-plane"] * settings.desktop
    session = Compositor(floaters.parent, artifacts, ("--input-socket", str(socket_path), *extra),
                         outputs=outputs, env={"NO_COLOR": "1", **REALTIMEKIT})
    burners = []
    try:
        if settings.vrr:
            enable_vrr(session)
        mouse = Mouse(session.wait_for(lambda: socket_path.exists() and socket_path, "input socket"))
        mouse.send({"type": "motion", "x": 960.0, "y": 540.0})
        if settings.desktop:
            known = session.snapshot()["outputs"]
            session.launch([str(tools / "latency-stress"), "--mode", "light", "--width", "800", "--height", "500"])
            window = session.wait_for(lambda: session.snapshot()["windows"], "second monitor's window")[0]
            mouse.send({"type": "place_window", "window": window["id"], "output": known[1]["id"], "x": 40, "y": 200,
                        "width": 800, "height": 500})
        if settings.cpu:
            burners = [burn(round(os.cpu_count() * settings.cpu))]
        log = artifacts / "game.log"
        with open(log, "wb") as output:
            # In a scope of its own, as the compositor starts apps, so the scheduler weighs both the same way.
            game = subprocess.Popen(
                ["systemd-run", "--user", "--scope", "--quiet", "--collect", "--slice=app.slice",
                 "prlimit", "--rttime=200000:200000", str(tools / "latency-game"), "--path", settings.path, "--passes", str(settings.passes),
                 "--present-mode", settings.mode, "--seconds", str(seconds),
                 *(("--fps", str(settings.fps)) if settings.fps else ()), "--output", "Headless-1"],
                env=session.env | {"WAYLAND_DISPLAY": str(session.runtime / DISPLAY), **USER_BUS}, stdout=output, stderr=subprocess.STDOUT)
        try:
            session.wait_for(lambda: b'"ready"' in log.read_bytes() or game.poll() is not None, "game", timeout=20)
            if game.poll() is None:
                # systemd-run and prlimit replace themselves, so the game has the process ID that was started.
                make_realtime(game.pid, game.pid, 3)
            sweep = threading.Thread(target=mouse.sweep, args=(seconds + 0.2,))
            sweep.start()
            sweep.join()
            game.wait(timeout=10)
        finally:
            game.kill()
            game.wait()
        lines = log.read_text().splitlines()
        assert game.returncode == 0, "\n".join(lines[-5:])
        result = json.loads(lines[-1])
        return summarize(result, mouse.times, 1000 / hz)
    finally:
        for burner in burners:
            os.killpg(burner.pid, signal.SIGKILL)
            burner.wait()
        session.close()
        shutil.rmtree(socket_path.parent, ignore_errors=True)


def main():
    resource.setrlimit(resource.RLIMIT_RTTIME, (200_000, 200_000))
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--floaters", type=Path, action="append",
                        help="Compositor binary, repeatable to compare builds; defaults to target/release/floaters")
    parser.add_argument("--scenarios", default=",".join(SCENARIOS))
    parser.add_argument("--hz", type=int, action="append", help="Refresh rate, repeatable; defaults to 165")
    parser.add_argument("--seconds", type=float, default=3.0)
    parser.add_argument("--rounds", type=int, default=1, help="Repetitions, alternating between the builds")
    parser.add_argument("--artifacts", type=Path, help="New directory; defaults to a temporary one")
    parser.add_argument("--argument", action="append", default=[], help="Extra compositor argument, repeatable")
    arguments = parser.parse_args()
    artifacts = arguments.artifacts or Path(tempfile.mkdtemp(prefix="floaters-steady-"))
    binaries = arguments.floaters or [REPOSITORY / "target/release/floaters"]
    results = []
    header = False
    for scenario in arguments.scenarios.split(","):
        for hz in arguments.hz or [165]:
            for turn in range(arguments.rounds):
                for build, binary in enumerate(binaries):
                    directory = artifacts / f"{scenario}-{hz}-{turn}-{build}"
                    directory.mkdir(parents=True)
                    result = run(binary.resolve(), directory, scenario, hz, arguments.seconds, arguments.argument)
                    results.append(dict(scenario=scenario, hz=hz, build=str(binary), **result))
                    if not header:
                        names = "".join(f"{name.replace('_ms', '').replace('_percent', '%'):>13}" for name in result)
                        print(f"{'scenario':15}{'hz':>4}{'build':>6}{names}", flush=True)
                        header = True
                    print(f"{scenario:15}{hz:4}{build:6}"
                          + "".join(f"{value:13.2f}" if isinstance(value, float) else f"{value:13}"
                                    for value in result.values()), flush=True)
    (artifacts / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    print(f"artifacts: {artifacts}")


if __name__ == "__main__":
    main()
