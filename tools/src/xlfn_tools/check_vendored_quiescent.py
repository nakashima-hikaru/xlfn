#!/usr/bin/env python3
"""Check the vendored quiescent proof sources against the locked crate.

`verification/verus/quiescent` mirrors the quiescent repository layout so its
proofs' `#[path]` includes resolve unchanged. Every vendored file must match
the recorded hash, and each production source must be byte-identical to the
locked `quiescent` package that xlfn compiles against.
"""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tomllib
from pathlib import Path

from ._repository import ROOT

VENDOR = Path("verification/verus/quiescent")
MANIFEST = VENDOR / "VENDORED.json"
UNTRACKED = {MANIFEST.name, "README.md"}


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def locked_version(root: Path) -> str:
    with open(root / "Cargo.lock", "rb") as source:
        lock = tomllib.load(source)
    versions = {package["version"] for package in lock["package"] if package["name"] == "quiescent"}
    if len(versions) != 1:
        raise SystemExit(f"Cargo.lock must lock exactly one quiescent version: {sorted(versions)}")
    return versions.pop()


def package_root(root: Path, version: str) -> Path:
    metadata = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    for package in json.loads(metadata.stdout)["packages"]:
        if package["name"] == "quiescent" and package["version"] == version:
            return Path(package["manifest_path"]).parent
    raise SystemExit(f"cargo metadata did not resolve quiescent {version}")


def check(root: Path, source_root: Path | None = None) -> list[str]:
    vendor = root / VENDOR
    manifest = json.loads((root / MANIFEST).read_text(encoding="utf-8"))
    errors: list[str] = []

    version = locked_version(root)
    if manifest["version"] != version:
        errors.append(
            f"{MANIFEST}: records quiescent {manifest['version']}, Cargo.lock has {version}"
        )

    recorded: dict[str, str] = manifest["files"]
    present = {
        path.relative_to(vendor).as_posix()
        for path in vendor.rglob("*")
        if path.is_file() and path.relative_to(vendor).as_posix() not in UNTRACKED
    }
    for name in sorted(present - recorded.keys()):
        errors.append(f"{VENDOR / name}: not recorded in {MANIFEST}")
    for name in sorted(recorded.keys() - present):
        errors.append(f"{VENDOR / name}: recorded but missing")
    for name in sorted(present & recorded.keys()):
        if digest(vendor / name) != recorded[name]:
            errors.append(f"{VENDOR / name}: differs from the vendored upstream copy")

    upstream = source_root if source_root is not None else package_root(root, version)
    for name in sorted(present):
        if not name.startswith("src/"):
            continue
        published = upstream / name
        if not published.is_file():
            errors.append(f"{VENDOR / name}: absent from quiescent {version}")
        elif published.read_bytes() != (vendor / name).read_bytes():
            errors.append(f"{VENDOR / name}: differs from quiescent {version}")
    return errors


def main() -> int:
    errors = check(ROOT)
    for error in errors:
        print(f"ERROR: {error}", file=sys.stderr)
    if errors:
        return 1
    print("Vendored quiescent proof sources match the locked crate.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
