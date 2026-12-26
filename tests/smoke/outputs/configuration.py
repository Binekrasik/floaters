#!/usr/bin/env python3
"""Exercise configuration receipts, previews, file replacement and recovery in isolated Cage."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

from PIL import Image

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, ipc, logs
from harness.nested import Session


class Settings(ipc.Subscription):
    def __init__(self, session):
        super().__init__(session.socket)
        self.session = session

    def request(self, kind, **fields):
        response = self.session.request(dict(type="config." + kind, **fields), version=2)
        assert response["error"] is None, response
        for event in self.drain():
            assert event["error"] is None, event
        return response["result"]

    def snapshot(self):
        return self.request("get")

    def settled(self):
        state = self.snapshot()
        return state if state["transaction"] is None else None

    def acquire(self):
        expected = self.snapshot()["identities"]
        result = self.request("acquire_preview", request_id=self.identity(), owner=self.owner, expected=expected)
        lease = result["lease"]
        self.session.wait_for(lambda: self.snapshot()["preview"]["ready"], "durable preview marker")
        return lease, expected

    def preview(self, lease, expected, sequence, field, value):
        return self.request("preview", request_id=self.identity(), owner=self.owner, lease=lease,
                            expected=expected, sequence=sequence,
                            edit=dict(kind="patch", fields={field: value}))


def supervisor_pid(parent):
    for task in Path(f"/proc/{parent}/task").iterdir():
        for child in (task / "children").read_text().split():
            if "--internal-config-supervisor" in Path(f"/proc/{child}/cmdline").read_bytes().decode(errors="replace"):
                return int(child)
    raise AssertionError("the configuration supervisor is not running")


def percentiles(values):
    ordered = sorted(values)
    return {name: ordered[min(len(ordered) - 1, int(len(ordered) * fraction))]
            for name, fraction in [("p50", 0.50), ("p95", 0.95), ("p99", 0.99)]}


def main():
    parser = arguments.parser(__doc__)
    parser.add_argument("--supervisor", action="store_true", help="Also stop this isolated compositor to test supervisor recovery and termination")
    args = parser.parse_args()
    artifacts = arguments.artifacts(args, "fcfg-")
    session = Session(artifacts)
    binaries = arguments.binaries(args)
    source = artifacts / "config.toml"
    source.write_text("# configuration smoke\nschema_version = 1\n")
    session.env.update(XDG_CONFIG_HOME=str(artifacts / "config"), XDG_STATE_HOME=str(artifacts / "state"))
    settings = None
    try:
        session.start_compositor(binaries / "floaters", "--no-xwayland", "--config", str(source))
        settings = Settings(session)
        session.wait_for(lambda: settings.settled() if settings.snapshot()["initialized"] else None, "configuration startup")
        session.launch("client", [str(binaries / "test-window")])
        window = session.wait_for(lambda: session.snapshot()["windows"], "decorated client")[0]
        session.window_id = window["id"]
        session.wait_for_animations()
        lease, expected = settings.acquire()
        generation = settings.snapshot()["active_generation"]
        receipts, input_times = [], []
        started = time.monotonic()
        pid = session.child_pid("floaters")
        for sequence in range(1, 121):
            due = started + (sequence - 1) / 120
            time.sleep(max(0, due - time.monotonic()))
            before = time.monotonic()
            settings.preview(lease, expected, sequence, "decorations.title_active", [0.45 + 0.35 * sequence / 120, 0.2, 0.1, 1])
            receipts.append((time.monotonic() - before) * 1000)
            if sequence % 12 == 0:
                before = time.monotonic()
                session.motion(20 + sequence, 20)
                input_times.append((time.monotonic() - before) * 1000)
        session.wait_for(lambda: settings.snapshot()["preview"]["accepted_sequence"] == 120, "last preview presentation request")
        settings.request("finish_preview", request_id=settings.identity(), owner=settings.owner, lease=lease,
                         expected_sequence=120, save=False)
        session.wait_for(settings.settled, "preview finish")
        session.capture("configured-color")
        x, y, width, _ = session.window()["geometry"]
        with Image.open(artifacts / "configured-color.png") as image:
            red, green, blue = image.convert("RGB").getpixel((x + width - 150, y + 5))
            assert red > green * 2 and red > blue * 2, (red, green, blue)
        publication_count = settings.snapshot()["active_generation"] - generation
        assert publication_count <= 65, publication_count
        lease, expected = settings.acquire()
        settings.preview(lease, expected, 1, "animations.enabled", False)
        session.wait_for(lambda: not settings.snapshot()["effective"]["animations"]["enabled"], "ordinary preview")
        os.utime(source, None)
        time.sleep(0.15)
        assert settings.snapshot()["preview"] is not None, "byte-identical notification cancelled the lease"
        temporary = source.with_suffix(".tmp")
        temporary.write_text("schema_version = 1\nunknown = true\n")
        temporary.replace(source)
        session.wait_for(lambda: settings.snapshot()["preview"] is None, "new invalid source cancels preview")
        assert settings.snapshot()["effective"]["animations"]["enabled"]
        expected = settings.snapshot()["identities"]
        request_id = settings.identity()
        command = dict(type="config.apply", request_id=request_id, expected=expected, save=True,
                       edit=dict(kind="document", text="# saved by smoke\nschema_version=1\n[animations]\nenabled=false\n"))
        response = session.request(command, version=2)
        assert response["error"] is None, response
        state = session.wait_for(settings.settled, "durable save")
        assert state["durability"] == "saved", state
        assert "# saved by smoke" in source.read_text()
        generation = state["active_generation"]
        assert session.request(command, version=2)["result"]["state"] == "committed"
        assert settings.snapshot()["active_generation"] == generation
        cli = [str(binaries / "floatersctl"), "--socket", str(session.socket), "config"]
        inspected = json.loads(subprocess.check_output(cli + ["get"], env=session.env))
        assert not inspected["result"]["effective"]["animations"]["enabled"]
        validated = json.loads(subprocess.check_output(cli + ["validate", str(source)], env=session.env))
        assert validated["result"]["valid"]
        patched = json.loads(subprocess.check_output(cli + ["patch", '{"animations.duration_scale":1.2}'], env=session.env))
        receipt_id = patched["result"]["request_id"]
        session.wait_for(settings.settled, "CLI patch")
        reconciled = json.loads(subprocess.check_output(cli + ["status", receipt_id["epoch"], str(receipt_id["sequence"])], env=session.env))
        assert reconciled["result"]["state"] == "committed"
        lease, expected = settings.acquire()
        settings.preview(lease, expected, 1, "animations.enabled", True)
        session.wait_for(lambda: settings.snapshot()["effective"]["animations"]["enabled"], "second owner preview")
        settings.close()
        settings = None
        session.wait_for(lambda: session.request(dict(type="config.get"), version=2)["result"]["preview"] is None, "owner disconnect rollback")
        assert not session.request(dict(type="config.get"), version=2)["result"]["effective"]["animations"]["enabled"]
        metrics = dict(receipt_ms=percentiles(receipts), synthetic_input_roundtrip_ms=percentiles(input_times),
                       publication_count=publication_count, elapsed_seconds=time.monotonic() - started,
                       vm_hwm_kib=next(int(line.split()[1]) for line in Path(f"/proc/{pid}/status").read_text().splitlines() if line.startswith("VmHWM:")))
        (artifacts / "metrics.json").write_text(json.dumps(metrics, indent=2) + "\n")
        print(json.dumps(metrics, indent=2), flush=True)
        if args.supervisor:
            settings = Settings(session)
            session.wait_for(settings.settled, "state before the stall")
            confirmed = settings.snapshot()
            lease, expected = settings.acquire()
            settings.preview(lease, expected, 1, "animations.enabled", True)
            session.wait_for(lambda: settings.snapshot()["effective"]["animations"]["enabled"], "preview before the stall")
            os.kill(pid, signal.SIGSTOP)
            time.sleep(2.3)
            os.kill(pid, signal.SIGCONT)
            session.wait_for(lambda: session.request(dict(type="config.get"), version=2)["result"]["preview"] is None, "supervisor rollback request")
            recovered = session.request(dict(type="config.get"), version=2)["result"]
            assert recovered["effective"] == confirmed["effective"] and not recovered["safe_mode"], "a stall changed confirmed settings"
            # Suspend freezes the whole session together, and the monotonic clock may run on
            # meanwhile. Resuming the supervisor first gives it the first look, as after a thaw.
            stalls = (artifacts / "compositor.log").read_text().count("the event loop stalled")
            supervisor = supervisor_pid(pid)
            os.kill(pid, signal.SIGSTOP)
            os.kill(supervisor, signal.SIGSTOP)
            time.sleep(6)
            os.kill(supervisor, signal.SIGCONT)
            time.sleep(0.3)
            os.kill(pid, signal.SIGCONT)
            time.sleep(0.5)
            assert Path(f"/proc/{pid}").exists(), "the supervisor terminated a parent frozen together with it"
            settings.snapshot()
            assert (artifacts / "compositor.log").read_text().count("the event loop stalled") == stalls, \
                "the supervisor took a freeze of the whole session for a stall"
            os.kill(pid, signal.SIGSTOP)
            session.processes[0].wait(timeout=7)
            assert not Path(f"/proc/{pid}").exists(), "supervisor did not terminate its stalled parent"
    finally:
        if settings is not None:
            settings.close()
        session.close()
    logs.check(artifacts)
    print(f"PASS: {artifacts}")


if __name__ == "__main__":
    main()
