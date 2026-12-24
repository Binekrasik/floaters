#!/usr/bin/env python3
"""Check path classification, frame joining and log parsing of the fullscreen latency benchmark."""
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import fullscreen_latency as bench

HARDWARE = bench.VSYNC | bench.HW_CLOCK | bench.HW_COMPLETION


def frame_line(output="eDP-1", kind="desktop", scanout='scanout="direct" '):
    return (f'2026-12-24T12:00:00.000000Z  INFO floaters::frame::latency: frame output="{output}" kind="{kind}" '
            f'sample_at_us=3100 render_us=200 commit_us=900 commit_cpu_us=40 flip_us=5900 target_us=5900 '
            f'missed=false fenced=false overlap=false {scanout}cursor_moved=false')


class FullscreenAccounting(unittest.TestCase):
    def setUp(self):
        self.row = dict(phase="direct/idle", path="direct", token=1, injected_ns=1_000_000)
        self.response = dict(event="committed", token=1, received_ns=2_000_000, commit_requested_ns=3_000_000)

    def endpoint(self, flags, **changes):
        return self.response | dict(event="presented", presented_ns=9_000_400, refresh_ns=16_666_666, flags=flags) | changes

    def finish(self, path, flags, rehearsal=False, **changes):
        return bench.finish_sample(self.row | {"path": path}, self.response, self.endpoint(flags, **changes), rehearsal)

    def test_each_path_accepts_only_its_own_zero_copy_flag(self):
        zero_copy = HARDWARE | bench.ZERO_COPY
        self.assertEqual(self.finish("direct", zero_copy)["status"], "ok")
        self.assertEqual(self.finish("composited", HARDWARE)["status"], "ok")
        self.assertEqual(self.finish("direct", HARDWARE)["status"], "wrong_path")
        self.assertEqual(self.finish("composited", zero_copy)["status"], "wrong_path")

    def test_software_timestamps_count_only_in_a_rehearsal(self):
        software = bench.VSYNC | bench.ZERO_COPY
        self.assertEqual(self.finish("direct", software)["status"], "no_hardware_timestamp")
        self.assertEqual(self.finish("direct", software, rehearsal=True)["status"], "ok")
        self.assertEqual(self.finish("direct", bench.VSYNC, rehearsal=True)["status"], "wrong_path")

    def test_rejected_samples_carry_no_latency(self):
        discarded = bench.finish_sample(self.row, self.response, self.response | {"event": "discarded"})
        early = self.finish("direct", HARDWARE | bench.ZERO_COPY, presented_ns=2_500_000)
        self.assertEqual([discarded["status"], early["status"]], ["discarded", "invalid_timestamps"])
        summary = bench.summarize([discarded, early])["direct/idle"]
        self.assertEqual((summary["attempted"], summary["successful"]), (2, 0))
        self.assertIsNone(summary["end_to_end_ms"]["median"])
        self.assertIn("direct/idle", bench.render_table({"direct/idle": summary}))

    def test_joined_stages_add_up_to_the_whole(self):
        frames, _ = bench.parse_compositor_log(frame_line(), "eDP-1")
        row = bench.join_frame(self.finish("direct", HARDWARE | bench.ZERO_COPY), frames)
        self.assertEqual(row["status"], "ok")
        self.assertAlmostEqual(sum(row[stage] for stage in bench.STAGES), row["end_to_end_ms"], delta=.002)
        self.assertAlmostEqual(row["input_to_kms_ms"] + row["kms_to_flip_ms"], row["end_to_end_ms"], delta=.002)
        self.assertEqual(bench.summarize([row])["direct/idle"]["traced"], 1)

    def test_a_traced_overlay_plane_is_not_direct_scanout(self):
        frames, _ = bench.parse_compositor_log(frame_line(scanout='scanout="not_attempted" '), "eDP-1")
        direct = self.finish("direct", HARDWARE | bench.ZERO_COPY)
        self.assertEqual(bench.join_frame(direct, frames)["status"], "wrong_path")
        composited = self.finish("composited", HARDWARE)
        self.assertEqual(bench.join_frame(composited, frames)["status"], "ok")

    def test_a_missing_frame_leaves_the_sample_without_stages(self):
        row = self.finish("direct", HARDWARE | bench.ZERO_COPY)
        self.assertEqual(bench.join_frame(row, {}), row)

    def test_log_parsing_keeps_one_output_and_its_last_outcome(self):
        changed = ('INFO floaters::scene::present: \x1b[3mdirect\x1b[0m direct scanout status changed '
                   'output={} scanout="{}" previous="direct"')
        log = "\n".join([frame_line(), frame_line(output="DP-1"), frame_line(kind="cursor"),
                         changed.format("eDP-1", "occluded"), changed.format("DP-1", "test_failed")])
        frames, outcome = bench.parse_compositor_log(log, "eDP-1")
        self.assertEqual(list(frames), [9000])
        self.assertEqual(outcome, "occluded")



class PointerPlacement(unittest.TestCase):
    def setUp(self):
        self.requests = []
        self.runner = bench.Runner(SimpleNamespace(), None, SimpleNamespace(seed=1), {})
        self.runner.input = SimpleNamespace(move=lambda x, y: self.requests.append(x) or (1, 2))
        self.runner.output = dict(geometry=[0, 0, 1600, 1000])

    def test_a_rehearsal_drops_unchanged_positions_like_the_kernel(self):
        for token in (1, 1, 0):
            self.runner.inject(token)
        self.assertEqual(self.requests, [1200, 400])

    def test_the_pointer_is_on_the_first_half_before_the_probe_opens(self):
        self.runner.inject(1)
        self.runner.session.launch = lambda *_: self.requests.append("launch") or self.fail_launch()
        self.runner.binaries = Path()
        self.runner.output["name"] = "eDP-1"
        with self.assertRaises(InterruptedError):
            self.runner.open_probe("probe", "composited")
        self.assertEqual(self.requests, [1200, 400, "launch"])

    @staticmethod
    def fail_launch():
        raise InterruptedError


if __name__ == "__main__":
    unittest.main()
