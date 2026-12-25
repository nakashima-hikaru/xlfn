"""Build and compare actual raw argument ingress with three arena policies.

Run from any directory inside xlfn. Requires git, cargo 1.100.0, Python and
Linux taskset; the CPU list should contain exactly the requested worker count.
All source copies and output files go in the new user-specified directory.
"""

import argparse
import csv
import os
import pathlib
import re
import subprocess
import tarfile


HERE = pathlib.Path(__file__).resolve().parent
BASE = "c504e4969982aeb56e2f8c27b00ff665297d2c39"
TLS = "d393222e82b3ff6688f348a261229b9cde4c8c37"
BENCH = "call_scratch_pool_comparison"
VARIANTS = {"base": BASE, "tls": TLS, "flaque": TLS}
ORDERS = (
    ("base", "tls", "flaque"),
    ("tls", "flaque", "base"),
    ("flaque", "base", "tls"),
    ("base", "flaque", "tls"),
    ("tls", "base", "flaque"),
)
ITERATIONS = {
    "small": 1000000,
    "numeric": 100000,
    "mixed": 12500,
    "oversized": 600,
    "nested": 50000,
}


def run(args, cwd, **kwargs):
    return subprocess.run(args, cwd=cwd, check=True, **kwargs)


def prepare(root, variant, output):
    directory = output / variant
    directory.mkdir()
    archive = output / (variant + ".tar")
    with archive.open("wb") as stream:
        run(["git", "archive", VARIANTS[variant]], root, stdout=stream)
    with tarfile.open(archive) as bundle:
        bundle.extractall(directory, filter="data")
    if variant == "flaque":
        run(["git", "init", "-q"], directory)
        run(["git", "apply", str(HERE / "flaque.patch")], directory)

    ingress = directory / "crates/xlfn/src/benchmark_support/ingress.rs"
    source = ingress.read_text()
    signature = "    pub fn run_borrowed_numeric_matrix_plain(&mut self) {"
    start = source.index(signature)
    end = source.index("\n    pub fn ", start + len(signature))
    replacement = source[start:end].replace(
        signature,
        """    pub fn run_borrowed_numeric_matrix_plain(&mut self) {
        self.run_borrowed_numeric_matrix_plain_with(|| {});
    }

    /// Run an inner UDF while the outer input is still borrowed.
    pub fn run_borrowed_numeric_matrix_plain_with(&mut self, nested: impl FnOnce()) {""",
    ).replace(
        "            std::hint::black_box(matrix);",
        "            nested();\n            std::hint::black_box(matrix);",
    )
    ingress.write_text(source[:start] + replacement + source[end:])

    package = directory / "crates/xlfn"
    (package / "benches" / (BENCH + ".rs")).write_text((HERE / "probe.rs").read_text())
    with (package / "Cargo.toml").open("a") as manifest:
        manifest.write(
            f'\n[[bench]]\nname = "{BENCH}"\nharness = false\n'
            'required-features = ["bench-internals"]\n'
        )

    # Separate targets are essential: identical path-relative fingerprints
    # can otherwise reuse the wrong xlfn executable from another archive.
    env = {**os.environ, "CARGO_TARGET_DIR": str(directory / "target")}
    cargo = [
        "cargo",
        "+1.100.0",
        "bench",
        "--locked",
        "-p",
        "xlfn",
        "--features",
        "bench-internals async cache",
        "--bench",
        BENCH,
        "--no-run",
    ]
    result = run(cargo, directory, env=env, capture_output=True, text=True)
    (output / (variant + ".build.log")).write_text(result.stdout + result.stderr)
    matches = re.findall(r"Executable .*\((.*)\)", result.stderr)
    if len(matches) != 1:
        raise RuntimeError("could not identify benchmark executable")
    return pathlib.Path(matches[0])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=pathlib.Path)
    parser.add_argument("--single-cpu", default="8")
    parser.add_argument("--parallel-cpus", default="1-8")
    parser.add_argument("--threads", type=int, default=8)
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir()
    root = pathlib.Path(
        run(["git", "rev-parse", "--show-toplevel"], HERE, capture_output=True, text=True)
        .stdout.strip()
    )
    binaries = {variant: prepare(root, variant, output) for variant in VARIANTS}
    with (output / "results.csv").open("w", newline="") as stream:
        writer = csv.writer(stream)
        writer.writerow(
            [
                "variant", "case", "threads", "iterations", "alloc_counting",
                "ns_per_call", "allocations", "requested_bytes",
            ]
        )
        for threads, cpus in ((1, args.single_cpu), (args.threads, args.parallel_cpus)):
            for case, iterations in ITERATIONS.items():
                for index, order in enumerate((*ORDERS, tuple(VARIANTS))):
                    count = index == len(ORDERS)
                    for variant in order:
                        # The final independent run counts allocations only.
                        command = [
                            "taskset", "-c", cpus, str(binaries[variant]), case,
                            str(threads), str(1000 if count else iterations),
                            "alloc" if count else "time",
                        ]
                        record = run(command, root, capture_output=True, text=True).stdout.strip()
                        writer.writerow([variant, *next(csv.reader([record]))])
                        stream.flush()


if __name__ == "__main__":
    main()
