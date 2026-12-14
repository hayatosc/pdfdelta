"""Pin the oracle tokeniser and normalisation used by flow_eval.

The PyMuPDF order oracle in ``flow_eval.oracle_page_tokens`` calls ``tokenize``
and the order-agreement columns compare the oracle with the flow tokens under
``metric_token``/``metric_tokens``. Those functions are separate from quote
matching: quotes use ``split_token_edges`` so an extracted ``10th`` can match
``10``/``th`` without changing the oracle. A change to the shared helpers that
alters the oracle previously moved the reported order agreement by up to 0.09,
so this test pins the Phase N normalisation.
"""

import gzip
import json
import pathlib
import tempfile
import unittest

import flow_eval


def write_report(directory: pathlib.Path, report: dict, tokens: dict) -> pathlib.Path:
    path = directory / "pair.json.gz"
    with gzip.open(path, "wt", encoding="utf-8") as stream:
        json.dump(report, stream)
    for side, texts in tokens.items():
        with gzip.open(flow_eval.token_sidecar(path, side), "wt", encoding="utf-8") as stream:
            for text in texts:
                stream.write(json.dumps(text) + "\n")
    return path


class OracleTokenizerTests(unittest.TestCase):
    def test_oracle_tokenizer_keeps_digit_letter_runs(self):
        self.assertEqual(
            flow_eval.tokenize("10th Edition / December 2020"),
            ["10th", "Edition", "/", "December", "2020"],
        )
        self.assertEqual(
            flow_eval.tokenize("w3 and 03762v6 and 2024"),
            ["w3", "and", "03762v6", "and", "2024"],
        )
        self.assertEqual(flow_eval.tokenize("A2B"), ["A2B"])

    def test_oracle_tokenizer_splits_punctuation_and_cjk(self):
        self.assertEqual(flow_eval.tokenize("a,b"), ["a", ",", "b"])
        self.assertEqual(flow_eval.tokenize("設定"), ["設", "定"])
        self.assertEqual(flow_eval.tokenize("word\u00a0word"), ["word", "word"])

    def test_quote_edge_split_is_separate_from_the_oracle(self):
        self.assertEqual(flow_eval.split_token_edges("10th"), ["10", "th"])
        self.assertEqual(flow_eval.split_token_edges("03762v6"), ["03762", "v", "6"])
        self.assertEqual(flow_eval.split_token_edges("w3"), ["w", "3"])
        self.assertEqual(flow_eval.split_token_edges("2024"), ["2024"])

    def test_metric_normalisation(self):
        self.assertEqual(flow_eval.metric_token("\u00ad"), "")
        self.assertEqual(flow_eval.metric_token("\ufb01"), "fi")
        self.assertEqual(flow_eval.metric_token("e\u0301"), "\u00e9")
        self.assertEqual(flow_eval.metric_token("\u201cquoted\u201d"), '"quoted"')
        self.assertEqual(flow_eval.metric_token("\u2014"), "-")
        self.assertEqual(flow_eval.metric_token("a\u200bb"), "ab")
        self.assertEqual(flow_eval.metric_tokens(["a", "", "b"]), ["a", "b"])

    def test_order_agreement_uses_token_sequences(self):
        self.assertEqual(
            flow_eval.oracle_order_agreement(
                ["a", "b", "c"], ["a", "b", "c"]
            ),
            (1.0, 3),
        )
        self.assertEqual(
            flow_eval.oracle_order_agreement(["a", "c"], ["a", "b", "c"]),
            (2 / 3, 3),
        )
        self.assertEqual(flow_eval.oracle_order_agreement([], []), (1.0, 0))

    def test_change_ranges_skip_changes_that_keep_the_text(self):
        # The CLI spells kinds with hyphens; layout-only and reading-order
        # spans keep their text and must not count as content changes.
        changes = [
            {"kind": "replace", "old": [0, 1], "new": [0, 1]},
            {"kind": "layout-only", "old": [1, 4], "new": [1, 4]},
            {"kind": "reading-order", "old": [4, 6], "new": [4, 6]},
        ]
        self.assertEqual(flow_eval.change_ranges(changes, "old"), [(0, 1, "replace")])

    def test_kind_totals_use_report_field_names(self):
        changes = [
            {"kind": "layout-only", "old": [1, 4], "new": [1, 4]},
            {"kind": "move", "old": [4, 6], "new": [7, 9]},
        ]
        totals = flow_eval.kind_totals(changes)
        self.assertEqual(totals["layout_only_old"], 3)
        self.assertEqual(totals["move_new"], 2)



class NgramDiagnosticTests(unittest.TestCase):
    CHANGES = [{"kind": "replace", "old": [1, 2], "new": [1, 2]}]
    TOKENS = {"old": ["a", "b", "c"], "new": ["a", "x", "c"]}

    def test_a_report_without_geometry_is_refused_not_scored_as_zero(self):
        with tempfile.TemporaryDirectory() as directory:
            report = write_report(
                pathlib.Path(directory), {"changes": self.CHANGES}, self.TOKENS
            )
            with self.assertRaisesRegex(ValueError, "--geometry"):
                flow_eval.scan_side(report, "old", self.CHANGES, [], with_geometry=True)

    def test_streamed_geometry_places_changed_tokens(self):
        geometry = [
            {"page": 1, "bounds": [0.0, 10.0, 5.0, 20.0], "text": text}
            for text in self.TOKENS["old"]
        ]
        with tempfile.TemporaryDirectory() as directory:
            report = write_report(
                pathlib.Path(directory),
                {"changes": self.CHANGES, "old_geometry": geometry},
                self.TOKENS,
            )
            self.assertEqual(flow_eval.stream_changes(report), self.CHANGES)
            scan = flow_eval.scan_side(report, "old", self.CHANGES, [], with_geometry=True)
        self.assertEqual(scan["changed_records"], [("b", 1, 15.0)])


if __name__ == "__main__":
    unittest.main()
