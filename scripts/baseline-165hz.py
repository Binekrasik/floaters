#!/usr/bin/env python3
"""Capture dual-1920x1080@165Hz compositor latency and stutter baselines under sustained CPU + GPU load."""
import argparse
from collections import Counter
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import random
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time

COLORS = [0xE83048, 0x28B8E8]
PROBE_TITLE = "Floaters latency probe"
PRIMARY_LIGHT_TITLE = "Floaters primary viewport"
PRIMARY_STRESS_TITLE = "Floaters primary stress"
SECONDARY_TITLE = "Floaters secondary viewport"
TARGET_HZ = 165.0
TARGET_INTERVAL_MS = 1000.0 / TARGET_HZ
ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
KV_RE = re.compile(r"([a-zA-Z0-9_]+)=([^\s]+)")


def strip_ansi(text):
    return ANSI_RE.sub("", text)


def percentile(values, quantile):
    if not values:
        return None
    ordered = sorted(values)
    return ordered[max(0, math.ceil(len(ordered) * quantile) - 1)]


def distribution(values):
    if not values:
        return {k: None for k in ("median", "p95", "p99", "p99_9", "worst", "mean", "stddev")}
    return {
        "median": percentile(values, 0.50),
        "p95": percentile(values, 0.95),
        "p99": percentile(values, 0.99),
        "p99_9": percentile(values, 0.999),
        "worst": percentile(values, 1.0),
        "mean": statistics.fmean(values),
        "stddev": statistics.pstdev(values) if len(values) > 1 else 0.0,
    }


def parse_kv_line(line):
    clean = strip_ansi(line).strip()
    if not clean:
        return None
    return {k: v.strip('"') for k, v in KV_RE.findall(clean)}, clean


def parse_frame_line(line):
    parsed = parse_kv_line(line)
    if not parsed:
        return None
    fields, clean = parsed
    if not clean.endswith(" frame") and " frame " not in clean and "latency: frame" not in clean:
        return None
    if "sample_at_us" not in fields or "output" not in fields:
        return None

    def opt_int(key):
        val = fields.get(key)
        if val is None or val == "None":
            return None
        return int(val)

    def opt_bool(key):
        return fields.get(key) == "true"

    sample_at_us = int(fields["sample_at_us"])
    flip_us = int(fields["flip_us"])
    return {
        "output": fields["output"],
        "kind": fields.get("kind", "desktop"),
        "sample_at_us": sample_at_us,
        "flip_at_us": sample_at_us + flip_us,
        "render_us": opt_int("render_us"),
        "gpu_us": opt_int("gpu_us"),
        "ready_us": opt_int("ready_us"),
        "commit_us": opt_int("commit_us"),
        "commit_cpu_us": opt_int("commit_cpu_us"),
        "flip_us": flip_us,
        "target_us": opt_int("target_us"),
        "missed": opt_bool("missed"),
        "fenced": opt_bool("fenced"),
        "overlap": opt_bool("overlap"),
        "cursor_moved": opt_bool("cursor_moved"),
        "cursor_interval_us": opt_int("cursor_interval_us"),
    }


def parse_pixel_line(line):
    parsed = parse_kv_line(line)
    if not parsed:
        return None
    fields, clean = parsed
    if "headless_pixel" not in clean or "pixel_rgb" not in fields:
        return None
    return {
        "event": "headless_pixel",
        "output": fields["output"],
        "submission_id": int(fields["submission_id"]),
        "rgb": int(fields["pixel_rgb"], 16),
        "gpu_ready_ns": int(fields["gpu_ready_ns"]),
        "presented_ns": int(fields["presented_ns"]),
        "wakeup_jitter_us": int(fields["wakeup_jitter_us"]),
    }


def match_response(events, token, injected_ns):
    return next(
        (
            event
            for event in events
            if event.get("event") == "committed"
            and event["token"] == token
            and event["received_ns"] >= injected_ns
        ),
        None,
    )


def match_presentation(events, response):
    return next(
        (
            event
            for event in events
            if event.get("event") in ("presented", "discarded")
            and event["received_ns"] == response["received_ns"]
            and event["commit_requested_ns"] == response["commit_requested_ns"]
        ),
        None,
    )


def match_pixel(pixel_events, token, commit_requested_ns, presented_ns=None):
    expected_rgb = COLORS[token]
    for event in pixel_events:
        if event["rgb"] != expected_rgb:
            continue
        if event["presented_ns"] < commit_requested_ns:
            continue
        if presented_ns is not None and event["presented_ns"] < presented_ns:
            continue
        return event
    return None


def finish_sample(row, response, presentation, pixel):
    if presentation.get("event") == "discarded":
        return row | {"status": "discarded", "response": response, "presentation": presentation}
    presented_ns = presentation["presented_ns"]
    gpu_ready_ns = pixel["gpu_ready_ns"] if pixel["gpu_ready_ns"] > 0 else pixel["presented_ns"]
    if not (
        row["injected_ns"]
        <= response["received_ns"]
        <= response["commit_requested_ns"]
        <= gpu_ready_ns
        <= pixel["presented_ns"]
    ):
        return row | {
            "status": "invalid_timestamps",
            "response": response,
            "presentation": presentation,
            "pixel": pixel,
        }
    end_ns = max(presented_ns, pixel["presented_ns"])
    return row | {
        "status": "ok",
        "response": response,
        "presentation": presentation,
        "pixel": pixel,
        "input_to_client_ms": (response["received_ns"] - row["injected_ns"]) / 1e6,
        "client_response_ms": (response["commit_requested_ns"] - response["received_ns"]) / 1e6,
        "commit_to_gpu_ready_ms": (gpu_ready_ns - response["commit_requested_ns"]) / 1e6,
        "input_to_gpu_ready_ms": (gpu_ready_ns - row["injected_ns"]) / 1e6,
        "gpu_ready_to_present_ms": (end_ns - gpu_ready_ns) / 1e6,
        "end_to_end_ms": (end_ns - row["injected_ns"]) / 1e6,
        "wakeup_jitter_ms": pixel["wakeup_jitter_us"] / 1e3,
    }


def summarize_frames(frames, phase_windows, refresh_hz=TARGET_HZ):
    target_ms = 1000.0 / refresh_hz
    result = {}
    for window in phase_windows:
        name = window["name"]
        start_us = window["start_ns"] / 1e3
        end_us = window["end_ns"] / 1e3
        duration_s = max((window["end_ns"] - window["start_ns"]) / 1e9, 1e-6)
        phase_frames = [f for f in frames if start_us <= f["flip_at_us"] <= end_us]
        outputs = sorted({f["output"] for f in phase_frames})
        per_output = {}
        for output in outputs:
            out_frames = sorted(
                (f for f in phase_frames if f["output"] == output),
                key=lambda f: f["flip_at_us"],
            )
            intervals = [
                (right["flip_at_us"] - left["flip_at_us"]) / 1e3
                for left, right in zip(out_frames, out_frames[1:])
                if right["flip_at_us"] > left["flip_at_us"]
            ]
            jitters = [abs(dt - target_ms) for dt in intervals]
            dropped_streaks = [max(0, round(dt / target_ms) - 1) for dt in intervals]
            missed_count = sum(1 for f in out_frames if f["missed"])
            per_output[output] = {
                "frames": len(out_frames),
                "effective_hz": len(out_frames) / duration_s,
                "missed_refreshes": missed_count,
                "missed_rate_percent": (100.0 * missed_count / len(out_frames)) if out_frames else 0.0,
                "stutter_gt_1_5x": sum(1 for dt in intervals if dt > target_ms * 1.5),
                "stutter_gt_2_5x": sum(1 for dt in intervals if dt > target_ms * 2.5),
                "stutter_gt_5x": sum(1 for dt in intervals if dt > target_ms * 5.0),
                "max_dropped_streak": max(dropped_streaks, default=0),
                "overlap_frames": sum(1 for f in out_frames if f["overlap"]),
                "fenced_commits": sum(1 for f in out_frames if f["fenced"]),
                "frame_interval_ms": distribution(intervals),
                "frame_jitter_ms": distribution(jitters),
                "render_ms": distribution([f["render_us"] / 1e3 for f in out_frames if f["render_us"] is not None]),
                "gpu_ms": distribution([f["gpu_us"] / 1e3 for f in out_frames if f["gpu_us"] is not None]),
                "ready_ms": distribution([f["ready_us"] / 1e3 for f in out_frames if f["ready_us"] is not None]),
                "commit_ms": distribution([f["commit_us"] / 1e3 for f in out_frames if f["commit_us"] is not None]),
                "flip_ms": distribution([f["flip_us"] / 1e3 for f in out_frames]),
                "cursor_interval_ms": distribution(
                    [f["cursor_interval_us"] / 1e3 for f in out_frames if f["cursor_interval_us"] is not None]
                ),
            }
        result[name] = per_output
    return result


class LineTail:
    def __init__(self, path, parser):
        self.file = path.open(errors="replace")
        self.parser = parser
        self.events = []

    def poll(self):
        while True:
            offset = self.file.tell()
            line = self.file.readline()
            if not line.endswith("\n"):
                self.file.seek(offset)
                return
            parsed = self.parser(line)
            if parsed is not None:
                self.events.append(parsed)

    def close(self):
        self.file.close()


class SystemTelemetry:
    def __init__(self):
        self.prev_cpu = self._read_cpu_stat()
        self.gpu_busy_files = sorted(Path("/sys/class/drm").glob("card[0-9]*/device/gpu_busy_percent"))
        self.vram_files = sorted(Path("/sys/class/drm").glob("card[0-9]*/device/mem_info_vram_used"))

    @staticmethod
    def _read_cpu_stat():
        try:
            first = Path("/proc/stat").read_text().splitlines()[0]
            parts = [int(x) for x in first.split()[1:]]
            idle = parts[3] + (parts[4] if len(parts) > 4 else 0)
            total = sum(parts)
            return idle, total
        except (OSError, ValueError, IndexError):
            return None

    def sample(self, phase):
        now = time.monotonic_ns()
        record = {"at_ns": now, "phase": phase}
        cur_cpu = self._read_cpu_stat()
        if cur_cpu and self.prev_cpu:
            d_idle = cur_cpu[0] - self.prev_cpu[0]
            d_total = cur_cpu[1] - self.prev_cpu[1]
            if d_total > 0:
                record["cpu_busy_percent"] = 100.0 * (1.0 - d_idle / d_total)
        self.prev_cpu = cur_cpu
        gpu = {}
        for path in self.gpu_busy_files:
            try:
                gpu[str(path)] = int(path.read_text().strip())
            except (OSError, ValueError):
                pass
        if gpu:
            record["gpu_busy_percent"] = gpu
        vram = {}
        for path in self.vram_files:
            try:
                vram[str(path)] = int(path.read_text().strip()) / (1024.0 * 1024.0)
            except (OSError, ValueError):
                pass
        if vram:
            record["vram_used_mib"] = vram
        return record


def start_private_bus(artifacts, runtime, env):
    """visual-smoke.py's private session bus, so the compositor's warden and activation environment
    never reach the real one."""
    spec = importlib.util.spec_from_file_location("visual_smoke", Path(__file__).with_name("visual-smoke.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.start_private_bus(artifacts, runtime, env)


class Session:
    def __init__(self, artifacts, args):
        self.artifacts = artifacts
        self.args = args
        self.processes = {}
        self.logs = []
        self.tails = []
        self.runtime = Path(tempfile.mkdtemp(prefix="fl-165-"))
        self.display = "wayland-floaters-baseline"
        self.input_socket_path = self.runtime / "input.sock"
        self.input_conn = None
        self.env = dict(
            os.environ,
            XDG_RUNTIME_DIR=str(self.runtime),
            WAYLAND_DISPLAY=self.display,
            RUST_LOG="info",
            NO_COLOR="1",
            VK_LOADER_LAYERS_DISABLE="~implicit~",
        )
        self.env.pop("WAYLAND_DEBUG", None)
        self.env.pop("XDG_ACTIVATION_TOKEN", None)
        self.env.pop("VK_INSTANCE_LAYERS", None)
        if args.validation:
            self.env["VK_INSTANCE_LAYERS"] = "VK_LAYER_KHRONOS_validation"
        # Stopped last, as close stops processes in reverse order.
        self.processes["bus"] = start_private_bus(artifacts, self.runtime, self.env)
        self.telemetry_reader = SystemTelemetry()
        self.telemetry = []
        self.next_telemetry_ns = 0
        self.phase = "setup"

    def launch(self, name, command):
        log = (self.artifacts / f"{name}.log").open("wb")
        self.logs.append(log)
        process = subprocess.Popen(
            command,
            env=self.env,
            stdout=log,
            stderr=log,
            start_new_session=True,
            stdin=subprocess.DEVNULL,
        )
        self.processes[name] = process
        return process

    def tail(self, name, parser):
        tail = LineTail(self.artifacts / f"{name}.log", parser)
        self.tails.append(tail)
        return tail

    def connect_input(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.args.timeout)
        sock.connect(str(self.input_socket_path))
        self.input_conn = sock

    def send_input(self, payload):
        raw = (json.dumps(payload) + "\n").encode()
        started_ns = time.monotonic_ns()
        self.input_conn.sendall(raw)
        sent_ns = time.monotonic_ns()
        return started_ns, sent_ns

    def send_motion(self, x, y):
        now_ns = time.monotonic_ns()
        raw = (json.dumps({"type": "motion", "x": x, "y": y, "sent_ns": now_ns}) + "\n").encode()
        started_ns = time.monotonic_ns()
        self.input_conn.sendall(raw)
        sent_ns = time.monotonic_ns()
        return started_ns, sent_ns

    def pump(self):
        for name, process in self.processes.items():
            if process.poll() is not None:
                raise RuntimeError(f"{name} exited with status {process.returncode}; see {name}.log")
        for tail in self.tails:
            tail.poll()
        now = time.monotonic_ns()
        if now >= self.next_telemetry_ns:
            self.telemetry.append(self.telemetry_reader.sample(self.phase))
            self.next_telemetry_ns = now + 100_000_000

    def wait(self, predicate, description, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.pump()
            value = predicate()
            if value:
                return value
            time.sleep(0.002)
        raise TimeoutError(description)

    def settle(self, seconds):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            self.pump()
            time.sleep(min(0.005, max(0.0, until - time.monotonic())))

    def request(self, command):
        payload = (json.dumps(dict(version=1, command=command)) + "\n").encode()
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(self.args.timeout)
            connection.connect(str(self.runtime / f"{self.display}.floaters-ipc"))
            connection.sendall(payload)
            chunks = bytearray()
            while chunk := connection.recv(65536):
                chunks.extend(chunk)
                if len(chunks) > 1_048_576:
                    raise RuntimeError("IPC response exceeds its bound")
        response = json.loads(chunks)
        if response["error"]:
            raise RuntimeError(response["error"])
        return response

    def snapshot(self):
        return self.request(dict(type="snapshot"))["snapshot"]

    def stop(self, name):
        process = self.processes.pop(name, None)
        if process is None:
            return
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)

    def close(self):
        if self.input_conn is not None:
            try:
                self.input_conn.close()
            except OSError:
                pass
            self.input_conn = None
        for name in reversed(list(self.processes)):
            self.stop(name)
        for tail in self.tails:
            tail.close()
        for log in self.logs:
            log.close()
        shutil.rmtree(self.runtime, ignore_errors=True)


def parse_stress_counts(log_text):
    matches = re.findall(
        r"stress_progress gfx_submitted=(\d+) gfx_completed=(\d+) "
        r"compute_submitted=(\d+) compute_completed=(\d+) "
        r"window_frames=(\d+) cpu_ops=(\d+)",
        log_text,
    )
    if not matches:
        return None
    last = matches[-1]
    return {
        "gfx_submitted": int(last[0]),
        "gfx_completed": int(last[1]),
        "compute_submitted": int(last[2]),
        "compute_completed": int(last[3]),
        "window_frames": int(last[4]),
        "cpu_ops": int(last[5]),
    }


def wait_window(session, title):
    return session.wait(
        lambda: next((w for w in session.snapshot()["windows"] if w["title"] == title), None),
        f"window {title!r} mapping",
    )


def place_window(session, window_id, output_id, x, y, width, height):
    session.send_input(
        {
            "type": "place_window",
            "window": window_id,
            "output": output_id,
            "x": x,
            "y": y,
            "width": width,
            "height": height,
        }
    )
    session.wait(
        lambda: next(
            (
                w
                for w in session.snapshot()["windows"]
                if w["id"] == window_id and w["geometry"][0] == x and w["geometry"][1] == y
            ),
            None,
        ),
        f"window {window_id} placement to ({x}, {y})",
    )


def run_probe_sample(session, probe_tail, pixel_tail, probe_geom, token, index, phase):
    session.pump()
    probe_tail.events.clear()
    pixel_tail.events.clear()
    gx, gy, _, _ = probe_geom
    position = (gx + (240.0 if token else 80.0), gy + 120.0)
    row = dict(index=index, phase=phase, token=token, target=list(position))
    started_ns, sent_ns = session.send_motion(*position)
    row.update(injected_ns=started_ns, sent_ns=sent_ns)
    deadline = started_ns / 1e9 + session.args.timeout
    response = None
    presentation = None
    while time.monotonic() < deadline:
        session.pump()
        if response is None:
            response = match_response(probe_tail.events, token, started_ns)
        if response is not None and presentation is None:
            presentation = match_presentation(probe_tail.events, response)
        if response is not None and presentation is not None:
            if presentation.get("event") == "discarded":
                return finish_sample(row, response, presentation, None)
            pixel = match_pixel(
                pixel_tail.events,
                token,
                response["commit_requested_ns"],
                presentation["presented_ns"],
            )
            if pixel is not None:
                return finish_sample(row, response, presentation, pixel)
        time.sleep(0.0005)
    status = "pixel_timeout" if presentation else ("presentation_timeout" if response else "input_timeout")
    return row | {"status": status, "response": response, "presentation": presentation}


def run_motion_sweep(session, seconds, rate_hz=1000):
    """Stream continuous simulated mouse motion across both 1920x1080 outputs."""
    start_ns = time.monotonic_ns()
    period_ns = int(1e9 / rate_hz)
    steps = max(1, int(seconds * rate_hz))
    sent = 0
    for step in range(steps):
        target_ns = start_ns + step * period_ns
        now = time.monotonic_ns()
        if target_ns > now:
            sleep_s = (target_ns - now) / 1e9
            if sleep_s > 0.0002:
                time.sleep(sleep_s)
        angle = step * 0.015
        # Alternate sweeps across both 1920x1080 outputs (x in 160..3680, y in 200..880).
        x = 1920.0 + 1600.0 * math.sin(angle)
        y = 540.0 + 300.0 * math.cos(angle * 1.3)
        session.send_motion(x, y)
        sent += 1
        if step % 25 == 0:
            session.pump()
    end_ns = time.monotonic_ns()
    return {"start_ns": start_ns, "end_ns": end_ns, "events_sent": sent}


def summarize_samples(rows, telemetry):
    phases = {}
    for phase in ("baseline", "load", "recovery"):
        samples = [row for row in rows if row["phase"] == phase]
        good = [row for row in samples if row["status"] == "ok"]
        phase_summary = {
            "attempted": len(samples),
            "successful": len(good),
            "statuses": dict(Counter(row["status"] for row in samples)),
        }
        for key in (
            "input_to_client_ms",
            "client_response_ms",
            "commit_to_gpu_ready_ms",
            "input_to_gpu_ready_ms",
            "gpu_ready_to_present_ms",
            "end_to_end_ms",
            "wakeup_jitter_ms",
        ):
            phase_summary[key] = distribution([row[key] for row in good])
        phase_tel = [t for t in telemetry if t["phase"] in (phase, f"{phase}-sweep")]
        cpu_vals = [t["cpu_busy_percent"] for t in phase_tel if "cpu_busy_percent" in t]
        phase_summary["cpu_busy_percent"] = distribution(cpu_vals)
        gpu_devices = sorted({d for t in phase_tel for d in t.get("gpu_busy_percent", {})})
        phase_summary["gpu_busy_percent"] = {
            dev: distribution(
                [t["gpu_busy_percent"][dev] for t in phase_tel if dev in t.get("gpu_busy_percent", {})]
            )
            for dev in gpu_devices
        }
        vram_devices = sorted({d for t in phase_tel for d in t.get("vram_used_mib", {})})
        phase_summary["vram_used_mib"] = {
            dev: distribution(
                [t["vram_used_mib"][dev] for t in phase_tel if dev in t.get("vram_used_mib", {})]
            )
            for dev in vram_devices
        }
        phases[phase] = phase_summary
    return phases


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--composition", choices=("adaptive", "compute", "graphics"), default="adaptive")
    parser.add_argument("--samples", type=int, default=200, help="Measured mouse probes per phase")
    parser.add_argument("--interval", type=float, default=0.02, help="Mean dwell between probes, seconds")
    parser.add_argument("--sweep-seconds", type=float, default=5.0, help="Continuous 1000Hz motion sweep per phase")
    parser.add_argument("--warmup", type=float, default=2.5, help="Phase warmup seconds")
    parser.add_argument("--timeout", type=float, default=4.0, help="Per-sample timeout seconds")
    parser.add_argument("--raster-draws", type=int, default=8)
    parser.add_argument("--raster-instances", type=int, default=16)
    parser.add_argument("--compute-groups", type=int, default=4096)
    parser.add_argument("--compute-passes", type=int, default=6)
    parser.add_argument("--cpu-threads", type=int, default=None)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--artifacts", type=Path, help="New directory; defaults to .notes/baseline-165hz/<timestamp>")
    parser.add_argument("--debug", action="store_true")
    parser.add_argument("--validation", action="store_true")
    args = parser.parse_args()

    repository = Path(__file__).resolve().parent.parent
    binaries = repository / "target" / ("debug" if args.debug else "release")
    required = [
        binaries / "floaters",
        binaries / "latency-probe",
        binaries / "examples" / "latency-stress",
    ]
    if any(not path.is_file() for path in required):
        parser.error("build first: cargo build --release --locked --workspace --bins --examples")

    artifacts = (
        args.artifacts
        or repository
        / ".notes"
        / "baseline-165hz"
        / (time.strftime("%Y%m%d-%H%M%S") + f"-{os.getpid()}-{args.composition}")
    ).resolve()
    artifacts.mkdir(parents=True, exist_ok=False)

    metadata = {
        "scenario": "dual_1920x1080_165hz_all_rounded_cpu_raster_compute",
        "composition": args.composition,
        "target_hz": TARGET_HZ,
        "arguments": vars(args) | {"artifacts": str(artifacts)},
        "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repository, text=True).strip(),
        "branch": subprocess.check_output(["git", "rev-parse", "--abbrev-ref", "HEAD"], cwd=repository, text=True).strip(),
        "dirty": bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=repository)),
        "clock": "CLOCK_MONOTONIC",
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "binary_sha256": {},
    }
    for path in required:
        with path.open("rb") as binary:
            metadata["binary_sha256"][path.name] = hashlib.file_digest(binary, "sha256").hexdigest()

    session = Session(artifacts, args)
    rows = []
    phase_windows = []
    sweep_windows = []
    status = "failed"
    error = None
    rng = random.Random(args.seed)

    try:
        session.launch(
            "compositor",
            [
                str(binaries / "floaters"),
                "--backend",
                "headless",
                "--headless-output",
                "1920x1080@165",
                "--headless-output",
                "1920x1080@165",
                "--composition",
                args.composition,
                "--socket",
                session.display,
                "--input-socket",
                str(session.input_socket_path),
                "--latency-trace",
                "--frame-trace",
                "--no-xwayland",
                "--safe-mode",
            ],
        )
        ipc_socket = session.runtime / f"{session.display}.floaters-ipc"
        session.wait(lambda: ipc_socket.exists() and session.input_socket_path.exists(), "headless sockets")
        session.connect_input()
        pixel_tail = session.tail("compositor", parse_pixel_line)
        metadata["outputs"] = session.snapshot()["outputs"]
        if len(metadata["outputs"]) != 2:
            raise RuntimeError(f"expected 2 simulated outputs, got {len(metadata['outputs'])}")

        # Secondary 1920x1080 active Vulkan viewport on Headless-2 across all phases.
        session.launch(
            "secondary",
            [
                str(binaries / "examples" / "latency-stress"),
                "--mode",
                "light",
                "--title",
                SECONDARY_TITLE,
                "--width",
                "1920",
                "--height",
                "1080",
            ],
        )
        secondary_win = wait_window(session, SECONDARY_TITLE)
        place_window(session, secondary_win["id"], 2, 1920, 0, 1920, 1080)

        # Primary 1920x1080 light viewport on Headless-1 for baseline phase.
        session.launch(
            "primary_light",
            [
                str(binaries / "examples" / "latency-stress"),
                "--mode",
                "light",
                "--title",
                PRIMARY_LIGHT_TITLE,
                "--width",
                "1920",
                "--height",
                "1080",
            ],
        )
        primary_win = wait_window(session, PRIMARY_LIGHT_TITLE)
        place_window(session, primary_win["id"], 1, 0, 0, 1920, 1080)

        # Latency probe placed on Headless-2 raised above the secondary viewport.
        session.launch("probe", [str(binaries / "latency-probe")])
        probe_tail = session.tail("probe", lambda line: json.loads(line) if line.startswith("{") else None)
        ready = session.wait(lambda: next((e for e in probe_tail.events if e["event"] == "ready"), None), "probe ready")
        if not ready["presentation"]:
            raise RuntimeError("headless backend must advertise wp_presentation")
        probe_win = wait_window(session, PROBE_TITLE)
        place_window(session, probe_win["id"], 2, 1968, 64, 320, 240)
        session.request(dict(type="action", action="activate", window=probe_win["id"]))
        session.wait(lambda: not session.snapshot()["animating"], "initial animations")
        probe_win = next(w for w in session.snapshot()["windows"] if w["id"] == probe_win["id"])
        probe_geom = probe_win["geometry"]
        probe_local_x = probe_geom[0] - 1920 + 24
        probe_local_y = probe_geom[1] + 80
        session.send_input(
            {"type": "pixel_probe", "output": "Headless-2", "x": probe_local_x, "y": probe_local_y}
        )
        session.settle(0.3)

        # Preflight priming sample to verify full input -> client -> GPU -> pixel-readback chain.
        token = 1 - next(e["token"] for e in reversed(probe_tail.events) if e["event"] == "committed")
        priming = run_probe_sample(session, probe_tail, pixel_tail, probe_geom, token, -1, "priming")
        metadata["priming"] = priming
        if priming["status"] != "ok":
            raise RuntimeError(f"preflight pixel-verified probe failed: {priming['status']}")

        with (artifacts / "samples.jsonl").open("w") as raw:
            for phase in ("baseline", "load", "recovery"):
                session.phase = f"{phase}-setup"
                if phase == "load":
                    session.stop("primary_light")
                    stress_cmd = [
                        str(binaries / "examples" / "latency-stress"),
                        "--mode",
                        "stress",
                        "--title",
                        PRIMARY_STRESS_TITLE,
                        "--width",
                        "1920",
                        "--height",
                        "1080",
                        "--raster-draws",
                        str(args.raster_draws),
                        "--raster-instances",
                        str(args.raster_instances),
                        "--compute-groups",
                        str(args.compute_groups),
                        "--compute-passes",
                        str(args.compute_passes),
                    ]
                    if args.cpu_threads is not None:
                        stress_cmd.extend(["--cpu-threads", str(args.cpu_threads)])
                    metadata["stress_command"] = stress_cmd
                    session.launch("stress", stress_cmd)
                    session.wait(
                        lambda: "stress_ready mode=stress" in (artifacts / "stress.log").read_text(errors="replace"),
                        "stress workload initialization",
                        timeout=20,
                    )
                    stress_win = wait_window(session, PRIMARY_STRESS_TITLE)
                    place_window(session, stress_win["id"], 1, 0, 0, 1920, 1080)
                    session.request(dict(type="action", action="activate", window=probe_win["id"]))
                    session.wait(lambda: not session.snapshot()["animating"], "load phase animations")
                    session.settle(args.warmup)
                    metadata["stress_counts_before"] = parse_stress_counts(
                        (artifacts / "stress.log").read_text(errors="replace")
                    )
                elif phase == "recovery":
                    stress_log = (artifacts / "stress.log").read_text(errors="replace")
                    before = metadata.get("stress_counts_before") or {}
                    after = parse_stress_counts(stress_log) or {}
                    metadata["stress_counts_after"] = after
                    for key in ("gfx_completed", "compute_completed", "window_frames", "cpu_ops"):
                        if after.get(key, 0) <= before.get(key, 0):
                            raise RuntimeError(f"stress workload stalled on {key}: before={before} after={after}")
                    session.stop("stress")
                    session.launch(
                        "primary_recovery",
                        [
                            str(binaries / "examples" / "latency-stress"),
                            "--mode",
                            "light",
                            "--title",
                            PRIMARY_LIGHT_TITLE,
                            "--width",
                            "1920",
                            "--height",
                            "1080",
                        ],
                    )
                    rec_win = wait_window(session, PRIMARY_LIGHT_TITLE)
                    place_window(session, rec_win["id"], 1, 0, 0, 1920, 1080)
                    session.request(dict(type="action", action="activate", window=probe_win["id"]))
                    session.wait(lambda: not session.snapshot()["animating"], "recovery animations")
                    session.settle(args.warmup)
                else:
                    session.settle(args.warmup)

                # Sub-phase A: End-to-end input-to-rendered-pixel latency trials.
                session.phase = phase
                phase_start_ns = time.monotonic_ns()
                for index in range(args.samples):
                    session.settle(args.interval * rng.uniform(0.5, 1.5))
                    token = 1 - token
                    row = run_probe_sample(session, probe_tail, pixel_tail, probe_geom, token, index, phase)
                    rows.append(row)
                    raw.write(json.dumps(row) + "\n")
                    raw.flush()
                    if row["status"] != "ok":
                        raise RuntimeError(f"sample {index} in {phase} failed: {row['status']}")
                phase_end_ns = time.monotonic_ns()
                phase_windows.append({"name": phase, "start_ns": phase_start_ns, "end_ns": phase_end_ns})

                # Sub-phase B: Continuous 1000Hz motion sweep across both 1920x1080 screens.
                if args.sweep_seconds > 0:
                    session.phase = f"{phase}-sweep"
                    sweep_info = run_motion_sweep(session, args.sweep_seconds, rate_hz=1000)
                    sweep_windows.append({"name": f"{phase}_sweep", **sweep_info})
                    # Re-focus probe and re-sync token cleanly after sweep.
                    session.request(dict(type="action", action="activate", window=probe_win["id"]))
                    session.settle(0.2)
                    committed = [e["token"] for e in probe_tail.events if e.get("event") == "committed"]
                    if committed:
                        token = committed[-1]

                ok_count = sum(1 for r in rows if r["phase"] == phase and r["status"] == "ok")
                print(f"{phase}: {ok_count}/{args.samples} pixel-verified responses", flush=True)

        status = "complete" if all(r["status"] == "ok" for r in rows) else "complete_with_missing_responses"
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError, KeyboardInterrupt) as failure:
        error = str(failure) or type(failure).__name__
    finally:
        session.close()
        metadata.update(
            status=status,
            error=error,
            phases=phase_windows,
            sweeps=sweep_windows,
        )
        compositor_log = (artifacts / "compositor.log").read_text(errors="replace")
        comp_clean = strip_ansi(compositor_log)
        metadata["compositor_priority"] = re.findall(
            r"[^\n]*(?:GPU priority|GPU scheduling|CPU scheduling|CPU priority|composition queue|adaptive composition switched lanes|simulated headless output ready)[^\n]*",
            comp_clean,
        )
        all_logs = "\n".join(path.read_text(errors="replace") for path in artifacts.glob("*.log"))
        metadata["diagnostic_errors"] = re.findall(
            r"[^\n]*(?:Validation Error|VUID-|panicked at)[^\n]*", all_logs
        )
        if metadata["diagnostic_errors"]:
            metadata["status"] = "failed"
            metadata["error"] = "validation errors or panic in captured logs"

        frames = []
        for line in compositor_log.splitlines():
            frame = parse_frame_line(line)
            if frame is not None:
                frames.append(frame)

        (artifacts / "frames.jsonl").write_text("".join(json.dumps(f) + "\n" for f in frames))
        (artifacts / "telemetry.jsonl").write_text(
            "".join(json.dumps(t) + "\n" for t in session.telemetry)
        )
        summary = {
            "latency": summarize_samples(rows, session.telemetry),
            "frames": summarize_frames(frames, phase_windows + sweep_windows, TARGET_HZ),
        }
        (artifacts / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
        (artifacts / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")

    print(f"{metadata['status']}: {artifacts}", flush=True)
    if metadata["error"]:
        print(metadata["error"], file=sys.stderr)
    return 0 if metadata["status"] == "complete" else 1


if __name__ == "__main__":
    sys.exit(main())
