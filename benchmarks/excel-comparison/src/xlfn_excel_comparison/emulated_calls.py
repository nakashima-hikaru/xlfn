"""Measure worksheet-function calls in the emulated Excel host.

The host opens one XLL, then calls the fixture's paired ``BENCH.*`` functions
through their registered exports, with the argument forms named by each
add-in's type text (``calls``), or calls the thread-safe ones from several
threads at once (``threads``). Every result is checked. A call includes reading
the result as Excel copies it into a cell and ``xlAutoFree12`` when the result
asks for it; Excel's own work per cell is not included.
"""

from __future__ import annotations

import json
import os
import statistics
from collections.abc import Sequence
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from xlfn_excel_comparison import runner
from xlfn_excel_comparison.emulated import (
    IMPLEMENTATIONS,
    LABELS,
    MAX_CONSECUTIVE_FAILURES,
    check_conditions,
    check_output,
    common_fields,
    format_ratio,
    format_seconds,
    load_manifest,
    order,
    ratio_interval,
    run_host,
    sha256,
    workflow_data,
    xll_path,
)

SCHEMA = 1
IDS = {"calls": "H02", "threads": "H03"}
DEFAULT_THREADS = (1, 2, 4, 8)
MARKERS = {
    "calls": ("<!-- emulated-calls:start -->", "<!-- emulated-calls:end -->"),
    "threads": ("<!-- emulated-threads:start -->", "<!-- emulated-threads:end -->"),
}
DESCRIPTIONS = {
    "id": "1 number",
    "errnum": "returns `#NUM!`",
    "cpu-10us": "10 µs of work",
    "shared": "reads add-in state",
}


def describe(name: str) -> str:
    """Describe a workload's arguments for a table row."""
    if name in DESCRIPTIONS:
        return DESCRIPTIONS[name]
    parts = name.split("-")
    if name.startswith("sum"):
        return f"{name[3:]} numbers"
    if parts[0] == "str":
        kind = "ASCII" if parts[2] == "ascii" else "Japanese"
        return f"{int(parts[3]):,} {kind} characters"
    if parts[0] == "mat":
        rows, columns = (int(n) for n in parts[2].split("x"))
        if parts[1] == "make":
            return f"makes {rows:,}×{columns:,} numbers"
        cells = "mixed cells" if parts[1] == "mixed" else "numbers"
        return f"{rows:,}×{columns:,} {cells}"
    return name


def options(measure: str, threads: Sequence[int], quick: bool) -> list[str]:
    result = []
    if measure == "threads":
        result += ["--threads", ",".join(str(n) for n in threads)]
    if quick:
        result.append("--quick")
    return result


def validation_error(record: dict[str, Any]) -> str | None:
    if record.get("status") != "ok":
        return str(record.get("error", "host reported failure"))
    if record.get("auto_open_result") == 0:
        return "xlAutoOpen returned 0"
    if record.get("refused_callbacks"):
        return "refused Excel calls: " + ", ".join(sorted(record["refused_callbacks"]))
    workloads = record.get("workloads") or []
    if not workloads:
        return "no workloads were measured"
    failed = [w for w in workloads if w.get("status") != "ok"]
    if failed:
        return "; ".join(f"{w['name']}: {w.get('error', 'failed')}" for w in failed)
    return None


def progress_line(record: dict[str, Any]) -> str:
    workloads = record.get("workloads") or []
    if record["status"] != "ok":
        return str(record["error"])[:200]
    first = workloads[0]
    if "median_s" in first:
        return f"{len(workloads)} workloads; {first['name']} {format_seconds(first['median_s'])}"
    best = max(first["runs"], key=lambda run: run["calls_per_s"])
    return (
        f"{len(workloads)} workloads; {first['name']} {format_rate(best['calls_per_s'])} "
        f"at {best['threads']} threads"
    )


def annotations(measure: str, records: Sequence[dict[str, Any]]) -> list[str]:
    """Summarize failures and the last successful sample as workflow commands."""
    lines = []
    for implementation in IMPLEMENTATIONS:
        mine = [r for r in records if r["implementation"] == implementation]
        failed = [r for r in mine if r["status"] != "ok"]
        if failed:
            lines.append(
                f"::error title=Emulated {measure} failed ({implementation})::"
                + workflow_data(
                    f"{len(failed)} of {len(mine)} sample(s) failed. First: {failed[0]['error']}"
                )
            )
        reported = [r for r in mine if r.get("workloads")]
        if not reported:
            continue
        rows = []
        for workload in reported[-1]["workloads"]:
            if workload.get("status") != "ok":
                detail = f"error: {workload.get('error')}"
            elif "median_s" in workload:
                detail = (
                    f"{format_seconds(workload['median_s'])}, "
                    f"{workload['callbacks_per_call']:.3g} callbacks per call"
                )
            else:
                detail = " ".join(
                    f"{run['threads']}:{format_rate(run['calls_per_s'])}"
                    for run in workload["runs"]
                )
            rows.append(f"{workload['name']} [{workload.get('type_text', '?')}] {detail}")
        lines.append(
            f"::notice title=Emulated {measure} ({implementation})::"
            + workflow_data("\n".join(rows) + f"\nCallbacks: {reported[-1].get('callbacks')}")
        )
    return lines


def run(
    *,
    measure: str,
    host_command: Sequence[str],
    artifacts: Path,
    out: Path,
    rounds: int,
    warmup: int,
    threads: Sequence[int] = DEFAULT_THREADS,
    quick: bool = False,
    timeout_s: float = 600.0,
    shard: str = "local",
    allow_local_artifacts: bool = False,
    append: bool = False,
    progress: bool = True,
    annotate: bool | None = None,
) -> int:
    """Run fresh host processes in alternating order and append JSONL records."""
    if measure not in IDS:
        raise ValueError(f"unknown measure {measure!r}; choose one of {', '.join(IDS)}")
    if annotate is None:
        annotate = os.environ.get("GITHUB_ACTIONS") == "true"
    manifest = load_manifest(artifacts, allow_local_artifacts)
    check_output(out, append)
    common = {
        "schema": SCHEMA,
        "id": IDS[measure],
        "measure": measure,
        "quick": quick,
        **common_fields(manifest, host_command, shard),
    }
    out.parent.mkdir(parents=True, exist_ok=True)
    files: dict[str, dict[str, Any]] = manifest["files"]
    written: list[dict[str, Any]] = []
    errors = 0
    consecutive = dict.fromkeys(IMPLEMENTATIONS, 0)
    with out.open("a", encoding="utf-8") as stream:
        for round_index in range(-warmup, rounds):
            for slot, implementation in enumerate(order(round_index, 0)):
                xll = xll_path(artifacts, implementation, 0)
                relative = xll.relative_to(artifacts).as_posix()
                record = run_host(
                    host_command,
                    xll,
                    timeout_s,
                    subcommand=measure,
                    options=options(measure, threads, quick),
                )
                error = validation_error(record)
                record.update(
                    common,
                    implementation=implementation,
                    round=round_index,
                    warmup=round_index < 0,
                    order=slot,
                    xll_bytes=xll.stat().st_size,
                    xll_sha256=files.get(relative, {}).get("sha256") or sha256(xll),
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
                    print(
                        f"round {round_index:>3} {implementation:<9} {progress_line(record)}",
                        flush=True,
                    )
                if annotate and error is not None and consecutive[implementation] == 1:
                    print(
                        f"::error title=Emulated {measure} sample failed ({implementation})::"
                        + workflow_data(error),
                        flush=True,
                    )
                if consecutive[implementation] >= MAX_CONSECUTIVE_FAILURES:
                    break
            if any(count >= MAX_CONSECUTIVE_FAILURES for count in consecutive.values()):
                print(f"stopping: {MAX_CONSECUTIVE_FAILURES} consecutive failures", flush=True)
                break
    if annotate:
        for line in annotations(measure, written):
            print(line, flush=True)
    return 1 if errors else 0


def selected(records: Sequence[dict[str, Any]], measure: str) -> list[dict[str, Any]]:
    return [r for r in records if r.get("id") == IDS[measure] and not r.get("warmup")]


def workload_values(
    records: Sequence[dict[str, Any]], implementation: str, name: str
) -> list[tuple[str, dict[str, Any]]]:
    """Each successful process's result for one workload, with its job label."""
    return [
        (str(record["shard"]), workload)
        for record in records
        if record["implementation"] == implementation
        for workload in record["workloads"]
        if workload["name"] == name and workload.get("status") == "ok"
    ]


def compare(
    faster_is_larger: bool,
    xlfn: Sequence[tuple[str, float]],
    dna: Sequence[tuple[str, float]],
    seed: int,
) -> dict[str, Any]:
    """Excel-DNA's cost relative to xlfn's, from times or from throughputs."""
    xlfn_values = [value for _, value in xlfn]
    dna_values = [value for _, value in dna]
    top, bottom = (xlfn_values, dna_values) if faster_is_larger else (dna_values, xlfn_values)
    shards = sorted({shard for shard, _ in xlfn} & {shard for shard, _ in dna})

    def by_shard(values: Sequence[tuple[str, float]], shard: str) -> float:
        return statistics.median(value for label, value in values if label == shard)

    pairs = [(by_shard(xlfn, shard), by_shard(dna, shard)) for shard in shards]
    return {
        "ratio": statistics.median(top) / statistics.median(bottom),
        "ratio_ci": ratio_interval(top, bottom, seed=seed),
        "shard_ratios": [x / d if faster_is_larger else d / x for x, d in pairs],
    }


def run_info(records: Sequence[dict[str, Any]]) -> dict[str, Any]:
    shards = sorted({str(r["shard"]) for r in records})
    return {
        "shards": shards,
        "processes_per_shard": max(
            sum(1 for r in records if str(r["shard"]) == shard and r["implementation"] == "xlfn")
            for shard in shards
        ),
        "processors": sorted({str(r.get("processor")) for r in records}),
        "logical_processors": sorted(
            {int(r["logical_processors"]) for r in records if r.get("logical_processors")}
        ),
        "runner_images": sorted(
            {
                f"{r.get('runner_image')} {r.get('runner_image_version')}"
                for r in records
                if r.get("runner_image")
            }
        ),
        "measured_on": min(str(r.get("measured_at", ""))[:10] for r in records),
    }


def summarize(records: Sequence[dict[str, Any]], measure: str) -> dict[str, Any]:
    """Summarize the successful measured records of one CI run."""
    chosen = selected(records, measure)
    failures = [r for r in chosen if r.get("status") != "ok"]
    ok = [r for r in chosen if r.get("status") == "ok"]
    conditions = check_conditions(ok)
    if len({r.get("quick") for r in ok}) > 1:
        raise ValueError("records mix quick and standard timing")
    names = list(dict.fromkeys(w["name"] for r in ok for w in r["workloads"]))
    rows = []
    for index, name in enumerate(names):
        values = {impl: workload_values(ok, impl, name) for impl in IMPLEMENTATIONS}
        if not all(values.values()):
            continue
        row: dict[str, Any] = {
            "name": name,
            "function": values["xlfn"][0][1]["function"],
            "type_text": {impl: values[impl][0][1]["type_text"] for impl in IMPLEMENTATIONS},
        }
        if measure == "calls":
            for impl in IMPLEMENTATIONS:
                times = [float(w["median_s"]) for _, w in values[impl]]
                row[impl] = {
                    "samples": len(times),
                    "median_s": statistics.median(times),
                    "p10_s": runner.percentile(times, 10),
                    "p90_s": runner.percentile(times, 90),
                    "callbacks_per_call": statistics.median(
                        float(w["callbacks_per_call"]) for _, w in values[impl]
                    ),
                }
            row.update(
                compare(
                    False,
                    [(shard, float(w["median_s"])) for shard, w in values["xlfn"]],
                    [(shard, float(w["median_s"])) for shard, w in values["excel_dna"]],
                    seed=index,
                )
            )
        else:
            counts = sorted(
                {run["threads"] for _, w in values["xlfn"] for run in w["runs"]}
                & {run["threads"] for _, w in values["excel_dna"] for run in w["runs"]}
            )
            row["threads"] = []
            for count in counts:
                rates = {
                    impl: [
                        (shard, float(run["calls_per_s"]))
                        for shard, w in values[impl]
                        for run in w["runs"]
                        if run["threads"] == count
                    ]
                    for impl in IMPLEMENTATIONS
                }
                entry: dict[str, Any] = {"threads": count}
                for impl in IMPLEMENTATIONS:
                    entry[impl] = {
                        "samples": len(rates[impl]),
                        "calls_per_s_median": statistics.median(v for _, v in rates[impl]),
                    }
                entry.update(
                    compare(True, rates["xlfn"], rates["excel_dna"], seed=index * 64 + count)
                )
                row["threads"].append(entry)
            for entry in row["threads"]:
                for impl in IMPLEMENTATIONS:
                    single = row["threads"][0][impl]["calls_per_s_median"]
                    entry[impl]["scaling"] = entry[impl]["calls_per_s_median"] / single
        rows.append(row)
    return {
        "measure": measure,
        "conditions": conditions,
        "rows": rows,
        "failures": len(failures),
        "quick": bool(ok and ok[0].get("quick")),
        **run_info(chosen),
    }


def format_rate(value: float) -> str:
    for scale, unit in ((1e6, "M"), (1e3, "k")):
        if value >= scale:
            return f"{value / scale:.3g} {unit}/s"
    return f"{value:.3g}/s"


def footer(summary: dict[str, Any]) -> str:
    commit = (summary["conditions"]["ci_commit"] or "local")[:12]
    images = ", ".join(summary["runner_images"]) or "unknown runner image"
    processors = "; ".join(summary["processors"])
    return f"Measured {summary['measured_on']} at commit `{commit}` on {images} ({processors})."


def markdown(summary: dict[str, Any]) -> str:
    rows = summary["rows"]
    if not rows:
        raise ValueError("no workload has successful records for both implementations")
    jobs = f"{len(summary['shards'])} job(s) × {summary['processes_per_shard']} processes"
    lines: list[str] = []
    if summary["measure"] == "calls":
        lines += [
            "| Call | xlfn | Excel-DNA (NativeAOT) | Excel-DNA ÷ xlfn (95% CI) | Per-job ratios |",
            "|---|---:|---:|---:|---:|",
        ]
        for row in rows:
            cells = [format_seconds(row[impl]["median_s"]) for impl in IMPLEMENTATIONS]
            low, high = row["ratio_ci"]
            shard_ratios = row["shard_ratios"]
            lines.append(
                f"| `{row['function']}`, {describe(row['name'])} | {cells[0]} | {cells[1]} | "
                f"{format_ratio(row['ratio'])} ({format_ratio(low)}–{format_ratio(high)}) | "
                f"{format_ratio(min(shard_ratios))}–{format_ratio(max(shard_ratios))} |"
            )
        lines += [
            "",
            f"Median time per call across {jobs}. Each process calls the function on one "
            "thread in batches of at least 2 ms and reports the median of 21 batches. "
            + footer(summary),
        ]
        callbacks = {
            (row["function"], impl): row[impl]["callbacks_per_call"]
            for row in rows
            for impl in IMPLEMENTATIONS
            if row[impl]["callbacks_per_call"] > 0
        }
        if callbacks:
            lines.append(
                "Excel C API calls made during worksheet calls: "
                + ", ".join(
                    f"{LABELS[impl]} `{function}` {count:.3g} per call"
                    for (function, impl), count in sorted(callbacks.items())
                )
                + "."
            )
    else:
        lines += [
            "| Call | Threads | xlfn calls/s (× 1 thread) | Excel-DNA calls/s (× 1 thread) "
            "| xlfn ÷ Excel-DNA (95% CI) | Per-job ratios |",
            "|---|---:|---:|---:|---:|---:|",
        ]
        for row in rows:
            for position, entry in enumerate(row["threads"]):
                label = f"`{row['function']}`, {describe(row['name'])}" if position == 0 else ""
                cells = [
                    f"{format_rate(entry[impl]['calls_per_s_median'])} "
                    f"({entry[impl]['scaling']:.2f}×)"
                    for impl in IMPLEMENTATIONS
                ]
                low, high = entry["ratio_ci"]
                shard_ratios = entry["shard_ratios"]
                lines.append(
                    f"| {label} | {entry['threads']} | {cells[0]} | {cells[1]} | "
                    f"{format_ratio(entry['ratio'])} ({format_ratio(low)}–{format_ratio(high)}) | "
                    f"{format_ratio(min(shard_ratios))}–{format_ratio(max(shard_ratios))} |"
                )
        processors = "/".join(str(n) for n in summary["logical_processors"]) or "unknown"
        lines += [
            "",
            f"Median throughput across {jobs}. Every thread makes the same number of calls "
            "after a warm-up; throughput is all calls divided by the time from their common "
            f"start until the last thread finished. Runners had {processors} logical "
            "processors, so higher thread counts share cores. " + footer(summary),
        ]
    lines += [
        "",
        "| Function | xlfn type text | Excel-DNA type text |",
        "|---|---|---|",
    ]
    for function, types in dict((row["function"], row["type_text"]) for row in rows).items():
        lines.append(f"| `{function}` | `{types['xlfn']}` | `{types['excel_dna']}` |")
    if summary["quick"]:
        lines += ["", "Quick timing: for checking the harness only."]
    if summary["failures"]:
        lines += ["", f"{summary['failures']} failed sample(s) were excluded."]
    return "\n".join(lines) + "\n"
