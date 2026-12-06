"""Detect drift between vendored quiescent proof sources and the locked crate."""

import hashlib
import json
import tempfile
import unittest
from pathlib import Path

from xlfn_tools import check_vendored_quiescent as checker


class VendoredQuiescentTests(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        base = Path(self.directory.name)
        self.root = base / "repo"
        self.upstream = base / "quiescent-0.1.0"
        self.vendor = self.root / checker.VENDOR
        (self.root / "Cargo.lock").parent.mkdir(parents=True)
        (self.root / "Cargo.lock").write_text(
            'version = 4\n\n[[package]]\nname = "quiescent"\nversion = "0.1.0"\n',
            encoding="utf-8",
        )
        self.write("src/protocol.rs", b"pub fn shared() {}\n", upstream=True)
        self.write("verification/verus/proof/src/lib.rs", b"// proof\n")
        self.record("0.1.0")

    def write(self, name: str, data: bytes, upstream: bool = False) -> None:
        for base in (self.vendor, self.upstream) if upstream else (self.vendor,):
            path = base / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)

    def record(self, version: str) -> None:
        files = {
            path.relative_to(self.vendor).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in self.vendor.rglob("*")
            if path.is_file() and path.name not in checker.UNTRACKED
        }
        manifest = {"version": version, "files": files}
        (self.root / checker.MANIFEST).write_text(json.dumps(manifest), encoding="utf-8")

    def check(self) -> list[str]:
        return checker.check(self.root, self.upstream)

    def test_matching_vendor_passes(self) -> None:
        self.assertEqual(self.check(), [])

    def test_local_edit_is_rejected(self) -> None:
        self.write("verification/verus/proof/src/lib.rs", b"// edited\n")
        self.assertEqual(len(self.check()), 1)
        self.assertIn("differs from the vendored upstream copy", self.check()[0])

    def test_source_must_match_the_locked_crate(self) -> None:
        (self.upstream / "src/protocol.rs").write_bytes(b"pub fn changed() {}\n")
        self.assertEqual(len(self.check()), 1)
        self.assertIn("differs from quiescent 0.1.0", self.check()[0])

    def test_unrecorded_file_and_version_mismatch_are_rejected(self) -> None:
        self.record("0.0.9")
        self.write("verification/verus/proof/src/extra.rs", b"// extra\n")
        errors = self.check()
        self.assertTrue(any("Cargo.lock has 0.1.0" in error for error in errors))
        self.assertTrue(any("not recorded" in error for error in errors))


if __name__ == "__main__":
    unittest.main()
