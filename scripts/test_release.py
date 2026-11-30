import io
from pathlib import Path
import tarfile
import tempfile
import unittest

import release


class ReleaseBundleTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.archive = self.root / "iroute-0.1.0-aarch64-apple-darwin.tar.gz"
        self.binary = self.root / "iroute"
        self.binary.write_bytes(b"test binary")
        self.guide = self.root / release.GUIDE
        self.guide.write_text("Test release guide")
        self.manifest = {
            "schema_version": 1,
            "version": "0.1.0",
            "target": "aarch64-apple-darwin",
            "binary": "iroute",
            "binary_sha256": release.file_hash(self.binary),
        }

    def write_checksum(self):
        (self.root / release.CHECKSUMS).write_text(
            f"{release.file_hash(self.archive)}  {self.archive.name}\n"
        )

    def write_bundle(self):
        release.archive_package(self.archive, self.binary, self.manifest, self.guide)
        self.write_checksum()

    def test_archive_is_repeatable_and_verifies(self):
        self.write_bundle()
        original = self.archive.read_bytes()
        self.binary.chmod(0o644)
        self.write_bundle()
        self.assertEqual(self.archive.read_bytes(), original)
        self.assertEqual(release.verify_bundle(self.root), self.archive)

    def test_modified_archive_fails_outer_checksum(self):
        self.write_bundle()
        with self.archive.open("ab") as archive:
            archive.write(b"appended bytes")
        with self.assertRaisesRegex(ValueError, "Archive checksum"):
            release.verify_bundle(self.root)

    def test_modified_binary_fails_manifest_even_with_new_archive_checksum(self):
        self.binary.write_bytes(b"different binary")
        self.write_bundle()
        with self.assertRaisesRegex(ValueError, "Binary mode or checksum"):
            release.verify_bundle(self.root)

    def test_unsafe_members_are_rejected(self):
        for name, entry_type in (("../iroute", tarfile.REGTYPE), ("iroute", tarfile.SYMTYPE)):
            with self.subTest(name=name, entry_type=entry_type):
                with tarfile.open(self.archive, "w:gz") as tar:
                    entry = tarfile.TarInfo(name)
                    entry.type = entry_type
                    entry.linkname = "../outside"
                    tar.addfile(entry, io.BytesIO())
                self.write_checksum()
                with self.assertRaisesRegex(ValueError, "Unexpected archive entry"):
                    release.verify_bundle(self.root)


if __name__ == "__main__":
    unittest.main()
