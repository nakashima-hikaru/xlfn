"""Compare xlfn release binaries and isolated codegen hints on one Windows host."""

import argparse
import csv
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import shutil
import statistics
import subprocess
import sys
import tempfile

# Immutable snapshots. None of the trials build the synthetic host's xlfn library.
BASE = "c504e4969982aeb56e2f8c27b00ff665297d2c39"
API = "1940709d2e79609ff21a2062982f83ceaab8af1b"
TARGET = "x86_64-pc-windows-msvc"
HOST_REV = "060295f94b883f2844343f3013da7c5341abb452"
INPUT = "argument_ingress/matrix_ref_f64_100k/prepare_identity"
CACHE = "cache_borrowed_keys/calculation_borrowed_warm_hit/16"
HINTS = {
    "size": [
        ("crates/xlfn/src/runtime/recovery.rs", "pub(crate) fn handle_unload_hazard<", "size"),
        ("crates/xlfn/src/boundary.rs", "pub(crate) fn report_boundary_error(", "size"),
    ],
    "decode": [("crates/xlfn/src/value/input.rs", "    pub(crate) fn borrowed_f64(", "speed")],
    "cache": [("crates/xlfn-services/src/cache.rs", "    fn first_lookup<'a, Q>(", "speed")],
}


def run(args, **kwargs):
    return subprocess.run(args, check=True, text=True, **kwargs)


def add_hints(work, hints):
    for file, needle, hint in hints:
        path = work / file
        s = path.read_text(encoding="utf-8")
        if s.count(needle) != 1:
            raise RuntimeError(f"expected one target: {file}: {needle}")
        indent = needle[: len(needle) - len(needle.lstrip())]
        path.write_text(s.replace(needle, f"{indent}#[optimize({hint})]\n{needle}"), encoding="utf-8")


def compile_host(host_checkout, temp):
    revision = run(["git", "-C", host_checkout, "rev-parse", "HEAD"], capture_output=True).stdout.strip()
    if revision != HOST_REV:
        raise RuntimeError("the synthetic host must be built from the pinned commit")
    vswhere = Path(os.environ["ProgramFiles(x86)"]) / "Microsoft Visual Studio/Installer/vswhere.exe"
    vs = run([vswhere, "-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "installationPath"], capture_output=True).stdout.strip()
    source = host_checkout / "benchmarks/excel-comparison/host-benchmark.cpp"
    vc = Path(vs) / "VC/Auxiliary/Build/vcvars64.bat"
    batch = temp / "host.cmd"
    batch.write_text(f'@call "{vc}" && cl /nologo /O2 /EHsc /std:c++20 "{source}" /Fe:host.exe user32.lib\n', encoding="ascii")
    run(["cmd", "/d", "/c", str(batch)], cwd=temp)
    return temp / "host.exe"


def build(work, out, target, tc, cases):
    env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_INCREMENTAL="0", BENCH_EXTRA_FUNCTIONS="0")
    prefix = ["cargo", f"+{tc}"]
    run([*prefix, "build", "--manifest-path", "benchmarks/excel-comparison/xlfn/Cargo.toml", "--release", "--target", TARGET, "--locked"], cwd=work, env=env)
    out.mkdir()
    xll = out / "benchmark.xll"
    shutil.copyfile(target / TARGET / "release/xlfn_excel_comparison.dll", xll)
    for case in cases:
        bench = "argument_ingress" if case == INPUT else "cache_registry"
        args = [*prefix, "bench", "-p", "xlfn", "--locked", "--target", TARGET, "--features", "bench-internals,cache", "--bench", bench, "--no-run", "--message-format=json-render-diagnostics"]
        events = [json.loads(line) for line in run(args, env=env, cwd=work, stdout=subprocess.PIPE).stdout.splitlines()]
        (exe,) = [e["executable"] for e in events if e.get("reason") == "compiler-artifact" and e["target"]["name"] == bench and e.get("executable")]
        shutil.copyfile(exe, out / f"{bench}.exe")
    return {"bytes": xll.stat().st_size, "sha256": hashlib.sha256(xll.read_bytes()).hexdigest()}


def measure(name, host, out, round_no, result):
    xll = out / name / "benchmark.xll"
    process = run([host, xll], timeout=120, capture_output=True)
    timing = [row for row in csv.reader(process.stdout.splitlines()) if row[:1] == ["BENCH.ID"]]
    if len(timing) != 1 or len(timing[0]) != 12 or "type QB$" not in process.stderr:
        raise RuntimeError(f"invalid export or missing batches: {process.stderr} {timing}")
    row = {"round": round_no, "variant": name, "registered": process.stderr.strip(), "ns_per_call": list(map(float, timing[0][1:]))}
    for case in result["builds"][name]["cases"]:
        bench = "argument_ingress" if case == INPUT else "cache_registry"
        criterion = out / f"criterion-{name}-{round_no}-{bench}"
        run([out / name / f"{bench}.exe", "--bench", case + "$", "--noplot", "--warm-up-time", "1", "--sample-size", "20"], cwd=out, env=dict(os.environ, CRITERION_HOME=str(criterion), XLFN_BENCH_MEASUREMENT_MS="1500"), stdout=subprocess.DEVNULL)
        (estimates,) = criterion.glob("**/new/estimates.json")
        estimate = json.loads(estimates.read_text())["median"]["point_estimate"]
        if not math.isfinite(estimate) or estimate <= 0:
            raise RuntimeError(f"invalid estimate for {case}")
        row[bench + "_ns"] = estimate
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host-checkout", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if sys.platform != "win32":
        parser.error("requires x64 Windows/MSVC, not Excel")
    repo = Path(__file__).resolve().parents[2]
    output = args.output.resolve()
    result = {"base": BASE, "api": API, "host_commit": HOST_REV, "cpu": platform.processor(), "platform": platform.platform(), "run_id": os.environ.get("GITHUB_RUN_ID"), "builds": {}, "rows": []}
    trials = [
        ("rust100", BASE, "1.100.0", [INPUT, CACHE]), ("rust101", BASE, "1.101.0", [INPUT, CACHE]),
        ("api101", API, "1.101.0", [INPUT, CACHE]), ("size", API, "1.101.0", []),
        ("decode", API, "1.101.0", [INPUT]), ("cache", API, "1.101.0", [CACHE]),
    ]
    with tempfile.TemporaryDirectory() as tmp:
        temp = Path(tmp)
        host = compile_host(args.host_checkout.resolve(), temp)
        work = temp / "source"
        run(["git", "-C", repo, "worktree", "add", "--detach", work, BASE])
        try:
            for name, rev, tc, cases in trials:
                run(["git", "-C", work, "switch", "--detach", rev])
                hints = HINTS.get(name, [])
                add_hints(work, hints)
                info = build(work, temp / name, temp / "target", tc, cases)
                info.update(source=rev, rustc=run(["rustc", f"+{tc}", "-vV"], capture_output=True).stdout, hints=hints, cases=cases)
                result["builds"][name] = info
                if hints:
                    run(["git", "-C", work, "restore", "--", *(h[0] for h in hints)])
            # Balanced cyclic order, six fresh processes per variant. Do not
            # count eleven inner batches as eleven independent process runs.
            names = list(result["builds"])
            random.Random(101).shuffle(names)
            for i in range(len(names)):
                for name in names[i:] + names[:i]:
                    result["rows"].append(measure(name, host, temp, i, result))
                    output.write_text(json.dumps(result, indent=2), encoding="utf-8")
        finally:
            run(["git", "-C", repo, "worktree", "remove", "--force", work])
    for name, build_info in result["builds"].items():
        rows = [r for r in result["rows"] if r["variant"] == name]
        med = lambda xs: round(statistics.median(xs), 4)
        scalar = [med(r["ns_per_call"]) for r in rows]
        cells = {key: med(r[key] for r in rows) for key in ("argument_ingress_ns", "cache_registry_ns") if key in rows[0]}
        print("OBSERVED", name, build_info["bytes"], med(scalar), scalar, cells, flush=True)


if __name__ == "__main__":
    main()
