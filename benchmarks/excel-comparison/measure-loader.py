"""Measure the OS-loader boundary of built XLLs, without Excel.

Never invoke xlAutoOpen or a worksheet function: no Excel host exists.
"""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import platform
import statistics
import subprocess
import sys
import time
from pathlib import Path


def worker(path: Path) -> None:
    if sys.platform != "win32" or ctypes.sizeof(ctypes.c_void_p) != 8:
        raise RuntimeError("requires 64-bit Windows")
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    load = kernel.LoadLibraryExW
    load.argtypes = (ctypes.c_wchar_p, ctypes.c_void_p, ctypes.c_uint32)
    load.restype = ctypes.c_void_p
    get = kernel.GetProcAddress
    get.argtypes = (ctypes.c_void_p, ctypes.c_char_p)
    get.restype = ctypes.c_void_p
    # Match DLL-search policy across all fixtures; do not time Python startup.
    absolute = str(path.resolve())
    start = time.perf_counter_ns()
    module = load(absolute, None, 0x1100)
    elapsed = time.perf_counter_ns() - start
    if not module:
        raise ctypes.WinError(ctypes.get_last_error())
    if not get(module, b"xlAutoOpen"):
        raise RuntimeError("XLL lacks xlAutoOpen")
    print(json.dumps({"load_ns": elapsed}))


def measure(root: Path, repeats: int) -> dict:
    manifest = json.loads((root / "manifest.json").read_text(encoding="utf-8"))
    files = manifest["files"]
    paths = sorted(files)
    samples: dict[str, list[int]] = {name: [] for name in paths}
    failures: dict[str, str] = {}
    for round_index in range(repeats + 1):
        # Warm the file/OS caches (round zero); rotate and reverse order.
        offset = round_index % len(paths)
        order = paths[offset:] + paths[:offset]
        if round_index % 2:
            order.reverse()
        for name in order:
            if name in failures:
                continue
            path = root / name
            if path.stat().st_size != files[name]["bytes"]:
                raise ValueError(f"artifact size mismatch: {name}")
            try:
                result = subprocess.run(
                    [sys.executable, __file__, "--worker", str(path)],
                    text=True,
                    capture_output=True,
                    timeout=30,
                    check=True,
                )
                elapsed = int(json.loads(result.stdout)["load_ns"])
                if round_index:
                    samples[name].append(elapsed)
            except subprocess.CalledProcessError as error:
                failures[name] = f"exit {error.returncode}: {error.stderr}"
            except subprocess.TimeoutExpired:
                failures[name] = "loader process timed out"
    return {
        "scope": "LoadLibraryExW only, fresh process, warm file cache",
        "provenance": {key: manifest[key] for key in ("commit", "run_id", "run_attempt")},
        "host": platform.platform(),
        "processor": os.environ.get("PROCESSOR_IDENTIFIER", platform.processor()),
        "python": platform.python_version(),
        "repeats": repeats,
        "results": {
            name: {
                "bytes": files[name]["bytes"],
                "median_load_ns": statistics.median(values) if name not in failures else None,
                "min_load_ns": min(values) if name not in failures else None,
                "max_load_ns": max(values) if name not in failures else None,
                "error": failures.get(name),
                "samples_ns": values,
            }
            for name, values in samples.items()
        },
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).parent / "artifacts")
    parser.add_argument("--repeats", type=int, default=11)
    parser.add_argument("--worker", type=Path)
    args = parser.parse_args()
    if args.worker:
        worker(args.worker)
        return
    if args.repeats < 3:
        parser.error("at least three repeats are required")
    print(json.dumps(measure(args.root, args.repeats), indent=2))


if __name__ == "__main__":
    main()
