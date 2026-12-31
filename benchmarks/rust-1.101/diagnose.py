"""Isolate a compiler regression using validated 100k-input control paths.

Run next to compare.py. Makes temporary worktrees, not edits to the checkout.
"""

import argparse
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import tempfile

import compare

PRODUCTION = "4708f5777e31f08f8a710206c3573869dd0535ce"
BACKEND = "crates/xlfn/src/input_identity/backend.rs"
INPUT = "crates/xlfn/src/value/input.rs"
CASES = {
    "xloper_prepare_identity": compare.INPUT,
    "xloper_plain": "argument_ingress/matrix_ref_f64_100k/plain",
    "xloper_1k": "argument_ingress/matrix_ref_f64_1k/prepare_identity",
    "fp12_validate": "numeric_fingerprint_breakdown/10x10000/fp12_validate",
    "fp12_hash": "numeric_fingerprint_breakdown/10x10000/fp12_fingerprint_reused_scratch",
    "fp12_validate_hash": "numeric_fingerprint_breakdown/10x10000/fp12_validate_fingerprint",
}


def build(root, tmp, output, compiler, patch):
    env = dict(os.environ, CARGO_TARGET_DIR=str(tmp / "build"), CARGO_INCREMENTAL="0")
    if patch:
        compare.run(["git", "-C", root, "apply", "--whitespace=error", patch])
    info = compare.build(root, output, tmp / "build", compiler, [compare.INPUT])
    if patch:
        # Check both the stream-equivalence matrix and partial iterator errors.
        compare.run(["cargo", f"+{compiler}", "test", "--profile", "release", "-p", "xlfn", "--locked", "--features", "handles", "--lib", "--target", compare.TARGET, "--", "input_identity::backend::tests"], cwd=root, env=env)
        compare.run(["git", "-C", root, "restore", "--", BACKEND, INPUT])
    return info


def measure(exe, directory, host, image):
    combined = "(?:" + "|".join("^" + re.escape(s) + "$" for s in CASES.values()) + ")"
    proc = compare.run([exe, "--bench", combined, "--noplot", "--warm-up-time", "0.7", "--sample-size", "15"], cwd=directory.parent, env=dict(os.environ, CRITERION_HOME=str(directory), XLFN_BENCH_MEASUREMENT_MS="1200"), stdout=subprocess.PIPE)
    # Criterion groups assert XLOPER12 vs packed FP12 digests before timing.
    digests = [s for s in proc.stdout.splitlines() if s.startswith("fp12_identity_digest_100000 ")]
    if len(digests) != 1:
        raise RuntimeError(f"expected a digest from the active binary: {digests}")
    medians = {}
    for est in directory.glob("**/new/estimates.json"):
        meta = json.loads((est.parent / "benchmark.json").read_text())
        key = next(k for k, v in CASES.items() if v == meta["full_id"])
        medians[key] = json.loads(est.read_text())["median"]["point_estimate"]
    if medians.keys() != CASES.keys():
        raise RuntimeError(f"missing cases: {set(CASES) - set(medians)}")
    direct = compare.run([host, image], timeout=120, capture_output=True)
    lines = [s.split(",") for s in direct.stdout.splitlines() if s.startswith("BENCH.ID,")]
    if len(lines) != 1 or len(lines[0]) != 12 or "type QB$" not in direct.stderr:
        raise RuntimeError("missing checked QB$ boundary samples")
    return {"digest": digests[0], "criterion_ns": medians, "scalar_ns": list(map(float, lines[0][1:]))}


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--host-checkout", required=True, type=Path)
    args.add_argument("--output", required=True, type=Path)
    args.add_argument("--probe", choices=("buffer", "conversion", "verify"), default="buffer")
    ns = args.parse_args()
    here = Path(__file__).resolve().parent
    repo = here.parents[1]
    variants = [
        ("100-old", compare.BASE, "1.100.0", None),
        ("101-old", compare.BASE, "1.101.0", None),
        ("101-pr", PRODUCTION, "1.101.0", None),
        ("101-force-inline", PRODUCTION, "1.101.0", here / "force-inline.diff"),
        ("101-fill-block", PRODUCTION, "1.101.0", here / "fill-block.diff"),
    ]
    if ns.probe == "conversion":
        variants = [
            ("100-old", compare.BASE, "1.100.0", None),
            ("101-pr", PRODUCTION, "1.101.0", None),
            ("101-split-convert", PRODUCTION, "1.101.0", here / "split-convert.diff"),
            ("101-packed-convert", PRODUCTION, "1.101.0", here / "packed-convert.diff"),
        ]
    if ns.probe == "verify":
        head = compare.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True).stdout.strip()
        variants = [
            ("100-old", compare.BASE, "1.100.0", None),
            ("101-no-fix", PRODUCTION, "1.101.0", None),
            ("101-final", head, "1.101.0", None),
        ]
    data = {"probe": ns.probe, "run_id": os.environ.get("GITHUB_RUN_ID"), "cpu": os.environ.get("PROCESSOR_IDENTIFIER"), "cases": CASES, "builds": {}, "rows": []}
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        host = compare.compile_host(ns.host_checkout.resolve(), tmp)
        root = tmp / "source"
        compare.run(["git", "-C", repo, "worktree", "add", "--detach", root, compare.BASE])
        try:
            for label, ref, compiler, patch in variants:
                compare.run(["git", "-C", root, "switch", "--detach", ref])
                info = build(root, tmp, tmp / label, compiler, patch)
                data["builds"][label] = dict(info, commit=ref, compiler=compiler, patch=patch.name if patch else None)
            order = [v[0] for v in variants]
            rounds = len(order) * (2 if ns.probe == "verify" else 1)
            for i in range(rounds):
                offset = i % len(order)
                for name in order[offset:] + order[:offset]:
                    dest = tmp / name
                    row = measure(dest / "argument_ingress.exe", tmp / f"bench-{i}-{name}", host, dest / "benchmark.xll")
                    if data["rows"] and data["rows"][0]["digest"] != row["digest"]:
                        raise RuntimeError(f"semantic fingerprint differs: {name}")
                    data["rows"].append(dict(row, variant=name, round=i))
                    ns.output.write_text(json.dumps(data, indent=2), encoding="utf-8")
        finally:
            compare.run(["git", "-C", repo, "worktree", "remove", "--force", root])
    for name in order:
        rows = [r for r in data["rows"] if r["variant"] == name]
        print("OBSERVED", name, {k: round(statistics.median(r["criterion_ns"][k] for r in rows), 3) for k in CASES}, "scalar_ns", round(statistics.median(statistics.median(r["scalar_ns"]) for r in rows), 3))


if __name__ == "__main__":
    main()
