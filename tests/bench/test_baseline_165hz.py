#!/usr/bin/env python3
"""Unit tests for dual-1080p@165Hz baseline parsing, sample matching, and stutter statistics."""
import importlib.util
from pathlib import Path
import sys
import unittest

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("baseline_165hz", Path(__file__).with_name("baseline_165hz.py"))
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)


class Baseline165HzTests(unittest.TestCase):
    def test_parse_frame_line_strips_ansi_and_extracts_stages(self):
        line = (
            "\x1b[2m2026-12-07T13:00:00Z\x1b[0m \x1b[32m INFO\x1b[0m "
            "floaters::frame::latency: frame output=\"Headless-2\" kind=desktop "
            "sample_at_us=1000000 render_us=420 gpu_us=180 ready_us=710 "
            "commit_us=730 commit_cpu_us=12 flip_us=4100 target_us=4000 "
            "missed=false fenced=false overlap=false cursor_moved=true cursor_interval_us=6060\n"
        )
        frame = mod.parse_frame_line(line)
        self.assertIsNotNone(frame)
        self.assertEqual(frame["output"], "Headless-2")
        self.assertEqual(frame["flip_at_us"], 1_004_100)
        self.assertEqual(frame["gpu_us"], 180)
        self.assertEqual(frame["ready_us"], 710)
        self.assertFalse(frame["missed"])
        self.assertTrue(frame["cursor_moved"])
        self.assertEqual(frame["cursor_interval_us"], 6060)

    def test_parse_pixel_line_decodes_hex_rgb(self):
        line = (
            "2026-12-07T13:00:00Z INFO floaters::backend::headless: headless_pixel "
            "output=Headless-2 submission_id=42 pixel_rgb=28b8e8 "
            "gpu_ready_ns=2000000 presented_ns=6000000 wakeup_jitter_us=85\n"
        )
        ev = mod.parse_pixel_line(line)
        self.assertIsNotNone(ev)
        self.assertEqual(ev["rgb"], 0x28B8E8)
        self.assertEqual(ev["gpu_ready_ns"], 2_000_000)
        self.assertEqual(ev["presented_ns"], 6_000_000)
        self.assertEqual(ev["wakeup_jitter_us"], 85)

    def test_finish_sample_enforces_monotonic_ordering(self):
        row = dict(phase="load", token=1, injected_ns=1_000_000)
        response = dict(event="committed", token=1, received_ns=1_200_000, commit_requested_ns=1_300_000)
        presentation = dict(event="presented", presented_ns=6_000_000)
        pixel = dict(rgb=mod.COLORS[1], gpu_ready_ns=2_500_000, presented_ns=6_000_000, wakeup_jitter_us=50)
        done = mod.finish_sample(row, response, presentation, pixel)
        self.assertEqual(done["status"], "ok")
        self.assertAlmostEqual(done["input_to_client_ms"], 0.2)
        self.assertAlmostEqual(done["input_to_gpu_ready_ms"], 1.5)
        self.assertAlmostEqual(done["end_to_end_ms"], 5.0)

        bad_pixel = pixel | {"gpu_ready_ns": 1_100_000}
        self.assertEqual(
            mod.finish_sample(row, response, presentation, bad_pixel)["status"],
            "invalid_timestamps",
        )

    def test_summarize_frames_detects_stutter_and_dropped_streaks(self):
        # 165Hz interval is ~6061 us; include a 2-frame drop (18182 us gap).
        frames = [
            dict(
                output="Headless-1",
                flip_at_us=t,
                render_us=300,
                gpu_us=150,
                ready_us=500,
                commit_us=520,
                flip_us=3000,
                missed=(t == 24_243),
                fenced=False,
                overlap=False,
                cursor_moved=False,
                cursor_interval_us=None,
            )
            for t in (0, 6_061, 24_243, 30_304)
        ]
        summary = mod.summarize_frames(
            frames, [{"name": "load", "start_ns": 0, "end_ns": 36_364_000}], 165.0
        )["load"]["Headless-1"]
        self.assertEqual(summary["frames"], 4)
        self.assertEqual(summary["missed_refreshes"], 1)
        self.assertEqual(summary["stutter_gt_1_5x"], 1)
        self.assertEqual(summary["stutter_gt_2_5x"], 1)
        self.assertEqual(summary["max_dropped_streak"], 2)


if __name__ == "__main__":
    unittest.main()
