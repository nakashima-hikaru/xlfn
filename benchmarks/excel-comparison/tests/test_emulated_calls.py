"""Tests for the emulated-host call and thread-scaling driver and report."""

from __future__ import annotations

import json
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

from test_emulated import write_artifacts
from typer.testing import CliRunner

from xlfn_excel_comparison import cli, emulated, emulated_calls

# Stands in for emulated-excel-host.exe. Excel-DNA calls take three times as
# long; on several threads xlfn scales linearly and Excel-DNA not at all.
FAKE_HOST = textwrap.dedent(
    """
    import json, sys
    from pathlib import Path

    command = sys.argv[1]
    xll = Path(sys.argv[sys.argv.index("--xll") + 1])
    dna = xll.parent.name == "excel_dna"
    record = {{
        "schema": 1, "tool": "fake", "tool_version": "0", "status": "ok",
        "auto_open_result": 1, "startup_s": 0.01,
        "callbacks": {{"xlfRegister": 3}}, "refused_callbacks": {{}},
    }}
    if command == "calls":
        record["workloads"] = [
            {{"name": "id", "function": "BENCH.ID", "type_text": "QE$" if dna else "QB$",
              "thread_safe": 1, "status": "ok", "median_s": 3e-8 if dna else 1e-8,
              "callbacks_per_call": 0.0}},
            {{"name": "str-out-ja-4096", "function": "BENCH.STR.OUT",
              "type_text": "QEL$" if dna else "QJA$", "thread_safe": 1, "status": "ok",
              "median_s": 3e-6 if dna else 1e-6,
              "callbacks_per_call": 1.0 if dna else 0.0}},
        ]
        if dna and {fail}:
            record["workloads"][1].update(status="error", error="returned 1, expected 2")
    else:
        threads = [int(n) for n in sys.argv[sys.argv.index("--threads") + 1].split(",")]
        record["workloads"] = [
            {{"name": "id", "function": "BENCH.ID", "type_text": "QE$" if dna else "QB$",
              "thread_safe": 1, "status": "ok", "calls_per_thread": 100, "repeats": 2,
              "runs": [{{"threads": n, "wall_median_s": 0.01, "wall_min_s": 0.01,
                         "calls_per_s": 1e6 if dna else 3e6 * n}} for n in threads]}},
        ]
    print(json.dumps(record))
    """
)


def fake_host(directory: Path, *, fail: bool = False) -> list[str]:
    script = directory / "fake_calls_host.py"
    script.write_text(FAKE_HOST.format(fail=fail), encoding="utf-8")
    return [sys.executable, str(script)]


def run(
    root: Path,
    measure: str,
    shard: str = "1",
    *,
    fail: bool = False,
    threads: tuple[int, ...] = emulated_calls.DEFAULT_THREADS,
) -> Path:
    artifacts = root / "artifacts"
    if not artifacts.exists():
        write_artifacts(artifacts)
    out = root / f"{measure}-{shard}.jsonl"
    emulated_calls.run(
        measure=measure,
        host_command=fake_host(root, fail=fail),
        artifacts=artifacts,
        out=out,
        rounds=3,
        warmup=1,
        shard=shard,
        threads=threads,
        progress=False,
    )
    return out


class CallsTests(unittest.TestCase):
    def test_run_and_summarize_single_thread_calls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            records = emulated.load([run(root, "calls", "1"), run(root, "calls", "2")])
            self.assertEqual(len(records), 2 * 4 * 2)
            self.assertTrue(all(r["id"] == "H02" and r["status"] == "ok" for r in records))
            summary = emulated_calls.summarize(records, "calls")
            self.assertEqual([row["name"] for row in summary["rows"]], ["id", "str-out-ja-4096"])
            first = summary["rows"][0]
            self.assertAlmostEqual(first["ratio"], 3.0)
            self.assertEqual(len(first["shard_ratios"]), 2)
            self.assertEqual(first["type_text"], {"xlfn": "QB$", "excel_dna": "QE$"})
            self.assertEqual(summary["processes_per_shard"], 3)
            report = emulated_calls.markdown(summary)
            self.assertIn("| `BENCH.ID`, 1 number | 10 ns | 30 ns | 3× (3×–3×) | 3×–3× |", report)
            self.assertIn("`BENCH.STR.OUT`, 4,096 Japanese characters", report)
            self.assertIn("| `BENCH.ID` | `QB$` | `QE$` |", report)
            self.assertIn("2 job(s) × 3 processes", report)
            self.assertIn("Excel-DNA (NativeAOT) `BENCH.STR.OUT` 1 per call", report)

    def test_failed_workloads_fail_the_sample(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            records = emulated.load([run(root, "calls", fail=True)])
            failed = [r for r in records if r["status"] != "ok"]
            self.assertEqual(len(failed), emulated.MAX_CONSECUTIVE_FAILURES)
            self.assertIn("str-out-ja-4096: returned 1, expected 2", failed[0]["error"])
            with self.assertRaisesRegex(ValueError, "no measured"):
                emulated_calls.summarize(
                    [r for r in records if r["implementation"] == "excel_dna"], "calls"
                )

    def test_validation_rejects_refused_callbacks(self) -> None:
        record = {"status": "ok", "refused_callbacks": {"xlCoerce": 2}, "workloads": [{}]}
        self.assertEqual(emulated_calls.validation_error(record), "refused Excel calls: xlCoerce")

    def test_describe_names_arguments(self) -> None:
        self.assertEqual(emulated_calls.describe("sum8"), "8 numbers")
        self.assertEqual(emulated_calls.describe("str-in-ascii-8"), "8 ASCII characters")
        self.assertEqual(emulated_calls.describe("mat-sum-1000x100"), "1,000×100 numbers")
        self.assertEqual(emulated_calls.describe("mat-mixed-10x10"), "10×10 mixed cells")
        self.assertEqual(emulated_calls.describe("mat-make-10x10"), "makes 10×10 numbers")

    def test_annotations_list_each_workload(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            records = emulated.load([run(Path(tmp), "calls")])
        lines = emulated_calls.annotations("calls", records)
        self.assertEqual(len(lines), 2)
        self.assertIn("id [QB$] 10 ns, 0 callbacks per call", lines[0])


class ThreadsTests(unittest.TestCase):
    def test_run_and_summarize_thread_scaling(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            records = emulated.load([run(Path(tmp), "threads", threads=(1, 2, 4))])
        self.assertTrue(all(r["id"] == "H03" and r["status"] == "ok" for r in records))
        summary = emulated_calls.summarize(records, "threads")
        entries = summary["rows"][0]["threads"]
        self.assertEqual([entry["threads"] for entry in entries], [1, 2, 4])
        self.assertAlmostEqual(entries[2]["xlfn"]["scaling"], 4.0)
        self.assertAlmostEqual(entries[2]["excel_dna"]["scaling"], 1.0)
        self.assertAlmostEqual(entries[2]["ratio"], 12.0)
        report = emulated_calls.markdown(summary)
        self.assertIn("| `BENCH.ID`, 1 number | 1 | 3 M/s (1.00×) | 1 M/s (1.00×) | 3×", report)
        self.assertIn("|  | 4 | 12 M/s (4.00×) | 1 M/s (1.00×) | 12×", report)

    def test_cli_runs_and_reports_into_the_readme(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            run(root, "threads", shard="2", threads=(1, 2))
            start, end = emulated_calls.MARKERS["threads"]
            readme = root / "README.md"
            readme.write_text(f"{start}\n{end}\n", encoding="utf-8")
            result = CliRunner().invoke(
                cli.app,
                [
                    "emulated-calls-report",
                    str(root / "threads-2.jsonl"),
                    "--measure",
                    "threads",
                    "--json",
                    str(root / "summary.json"),
                    "--update-readme",
                    str(readme),
                ],
            )
            self.assertEqual(result.exit_code, 0, result.output)
            self.assertIn("| 2 | 6 M/s (2.00×)", readme.read_text(encoding="utf-8"))
            summary = json.loads((root / "summary.json").read_text(encoding="utf-8"))
            self.assertEqual(summary["measure"], "threads")


if __name__ == "__main__":
    unittest.main()
