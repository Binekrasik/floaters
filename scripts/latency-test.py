#!/usr/bin/env python3
"""Measure injected mouse motion to changed output pixels or native presentation feedback."""
import argparse
from collections import Counter
import fcntl
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import random
import re
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

COLORS = [0xE83048, 0x28B8E8]
PROBE_TITLE = "Floaters latency probe"


def percentile(values, quantile):
    if not values:
        return None
    return sorted(values)[max(0, math.ceil(len(values) * quantile) - 1)]


def distribution(values):
    return {name: percentile(values, quantile) for name, quantile in
            [("median", .5), ("p95", .95), ("p99", .99), ("worst", 1)]}


def match_response(events, token, injected_ns):
    return next((event for event in events if event.get("event") == "committed"
                 and event["token"] == token and event["received_ns"] >= injected_ns), None)


def match_endpoint(mode, events, response):
    if mode == "headless":
        return next((event for event in events if event.get("event") == "pixel"
                     and event["rgb"] == COLORS[response["token"]]
                     and event["observed_ns"] >= response["commit_requested_ns"]), None)
    return next((event for event in events if event.get("event") in ("presented", "discarded")
                 and event["received_ns"] == response["received_ns"]
                 and event["commit_requested_ns"] == response["commit_requested_ns"]), None)


def finish_sample(row, response, endpoint, mode):
    if endpoint.get("event") == "discarded":
        return row | {"status": "discarded", "response": response, "endpoint": endpoint}
    end_ns = endpoint["observed_ns" if mode == "headless" else "presented_ns"]
    if not row["injected_ns"] <= response["received_ns"] <= response["commit_requested_ns"] <= end_ns:
        return row | {"status": "invalid_timestamps", "response": response, "endpoint": endpoint}
    if mode == "native" and endpoint["flags"] & 6 != 6:
        return row | {"status": "no_hardware_timestamp", "response": response, "endpoint": endpoint}
    return row | {"status": "ok", "response": response, "endpoint": endpoint,
                  "input_to_client_ms": (response["received_ns"] - row["injected_ns"]) / 1e6,
                  "client_response_ms": (response["commit_requested_ns"] - response["received_ns"]) / 1e6,
                  "end_to_end_ms": (end_ns - row["injected_ns"]) / 1e6}


class JsonTail:
    def __init__(self, path):
        self.file = path.open()
        self.events = []

    def poll(self):
        while True:
            offset = self.file.tell()
            line = self.file.readline()
            if not line.endswith("\n"):
                self.file.seek(offset)
                return
            if line.startswith("{"):
                self.events.append(json.loads(line))

    def close(self):
        self.file.close()


def start_private_bus(artifacts, runtime, env):
    """visual-smoke.py's private session bus, so the compositor's warden and activation environment
    never reach the real one."""
    spec = importlib.util.spec_from_file_location("visual_smoke", Path(__file__).with_name("visual-smoke.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.start_private_bus(artifacts, runtime, env)


class Session:
    def __init__(self, repository, artifacts, args):
        self.repository = repository
        self.artifacts = artifacts
        self.args = args
        self.processes = {}
        self.logs = []
        self.tails = []
        self.owns_runtime = args.mode == "headless"
        self.runtime = Path(tempfile.mkdtemp(prefix="fl-lat-")) if self.owns_runtime else Path(os.environ["XDG_RUNTIME_DIR"])
        self.display = "wayland-floaters-latency" if self.owns_runtime else args.socket
        self.env = dict(os.environ, XDG_RUNTIME_DIR=str(self.runtime), WAYLAND_DISPLAY=self.display,
                        RUST_LOG="info", VK_LOADER_LAYERS_DISABLE="~implicit~")
        self.env.pop("WAYLAND_DEBUG", None)
        self.env.pop("XDG_ACTIVATION_TOKEN", None)
        self.env.pop("VK_INSTANCE_LAYERS", None)
        if args.validation:
            self.env["VK_INSTANCE_LAYERS"] = "VK_LAYER_KHRONOS_validation"
        if self.owns_runtime:
            # Stopped last, as close stops processes in reverse order. A live run joins the user's
            # own session and its bus.
            self.processes["bus"] = start_private_bus(artifacts, self.runtime, self.env)
        self.gpu_files = list(Path("/sys/class/drm").glob("card[0-9]*/device/gpu_busy_percent"))
        self.telemetry = []
        self.next_telemetry_ns = 0
        self.phase = "setup"

    def launch(self, name, command, extra_env=None, controlled=False):
        log = (self.artifacts / f"{name}.log").open("wb")
        self.logs.append(log)
        process = subprocess.Popen(command, env=self.env | (extra_env or {}), stdout=log,
                                   stderr=log, start_new_session=True,
                                   stdin=subprocess.PIPE if controlled else subprocess.DEVNULL)
        self.processes[name] = process
        return process

    def observe(self, token):
        if self.owns_runtime and self.args.capture == "on-demand":
            commands = self.processes["observer"].stdin
            commands.write(struct.pack("<I", COLORS[token]))
            commands.flush()

    def tail(self, name):
        tail = JsonTail(self.artifacts / f"{name}.log")
        self.tails.append(tail)
        return tail

    def pump(self):
        for name, process in self.processes.items():
            if process.poll() is not None:
                raise RuntimeError(f"{name} exited with status {process.returncode}; see {name}.log")
        for tail in self.tails:
            tail.poll()
        now = time.monotonic_ns()
        if now >= self.next_telemetry_ns:
            for path in self.gpu_files:
                try:
                    busy = int(path.read_text())
                except (OSError, ValueError):
                    continue
                self.telemetry.append(dict(at_ns=now, phase=self.phase, device=str(path), busy_percent=busy))
            self.next_telemetry_ns = now + 100_000_000

    def wait(self, predicate, description, timeout=10):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.pump()
            value = predicate()
            if value:
                return value
            time.sleep(.002)
        raise TimeoutError(description)

    def settle(self, seconds):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            self.pump()
            time.sleep(min(.01, max(0, until - time.monotonic())))

    def request(self, command, injected=False):
        payload = (json.dumps(dict(version=1, command=command)) + "\n").encode()
        with socket.socket(socket.AF_UNIX) as connection:
            connection.settimeout(self.args.timeout)
            connection.connect(str(self.runtime / f"{self.display}.floaters-ipc"))
            started_ns = time.monotonic_ns()
            connection.sendall(payload)
            sent_ns = time.monotonic_ns()
            chunks = bytearray()
            while chunk := connection.recv(65536):
                chunks.extend(chunk)
                if len(chunks) > 1_048_576:
                    raise RuntimeError("IPC response exceeds its bound")
        response = json.loads(chunks)
        if response["error"]:
            raise RuntimeError(response["error"])
        if injected:
            return started_ns, sent_ns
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
        if process.stdin:
            process.stdin.close()

    def close(self):
        for name in reversed(list(self.processes)):
            self.stop(name)
        for tail in self.tails:
            tail.close()
        for log in self.logs:
            log.close()
        if self.owns_runtime:
            shutil.rmtree(self.runtime)


class VirtualMouse:
    def __init__(self, seat):
        self.fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK | os.O_CLOEXEC)
        self.created = False
        try:
            for event_type in (1, 3):
                fcntl.ioctl(self.fd, 0x40045564, event_type)
            for button in (272, 273):
                fcntl.ioctl(self.fd, 0x40045565, button)
            for axis in (0, 1):
                fcntl.ioctl(self.fd, 0x40045567, axis)
            maximum = [65535, 65535] + [0] * 62
            descriptor = struct.pack("=80sHHHHI256i", b"Floaters latency probe", 3, 0x1234, 0x5678, 1, 0,
                                     *(maximum + [0] * 192))
            if os.write(self.fd, descriptor) != len(descriptor):
                raise RuntimeError("incomplete uinput device descriptor")
            fcntl.ioctl(self.fd, 0x5501)
            self.created = True
            sysname = bytearray(128)
            fcntl.ioctl(self.fd, (2 << 30) | (128 << 16) | (ord("U") << 8) | 44, sysname)
            path = "/sys/devices/virtual/input/" + bytes(sysname).split(b"\0", 1)[0].decode()
            subprocess.run(["udevadm", "settle", "--timeout=5"], check=True, timeout=6)
            event_nodes = list(Path(path).glob("event*"))
            if len(event_nodes) != 1:
                raise RuntimeError("virtual mouse did not expose exactly one input event node")
            properties = subprocess.check_output(["udevadm", "info", "--query=property", "--path", str(event_nodes[0])],
                                                 text=True, timeout=5)
            assigned = dict(line.split("=", 1) for line in properties.splitlines() if "=" in line)
            if assigned.get("ID_SEAT", "seat0") != seat:
                raise RuntimeError(f"virtual mouse belongs to {assigned.get('ID_SEAT', 'seat0')}, not {seat}")
        except BaseException:
            self.close()
            raise

    def move(self, x, y, area):
        left, top, width, height = area
        if not left <= x < left + width or not top <= y < top + height:
            raise ValueError("native absolute input targets the first output only")
        normalized = [round((x - left) / width * 65535), round((y - top) / height * 65535)]
        payload = b"".join(struct.pack("@llHHi", 0, 0, 3, axis, value)
                           for axis, value in enumerate(normalized)) + struct.pack("@llHHi", 0, 0, 0, 0, 0)
        started_ns = time.monotonic_ns()
        written = os.write(self.fd, payload)
        sent_ns = time.monotonic_ns()
        if written != len(payload):
            raise RuntimeError("incomplete uinput write")
        return started_ns, sent_ns

    def close(self):
        if self.fd is not None:
            try:
                if self.created:
                    fcntl.ioctl(self.fd, 0x5502)
            finally:
                os.close(self.fd)
                self.fd = None


def setup(session, binaries):
    if session.owns_runtime:
        extra = dict(WLR_BACKENDS="headless", WLR_HEADLESS_OUTPUTS="1", WLR_RENDERER="vulkan")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            extra["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch("compositor", ["cage", "--", str(binaries / "floaters"), "--wayland",
                       "--socket", session.display, "--test-input", "--no-xwayland", "--safe-mode", "--latency-trace"], extra)
    ipc = session.runtime / f"{session.display}.floaters-ipc"
    session.wait(ipc.exists, "Floaters IPC socket did not appear")
    session.launch("probe", [str(binaries / "latency-probe")])
    probe = session.tail("probe")
    ready = session.wait(lambda: next((e for e in probe.events if e["event"] == "ready"), None), "probe configure")
    if session.args.mode == "native" and not ready["presentation"]:
        raise RuntimeError("native mode requires Floaters DRM presentation feedback")
    if session.args.mode == "native":
        seat = session.wait(lambda: next((e["name"] for e in probe.events if e["event"] == "seat"), None),
                            "native Wayland seat name")
        if seat != session.args.seat:
            raise RuntimeError(f"Floaters serves {seat}, not the requested {session.args.seat}")
        session.wait(lambda: any(e["event"] == "presented" and e["flags"] & 6 == 6 for e in probe.events),
                     "initial hardware presentation before creating an input device")
    window = session.wait(lambda: next((w for w in session.snapshot()["windows"]
                          if w["title"] == PROBE_TITLE), None), "probe window mapping")
    session.request(dict(type="action", action="activate", window=window["id"]))
    session.wait(lambda: not session.snapshot()["animating"], "initial animations")
    window = next(w for w in session.snapshot()["windows"] if w["id"] == window["id"])
    observer = None
    if session.owns_runtime:
        x, y, _, _ = window["geometry"]
        capture_options = ["--on-demand"] if session.args.capture == "on-demand" else []
        session.launch("observer", [str(binaries / "latency-capture"), *capture_options, str(x + 24), str(y + 80)],
                       dict(WAYLAND_DISPLAY="wayland-0"), controlled=True)
        session.observe(next(e["token"] for e in reversed(probe.events) if e["event"] == "committed"))
        observer = session.tail("observer")
        session.wait(lambda: any(e["rgb"] in COLORS for e in observer.events), "probe pixels at parent output")
    return probe, observer, window


def sample(session, probe, observer, mouse, window, token, index, phase):
    session.pump()
    probe.events.clear()
    if observer:
        observer.events.clear()
    x, y, _, _ = window["geometry"]
    position = (x + (240 if token else 80), y + 120)
    row = dict(index=index, phase=phase, token=token, target=list(position))
    session.observe(token)
    if mouse:
        started, sent = mouse.move(*position, session.snapshot()["outputs"][0]["geometry"])
    else:
        try:
            started, sent = session.request(dict(type="test_input", event=dict(type="motion",
                                           x=position[0], y=position[1])), injected=True)
        except socket.timeout:
            return row | {"status": "injection_timeout"}
    row.update(injected_ns=started, sent_ns=sent)
    deadline = started / 1e9 + session.args.timeout
    response = None
    while time.monotonic() < deadline:
        session.pump()
        response = match_response(probe.events, token, started)
        if response:
            endpoint = match_endpoint(session.args.mode, observer.events if observer else probe.events, response)
            if endpoint:
                return finish_sample(row, response, endpoint, session.args.mode)
        time.sleep(.002)
    return row | {"status": "response_timeout" if response else "input_timeout", "response": response}


def workload_counts(log):
    return {queue: int(completed) for queue, completed in
            re.findall(r"load_progress queue=(\w+) submitted=\d+ completed=(\d+)", log)}


def summarize(rows, telemetry):
    phases = {}
    for phase in ("baseline", "load", "recovery"):
        samples = [row for row in rows if row["phase"] == phase]
        good = [row for row in samples if row["status"] == "ok"]
        phases[phase] = dict(attempted=len(samples), successful=len(good),
                            statuses=dict(Counter(row["status"] for row in samples)))
        for key in ("end_to_end_ms", "input_to_client_ms", "client_response_ms"):
            phases[phase][key] = distribution([row[key] for row in good])
        phases[phase]["gpu_busy_percent"] = {
            device: distribution([e["busy_percent"] for e in telemetry if e["phase"] == phase and e["device"] == device])
            for device in sorted({e["device"] for e in telemetry})}
    return phases


def observation_intervals(artifacts, phase_markers, summary):
    path = artifacts / "observer.log"
    if not path.exists():
        return
    events = [json.loads(line) for line in path.read_text().splitlines(keepends=True)
              if line.startswith("{") and line.endswith("\n")]
    for phase in phase_markers:
        observations = [event for event in events
                 if phase["start_ns"] <= event["observed_ns"] <= phase.get("end_ns", 0)]
        summary[phase["name"]]["observation_interval_ms"] = distribution(
            [(right["observed_ns"] - left["observed_ns"]) / 1e6
             for left, right in zip(observations, observations[1:])
             if left.get("capture_run") == right.get("capture_run")])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("headless", "native"), default="headless")
    parser.add_argument("--capture", choices=("on-demand", "continuous"), default="on-demand",
                        help="Headless pixel observation: only during trials, or continuously for comparisons")
    parser.add_argument("--socket", default=os.environ.get("WAYLAND_DISPLAY", "wayland-0"), help="Existing native Floaters socket")
    parser.add_argument("--seat", default="seat0", help="Expected udev seat for the native virtual mouse")
    parser.add_argument("--load", choices=("graphics", "compute", "both"), default="graphics")
    parser.add_argument("--load-command", help="External workload command instead of latency-load")
    parser.add_argument("--layers", type=int, default=32)
    parser.add_argument("--size", type=int, default=4096)
    parser.add_argument("--samples", type=int, default=60, help="Measured movements per phase")
    parser.add_argument("--interval", type=float, default=.025, help="Mean randomized idle time between trials, seconds")
    parser.add_argument("--warmup", type=float, default=2)
    parser.add_argument("--timeout", type=float, default=3, help="Bound on each injection/response wait, seconds")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--artifacts", type=Path, help="New directory; defaults to .notes/latency-runs/<timestamp>")
    parser.add_argument("--debug", action="store_true", help="Use debug binaries; unsuitable for performance comparisons")
    parser.add_argument("--validation", action="store_true", help="Enable Vulkan validation; record its measurement overhead")
    args = parser.parse_args()
    if not 1 <= args.samples <= 10000 or not 1 <= args.layers <= 1024 or not 64 <= args.size <= 8192:
        parser.error("samples must be 1..10000, layers 1..1024 and size 64..8192")
    if any(not math.isfinite(value) for value in (args.interval, args.warmup, args.timeout)) or not (
            0 <= args.interval <= 10 and 1 <= args.warmup <= 60 and .01 <= args.timeout <= 30):
        parser.error("interval must be 0..10, warmup 1..60 and timeout .01..30 seconds")
    if args.mode == "headless" and not shutil.which("cage"):
        parser.error("headless mode requires Cage with its Vulkan renderer")
    if args.mode == "native" and not os.access("/dev/uinput", os.W_OK):
        parser.error("native mode requires write access to /dev/uinput and an active Floaters seat")
    if args.mode == "native" and (not os.environ.get("XDG_RUNTIME_DIR") or not shutil.which("udevadm")):
        parser.error("native mode requires XDG_RUNTIME_DIR and udevadm")
    repository = Path(__file__).resolve().parent.parent
    binaries = repository / "target" / ("debug" if args.debug else "release")
    required = [binaries / "latency-probe", binaries / "latency-capture", binaries / "floaters"]
    if not args.load_command:
        required.append(binaries / "examples" / "latency-load")
    if any(not path.is_file() for path in required):
        parser.error("build first: cargo build --release --locked --workspace --bins --examples")
    artifacts = (args.artifacts or repository / ".notes" / "latency-runs" /
                 (time.strftime("%Y%m%d-%H%M%S") + f"-{os.getpid()}-{args.mode}-{args.load}")).resolve()
    artifacts.mkdir(parents=True, exist_ok=False)
    metadata = dict(mode=args.mode, load="external" if args.load_command else args.load,
                    arguments=vars(args) | {"artifacts": str(artifacts)},
                    revision=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repository, text=True).strip(),
                    dirty=bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=repository)),
                    clock="CLOCK_MONOTONIC", endpoint="parent_pixel_observation_upper_bound" if args.mode == "headless"
                    else "hardware_presentation_feedback", started_utc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
    metadata["binary_sha256"] = {}
    for path in required:
        with path.open("rb") as binary:
            metadata["binary_sha256"][path.name] = hashlib.file_digest(binary, "sha256").hexdigest()
    session = Session(repository, artifacts, args)
    rows = []
    mouse = None
    status = "failed"
    error = None
    rng = random.Random(args.seed)
    try:
        probe, observer, window = setup(session, binaries)
        metadata["outputs"] = session.snapshot()["outputs"]
        if args.mode == "native":
            mouse = VirtualMouse(args.seat)
            session.settle(1)
        token = 1 - next(event["token"] for event in reversed(probe.events) if event["event"] == "committed")
        priming = sample(session, probe, observer, mouse, window, token, -1, "priming")
        metadata["priming"] = priming
        if priming["status"] != "ok":
            raise RuntimeError(f"input-to-visible-response preflight failed: {priming['status']}")
        with (artifacts / "samples.jsonl").open("w") as raw:
            for phase in ("baseline", "load", "recovery"):
                session.phase = phase + "-setup"
                if phase == "load":
                    command = shlex.split(args.load_command) if args.load_command else [
                        str(binaries / "examples" / "latency-load"), args.load, str(args.layers), str(args.size)]
                    metadata["load_command"] = command
                    session.launch("load", command)
                    if not args.load_command:
                        expected = ("Graphics", "Compute") if args.load == "both" else (args.load.capitalize(),)
                        session.wait(lambda: all(f"workload_ready queue={queue}" in
                                     (artifacts / "load.log").read_text() for queue in expected), "load queue creation")
                    session.settle(args.warmup)
                    session.request(dict(type="action", action="activate", window=window["id"]))
                    session.wait(lambda: not session.snapshot()["animating"], "load phase animations")
                    metadata["load_counts_before"] = workload_counts((artifacts / "load.log").read_text())
                elif phase == "recovery":
                    if not args.load_command:
                        session.wait(lambda: all(workload_counts((artifacts / "load.log").read_text()).get(queue, 0)
                                     > metadata["load_counts_before"].get(queue, 0) for queue in expected),
                                     "workload completion progress across the measured load", timeout=1)
                    metadata["load_counts_after"] = workload_counts((artifacts / "load.log").read_text())
                    session.stop("load")
                    session.settle(args.warmup)
                else:
                    session.settle(args.warmup)
                session.phase = phase
                metadata.setdefault("phases", []).append(dict(name=phase, start_ns=time.monotonic_ns()))
                for index in range(args.samples):
                    session.settle(args.interval * rng.uniform(.5, 1.5))
                    token = 1 - token
                    row = sample(session, probe, observer, mouse, window, token, index, phase)
                    rows.append(row)
                    raw.write(json.dumps(row) + "\n")
                    raw.flush()
                    if row["status"] != "ok" and (args.mode == "native" or args.capture == "on-demand"):
                        raise RuntimeError("response missing; stopping input injection")
                metadata["phases"][-1]["end_ns"] = time.monotonic_ns()
                print(f"{phase}: {sum(r['status'] == 'ok' for r in rows if r['phase'] == phase)}/{args.samples} responses", flush=True)
        status = "complete" if all(row["status"] == "ok" for row in rows) else "complete_with_missing_responses"
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError, KeyboardInterrupt) as failure:
        error = str(failure) or type(failure).__name__
    finally:
        if mouse:
            mouse.close()
        session.close()
        metadata.update(status=status, error=error)
        logs = "\n".join(path.read_text(errors="replace") for path in artifacts.glob("*.log"))
        metadata["diagnostic_errors"] = re.findall(r"[^\n]*(?:Validation Error|VUID-|panicked at)[^\n]*", logs)
        if metadata["diagnostic_errors"]:
            metadata["status"] = "failed"
            metadata["error"] = "validation errors or panic in captured logs"
        (artifacts / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
        (artifacts / "gpu.jsonl").write_text("".join(json.dumps(event) + "\n" for event in session.telemetry))
        summary = summarize(rows, session.telemetry)
        observation_intervals(artifacts, metadata.get("phases", []), summary)
        (artifacts / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"{metadata['status']}: {artifacts}", flush=True)
    if metadata["error"]:
        print(metadata["error"], file=sys.stderr)
    return 0 if metadata["status"] == "complete" else 1


if __name__ == "__main__":
    sys.exit(main())
