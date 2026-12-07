"""Measure XLL startup in the emulated Excel host on machines without Excel.

The host (``emulated-host``) loads one XLL per process, calls ``xlAutoOpen``,
and answers the Excel C API callbacks that the add-in makes while opening.
These measurements cover the add-in's own load and registration cost. They do
not include Excel's startup, workbook recalculation, COM, async, or RTD.
"""

from __future__ import annotations

import hashlib
import json
import os
import platform
import random
import re
import statistics
import subprocess
import sys
from collections.abc import Iterable, Sequence
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from xlfn_excel_comparison import artifact_manifest, runner

ID = "H01"
SCHEMA = 1
IMPLEMENTATIONS = ("xlfn", "excel_dna")
LABELS = {"xlfn": "xlfn", "excel_dna": "Excel-DNA (NativeAOT)"}
VARIANTS = (0, *artifact_manifest.REGISTRATION_COUNTS)
# Worksheet functions present in both fixtures; each must be registered.
CORE_FUNCTIONS = (
    "BENCH.ALLOC.BYTES",
    "BENCH.ALLOC.TRACK",
    "BENCH.ASYNC",
    "BENCH.ASYNC.ACTIVE",
    "BENCH.ASYNC.ARM",
    "BENCH.ASYNC.FINISHED",
    "BENCH.ASYNC.RELEASE",
    "BENCH.CONTENDED",
    "BENCH.CPU",
    "BENCH.ERRNUM",
    "BENCH.ID",
    "BENCH.MAT.COPY",
    "BENCH.MAT.MAKE",
    "BENCH.MAT.MIXED",
    "BENCH.MAT.SUM",
    "BENCH.RTD",
    "BENCH.RTD.COUNT",
    "BENCH.RTD.EMITTED",
    "BENCH.RTD.PULSE",
    "BENCH.SHARED",
    "BENCH.STR.COPY",
    "BENCH.STR.IN",
    "BENCH.STR.OUT",
    "BENCH.SUM2",
    "BENCH.SUM4",
    "BENCH.SUM8",
)
# Conditions that must match for records to be summarized together.
CONDITIONS = ("ci_commit", "ci_run_id", "host_sha256", "tool_version", "runner_sources")
README_START = "<!-- emulated-startup:start -->"
README_END = "<!-- emulated-startup:end -->"
BOOTSTRAP_RESAMPLES = 2_000
# Stop instead of spending the job timeout on an add-in that cannot open.
MAX_CONSECUTIVE_FAILURES = 3


def xll_path(artifacts: Path, implementation: str, extras: int) -> Path:
    name = "benchmark.xll" if extras == 0 else f"registration-{extras}.xll"
    return artifacts / implementation / name


def sha256(path: Path) -> str:
    return artifact_manifest.sha256(path)


def runner_sources() -> str:
    digest = hashlib.sha256()
    for name in ("artifact_manifest.py", "emulated.py", "emulated_calls.py"):
        digest.update((runner.PACKAGE_DIR / name).read_bytes())
    return digest.hexdigest()


def processor_name() -> str:
    if sys.platform == "win32":
        import winreg

        try:
            with winreg.OpenKey(
                winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"
            ) as key:
                return str(winreg.QueryValueEx(key, "ProcessorNameString")[0]).strip()
        except OSError:
            pass
    return platform.processor() or platform.machine()


def environment(shard: str) -> dict[str, Any]:
    return {
        "shard": shard,
        "os": platform.platform(),
        "processor": processor_name(),
        "logical_processors": os.cpu_count(),
        "runner_image": os.environ.get("ImageOS"),
        "runner_image_version": os.environ.get("ImageVersion"),
        "github_run_id": os.environ.get("GITHUB_RUN_ID"),
        "github_run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
    }


def order(round_index: int, position: int) -> tuple[str, ...]:
    """Alternate which implementation runs first, across rounds and variants."""
    if (round_index + position) % 2 == 0:
        return IMPLEMENTATIONS
    return tuple(reversed(IMPLEMENTATIONS))


def run_host(
    command: Sequence[str],
    xll: Path,
    timeout_s: float,
    subcommand: str = "startup",
    options: Sequence[str] = (),
) -> dict[str, Any]:
    try:
        child = subprocess.run(
            [*command, subcommand, "--xll", str(xll), *options],
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=timeout_s,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return {"status": "error", "error": f"host timed out after {timeout_s} s"}
    except OSError as error:
        return {"status": "error", "error": f"cannot start host: {error}"}
    rows = [line for line in child.stdout.splitlines() if line.startswith("{")]
    if not rows:
        detail = (child.stderr or child.stdout).strip()[-2_000:]
        return {
            "status": "error",
            "error": f"host exited with {child.returncode} without a record: {detail}",
        }
    try:
        record = json.loads(rows[-1])
    except ValueError as error:
        return {"status": "error", "error": f"host printed invalid JSON: {error}"}
    record["host_exit_code"] = child.returncode
    return record


def workflow_data(text: str) -> str:
    """Escape a GitHub Actions workflow-command message."""
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def annotations(records: Sequence[dict[str, Any]]) -> list[str]:
    """Summarize failures and host compatibility as workflow commands."""
    lines = []
    for implementation in IMPLEMENTATIONS:
        mine = [r for r in records if r["implementation"] == implementation]
        failed = [r for r in mine if r["status"] != "ok"]
        if failed:
            lines.append(
                f"::error title=Emulated startup failed ({implementation})::"
                + workflow_data(
                    f"{len(failed)} of {len(mine)} sample(s) failed. "
                    f"First, variant {failed[0]['variant']}: {failed[0]['error']}"
                )
            )
        reported = [r for r in mine if "callbacks" in r]
        if reported:
            last = reported[-1]
            refused = sorted({name for r in reported for name in r.get("refused_callbacks", {})})
            lines.append(
                f"::notice title=Emulated host callbacks ({implementation})::"
                + workflow_data(
                    f"Callbacks: {json.dumps(last['callbacks'], sort_keys=True)}\n"
                    f"Refused: {', '.join(refused) or 'none'}\n"
                    f"Registrations: {json.dumps(last.get('registrations'), sort_keys=True)}\n"
                    f"Internal: {', '.join(last.get('internal_registrations', [])[:20])}"
                )
            )
    return lines


def validation_error(record: dict[str, Any], extras: int) -> str | None:
    if record.get("status") != "ok":
        return str(record.get("error", "host reported failure"))
    if record.get("auto_open_result") == 0:
        return "xlAutoOpen returned 0"
    registered = record.get("registrations", {}).get("bench_extra")
    if registered != extras:
        return f"registered {registered} BENCH.EXTRA functions, expected {extras}"
    missing = [name for name in CORE_FUNCTIONS if name not in record.get("signatures", {})]
    if missing:
        return "missing worksheet functions: " + ", ".join(missing)
    return None


def load_manifest(artifacts: Path, allow_local_artifacts: bool) -> dict[str, Any]:
    """Verify the CI artifact manifest, or allow unverified local XLLs."""
    if (artifacts / "manifest.json").is_file():
        return artifact_manifest.verify(artifacts)
    if not allow_local_artifacts:
        raise ValueError(f"CI artifact manifest is missing: {artifacts / 'manifest.json'}")
    return {"commit": None, "run_id": None, "files": {}}


def check_output(out: Path, append: bool) -> None:
    if out.exists() and out.stat().st_size > 0 and not append:
        raise ValueError(f"{out} already contains results; choose a new --out or pass --append")


def common_fields(
    manifest: dict[str, Any], host_command: Sequence[str], shard: str
) -> dict[str, Any]:
    """Fields shared by every record of one run: provenance and machine."""
    host_executable = Path(host_command[-1])
    return {
        "ci_commit": manifest["commit"],
        "ci_run_id": manifest["run_id"],
        "artifact_source": "github-actions" if manifest["commit"] else "local-unverified",
        "runner_commit": runner.checkout_commit(),
        "runner_sources": runner_sources(),
        "host_sha256": sha256(host_executable) if host_executable.is_file() else None,
        **environment(shard),
    }


def run(
    *,
    host_command: Sequence[str],
    artifacts: Path,
    out: Path,
    rounds: int,
    warmup: int,
    variants: Sequence[int] = VARIANTS,
    timeout_s: float = 120.0,
    shard: str = "local",
    allow_local_artifacts: bool = False,
    append: bool = False,
    progress: bool = True,
    annotate: bool | None = None,
) -> int:
    """Run every variant in fresh host processes and append JSONL records."""
    if annotate is None:
        annotate = os.environ.get("GITHUB_ACTIONS") == "true"
    manifest = load_manifest(artifacts, allow_local_artifacts)
    unknown = sorted(set(variants) - set(VARIANTS))
    if unknown:
        raise ValueError(f"unknown registration variants: {unknown}")
    check_output(out, append)
    common = {"schema": SCHEMA, "id": ID, **common_fields(manifest, host_command, shard)}
    out.parent.mkdir(parents=True, exist_ok=True)
    files: dict[str, dict[str, Any]] = manifest["files"]
    digests: dict[str, str] = {}
    written: list[dict[str, Any]] = []
    errors = 0
    consecutive = dict.fromkeys(IMPLEMENTATIONS, 0)
    schedule = [
        (round_index, extras, slot, implementation)
        for round_index in range(-warmup, rounds)
        for position, extras in enumerate(variants)
        for slot, implementation in enumerate(order(round_index, position))
    ]
    with out.open("a", encoding="utf-8") as stream:
        for round_index, extras, slot, implementation in schedule:
            xll = xll_path(artifacts, implementation, extras)
            relative = xll.relative_to(artifacts).as_posix()
            if relative not in digests:
                listed = files.get(relative, {}).get("sha256")
                digests[relative] = listed or sha256(xll)
            record = run_host(host_command, xll, timeout_s)
            error = validation_error(record, extras)
            record.update(
                common,
                variant=str(extras),
                implementation=implementation,
                round=round_index,
                warmup=round_index < 0,
                order=slot,
                xll_bytes=xll.stat().st_size,
                xll_sha256=digests[relative],
                measured_at=datetime.now(UTC).isoformat(timespec="seconds"),
            )
            if error is None:
                consecutive[implementation] = 0
            else:
                record.update(status="error", error=error)
                errors += 1
                consecutive[implementation] += 1
            stream.write(json.dumps(record, ensure_ascii=False) + "\n")
            stream.flush()
            written.append(record)
            if progress:
                detail = f"{record['startup_s'] * 1e3:.2f} ms" if error is None else record["error"]
                print(
                    f"round {round_index:>3} {extras:>5} {implementation:<9} {detail}",
                    flush=True,
                )
            if annotate and error is not None and consecutive[implementation] == 1:
                # Report at once: a hung add-in can exhaust the job timeout.
                print(
                    f"::error title=Emulated startup sample failed ({implementation})::"
                    + workflow_data(f"variant {extras}: {error}"),
                    flush=True,
                )
            if consecutive[implementation] >= MAX_CONSECUTIVE_FAILURES:
                print(
                    f"stopping: {implementation} failed {MAX_CONSECUTIVE_FAILURES} "
                    "consecutive samples",
                    flush=True,
                )
                break
    if annotate:
        for line in annotations(written):
            print(line, flush=True)
    return 1 if errors else 0


def load(paths: Iterable[Path]) -> list[dict[str, Any]]:
    records = []
    for path in paths:
        for line in path.read_text(encoding="utf-8").splitlines():
            if line.strip():
                records.append(json.loads(line))
    return records


def measured(records: Iterable[dict[str, Any]]) -> list[dict[str, Any]]:
    return [r for r in records if r.get("id") == ID and not r.get("warmup")]


def check_conditions(records: Sequence[dict[str, Any]]) -> dict[str, Any]:
    if not records:
        raise ValueError("no measured emulated-host records")
    conditions = {}
    for key in CONDITIONS:
        values = {json.dumps(r.get(key), sort_keys=True) for r in records}
        if len(values) != 1:
            raise ValueError(f"records differ in {key}; summarize one CI run at a time")
        conditions[key] = records[0].get(key)
    return conditions


def ratio_interval(
    numerator: Sequence[float], denominator: Sequence[float], seed: int = 0
) -> tuple[float, float]:
    """Percentile bootstrap 95% interval for a ratio of medians."""
    generator = random.Random(seed)
    ratios = []
    for _ in range(BOOTSTRAP_RESAMPLES):
        top = statistics.median(generator.choices(numerator, k=len(numerator)))
        bottom = statistics.median(generator.choices(denominator, k=len(denominator)))
        ratios.append(top / bottom)
    ratios.sort()
    return ratios[int(0.025 * len(ratios))], ratios[int(0.975 * len(ratios)) - 1]


def delta(record: dict[str, Any], key: str) -> float:
    return float(record["after"][key] - record["before"][key])


def summarize(records: Sequence[dict[str, Any]]) -> dict[str, Any]:
    """Summarize successful measured records from one CI run."""
    selected = measured(records)
    failures = [r for r in selected if r.get("status") != "ok"]
    ok = [r for r in selected if r.get("status") == "ok"]
    # A failed host may not report its own fields; compare successful samples.
    conditions = check_conditions(ok)
    rows = []
    for variant in sorted({int(r["variant"]) for r in ok}):
        groups = {
            impl: [r for r in ok if r["implementation"] == impl and int(r["variant"]) == variant]
            for impl in IMPLEMENTATIONS
        }
        if not all(groups.values()):
            continue
        row: dict[str, Any] = {"variant": variant}
        for impl, group in groups.items():
            times = [float(r["startup_s"]) for r in group]
            row[impl] = {
                "samples": len(times),
                "median_s": statistics.median(times),
                "p10_s": runner.percentile(times, 10),
                "p90_s": runner.percentile(times, 90),
                "cpu_median_s": statistics.median(float(r["startup_cpu_s"]) for r in group),
                "callback_median_s": statistics.median(float(r["callback_s"]) for r in group),
                "private_bytes_median": statistics.median(delta(r, "private_bytes") for r in group),
                "working_set_bytes_median": statistics.median(
                    delta(r, "working_set_bytes") for r in group
                ),
                "threads_median": statistics.median(delta(r, "threads") for r in group),
                "xll_bytes": group[0]["xll_bytes"],
                "registrations": group[0]["registrations"],
                # Registration callbacks are deterministic; xlFree only releases results.
                "callbacks": {
                    name: count
                    for name, count in group[0].get("callbacks", {}).items()
                    if name != "xlFree"
                },
                "refused_callbacks": sorted(
                    {name for r in group for name in r.get("refused_callbacks", {})}
                ),
            }
        dna = [float(r["startup_s"]) for r in groups["excel_dna"]]
        xlfn = [float(r["startup_s"]) for r in groups["xlfn"]]
        row["ratio"] = statistics.median(dna) / statistics.median(xlfn)
        row["ratio_ci"] = ratio_interval(dna, xlfn, seed=variant)
        shards = sorted(
            {str(r["shard"]) for r in groups["xlfn"]}
            & {str(r["shard"]) for r in groups["excel_dna"]}
        )
        row["shard_ratios"] = [
            statistics.median(
                float(r["startup_s"]) for r in groups["excel_dna"] if str(r["shard"]) == shard
            )
            / statistics.median(
                float(r["startup_s"]) for r in groups["xlfn"] if str(r["shard"]) == shard
            )
            for shard in shards
        ]
        rows.append(row)
    return {
        "conditions": conditions,
        "rows": rows,
        "failures": len(failures),
        "shards": sorted({str(r["shard"]) for r in selected}),
        "rounds_per_shard": max(
            len({r["round"] for r in selected if r["shard"] == shard})
            for shard in {r["shard"] for r in selected}
        ),
        "processors": sorted({str(r.get("processor")) for r in selected}),
        "runner_images": sorted(
            {
                f"{r.get('runner_image')} {r.get('runner_image_version')}"
                for r in selected
                if r.get("runner_image")
            }
        ),
        "measured_on": min(str(r.get("measured_at", ""))[:10] for r in selected),
    }


def format_seconds(value: float) -> str:
    for scale, unit in ((1.0, "s"), (1e-3, "ms"), (1e-6, "µs")):
        if abs(value) >= scale:
            return f"{value / scale:.3g} {unit}"
    return f"{value / 1e-9:.3g} ns"


def format_bytes(value: float) -> str:
    sign = "-" if value < 0 else ""
    value = abs(value)
    for scale, unit in ((1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")):
        if value >= scale:
            return f"{sign}{value / scale:.3g} {unit}"
    return f"{sign}{value:.0f} B"


def format_ratio(value: float) -> str:
    return f"{value:.3g}×"


def markdown(summary: dict[str, Any]) -> str:
    rows = summary["rows"]
    if not rows:
        raise ValueError("no variant has successful records for both implementations")
    lines = [
        "| Extra registered functions | xlfn | Excel-DNA (NativeAOT) "
        "| Excel-DNA ÷ xlfn (95% CI) | Per-job ratios |",
        "|---:|---:|---:|---:|---:|",
    ]
    for row in rows:
        cells = []
        for impl in IMPLEMENTATIONS:
            stats = row[impl]
            cells.append(
                f"{format_seconds(stats['median_s'])} "
                f"({format_seconds(stats['p10_s'])}–{format_seconds(stats['p90_s'])})"
            )
        low, high = row["ratio_ci"]
        label = "0 (fixture only)" if row["variant"] == 0 else f"{row['variant']:,}"
        jobs = row["shard_ratios"]
        lines.append(
            f"| {label} | {cells[0]} | {cells[1]} | "
            f"{format_ratio(row['ratio'])} ({format_ratio(low)}–{format_ratio(high)}) | "
            f"{format_ratio(min(jobs))}–{format_ratio(max(jobs))} |"
        )
    baseline = next((row for row in rows if row["variant"] == 0), rows[0])
    xlfn, dna = baseline["xlfn"], baseline["excel_dna"]

    def counts(stats: dict[str, Any]) -> str:
        registrations = stats["registrations"]
        return (
            f"{registrations['worksheet_functions']} + "
            f"{registrations['total'] - registrations['worksheet_functions']}"
        )

    lines += [
        "",
        "| Fixture without extra functions | xlfn | Excel-DNA (NativeAOT) |",
        "|---|---:|---:|",
        f"| XLL file size | {format_bytes(xlfn['xll_bytes'])} | {format_bytes(dna['xll_bytes'])} |",
        "| Registered worksheet functions + internal registrations | "
        f"{counts(xlfn)} | {counts(dna)} |",
        "| Private bytes added | "
        f"{format_bytes(xlfn['private_bytes_median'])} | "
        f"{format_bytes(dna['private_bytes_median'])} |",
        "| Working set added | "
        f"{format_bytes(xlfn['working_set_bytes_median'])} | "
        f"{format_bytes(dna['working_set_bytes_median'])} |",
        f"| Threads added | {xlfn['threads_median']:.0f} | {dna['threads_median']:.0f} |",
        "| Excel C API calls, excluding `xlFree` | "
        f"{format_calls(xlfn['callbacks'])} | {format_calls(dna['callbacks'])} |",
    ]
    conditions = summary["conditions"]
    commit = (conditions["ci_commit"] or "local")[:12]
    images = ", ".join(summary["runner_images"]) or "unknown runner image"
    processors = "; ".join(summary["processors"])
    lines += [
        "",
        f"Medians with 10th–90th percentiles of {len(summary['shards'])} job(s) × "
        f"{summary['rounds_per_shard']} rounds; each sample is a fresh process, and each job "
        "is a separate runner VM. "
        f"Measured {summary['measured_on']} at commit `{commit}` on {images} ({processors}).",
    ]
    largest = rows[-1]
    host_time = largest["xlfn"]["callback_median_s"] + largest["excel_dna"]["callback_median_s"]
    host_calls = sum(largest["xlfn"]["callbacks"].values()) + sum(
        largest["excel_dna"]["callbacks"].values()
    )
    lines += [
        "",
        f"With {largest['variant']:,} extra functions, xlfn made "
        f"{format_calls(largest['xlfn']['callbacks'])} calls and Excel-DNA made "
        f"{format_calls(largest['excel_dna']['callbacks'])}. The host answered a call in "
        f"about {format_seconds(host_time / max(1, host_calls))}; Excel answers more slowly, "
        "so these times understate the cost of every call, most for the add-in that makes "
        "more of them.",
    ]
    if summary["failures"]:
        lines.append(f"{summary['failures']} failed sample(s) were excluded.")
    return "\n".join(lines) + "\n"


def format_calls(callbacks: dict[str, int]) -> str:
    detail = ", ".join(
        f"{count:,} `{name}`"
        for name, count in sorted(callbacks.items(), key=lambda item: (-item[1], item[0]))
    )
    return f"{sum(callbacks.values()):,} ({detail})" if detail else "0"


def update_readme(
    path: Path, content: str, start: str = README_START, end: str = README_END
) -> None:
    text = path.read_text(encoding="utf-8")
    pattern = re.compile(re.escape(start) + r".*?" + re.escape(end), re.DOTALL)
    if len(pattern.findall(text)) != 1:
        raise ValueError(f"{path} must contain one {start} … {end} block")
    replacement = f"{start}\n{content.rstrip()}\n{end}"
    path.write_text(pattern.sub(lambda _: replacement, text), encoding="utf-8")
