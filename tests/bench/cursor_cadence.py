#!/usr/bin/env python3
"""Measure how evenly a headless output with a simulated cursor plane shows a steadily moving pointer.

A pointer moves at constant speed with the polling rate of `--rate`, and every flip in the frame trace names the position it showed. The age
of a position is the time from its injection to its refresh. Even motion needs a new position on every refresh, all
of them equally old. `rate_hz` is the polling rate that was reached, `loop_cpu%` the event loop's share of a core, and
`rt` whether the loop still had real-time priority at the end."""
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
    pauses: bool = False
    """The pointer rests between short movements, which lets the CPU fall asleep."""
    hover: bool = False
    """A window under the pointer, which gets every motion."""
    software: bool = False
    """No cursor plane, so every cursor position is composited."""


class Display(NamedTuple):
    hz: int
    commit_deadline: int
    """How long before a refresh the simulated hardware stops taking a commit, in microseconds."""

    @property
    def interval_ms(self):
        return 1000 / self.hz


SCENARIOS = {
    "idle": Scenario(),
    "pauses": Scenario(pauses=True),
    "software": Scenario(software=True),
    "hover": Scenario(hover=True),
    "client": Scenario(client=True),
    "drag": Scenario(drag=True),
    "dual": Scenario(second=True),
    "dual-drag": Scenario(drag=True, second=True),
    "game": Scenario(gpu="game"),
    "game-cpu": Scenario(gpu="game", cpu=True),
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
    libc = ctypes.CDLL(None)
    libc.syscall(314, 0, ctypes.byref(attributes), 0)
    # The default 50 us of timer slack is a large part of an 8000 Hz mouse's 125 us.
    libc.prctl(29, 1, 0, 0, 0)


class Pointer:
    """Moves at `SPEED` between two columns. Each position's row names its injection."""

    ROW = 300.0
    STEP = 1 / 1024
    MOVE, REST = 0.35, 0.4

    def __init__(self, path, rate, pauses):
        self.rate = rate
        self.pauses = pauses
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
            if not self.pauses or elapsed % (self.MOVE + self.REST) < self.MOVE:
                self.move(elapsed)
            step += 1
            time.sleep(max(0.0, start + step / self.rate - time.monotonic()))

    def rate_reached(self):
        """How often the pointer moved while it moved, and how late its latest 1% of moves were in ms."""
        gaps = [(b - a) / 1e6 for a, b in zip(self.times[1:], self.times[2:]) if b - a < self.REST * 5e8]
        return 1e3 / statistics.mean(gaps), percentile(gaps, 0.99) - 1e3 / self.rate

    def next_after(self, injected_ms):
        """When the first position after the one injected at `injected_ms` was."""
        return self.times[bisect.bisect_right(self.times, round(injected_ms * 1e6) + 1000)] / 1e6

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


def summarize(flips, pointer, start, end, interval_ms):
    shown = []
    for flip, _, _, row, _ in flips:
        injected = pointer.injected_ms(row) if row is not None and start <= flip <= end else None
        if injected is not None and (not shown or injected != shown[-1][1]):
            shown.append((flip, injected))
    desktop = [(flip, sampled, render) for flip, kind, sampled, _, render in flips
               if kind == "desktop" and start <= flip <= end]
    if len(shown) < 10:
        return {"updates": len(shown)}
    # A refresh without a new position only counts if a movement was waiting for longer than a refresh by then: a
    # resting mouse, or one slower than the display, has nothing to show.
    moving = [(a, b) for a, b in zip(shown, shown[1:])
              if b[0] - a[0] <= 1.5 * interval_ms or b[0] - pointer.next_after(a[1]) > 1.5 * interval_ms + 2]
    gaps = [b[0] - a[0] for a, b in moving]
    ages = [flip - injected for flip, injected in shown]
    # How far each step on screen is from the distance the pointer covered since the previous refresh.
    steps = [abs((b[1] - a[1]) - (b[0] - a[0])) for a, b in moving]
    result = {
        "updates_hz": len(shown) / ((end - start) / 1e3),
        "held_percent": 100 * sum(gap > 1.5 * interval_ms for gap in gaps) / len(gaps),
        "gap_worst_ms": max(gaps),
        "age_median_ms": statistics.median(ages),
        "age_worst_ms": max(ages),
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


def cpu_seconds(thread):
    fields = Path(f"/proc/{thread}/task/{thread}/stat").read_text().rpartition(")")[2].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def run(floaters, artifacts, scenario, vrr, seconds, rate, display):
    drag, gpu, cpu, client, second, pauses, hover, software = SCENARIOS[scenario]
    plane = "" if software else ";cursor-plane"
    deadline = f";commit-deadline={display.commit_deadline}" if display.commit_deadline else ""
    tools = REPOSITORY / "target/release"
    socket_path = Path(tempfile.mkdtemp(prefix="fc-", dir=f"/run/user/{os.getuid()}")) / "input"
    session = Compositor(floaters.parent, artifacts, ("--input-socket", str(socket_path), "--frame-trace"),
                         outputs=[f"1920x1080@{display.hz};vrr{plane}{deadline}"]
                         + [f"1920x1080@{SECOND_HZ};cursor-plane"] * second, env={"NO_COLOR": "1", **REALTIMEKIT})
    burners = []
    try:
        if vrr:
            enable_vrr(session)
        pointer = Pointer(session.wait_for(lambda: socket_path.exists() and socket_path, "input socket"),
                          rate, pauses)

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
        if hover:
            window("test-window", [], (200, 200, 1400, 500))
        session.wait_for(lambda: not session.snapshot()["animating"], "animations")
        if cpu:
            burners = [burn(os.cpu_count() * 3 // 2)]
        pointer.move(0.0)
        if drag:
            pointer.send({"type": "key", "code": KEY_LEFTMETA, "pressed": True})
            pointer.send({"type": "button", "code": 0x110, "pressed": True})
        sweep = threading.Thread(target=pointer.sweep, args=(seconds + 0.5,))
        started = time.monotonic_ns() / 1e6
        cpu_before = cpu_seconds(session.process.pid)
        sweep.start()
        sweep.join()
        loop_cpu = 100 * (cpu_seconds(session.process.pid) - cpu_before) / (seconds + 0.5)
        realtime = os.sched_getscheduler(session.process.pid) & ~os.SCHED_RESET_ON_FORK == os.SCHED_RR
        if drag:
            pointer.send({"type": "button", "code": 0x110, "pressed": False})
            pointer.send({"type": "key", "code": KEY_LEFTMETA, "pressed": False})
        time.sleep(0.1)
        log = (artifacts / "floaters.log").read_text(errors="replace")
        reached, late = pointer.rate_reached()
        return {"rate_hz": reached, "rate_late_ms": late, "loop_cpu_percent": loop_cpu, "rt": realtime} | summarize(
            list(frames(log, outputs[0]["name"])), pointer, started + 500, started + 500 + seconds * 1000,
            display.interval_ms)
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
    parser.add_argument("--rate", type=int, default=1000, help="Polling rate of the mouse in Hz")
    parser.add_argument("--hz", type=int, default=165, help="Refresh rate of the measured output")
    parser.add_argument("--commit-deadline", type=int, default=0,
                        help="Microseconds before a refresh when the simulated hardware stops taking commits")
    parser.add_argument("--artifacts", type=Path, help="New directory; defaults to a temporary one")
    arguments = parser.parse_args()
    artifacts = arguments.artifacts or Path(tempfile.mkdtemp(prefix="floaters-cadence-"))
    binaries = arguments.floaters or [REPOSITORY / "target/release/floaters"]
    display = Display(arguments.hz, arguments.commit_deadline)
    results = []
    columns = ("rate_hz", "rate_late_ms", "loop_cpu_percent", "rt", "updates_hz", "held_percent", "gap_worst_ms",
               "age_median_ms", "age_worst_ms", "age_spread_ms", "uneven_p95_ms", "desktop_hz", "window_age_spread_ms",
               "render_worst_ms")
    print(f"{'scenario':11}{'refresh':8}{'build':>6}" + "".join(f"{c.replace('_ms', '').replace('_percent', '%'):>18}"
                                                                 for c in columns), flush=True)
    for scenario in arguments.scenarios.split(","):
        for refresh in ("fixed", "vrr") if arguments.refresh == "both" else (arguments.refresh,):
            for build, binary in enumerate(binaries):
                directory = artifacts / f"{scenario}-{refresh}-{build}"
                directory.mkdir(parents=True)
                result = run(binary.resolve(), directory, scenario, refresh == "vrr", arguments.seconds,
                             arguments.rate, display)
                results.append(dict(scenario=scenario, refresh=refresh, build=str(binary), **result))
                print(f"{scenario:11}{refresh:8}{build:>6}"
                      + "".join(f"{result[c]:18.2f}" if c in result else f"{'-':>18}" for c in columns), flush=True)
    (artifacts / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    print(f"artifacts: {artifacts}")


if __name__ == "__main__":
    main()
