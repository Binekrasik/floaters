#!/usr/bin/env python3
"""Measure how evenly a headless output with a simulated cursor plane shows a steadily moving pointer.

A 1000 Hz pointer moves at constant speed, and every flip in the frame trace names the position it showed. The age
of a position is the time from its injection to its refresh. Even motion needs a new position on every refresh, all
of them equally old."""
import argparse
import bisect
import ctypes
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import NamedTuple

sys.path[:0] = [str(Path(__file__).resolve().parent), str(Path(__file__).resolve().parents[1] / "smoke")]
from baseline_165hz import KV_RE, percentile, strip_ansi
from harness import REPOSITORY
from harness.headless import Compositor, Settings, rule
from harness.keys import KEY_ENTER, KEY_LEFTMETA

HZ = 165
INTERVAL_MS = 1000 / HZ
SPEED = 1200.0
GPU_LOADS = {"game": ("2", "8", "64", "1"), "heavy": ("32", "32", "4096", "6")}
SECOND_HZ = 72
# The real system bus, where the compositor asks RealtimeKit for the priority it has in a session.
REALTIMEKIT = {"DBUS_SYSTEM_BUS_ADDRESS": os.environ.get("DBUS_SYSTEM_BUS_ADDRESS",
                                                        "unix:path=/run/dbus/system_bus_socket")}


class Scenario(NamedTuple):
    drag: bool = False
    gpu: str | None = None
    cpu: bool = False
    client: bool = False
    """A client that draws on every refresh."""
    second: bool = False
    """A `SECOND_HZ` monitor beside the measured one, with such a client on it."""


SCENARIOS = {
    "idle": Scenario(),
    "client": Scenario(client=True),
    "drag": Scenario(drag=True),
    "dual": Scenario(second=True),
    "dual-drag": Scenario(drag=True, second=True),
    "game": Scenario(gpu="game"),
    "heavy": Scenario(gpu="heavy"),
    "heavy-drag": Scenario(drag=True, gpu="heavy"),
    "cpu": Scenario(cpu=True),
    "cpu-drag": Scenario(drag=True, cpu=True),
}


class SchedAttr(ctypes.Structure):
    _fields_ = [("size", ctypes.c_uint32), ("policy", ctypes.c_uint32), ("flags", ctypes.c_uint64),
                ("nice", ctypes.c_int32), ("priority", ctypes.c_uint32), ("runtime", ctypes.c_uint64),
                ("deadline", ctypes.c_uint64), ("period", ctypes.c_uint64)]


def prioritize_injection():
    """Keeps the injected mouse on time under CPU load, as a real one's interrupts are."""
    attributes = SchedAttr(size=ctypes.sizeof(SchedAttr), nice=-18, runtime=100_000)
    ctypes.CDLL(None).syscall(314, 0, ctypes.byref(attributes), 0)


class Pointer:
    """Moves at `SPEED` between two columns. Each position's row names its injection."""

    ROW = 300.0
    STEP = 1 / 1024

    def __init__(self, path):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.connect(str(path))
        self.times = []

    def send(self, message):
        self.socket.sendall((json.dumps(message) + "\n").encode())

    def position(self, elapsed, span=(300.0, 1500.0)):
        width = span[1] - span[0]
        phase = (elapsed * SPEED) % (2 * width)
        return span[0] + (phase if phase < width else 2 * width - phase)

    def move(self, elapsed):
        now = time.monotonic_ns()
        self.send({"type": "motion", "x": self.position(elapsed), "y": self.ROW + len(self.times) * self.STEP,
                   "sent_ns": now})
        self.times.append(now)

    def sweep(self, seconds):
        prioritize_injection()
        start = time.monotonic()
        step = 0
        while (elapsed := time.monotonic() - start) < seconds:
            self.move(elapsed)
            step += 1
            time.sleep(max(0.0, start + step / 1000 - time.monotonic()))

    def injected_ms(self, row):
        index = round((row - self.ROW) / self.STEP)
        return self.times[index] / 1e6 if 0 <= index < len(self.times) else None


def frames(log, output):
    """An output's flips of the frame trace as (flip ms, kind, sample ms, cursor row, render ms)."""
    for line in strip_ansi(log).splitlines():
        if "sample_at_us=" not in line:
            continue
        fields = dict(KV_RE.findall(line))
        if fields["output"].strip('"') != output:
            continue
        sampled = int(fields["sample_at_us"]) / 1e3
        yield (sampled + int(fields["flip_us"]) / 1e3, fields["kind"].strip('"'), sampled,
               float(fields["cursor_y"]) if "cursor_y" in fields else None, int(fields["render_us"]) / 1e3)


def spread(values):
    """The width of the band that holds the middle 90% of `values`."""
    return percentile(values, 0.95) - percentile(values, 0.05) if values else float("nan")


def summarize(flips, pointer, start, end):
    shown = []
    for flip, _, _, row, _ in flips:
        injected = pointer.injected_ms(row) if row is not None and start <= flip <= end else None
        if injected is not None and (not shown or injected != shown[-1][1]):
            shown.append((flip, injected))
    desktop = [(flip, sampled, render) for flip, kind, sampled, _, render in flips
               if kind == "desktop" and start <= flip <= end]
    if len(shown) < 10:
        return {"updates": len(shown)}
    gaps = [b[0] - a[0] for a, b in zip(shown, shown[1:])]
    ages = [flip - injected for flip, injected in shown]
    # How far each step on screen is from the distance the pointer covered since the previous refresh.
    steps = [abs((b[1] - a[1]) - (b[0] - a[0])) for a, b in zip(shown, shown[1:])]
    result = {
        "updates_hz": len(shown) / ((end - start) / 1e3),
        "held_percent": 100 * sum(gap > 1.5 * INTERVAL_MS for gap in gaps) / len(gaps),
        "gap_worst_ms": max(gaps),
        "age_median_ms": statistics.median(ages),
        "age_spread_ms": spread(ages),
        "uneven_p95_ms": percentile(steps, 0.95),
        "desktop_hz": len(desktop) / ((end - start) / 1e3),
    }
    if desktop:
        result["window_age_spread_ms"] = spread([flip - sampled for flip, sampled, _ in desktop])
        result["render_worst_ms"] = max(render for _, _, render in desktop)
    return result


def burn(processes):
    """Busy processes in a scope of their own, so the scheduler weighs them against the compositor as it does an app."""
    spin = f"for i in $(seq {processes}); do while :; do :; done & done; wait"
    scope = ["systemd-run", "--user", "--scope", "--quiet", "--collect", "--slice=app.slice"]
    return subprocess.Popen([*scope, "bash", "-c", spin], start_new_session=True)


def enable_vrr(session):
    rules = [rule(session.outputs()["outputs"][0]["identity"], vrr=True)]
    settings = Settings(session)

    def applied():
        # Startup work may still own the configuration.
        result = settings.wait(request := settings.apply(rules), {"trial", "rejected"})
        return request if result["state"] == "trial" else None

    request = session.wait_for(applied, "variable refresh trial")
    session.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
    session.key(KEY_ENTER)
    result = settings.wait(request, {"committed", "reverted"})
    assert result["state"] == "committed", result


def run(floaters, artifacts, scenario, vrr, seconds):
    drag, gpu, cpu, client, second = SCENARIOS[scenario]
    tools = REPOSITORY / "target/release"
    socket_path = Path(tempfile.mkdtemp(prefix="fc-", dir=f"/run/user/{os.getuid()}")) / "input"
    session = Compositor(floaters.parent, artifacts, ("--input-socket", str(socket_path), "--frame-trace"),
                         outputs=[f"1920x1080@{HZ};vrr;cursor-plane"]
                         + [f"1920x1080@{SECOND_HZ};cursor-plane"] * second, env={"NO_COLOR": "1", **REALTIMEKIT})
    burners = []
    try:
        if vrr:
            enable_vrr(session)
        pointer = Pointer(session.wait_for(lambda: socket_path.exists() and socket_path, "input socket"))

        outputs = session.snapshot()["outputs"]

        def window(program, arguments, geometry, output=0):
            before = {w["id"] for w in session.snapshot()["windows"]}
            session.launch([str(tools / program), *arguments])
            found = session.wait_for(lambda: next((w for w in session.snapshot()["windows"] if w["id"] not in before),
                                                  None), program)
            x, y, width, height = geometry
            pointer.send({"type": "place_window", "window": found["id"], "output": outputs[output]["id"], "x": x, "y": y, "width": width,
                          "height": height})

        if gpu:
            draws, instances, groups, passes = GPU_LOADS[gpu]
            window("latency-stress", ["--mode", "stress", "--raster-draws", draws, "--raster-instances", instances,
                          "--compute-groups", groups, "--compute-passes", passes, "--cpu-threads", "0",
                          "--width", "640", "--height", "360"], (1200, 640, 640, 360))
        if client:
            window("latency-stress", ["--mode", "light", "--width", "800", "--height", "500"], (40, 200, 800, 500))
        if second:
            window("latency-stress", ["--mode", "light", "--width", "800", "--height", "500"], (40, 200, 800, 500), 1)
        if drag:
            window("test-window", [], (40, 200, 800, 500))
        session.wait_for(lambda: not session.snapshot()["animating"], "animations")
        if cpu:
            burners = [burn(os.cpu_count() * 3 // 2)]
        pointer.move(0.0)
        if drag:
            pointer.send({"type": "key", "code": KEY_LEFTMETA, "pressed": True})
            pointer.send({"type": "button", "code": 0x110, "pressed": True})
        sweep = threading.Thread(target=pointer.sweep, args=(seconds + 0.5,))
        started = time.monotonic_ns() / 1e6
        sweep.start()
        sweep.join()
        if drag:
            pointer.send({"type": "button", "code": 0x110, "pressed": False})
            pointer.send({"type": "key", "code": KEY_LEFTMETA, "pressed": False})
        time.sleep(0.1)
        log = (artifacts / "floaters.log").read_text(errors="replace")
        return summarize(list(frames(log, outputs[0]["name"])), pointer, started + 500, started + 500 + seconds * 1000)
    finally:
        for burner in burners:
            os.killpg(burner.pid, signal.SIGKILL)
            burner.wait()
        session.close()
        shutil.rmtree(socket_path.parent, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--floaters", type=Path, action="append",
                        help="Compositor binary, repeatable to compare builds; defaults to target/release/floaters")
    parser.add_argument("--scenarios", default=",".join(SCENARIOS))
    parser.add_argument("--refresh", choices=("fixed", "vrr", "both"), default="both")
    parser.add_argument("--seconds", type=float, default=3.0)
    parser.add_argument("--artifacts", type=Path, help="New directory; defaults to a temporary one")
    arguments = parser.parse_args()
    artifacts = arguments.artifacts or Path(tempfile.mkdtemp(prefix="floaters-cadence-"))
    binaries = arguments.floaters or [REPOSITORY / "target/release/floaters"]
    results = []
    columns = ("updates_hz", "held_percent", "gap_worst_ms", "age_median_ms", "age_spread_ms", "uneven_p95_ms",
               "desktop_hz", "window_age_spread_ms", "render_worst_ms")
    print(f"{'scenario':11}{'refresh':8}{'build':>6}" + "".join(f"{c.replace('_ms', '').replace('_percent', '%'):>18}"
                                                                 for c in columns), flush=True)
    for scenario in arguments.scenarios.split(","):
        for refresh in ("fixed", "vrr") if arguments.refresh == "both" else (arguments.refresh,):
            for build, binary in enumerate(binaries):
                directory = artifacts / f"{scenario}-{refresh}-{build}"
                directory.mkdir(parents=True)
                result = run(binary.resolve(), directory, scenario, refresh == "vrr", arguments.seconds)
                results.append(dict(scenario=scenario, refresh=refresh, build=str(binary), **result))
                print(f"{scenario:11}{refresh:8}{build:>6}"
                      + "".join(f"{result[c]:18.2f}" if c in result else f"{'-':>18}" for c in columns), flush=True)
    (artifacts / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    print(f"artifacts: {artifacts}")


if __name__ == "__main__":
    main()
