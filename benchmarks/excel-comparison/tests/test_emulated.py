"""Tests for the emulated-host startup driver and report."""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

from typer.testing import CliRunner

from xlfn_excel_comparison import artifact_manifest, cli, emulated

# Stands in for emulated-excel-host.exe: Excel-DNA takes five times as long.
FAKE_HOST = textwrap.dedent(
    """
    import json, sys
    from pathlib import Path

    CORE = {core!r}
    xll = Path(sys.argv[sys.argv.index("--xll") + 1])
    implementation = xll.parent.name
    extras = 0 if xll.stem == "benchmark" else int(xll.stem.split("-")[1])
    if implementation == "excel_dna" and extras == {fail_extras}:
        print("no record", file=sys.stderr)
        sys.exit(1)
    if implementation == "excel_dna" and extras == {drop_core_extras}:
        CORE = CORE[1:]
    base = 0.010 if implementation == "xlfn" else 0.050
    startup = base * (1 + extras / 1000)
    record = {{
        "schema": 1,
        "tool": "fake",
        "tool_version": "0",
        "status": "ok",
        "auto_open_result": 1,
        "startup_s": startup,
        "startup_cpu_s": startup / 2,
        "callback_s": startup / 10,
        "before": {{"private_bytes": 1000, "working_set_bytes": 2000, "threads": 1}},
        "after": {{"private_bytes": 5000, "working_set_bytes": 9000, "threads": 3}},
        "callbacks": {{"xlfRegister": len(CORE) + extras, "xlFree": 3, "xlGetName": 1}},
        "refused_callbacks": {{"function 16386 (0x4002)": 1}} if implementation == "excel_dna" else {{}},
        "registrations": {{"total": len(CORE) + extras + 2, "worksheet_functions": len(CORE) + extras,
                           "commands": 1, "hidden": 1, "bench_extra": extras}},
        "signatures": {{name: "BB$" for name in CORE}},
    }}
    print("diagnostic line")
    print(json.dumps(record))
    """
)


def write_artifacts(root: Path) -> None:
    for relative in artifact_manifest.FILES:
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        mz = bytearray(64)
        mz[:2] = b"MZ"
        mz[0x3C:0x40] = (64).to_bytes(4, "little")
        path.write_bytes(bytes(mz) + b"PE\0\0" + (0x8664).to_bytes(2, "little") + relative.encode())
    artifact_manifest.create(root, "a" * 40, "42", "1")


def fake_host(directory: Path, *, fail_extras: int = -1, drop_core_extras: int = -1) -> list[str]:
    script = directory / "fake_host.py"
    script.write_text(
        FAKE_HOST.format(
            core=emulated.CORE_FUNCTIONS,
            fail_extras=fail_extras,
            drop_core_extras=drop_core_extras,
        ),
        encoding="utf-8",
    )
    return [sys.executable, str(script)]


class EmulatedRunTests(unittest.TestCase):
    def test_order_alternates_between_rounds_and_variants(self) -> None:
        self.assertEqual(emulated.order(0, 0), ("xlfn", "excel_dna"))
        self.assertEqual(emulated.order(0, 1), ("excel_dna", "xlfn"))
        self.assertEqual(emulated.order(1, 0), ("excel_dna", "xlfn"))
        self.assertEqual(emulated.order(-1, 1), ("xlfn", "excel_dna"))

    def test_run_records_every_sample_and_report_compares_medians(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifacts = root / "artifacts"
            write_artifacts(artifacts)
            out = root / "results.jsonl"
            code = emulated.run(
                host_command=fake_host(root),
                artifacts=artifacts,
                out=out,
                rounds=3,
                warmup=1,
                shard="job-1",
                progress=False,
            )
            self.assertEqual(code, 0)
            records = emulated.load([out])
            self.assertEqual(len(records), 4 * len(emulated.VARIANTS) * 2)
            self.assertEqual(sum(r["warmup"] for r in records), len(emulated.VARIANTS) * 2)
            self.assertTrue(all(r["status"] == "ok" for r in records))
            first = records[0]
            self.assertEqual((first["ci_commit"], first["ci_run_id"]), ("a" * 40, "42"))
            self.assertEqual(first["artifact_source"], "github-actions")
            self.assertEqual(
                first["xll_sha256"],
                artifact_manifest.sha256(artifacts / first["implementation"] / "benchmark.xll"),
            )
            with self.assertRaisesRegex(ValueError, "already contains results"):
                emulated.run(
                    host_command=fake_host(root),
                    artifacts=artifacts,
                    out=out,
                    rounds=1,
                    warmup=0,
                    progress=False,
                )

            summary = emulated.summarize(records)
            self.assertEqual([row["variant"] for row in summary["rows"]], [0, 10, 100, 1000, 5000])
            baseline = summary["rows"][0]
            self.assertAlmostEqual(baseline["ratio"], 5.0)
            low, high = baseline["ratio_ci"]
            self.assertLessEqual(low, 5.0)
            self.assertGreaterEqual(high, 5.0)
            self.assertEqual(baseline["xlfn"]["samples"], 3)
            self.assertEqual(baseline["xlfn"]["private_bytes_median"], 4000)
            self.assertEqual(baseline["xlfn"]["threads_median"], 2)
            self.assertEqual(
                baseline["excel_dna"]["refused_callbacks"], ["function 16386 (0x4002)"]
            )
            self.assertEqual(summary["rounds_per_shard"], 3)
            report = emulated.markdown(summary)
            self.assertIn("| 0 (fixture only) | 10 ms", report)
            self.assertIn("| 5,000 | 60 ms", report)
            self.assertIn("| 5× (5×–5×) | 5×–5× |", report)
            self.assertIn("1 job(s) × 3 rounds", report)
            self.assertIn("`aaaaaaaaaaaa`", report)
            self.assertIn("| 27 (26 `xlfRegister`, 1 `xlGetName`) |", report)
            self.assertIn("xlfn made 5,027 (5,026 `xlfRegister`, 1 `xlGetName`) calls", report)

    def test_failed_and_invalid_samples_are_kept_but_excluded(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifacts = root / "artifacts"
            write_artifacts(artifacts)
            out = root / "results.jsonl"
            code = emulated.run(
                host_command=fake_host(root, fail_extras=10, drop_core_extras=100),
                artifacts=artifacts,
                out=out,
                rounds=2,
                warmup=0,
                variants=(0, 10, 100),
                progress=False,
            )
            self.assertEqual(code, 1)
            records = emulated.load([out])
            failed = [r for r in records if r["status"] != "ok"]
            self.assertEqual(len(failed), 4)
            self.assertTrue(
                any("without a record" in r["error"] and "no record" in r["error"] for r in failed)
            )
            self.assertTrue(
                any("missing worksheet functions: BENCH.ALLOC.BYTES" in r["error"] for r in failed)
            )
            summary = emulated.summarize(records)
            self.assertEqual([row["variant"] for row in summary["rows"]], [0])
            self.assertEqual(summary["failures"], 4)
            self.assertIn("4 failed sample(s) were excluded.", emulated.markdown(summary))

    def test_run_stops_after_consecutive_failures(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifacts = root / "artifacts"
            write_artifacts(artifacts)
            out = root / "results.jsonl"
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                code = emulated.run(
                    host_command=fake_host(root, fail_extras=0),
                    artifacts=artifacts,
                    out=out,
                    rounds=10,
                    warmup=0,
                    variants=(0,),
                    annotate=True,
                )
            self.assertEqual(code, 1)
            records = emulated.load([out])
            failed = [r for r in records if r["status"] != "ok"]
            self.assertEqual(len(failed), emulated.MAX_CONSECUTIVE_FAILURES)
            self.assertLess(len(records), 20)
            output = stdout.getvalue()
            self.assertEqual(
                output.count("::error title=Emulated startup sample failed (excel_dna)::"), 1
            )
            self.assertIn("stopping: excel_dna failed 3 consecutive samples", output)

    def test_run_rejects_missing_manifest_and_unknown_variants(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaisesRegex(ValueError, "manifest is missing"):
                emulated.run(
                    host_command=fake_host(root),
                    artifacts=root,
                    out=root / "out.jsonl",
                    rounds=1,
                    warmup=0,
                    progress=False,
                )
            write_artifacts(root / "artifacts")
            with self.assertRaisesRegex(ValueError, "unknown registration variants"):
                emulated.run(
                    host_command=fake_host(root),
                    artifacts=root / "artifacts",
                    out=root / "out.jsonl",
                    rounds=1,
                    warmup=0,
                    variants=(7,),
                    progress=False,
                )


class AnnotationTests(unittest.TestCase):
    def test_annotations_report_failures_and_refused_callbacks(self) -> None:
        records = [
            {
                "implementation": "xlfn",
                "variant": "0",
                "status": "ok",
                "callbacks": {"xlfRegister": 3},
                "refused_callbacks": {},
                "registrations": {"total": 3},
                "internal_registrations": ["handler"],
            },
            {
                "implementation": "excel_dna",
                "variant": "10",
                "status": "error",
                "error": "100% broken\nsecond line",
            },
            {
                "implementation": "excel_dna",
                "variant": "0",
                "status": "ok",
                "callbacks": {"xlfRegister": 2},
                "refused_callbacks": {"xlCoerce": 1},
            },
        ]
        lines = emulated.annotations(records)
        self.assertEqual(len(lines), 3)
        self.assertTrue(lines[0].startswith("::notice title=Emulated host callbacks (xlfn)::"))
        self.assertIn("Refused: none%0A", lines[0])
        self.assertIn(
            "::error title=Emulated startup failed (excel_dna)::1 of 2 sample(s) failed. "
            "First, variant 10: 100%25 broken%0Asecond line",
            lines,
        )
        self.assertIn("Refused: xlCoerce%0A", lines[2])


class EmulatedReportTests(unittest.TestCase):
    def test_summarize_rejects_records_from_different_runs(self) -> None:
        base = {"id": emulated.ID, "warmup": False, "status": "ok", "shard": "1", "round": 0}
        records = [
            {**base, **{key: "x" for key in emulated.CONDITIONS}},
            {**base, **{key: "x" for key in emulated.CONDITIONS}, "ci_run_id": "y"},
        ]
        with self.assertRaisesRegex(ValueError, "differ in ci_run_id"):
            emulated.summarize(records)

    def test_update_readme_replaces_only_the_marker_block(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            readme = Path(tmp) / "README.md"
            readme.write_text(
                f"# Title\n\n{emulated.README_START}\nold\n{emulated.README_END}\n\nTail\n",
                encoding="utf-8",
            )
            emulated.update_readme(readme, "| new |\n")
            self.assertEqual(
                readme.read_text(encoding="utf-8"),
                f"# Title\n\n{emulated.README_START}\n| new |\n{emulated.README_END}\n\nTail\n",
            )
            readme.write_text("no markers\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "must contain one"):
                emulated.update_readme(readme, "x")

    def test_formatting_chooses_readable_units(self) -> None:
        self.assertEqual(emulated.format_seconds(0.0123), "12.3 ms")
        self.assertEqual(emulated.format_seconds(2.5), "2.5 s")
        self.assertEqual(emulated.format_seconds(0.0000456), "45.6 µs")
        self.assertEqual(emulated.format_bytes(3 * 1024 * 1024), "3 MiB")
        self.assertEqual(emulated.format_bytes(-2048), "-2 KiB")
        self.assertEqual(emulated.format_ratio(12.345), "12.3×")

    def test_cli_report_writes_markdown_json_and_readme(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifacts = root / "artifacts"
            write_artifacts(artifacts)
            results = []
            for shard in ("1", "2"):
                out = root / f"results-{shard}.jsonl"
                emulated.run(
                    host_command=fake_host(root),
                    artifacts=artifacts,
                    out=out,
                    rounds=2,
                    warmup=0,
                    variants=(0, 10),
                    shard=shard,
                    progress=False,
                )
                results.append(str(out))
            readme = root / "README.md"
            readme.write_text(f"{emulated.README_START}\n{emulated.README_END}\n", encoding="utf-8")
            result = CliRunner().invoke(
                cli.app,
                [
                    "emulated-report",
                    *results,
                    "--markdown",
                    str(root / "report.md"),
                    "--json",
                    str(root / "summary.json"),
                    "--update-readme",
                    str(readme),
                ],
            )
            self.assertEqual(result.exit_code, 0, result.output)
            report = (root / "report.md").read_text(encoding="utf-8")
            self.assertIn("2 job(s) × 2 rounds", report)
            self.assertIn(report.rstrip(), readme.read_text(encoding="utf-8"))
            summary = json.loads((root / "summary.json").read_text(encoding="utf-8"))
            self.assertEqual(len(summary["rows"][0]["shard_ratios"]), 2)


if __name__ == "__main__":
    unittest.main()
