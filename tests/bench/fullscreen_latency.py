#!/usr/bin/env python3
"""Measure input-to-scanout latency of a fullscreen client on native DRM, scanned out directly and composited."""
import argparse
from collections import Counter
import hashlib
import json
import math
import os
from pathlib import Path
import random
import re
import shutil
import socket
import struct
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from baseline_165hz import parse_frame_line, parse_kv_line
from harness.headless import Settings, rule
from harness.ipc import request as ipc_request
from harness.keys import KEY_ENTER
from latency import REPOSITORY, Session, VirtualMouse, distribution, match_endpoint, match_response, workload_counts

PROBE_TITLE = "Floaters fullscreen latency probe"
PATHS = ("direct", "composited")
# wp_presentation_feedback.kind
VSYNC, HW_CLOCK, HW_COMPLETION, ZERO_COPY = 1, 2, 4, 8
# Movements allowed for the path to settle: the window animation ends and buffers are reallocated.
PRIMING_ATTEMPTS = 40
PRIMING_STREAK = 3
STAGES = {
    "input_to_client_ms": "input -> client",
    "client_ms": "client -> commit",
    "commit_to_scene_ms": "commit -> scene",
    "scene_to_rendered_ms": "scene -> rendered",
    "rendered_to_kms_ms": "rendered -> KMS",
    "kms_to_flip_ms": "KMS -> flip",
}


def took_path(path, flags):
    return bool(flags & ZERO_COPY) == (path == "direct")


def finish_sample(row, response, endpoint, rehearsal=False):
    """Classifies one answered movement. A rehearsal has no hardware timestamps."""
    row = row | {"response": response, "endpoint": endpoint}
    if endpoint["event"] == "discarded":
        return row | {"status": "discarded"}
    if not row["injected_ns"] <= response["received_ns"] <= response["commit_requested_ns"] <= endpoint["presented_ns"]:
        return row | {"status": "invalid_timestamps"}
    if not rehearsal:
        hardware = HW_CLOCK | HW_COMPLETION
        if endpoint["flags"] & hardware != hardware:
            return row | {"status": "no_hardware_timestamp"}
    if not took_path(row["path"], endpoint["flags"]):
        return row | {"status": "wrong_path"}
    return row | {"status": "ok",
                  "end_to_end_ms": (endpoint["presented_ns"] - row["injected_ns"]) / 1e6,
                  "input_to_client_ms": (response["received_ns"] - row["injected_ns"]) / 1e6,
                  "client_ms": (response["commit_requested_ns"] - response["received_ns"]) / 1e6,
                  "commit_to_flip_ms": (endpoint["presented_ns"] - response["commit_requested_ns"]) / 1e6}


def join_frame(row, frames):
    """Adds the compositor's stages from the traced frame whose flip the feedback reported.

    Both sides carry the same page-flip timestamp; the trace truncates it to microseconds.
    """
    if row["status"] != "ok":
        return row
    flip_us = row["endpoint"]["presented_ns"] // 1000
    frame = next((frames[at] for at in (flip_us, flip_us - 1, flip_us + 1) if at in frames), None)
    if frame is None or frame["commit_us"] is None or frame["render_us"] is None:
        return row
    row = row | {"frame": frame}
    if (frame["scanout"] == "direct") != (row["path"] == "direct"):
        # The buffer can also sit on an overlay plane above a composited primary plane.
        return row | {"status": "wrong_path"}
    commit_at_ms = (frame["sample_at_us"] + frame["commit_us"]) / 1e3
    return row | {"input_to_kms_ms": commit_at_ms - row["injected_ns"] / 1e6,
                  "commit_to_scene_ms": frame["sample_at_us"] / 1e3 - row["response"]["commit_requested_ns"] / 1e6,
                  "scene_to_rendered_ms": frame["render_us"] / 1e3,
                  "rendered_to_kms_ms": (frame["commit_us"] - frame["render_us"]) / 1e3,
                  "kms_to_flip_ms": (frame["flip_us"] - frame["commit_us"]) / 1e3}


def parse_compositor_log(text, output):
    """Returns the traced desktop frames of `output` by flip time, and its last scanout outcome."""
    frames, outcome = {}, None
    for line in text.splitlines():
        if "direct scanout status changed" in line:
            fields, _ = parse_kv_line(line)
            if fields.get("output") == output:
                outcome = fields.get("scanout")
        elif "sample_at_us" in line:
            frame = parse_frame_line(line)
            if frame and frame["output"] == output and frame["kind"] == "desktop":
                frames[frame["flip_at_us"]] = frame
    return frames, outcome


def summarize(rows):
    summary = {}
    for phase in dict.fromkeys(row["phase"] for row in rows):
        samples = [row for row in rows if row["phase"] == phase]
        good = [row for row in samples if row["status"] == "ok"]
        summary[phase] = dict(attempted=len(samples), successful=len(good),
                              statuses=dict(Counter(row["status"] for row in samples)),
                              traced=sum("frame" in row for row in good))
        for key in ("end_to_end_ms", "input_to_kms_ms", "commit_to_flip_ms", *STAGES):
            summary[phase][key] = distribution([row[key] for row in good if key in row])
        summary[phase]["gpu_ms"] = distribution([row["frame"]["gpu_us"] / 1e3 for row in good
                                                 if row.get("frame", {}).get("gpu_us") is not None])
    return summary


def render_table(summary):
    def cell(value):
        return "-" if value is None else f"{value:.3f}"

    lines = []
    for title, key in (("end to end (ms)", "end_to_end_ms"), ("input -> KMS (ms)", "input_to_kms_ms")):
        lines.append(f"{title:<20}{'ok':>10}" + "".join(f"{name:>9}" for name in ("median", "p95", "p99", "worst")))
        for phase, result in summary.items():
            lines.append(f"{phase:<20}{result['successful']:>6}/{result['attempted']:<3}"
                         + "".join(f"{cell(result[key][name]):>9}" for name in ("median", "p95", "p99", "worst")))
        lines.append("")
    lines += [f"{'median stage (ms)':<20}" + "".join(f"{phase:>21}" for phase in summary)]
    for key, label in STAGES.items():
        lines.append(f"{label:<20}" + "".join(f"{cell(result[key]['median']):>21}" for result in summary.values()))
    return "\n".join(lines)


def compositor_process(ipc):
    """Identifies the compositor that owns the `ipc` socket, which may be another build than this one."""
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(3)
        connection.connect(str(ipc))
        pid, _, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    process = dict(pid=pid)
    try:
        process["arguments"] = Path(f"/proc/{pid}/cmdline").read_bytes().decode(errors="replace").split("\0")[:-1]
        process["executable"] = os.readlink(f"/proc/{pid}/exe")
        with open(f"/proc/{pid}/exe", "rb") as binary:
            process["sha256"] = hashlib.file_digest(binary, "sha256").hexdigest()
    except OSError as error:
        # A binary with file capabilities hides its /proc entries from its own user.
        process["unreadable"] = str(error)
    return process


class CompositorLog:
    """The compositor's output since the run began: a file, or the user journal of its process."""

    def __init__(self, path, pid):
        self.path = path
        self.pid = pid
        self.offset = path.stat().st_size if path else 0
        self.since = time.time()

    def read(self):
        if self.path:
            with self.path.open("rb") as log:
                log.seek(self.offset)
                return log.read().decode(errors="replace")
        if not shutil.which("journalctl"):
            return ""
        return subprocess.run(["journalctl", "--user", "--quiet", "--no-pager", "--output=cat",
                               f"--since=@{self.since:.6f}", f"_PID={self.pid}"],
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=30,
                              check=False).stdout.decode(errors="replace")


class RehearsalOutput:
    """What the harness's `Settings` needs to change the output of a rehearsal's compositor."""

    def __init__(self, session, ipc):
        self.session = session
        self.socket = ipc

    def request(self, command, version=1):
        return ipc_request(self.socket, command, version)

    def wait_for(self, check, what, timeout=10):
        return self.session.wait(check, what, timeout)

    def key(self, code):
        for pressed in (True, False):
            self.session.request(dict(type="test_input", event=dict(type="key", code=code, pressed=pressed)))

    def enable_vrr(self):
        identity = self.request({"type": "config.outputs"}, version=2)["result"]["outputs"][0]["identity"]
        rules = [rule(identity, vrr=True)]
        settings = Settings(self)

        def trial():
            # Startup work may still own the configuration.
            request = settings.apply(rules)
            return request if settings.wait(request, {"trial", "rejected"})["state"] == "trial" else None

        try:
            request = self.wait_for(trial, "variable refresh trial")
            self.wait_for(lambda: not settings.status(request)["awaiting_presentation"], "card presented")
            self.key(KEY_ENTER)
            if settings.wait(request, {"committed", "reverted"})["state"] != "committed":
                raise RuntimeError("the simulated output refused variable refresh")
        finally:
            settings.close()


class InputSocket:
    """The headless compositor's test input, one connection for the whole run like a mouse's device node."""

    def __init__(self, path):
        self.connection = socket.socket(socket.AF_UNIX)
        self.connection.connect(str(path))

    def move(self, x, y):
        message = json.dumps(dict(type="motion", x=x, y=y)).encode() + b"\n"
        started_ns = time.monotonic_ns()
        self.connection.sendall(message)
        return started_ns, time.monotonic_ns()

    def close(self):
        self.connection.close()


class Runner:
    def __init__(self, session, binaries, args, metadata):
        self.session = session
        self.binaries = binaries
        self.args = args
        self.metadata = metadata
        self.rng = random.Random(args.seed)
        self.mouse = None
        self.input = None
        self.log = None
        self.output = None
        self.position = None
        self.rows = []

    def start(self):
        session = self.session
        ipc = session.runtime / f"{session.display}.floaters-ipc"
        log_path = self.args.compositor_log
        if self.args.rehearse:
            log_path = session.artifacts / "compositor.log"
            home = session.runtime / "home"
            input_socket = session.runtime / "input"
            floaters = self.args.floaters or self.binaries / "floaters"
            session.launch("compositor", [str(floaters), "--backend", "headless",
                           "--headless-output", f"{self.args.rehearse};vrr;direct-scanout",
                           "--headless-output", "1920x1080@72;cursor-plane", "--shell", "--socket", session.display, "--test-input", "--input-socket", str(input_socket),
                           "--config", str(home / "config.toml"), "--no-xwayland", "--frame-trace"],
                           {"XDG_CONFIG_HOME": str(home / "config"), "XDG_STATE_HOME": str(home / "state")})
        session.wait(ipc.exists, f"no Floaters IPC socket at {ipc}")
        if self.args.rehearse:
            if not self.args.fixed_refresh:
                RehearsalOutput(session, ipc).enable_vrr()
            self.input = InputSocket(session.wait(lambda: input_socket.exists() and input_socket, "input socket"))
            for index in range(self.args.windows):
                session.launch(f"window-{index}", [str(self.binaries / "latency-probe")])
            session.wait(lambda: len(session.snapshot()["windows"]) == self.args.windows, "the idle windows")
        process = compositor_process(ipc)
        self.metadata["compositor"] = process
        self.log = CompositorLog(log_path, process["pid"])
        outputs = session.snapshot()["outputs"]
        self.metadata["outputs"] = outputs
        # Absolute devices map to the first output, so that is the one the mouse can reach.
        self.output = outputs[0]
        if not self.args.rehearse:
            self.mouse = VirtualMouse(self.args.seat)
            session.settle(1)

    def inject(self, token):
        x, y, width, height = self.output["geometry"]
        position = (x + width * (3 if token else 1) // 4, y + height // 2)
        moved, self.position = position != self.position, position
        if self.mouse:
            return self.mouse.move(*position, self.output["geometry"])
        if not moved:
            # The kernel drops a mouse report that changes nothing; the test input would deliver it.
            now = time.monotonic_ns()
            return now, now
        return self.input.move(*position)

    def sample(self, probe, token, path, phase, index):
        session = self.session
        session.pump()
        probe.events.clear()
        started, sent = self.inject(token)
        row = dict(index=index, phase=phase, path=path, token=token, injected_ns=started, sent_ns=sent)
        deadline = started / 1e9 + self.args.timeout
        response = None
        while time.monotonic() < deadline:
            session.pump()
            response = match_response(probe.events, token, started)
            endpoint = response and match_endpoint("native", probe.events, response)
            if endpoint:
                return finish_sample(row, response, endpoint, bool(self.args.rehearse))
            time.sleep(.002)
        return row | {"status": "response_timeout" if response else "input_timeout", "response": response}

    def dwell(self, refresh_ns):
        """Waits a time spread evenly over two refreshes, so movements meet every refresh phase."""
        self.session.settle(self.args.dwell + self.rng.uniform(0, 2 * refresh_ns / 1e9))

    def open_probe(self, name, path):
        session = self.session
        # The probe opens showing token 0. The previous phase may have left the pointer on the other
        # half, where the first movement would change nothing.
        self.inject(0)
        session.launch(name, [str(self.binaries / "latency-fullscreen"), "--path", path,
                       "--output", self.output["name"]])
        probe = session.tail(name)
        if not self.args.rehearse:
            seat = session.wait(lambda: next((e["name"] for e in probe.events if e["event"] == "seat"), None),
                                "Wayland seat name")
            if seat != self.args.seat:
                raise RuntimeError(f"Floaters serves {seat}, not the requested {self.args.seat}")
        session.wait(lambda: any(e["event"] == "presented" for e in probe.events), "first fullscreen presentation")

        def fullscreen():
            snapshot = session.snapshot()
            window = next((w for w in snapshot["windows"] if w["title"] == PROBE_TITLE), None)
            return (window and window["placement"] == "fullscreen" and window["id"] == snapshot["focused"]
                    and not snapshot["animating"])
        session.wait(fullscreen, "a focused, settled fullscreen probe")
        buffers = [event for event in probe.events if event["event"] == "buffers"]
        return probe, buffers

    def prime(self, probe, path, phase):
        """Moves until the path holds, and returns the shown token and the refresh interval."""
        token = next(e["token"] for e in reversed(probe.events) if e["event"] == "committed")
        streak, row = 0, None
        buffers = []
        for index in range(PRIMING_ATTEMPTS):
            token = 1 - token
            row = self.sample(probe, token, path, phase, index)
            buffers += [event for event in probe.events if event["event"] == "buffers"]
            if row["status"] in ("input_timeout", "response_timeout"):
                raise RuntimeError(f"{phase}: the probe did not answer a movement ({row['status']})")
            streak = streak + 1 if row["status"] == "ok" else 0
            if streak == PRIMING_STREAK:
                return token, row["endpoint"]["refresh_ns"], buffers
            self.session.settle(.05)
        _, outcome = parse_compositor_log(self.log.read(), self.output["name"])
        reason = f"; the compositor last logged scanout={outcome}" if outcome else ""
        raise RuntimeError(f"{phase}: frames do not take the {path} path ({row['status']}){reason}")

    def measure(self, path, load, raw):
        session = self.session
        phase = f"{path}/{load}"
        name = f"probe-{path}-{load}"
        session.phase = phase + "-setup"
        probe, buffers = self.open_probe(name, path)
        token, refresh_ns, reallocated = self.prime(probe, path, phase)
        if not refresh_ns:
            raise RuntimeError("the output reports no refresh interval")
        session.settle(self.args.warmup)
        session.phase = phase
        window = dict(name=phase, refresh_ns=refresh_ns, buffers=(buffers + reallocated)[-1],
                      start_ns=time.monotonic_ns())
        self.metadata["phases"].append(window)
        for index in range(self.args.samples):
            self.dwell(refresh_ns)
            token = 1 - token
            row = self.sample(probe, token, path, phase, index)
            self.rows.append(row)
            raw.write(json.dumps(row) + "\n")
            raw.flush()
            if row["status"] in ("input_timeout", "response_timeout"):
                raise RuntimeError(f"{phase}: no response to a movement; stopping input injection")
        window["end_ns"] = time.monotonic_ns()
        session.stop(name)
        good = sum(row["status"] == "ok" for row in self.rows if row["phase"] == phase)
        print(f"{phase}: {good}/{self.args.samples} samples on the expected path", flush=True)

    def start_load(self):
        """Starts the load without a window: a covered one stops getting frames and stalls the load."""
        session = self.session
        session.launch("load", [str(self.binaries / "latency-load"), self.args.load,
                       str(self.args.layers), str(self.args.size), "--no-window"])
        log = session.artifacts / "load.log"
        queues = ("Graphics", "Compute") if self.args.load == "both" else (self.args.load.capitalize(),)
        session.wait(lambda: all(f"workload_ready queue={queue}" in log.read_text() for queue in queues),
                     "load queue creation")
        session.settle(self.args.warmup)

    def load_counts(self):
        return workload_counts((self.session.artifacts / "load.log").read_text())

    def run(self):
        with (self.session.artifacts / "samples.jsonl").open("w") as raw:
            for path in self.args.paths:
                self.measure(path, "idle", raw)
            if self.args.load == "none":
                return
            self.start_load()
            for path in self.args.paths:
                before = self.load_counts()
                self.measure(path, self.args.load, raw)
                after = self.load_counts()
                self.metadata["phases"][-1]["load_completed"] = {
                    queue: after[queue] - before.get(queue, 0) for queue in after}
                if any(after[queue] <= before.get(queue, 0) for queue in after) or not after:
                    raise RuntimeError(f"the {self.args.load} load made no progress under the {path} probe")

    def close(self):
        for device in (self.mouse, self.input):
            if device:
                device.close()


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", default=os.environ.get("WAYLAND_DISPLAY", "wayland-0"),
                        help="Wayland socket of the active native Floaters session")
    parser.add_argument("--seat", default="seat0", help="Expected udev seat for the virtual mouse")
    parser.add_argument("--path", choices=("both", *PATHS), default="both")
    parser.add_argument("--load", choices=("none", "graphics", "compute", "both"), default="graphics",
                        help="GPU load of the second half of the run")
    parser.add_argument("--layers", type=int, default=32)
    parser.add_argument("--size", type=int, default=4096)
    parser.add_argument("--samples", type=int, default=200, help="Measured movements per phase")
    parser.add_argument("--dwell", type=float,
                        help="Shortest idle time between movements, seconds; up to two refreshes are added. "
                             "Defaults to .02, or in a rehearsal to .0065, which at 165 Hz keeps movements within "
                             "the time a variable refresh display waits for a frame")
    parser.add_argument("--warmup", type=float, default=2)
    parser.add_argument("--timeout", type=float, default=3, help="Bound on each response, seconds")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--compositor-log", type=Path,
                        help="File the compositor's stderr goes to; defaults to its process's user journal")
    parser.add_argument("--rehearse", nargs="?", const="1920x1080@165", metavar="WxH@HZ",
                        help="Measure on a private headless compositor whose output simulates variable refresh and "
                             "a primary plane. This covers Floaters and the client, but no KMS or display time")
    parser.add_argument("--fixed-refresh", action="store_true", help="Rehearse without variable refresh")
    parser.add_argument("--windows", type=int, default=6, help="Idle windows behind the rehearsed client")
    parser.add_argument("--floaters", type=Path, help="Compositor binary to rehearse with, to compare builds")
    parser.add_argument("--artifacts", type=Path, help="New directory; defaults to .notes/fullscreen-latency/<timestamp>")
    parser.add_argument("--debug", action="store_true", help="Use debug binaries; unsuitable for performance comparisons")
    parser.add_argument("--validation", action="store_true", help="Enable Vulkan validation in the processes started here")
    args = parser.parse_args()
    if args.dwell is None:
        args.dwell = .0065 if args.rehearse else .02
    if not 1 <= args.samples <= 10000 or not 1 <= args.layers <= 1024 or not 64 <= args.size <= 8192:
        parser.error("samples must be 1..10000, layers 1..1024 and size 64..8192")
    if any(not math.isfinite(value) for value in (args.dwell, args.warmup, args.timeout)) or not (
            0 <= args.dwell <= 10 and .1 <= args.warmup <= 60 and .1 <= args.timeout <= 30):
        parser.error("dwell must be 0..10, warmup .1..60 and timeout .1..30 seconds")
    if args.compositor_log and not args.compositor_log.is_file():
        parser.error(f"no compositor log at {args.compositor_log}")
    if not args.rehearse:
        if not os.access("/dev/uinput", os.W_OK):
            parser.error("a native run requires write access to /dev/uinput")
        if not os.environ.get("XDG_RUNTIME_DIR") or not shutil.which("udevadm"):
            parser.error("a native run requires XDG_RUNTIME_DIR and udevadm")
    args.paths = PATHS if args.path == "both" else (args.path,)
    # What the shared Session reads to choose between a private runtime directory and the user's.
    args.mode = "headless" if args.rehearse else "native"
    return parser, args


def main():
    parser, args = parse_arguments()
    binaries = REPOSITORY / "target" / ("debug" if args.debug else "release")
    required = ["latency-fullscreen", *(["latency-load"] if args.load != "none" else []),
                *(["floaters", "floaters-shell", "latency-probe"] if args.rehearse else [])]
    if any(not (binaries / name).is_file() for name in required):
        parser.error("build first: cargo build --release --locked --workspace --bins")
    artifacts = (args.artifacts or REPOSITORY / ".notes" / "fullscreen-latency" /
                 (time.strftime("%Y%m%d-%H%M%S") + f"-{os.getpid()}-{args.mode}")).resolve()
    artifacts.mkdir(parents=True, exist_ok=False)
    metadata = dict(arguments={key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
                    revision=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPOSITORY, text=True).strip(),
                    dirty=bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=REPOSITORY)),
                    clock="CLOCK_MONOTONIC", rehearsal=bool(args.rehearse),
                    endpoint="simulated_vblank" if args.rehearse else "page_flip_timestamp",
                    started_utc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), phases=[], binary_sha256={})
    for name in required:
        with (binaries / name).open("rb") as binary:
            metadata["binary_sha256"][name] = hashlib.file_digest(binary, "sha256").hexdigest()
    session = Session(artifacts, args)
    runner = Runner(session, binaries, args, metadata)
    error, log_text = None, ""
    try:
        runner.start()
        runner.run()
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError, KeyboardInterrupt) as failure:
        error = str(failure) or type(failure).__name__
    finally:
        try:
            runner.close()
            if runner.log:
                # Lets the journal receive the last frames.
                time.sleep(.5)
                log_text = runner.log.read()
        except (OSError, subprocess.SubprocessError) as failure:
            error = error or f"cleanup: {failure}"
        finally:
            session.close()
    frames, _ = parse_compositor_log(log_text, runner.output["name"]) if runner.output else ({}, None)
    rows = [join_frame(row, frames) for row in runner.rows]
    logs = "\n".join(path.read_text(errors="replace") for path in artifacts.glob("*.log"))
    metadata["diagnostic_errors"] = re.findall(r"[^\n]*(?:Validation Error|VUID-|panicked at)[^\n]*", logs)
    if metadata["diagnostic_errors"]:
        error = error or "validation errors or panic in captured logs"
    rejected = sum(row["status"] != "ok" for row in rows)
    if error is None and rejected:
        error = f"{rejected} samples were rejected; see statuses in summary.json"
    metadata.update(status="failed" if error else "complete", error=error)
    summary = summarize(rows)
    (artifacts / "samples.jsonl").write_text("".join(json.dumps(row) + "\n" for row in rows))
    (artifacts / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    (artifacts / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    (artifacts / "gpu.jsonl").write_text("".join(json.dumps(event) + "\n" for event in session.telemetry))
    if summary:
        print("\n" + render_table(summary) + "\n")
        if not frames:
            print("No compositor stages: start Floaters with --frame-trace, and pass --compositor-log "
                  "if its stderr is not in the user journal.")
    if args.rehearse:
        print("Simulated output: these numbers leave out KMS and the display.")
    print(f"{metadata['status']}: {artifacts}", flush=True)
    if error:
        print(error, file=sys.stderr)
    return 1 if error else 0


if __name__ == "__main__":
    sys.exit(main())
