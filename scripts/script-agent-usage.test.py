import unittest
from unittest.mock import patch

from genehub_agent import usage as accounting


class ScriptAgentUsageTest(unittest.TestCase):
    def span(self, usage, first, last, chars):
        text = "x" * chars
        with patch.object(accounting, "now_ms", side_effect=[first, last]):
            accounting.record_visible_output(usage, text[:1])
            accounting.record_visible_output(usage, text[1:])

    def test_live_rate_from_reported_tokens(self):
        usage = accounting.Usage()
        usage.output_tokens = 120
        self.span(usage, 1_000, 2_900, 480)
        with patch.object(accounting, "now_ms", return_value=3_000):
            live = accounting.with_live_output_rate(usage).to_wire()
        self.assertEqual(live["avgOutputRateTps"], 60)
        self.assertFalse(live["outputRateEstimated"])
        self.assertNotIn("avgOutputRateTps", usage.to_wire())
        self.assertEqual(usage.span_started_at_ms, 1_000)

    def test_rate_sums_all_rounds(self):
        usage = accounting.Usage()
        usage.output_tokens = 360
        for start in [100, 6_100, 12_100]:
            with patch.object(accounting, "now_ms", return_value=start):
                accounting.record_round_start(usage)
            self.span(usage, start + 500, start + 2_500, 480)
        accounting.finalize_output_rate(usage)
        self.assertEqual(usage.to_wire()["avgOutputRateTps"], 60)
        self.assertEqual(usage.active_output_ms, 6_000)

    def test_rate_excludes_tool_gaps(self):
        usage = accounting.Usage()
        usage.output_tokens = 120
        self.span(usage, 1_000, 3_000, 480)
        with patch.object(accounting, "now_ms", return_value=63_000):
            accounting.record_round_start(usage)
        self.span(usage, 63_000, 64_000, 4)
        accounting.finalize_output_rate(usage)
        self.assertEqual(usage.to_wire()["avgOutputRateTps"], 40)

    def test_live_rate_marks_visible_text_estimate(self):
        usage = accounting.Usage()
        self.span(usage, 1_000, 2_900, 480)
        with patch.object(accounting, "now_ms", return_value=3_000):
            live = accounting.with_live_output_rate(usage).to_wire()
        self.assertEqual(live["avgOutputRateTps"], 60)
        self.assertTrue(live["outputRateEstimated"])

    def test_live_rate_absent_without_output(self):
        self.assertNotIn("avgOutputRateTps", accounting.with_live_output_rate(accounting.Usage()).to_wire())

    def test_one_chunk_per_round_uses_first_and_last_output(self):
        usage = accounting.Usage()
        usage.output_tokens = 100
        self.span(usage, 1_000, 1_000, 200)
        with patch.object(accounting, "now_ms", return_value=5_000):
            accounting.record_round_start(usage)
        self.span(usage, 5_000, 5_000, 200)
        accounting.finalize_output_rate(usage)
        self.assertEqual(usage.to_wire()["avgOutputRateTps"], 25)

    def test_final_rate_prefers_reported_tokens(self):
        usage = accounting.Usage()
        usage.output_tokens = 200
        self.span(usage, 1_000, 3_000, 40)
        accounting.finalize_output_rate(usage)
        wire = usage.to_wire()
        self.assertEqual(wire["avgOutputRateTps"], 100)
        self.assertFalse(wire["outputRateEstimated"])
        self.assertIsNone(usage.span_started_at_ms)


if __name__ == "__main__":
    unittest.main()
