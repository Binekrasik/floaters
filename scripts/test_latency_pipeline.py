#!/usr/bin/env python3
"""Check sample identity, timestamp provenance and missing-response accounting."""
import importlib.util
from pathlib import Path
import sys
import json
import tempfile
import unittest

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("latency_pipeline", Path(__file__).with_name("latency-test.py"))
pipeline = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pipeline)


class LatencyAccounting(unittest.TestCase):
    def setUp(self):
        self.row = dict(phase="load", token=1, injected_ns=1_000_000)
        self.response = dict(event="committed", token=1, received_ns=2_000_000, commit_requested_ns=3_000_000)

    def test_stale_same_color_is_not_a_response(self):
        stale = self.response | {"received_ns": 900_000}
        self.assertIsNone(pipeline.match_response([stale], 1, self.row["injected_ns"]))
        self.assertIs(pipeline.match_response([stale, self.response], 1, 1_000_000), self.response)

    def test_pixel_must_match_color_and_postdate_commit(self):
        pixels = [dict(event="pixel", rgb=pipeline.COLORS[1], observed_ns=2_500_000),
                  dict(event="pixel", rgb=pipeline.COLORS[0], observed_ns=4_000_000),
                  dict(event="pixel", rgb=pipeline.COLORS[1], observed_ns=5_000_000)]
        self.assertIs(pipeline.match_endpoint("headless", pixels, self.response), pixels[2])
        row = pipeline.finish_sample(self.row, self.response, pixels[2], "headless")
        self.assertEqual(row["end_to_end_ms"], 4)
        self.assertEqual(row["input_to_client_ms"], 1)
        self.assertEqual(row["client_response_ms"], 1)

    def test_presentation_is_paired_to_the_exact_commit(self):
        stale = self.response | dict(event="presented", received_ns=900_000)
        discarded = self.response | dict(event="discarded")
        self.assertIs(pipeline.match_endpoint("native", [stale, discarded], self.response), discarded)
        row = pipeline.finish_sample(self.row, self.response, discarded, "native")
        self.assertEqual(row["status"], "discarded")
        self.assertNotIn("end_to_end_ms", row)

    def test_native_uses_presentation_time_not_feedback_delivery_time(self):
        endpoint = self.response | dict(event="presented", presented_ns=6_000_000,
                                       feedback_received_ns=90_000_000, flags=7)
        row = pipeline.finish_sample(self.row, self.response, endpoint, "native")
        self.assertEqual(row["end_to_end_ms"], 5)
        endpoint["flags"] = 1
        self.assertEqual(pipeline.finish_sample(self.row, self.response, endpoint, "native")["status"],
                         "no_hardware_timestamp")

    def test_negative_latency_is_invalid_instead_of_clamped(self):
        endpoint = dict(event="pixel", observed_ns=2_000_000)
        self.assertEqual(pipeline.finish_sample(self.row, self.response, endpoint, "headless")["status"],
                         "invalid_timestamps")

    def test_missing_and_discarded_samples_stay_in_denominator(self):
        rows = [self.row | dict(status="ok", end_to_end_ms=5, input_to_client_ms=1, client_response_ms=1),
                self.row | dict(status="response_timeout"), self.row | dict(status="discarded")]
        summary = pipeline.summarize(rows, [])["load"]
        self.assertEqual(summary["attempted"], 3)
        self.assertEqual(summary["successful"], 1)
        self.assertEqual(summary["end_to_end_ms"]["p95"], 5)
        self.assertIsNone(pipeline.summarize([], [])["load"]["end_to_end_ms"]["p95"])

    def test_observation_intervals_exclude_idle_between_capture_runs(self):
        with tempfile.TemporaryDirectory() as directory:
            artifacts = Path(directory)
            events = [dict(observed_ns=at, capture_run=run) for at, run in
                      [(1_000_000, 1), (17_000_000, 1), (500_000_000, 2), (518_000_000, 2)]]
            (artifacts / "observer.log").write_text("".join(json.dumps(e) + "\n" for e in events))
            summary = {"baseline": {}}
            pipeline.observation_intervals(artifacts, [dict(name="baseline", start_ns=0, end_ns=600_000_000)], summary)
            self.assertEqual(summary["baseline"]["observation_interval_ms"],
                             dict(median=16, p95=18, p99=18, worst=18))

    def test_percentiles_include_the_tail_at_small_sample_sizes(self):
        self.assertEqual(pipeline.distribution([1, 2, 40])["p95"], 40)


if __name__ == "__main__":
    unittest.main()
