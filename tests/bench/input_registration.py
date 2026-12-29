#!/usr/bin/env python3
"""Measure HID/input-to-app-registration latency across direct scanout, composited, multi-output stress, and XWayland."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from baseline_165hz import distribution, parse_kv_line, strip_ansi
from fullscreen_latency import RehearsalOutput, ZERO_COPY
from latency import REPOSITORY, Session

PROBE_TITLE = "Floaters input registration probe"
X11_TITLE = "Floaters X11 input probe"
STRESS_TITLE = "Floaters secondary stress"
KEY_A = 30
BTN_LEFT = 0x110


class InputSocket:
    """Headless input socket sending timestamped JSON events."""

    def __init__(self, path):
        self.connection = socket.socket(socket.AF_UNIX)
        self.connection.connect(str(path))

    def send(self, payload):
        now = time.monotonic_ns()
        if "sent_ns" in payload and payload["sent_ns"] is None:
            payload = payload | {"sent_ns": now}
        raw = json.dumps(payload).encode() + b"\n"
        injected_ns = time.monotonic_ns()
        self.connection.sendall(raw)
        return injected_ns

    def move(self, x, y):
        return self.send({"type": "motion", "x": x, "y": y, "sent_ns": None})

    def relative(self, dx, dy):
        return self.send({"type": "relative_motion", "dx": dx, "dy": dy, "sent_ns": None})

    def button(self, code, pressed):
        return self.send({"type": "button", "code": code, "pressed": pressed, "sent_ns": None})

    def key(self, code, pressed):
        return self.send({"type": "key", "code": code, "pressed": pressed, "sent_ns": None})

    def place_window(self, window, output, x, y, width, height):
        self.send({
            "type": "place_window",
            "window": window,
            "output": output,
            "x": x,
            "y": y,
            "width": width,
            "height": height,
        })

    def close(self):
        self.connection.close()


def sleep_until_ns(target_ns):
    while True:
        remaining = target_ns - time.monotonic_ns()
        if remaining <= 0:
            return
        if remaining > 400_000:
            time.sleep((remaining - 250_000) / 1e9)


def parse_compositor_metrics(log_text):
    """Collects latest rolling percentiles for input_dispatch and input_to_flush from --latency-trace."""
    metrics = {}
    for line in log_text.splitlines():
        if "latency samples" not in line:
            continue
        parsed = parse_kv_line(line)
        if not parsed:
            continue
        fields, _ = parsed
        name = fields.get("metric")
        if name in ("input_dispatch", "input_to_flush", "client_dispatch", "scene_cpu", "submit_cpu"):
            metrics.setdefault(name, []).append({
                "output": fields.get("output"),
                "median_us": int(fields["median_us"]),
                "p95_us": int(fields["p95_us"]),
                "p99_us": int(fields["p99_us"]),
                "worst_us": int(fields["worst_us"]),
            })
    return metrics


def find_x11_display(log_path):
    text = strip_ansi(log_path.read_text(errors="replace"))
    match = re.search(r'Xwayland ready.*display=(:\d+)|display=(:\d+).*Xwayland ready', text)
    if not match:
        return None
    return match.group(1) or match.group(2)


class Runner:
    def __init__(self, session, binaries, args, metadata):
        self.session = session
        self.binaries = binaries
        self.args = args
        self.metadata = metadata
        self.input = None
        self.x11_display = None
        self.results = {}
        self.raw_samples = {}

    def start(self):
        session = self.session
        ipc = session.runtime / f"{session.display}.floaters-ipc"
        home = session.runtime / "home"
        input_socket = session.runtime / "input"
        floaters = self.args.floaters or (self.binaries / "floaters")
        cmd = [
            str(floaters),
            "--backend", "headless",
            "--headless-output", "1920x1080@165;vrr;direct-scanout",
            "--headless-output", "1920x1080@165;cursor-plane",
            "--shell",
            "--socket", session.display,
            "--test-input",
            "--input-socket", str(input_socket),
            "--config", str(home / "config.toml"),
            "--latency-trace",
        ]
        if self.args.no_realtime:
            cmd.append("--no-realtime")
        if self.args.no_xwayland:
            cmd.append("--no-xwayland")
        session.launch(
            "compositor",
            cmd,
            {"XDG_CONFIG_HOME": str(home / "config"), "XDG_STATE_HOME": str(home / "state")},
        )
        session.wait(ipc.exists, f"no Floaters IPC socket at {ipc}")
        RehearsalOutput(session, ipc).enable_vrr()
        self.input = InputSocket(
            session.wait(lambda: input_socket.exists() and input_socket, "input socket")
        )
        if not self.args.no_xwayland:
            log_path = session.artifacts / "compositor.log"
            try:
                self.x11_display = session.wait(
                    lambda: find_x11_display(log_path), "Xwayland display", timeout=10
                )
            except RuntimeError:
                self.x11_display = None
        for index in range(self.args.windows):
            session.launch(f"window-{index}", [str(self.binaries / "latency-probe")])
        session.wait(
            lambda: len(session.snapshot()["windows"]) == self.args.windows,
            "idle background windows",
        )
        self.metadata["outputs"] = session.snapshot()["outputs"]
        self.metadata["x11_display"] = self.x11_display

    def focus_center_primary(self):
        self.input.move(960.0, 540.0)

    def run_wayland_phase(self, phase, path, mode, count, rate_hz, active_frames=True):
        session = self.session
        session.phase = phase
        name = "probe-" + phase.replace("/", "-")
        cmd = [
            str(self.binaries / "latency-input"),
            "--path", path,
            "--mode", mode,
            "--output", "Headless-1",
            "--expect", str(count),
        ]
        if active_frames:
            cmd.append("--active-frames")
        # Place pointer at center of Headless-1 before launching so the fullscreen window
        # receives wl_pointer.enter (no stray wl_pointer.motion) once mapped.
        self.input.move(960.0, 540.0)
        session.settle(0.05)
        session.launch(name, cmd)
        probe = session.tail(name)

        def settled():
            snap = session.snapshot()
            win = next((w for w in snap["windows"] if w["title"] == PROBE_TITLE), None)
            return (
                win
                and win["placement"] == "fullscreen"
                and win["id"] == snap["focused"]
                and not snap["animating"]
            )

        session.wait(settled, f"{phase}: focused fullscreen probe", timeout=15)
        session.wait(
            lambda: any(e.get("event") == "ready" for e in probe.events),
            f"{phase}: probe ready (entered & constraint active)",
            timeout=15,
        )
        # Wait until presentation path (direct scanout vs composited) settles after animation/reallocation.
        want_zc = path == "direct"
        def path_settled():
            presented = [e for e in probe.events if e.get("event") == "presented"]
            return bool(presented) and (bool(presented[-1]["flags"] & ZERO_COPY) == want_zc)

        session.wait(path_settled, f"{phase}: presentation path={path} (zero_copy={want_zc})", timeout=10)

        session.settle(0.15)
        interval_ns = int(1_000_000_000 / rate_hz)
        injected = []
        next_at = time.monotonic_ns()
        for i in range(count):
            sleep_until_ns(next_at)
            if mode in ("relative", "locked", "confined"):
                dx = 2.0 if (i % 2 == 0) else -2.0
                ts = self.input.relative(dx, 0.0)
            elif mode == "button":
                ts = self.input.button(BTN_LEFT, i % 2 == 0)
            elif mode == "key":
                ts = self.input.key(KEY_A, i % 2 == 0)
            else:
                raise ValueError(mode)
            injected.append(ts)
            next_at += interval_ns

        samples_event = session.wait(
            lambda: next((e for e in probe.events if e.get("event") == "samples"), None),
            f"{phase}: {count} received samples",
            timeout=15,
        )
        received = samples_event["timestamps_ns"]
        session.stop(name)
        if len(received) != len(injected):
            raise RuntimeError(f"{phase}: expected {len(injected)} samples, got {len(received)}")
        latencies_ms = []
        for inj, rec in zip(injected, received):
            if rec < inj:
                raise RuntimeError(f"{phase}: clock inversion rec={rec} < inj={inj}")
            latencies_ms.append((rec - inj) / 1e6)
        dist = distribution(latencies_ms)
        self.results[phase] = {
            "count": len(latencies_ms),
            "path": path,
            "mode": mode,
            "rate_hz": rate_hz,
            "zero_copy_verified": True,
            "input_to_client_ms": dist,
        }
        self.raw_samples[phase] = latencies_ms
        print(
            f"{phase:<28} n={len(latencies_ms):>4}  "
            f"med={dist['median']:.3f}ms  p95={dist['p95']:.3f}ms  "
            f"p99={dist['p99']:.3f}ms  worst={dist['worst']:.3f}ms",
            flush=True,
        )

    def run_xwayland_key_phase(self, phase, count, rate_hz):
        if not self.x11_display:
            return
        session = self.session
        session.phase = phase
        name = "probe-" + phase.replace("/", "-")
        session.launch(
            name,
            [str(self.binaries / "latency-x11"), "--mode", "key", "--expect", str(count)],
            {"DISPLAY": self.x11_display},
        )
        probe = session.tail(name)

        def settled():
            snap = session.snapshot()
            win = next((w for w in snap["windows"] if w["title"] == X11_TITLE), None)
            return (
                win
                and win["id"] == snap["focused"]
                and not snap["animating"]
                and any(e.get("event") == "ready" for e in probe.events)
            )

        session.wait(settled, f"{phase}: X11 window ready & focused", timeout=15)
        self.input.move(960.0, 540.0)
        session.settle(0.15)
        interval_ns = int(1_000_000_000 / rate_hz)
        injected = []
        next_at = time.monotonic_ns()
        for i in range(count):
            sleep_until_ns(next_at)
            injected.append(self.input.key(KEY_A, i % 2 == 0))
            next_at += interval_ns
        samples_event = session.wait(
            lambda: next((e for e in probe.events if e.get("event") == "samples"), None),
            f"{phase}: {count} X11 key samples",
            timeout=15,
        )
        received = samples_event["timestamps_ns"]
        session.stop(name)
        if len(received) != len(injected):
            raise RuntimeError(f"{phase}: expected {len(injected)} X11 keys, got {len(received)}")
        latencies_ms = [(rec - inj) / 1e6 for inj, rec in zip(injected, received)]
        dist = distribution(latencies_ms)
        self.results[phase] = {
            "count": len(latencies_ms),
            "path": "xwayland",
            "mode": "key",
            "rate_hz": rate_hz,
            "input_to_client_ms": dist,
        }
        self.raw_samples[phase] = latencies_ms
        print(
            f"{phase:<28} n={len(latencies_ms):>4}  "
            f"med={dist['median']:.3f}ms  p95={dist['p95']:.3f}ms  "
            f"p99={dist['p99']:.3f}ms  worst={dist['worst']:.3f}ms",
            flush=True,
        )

    def run_xwayland_motion_phase(self, phase, count):
        if not self.x11_display:
            return
        session = self.session
        session.phase = phase
        name = "probe-" + phase.replace("/", "-")
        session.launch(
            name,
            [str(self.binaries / "latency-x11"), "--mode", "motion", "--expect", str(count)],
            {"DISPLAY": self.x11_display},
        )
        probe = session.tail(name)

        def settled():
            snap = session.snapshot()
            win = next((w for w in snap["windows"] if w["title"] == X11_TITLE), None)
            return (
                win
                and win["id"] == snap["focused"]
                and not snap["animating"]
                and any(e.get("event") == "ready" for e in probe.events)
            )

        session.wait(settled, f"{phase}: X11 motion window ready", timeout=15)
        self.input.move(500.0, 540.0)
        session.settle(0.15)
        latencies_ms = []
        for i in range(count):
            probe.events.clear()
            target_x = 600.0 if (i % 2 == 0) else 1200.0
            injected_ns = self.input.move(target_x, 540.0)
            ev = session.wait(
                lambda: next(
                    (
                        e
                        for e in probe.events
                        if e.get("event") == "motion" and e["received_ns"] >= injected_ns
                    ),
                    None,
                ),
                f"{phase}: X11 motion {i}",
                timeout=5,
            )
            latencies_ms.append((ev["received_ns"] - injected_ns) / 1e6)
            time.sleep(0.004)
        session.stop(name)
        dist = distribution(latencies_ms)
        self.results[phase] = {
            "count": len(latencies_ms),
            "path": "xwayland",
            "mode": "motion",
            "rate_hz": 250,
            "input_to_client_ms": dist,
        }
        self.raw_samples[phase] = latencies_ms
        print(
            f"{phase:<28} n={len(latencies_ms):>4}  "
            f"med={dist['median']:.3f}ms  p95={dist['p95']:.3f}ms  "
            f"p99={dist['p99']:.3f}ms  worst={dist['worst']:.3f}ms",
            flush=True,
        )

    def start_stress_on_secondary(self):
        session = self.session
        session.phase = "stress-setup"
        session.launch(
            "stress",
            [
                str(self.binaries / "latency-stress"),
                "--mode", "stress",
                "--title", STRESS_TITLE,
                "--width", "1920",
                "--height", "1080",
            ],
        )
        win = session.wait(
            lambda: next(
                (w for w in session.snapshot()["windows"] if w["title"] == STRESS_TITLE),
                None,
            ),
            "latency-stress window",
            timeout=20,
        )
        self.input.place_window(win["id"], 2, 1920, 0, 1920, 1080)
        session.settle(1.5)

    def run(self):
        n_stream = self.args.samples
        n_discrete = max(100, n_stream // 2)
        # Idle desktop phases: direct scanout & composited
        for path in ("direct", "composited"):
            self.run_wayland_phase(f"{path}/relative-1khz", path, "relative", n_stream, 1000)
            self.run_wayland_phase(f"{path}/locked-1khz", path, "locked", n_stream, 1000)
            self.run_wayland_phase(f"{path}/confined-1khz", path, "confined", n_stream, 1000)
            self.run_wayland_phase(f"{path}/button", path, "button", n_discrete, 500)
            self.run_wayland_phase(f"{path}/key", path, "key", n_discrete, 500)
        # XWayland idle
        self.run_xwayland_key_phase("xwayland/idle-key", n_discrete, 500)
        self.run_xwayland_motion_phase("xwayland/idle-motion", min(100, n_discrete))

        # Multi-output + CPU + GPU stress phases
        self.start_stress_on_secondary()
        self.run_wayland_phase("direct/multiout-stress", "direct", "locked", n_stream, 1000)
        self.run_wayland_phase("composited/multiout-stress", "composited", "locked", n_stream, 1000)
        self.run_wayland_phase("direct/key-stress", "direct", "key", n_discrete, 500)
        self.run_xwayland_key_phase("xwayland/stress-key", n_discrete, 500)
        self.run_xwayland_motion_phase("xwayland/stress-motion", min(100, n_discrete))

    def close(self):
        if self.input:
            self.input.close()


def render_table(summary, baseline=None):
    lines = []
    if baseline:
        lines.append(
            f"{'phase':<28} {'base med':>9} {'new med':>9} {'delta':>8}  "
            f"{'base p99':>9} {'new p99':>9} {'delta':>8}  "
            f"{'base max':>9} {'new max':>9}"
        )
        for phase, data in summary["phases"].items():
            cur = data["input_to_client_ms"]
            base = baseline.get("phases", {}).get(phase, {}).get("input_to_client_ms")
            if base:
                dm = ((cur["median"] - base["median"]) / base["median"] * 100.0) if base["median"] else 0.0
                dp = ((cur["p99"] - base["p99"]) / base["p99"] * 100.0) if base["p99"] else 0.0
                lines.append(
                    f"{phase:<28} {base['median']:>8.3f}ms {cur['median']:>8.3f}ms {dm:>+7.1f}%  "
                    f"{base['p99']:>8.3f}ms {cur['p99']:>8.3f}ms {dp:>+7.1f}%  "
                    f"{base['worst']:>8.3f}ms {cur['worst']:>8.3f}ms"
                )
            else:
                lines.append(
                    f"{phase:<28} {'-':>9} {cur['median']:>8.3f}ms {'-':>8}  "
                    f"{'-':>9} {cur['p99']:>8.3f}ms {'-':>8}  "
                    f"{'-':>9} {cur['worst']:>8.3f}ms"
                )
    else:
        lines.append(f"{'phase':<28} {'n':>5} {'median':>10} {'p95':>10} {'p99':>10} {'worst':>10}")
        for phase, data in summary["phases"].items():
            d = data["input_to_client_ms"]
            lines.append(
                f"{phase:<28} {data['count']:>5} {d['median']:>9.3f}ms {d['p95']:>9.3f}ms "
                f"{d['p99']:>9.3f}ms {d['worst']:>9.3f}ms"
            )
    return "\n".join(lines)


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=400, help="Events per 1 kHz stream phase")
    parser.add_argument("--windows", type=int, default=6, help="Idle background windows")
    parser.add_argument("--no-realtime", action="store_true", help="Pass --no-realtime to floaters")
    parser.add_argument("--no-xwayland", action="store_true", help="Skip XWayland phases")
    parser.add_argument("--floaters", type=Path, help="Alternate floaters binary path")
    parser.add_argument("--artifacts", type=Path, help="Output directory for artifacts")
    parser.add_argument("--compare", type=Path, help="Baseline summary.json to compare against")
    parser.add_argument("--validation", action="store_true")
    parser.add_argument("--debug", action="store_true")
    parser.add_argument("--timeout", type=float, default=3.0)
    args = parser.parse_args()
    args.mode = "headless"
    return parser, args


def main():
    parser, args = parse_arguments()
    binaries = REPOSITORY / "target" / ("debug" if args.debug else "release")
    required = ["floaters", "floaters-shell", "latency-input", "latency-x11", "latency-probe", "latency-stress"]
    if any(not (binaries / name).is_file() for name in required):
        parser.error("build first: cargo build --release --locked --workspace --bins")
    artifacts = (
        args.artifacts
        or REPOSITORY / ".notes" / "input-registration" / (time.strftime("%Y%m%d-%H%M%S") + f"-{os.getpid()}")
    ).resolve()
    artifacts.mkdir(parents=True, exist_ok=True)
    metadata = dict(
        revision=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPOSITORY, text=True).strip(),
        dirty=bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=REPOSITORY)),
        started_utc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        binary_sha256={},
    )
    for name in required:
        with (binaries / name).open("rb") as f:
            metadata["binary_sha256"][name] = hashlib.file_digest(f, "sha256").hexdigest()
    session = Session(artifacts, args)
    runner = Runner(session, binaries, args, metadata)
    error = None
    try:
        runner.start()
        runner.run()
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError, KeyboardInterrupt) as failure:
        error = str(failure) or type(failure).__name__
    finally:
        runner.close()
        session.close()

    comp_log = (artifacts / "compositor.log").read_text(errors="replace")
    comp_metrics = parse_compositor_metrics(comp_log)
    logs = "\n".join(path.read_text(errors="replace") for path in artifacts.glob("*.log"))
    metadata["diagnostic_errors"] = re.findall(r"[^\n]*(?:Validation Error|VUID-|panicked at)[^\n]*", logs)
    if metadata["diagnostic_errors"]:
        error = error or "validation errors or panic in captured logs"
    metadata["status"] = "failed" if error else "complete"
    metadata["error"] = error
    summary = {"phases": runner.results, "compositor_metrics": comp_metrics}
    (artifacts / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    (artifacts / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    (artifacts / "samples.json").write_text(json.dumps(runner.raw_samples) + "\n")

    baseline = json.loads(args.compare.read_text()) if args.compare else None
    if summary["phases"]:
        print("\n" + render_table(summary, baseline) + "\n")
    print(f"{metadata['status']}: {artifacts}", flush=True)
    if error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
