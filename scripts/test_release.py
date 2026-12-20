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

    def add_archive(self, target):
        archive = self.root / f"iroute-0.1.0-{target}.tar.gz"
        manifest = dict(self.manifest, target=target)
        release.archive_package(archive, self.binary, manifest, self.guide)
        return archive

    def write_checksums(self, archives):
        (self.root / release.CHECKSUMS).write_text(
            "".join(f"{release.file_hash(archive)}  {archive.name}\n" for archive in archives)
        )

    def test_archive_is_repeatable_and_verifies(self):
        self.write_bundle()
        original = self.archive.read_bytes()
        self.binary.chmod(0o644)
        self.write_bundle()
        self.assertEqual(self.archive.read_bytes(), original)
        self.assertEqual(release.verify_bundle(self.root), [self.archive])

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

    def test_target_with_an_underscore_verifies(self):
        archive = self.add_archive("x86_64-apple-darwin")
        self.write_checksums([archive])
        self.assertEqual(release.verify_bundle(self.root), [archive])

    def test_several_listed_archives_are_each_verified(self):
        other = self.add_archive("x86_64-unknown-linux-gnu")
        self.write_bundle()
        self.write_checksums([self.archive, other])
        self.assertEqual(release.verify_bundle(self.root), sorted([self.archive, other]))

    def test_listed_archive_that_is_absent_is_skipped(self):
        other = self.add_archive("x86_64-unknown-linux-gnu")
        self.write_bundle()
        self.write_checksums([self.archive, other])
        other.unlink()
        self.assertEqual(release.verify_bundle(self.root), [self.archive])

    def test_tampered_archive_among_several_fails(self):
        other = self.add_archive("x86_64-unknown-linux-gnu")
        self.write_bundle()
        self.write_checksums([self.archive, other])
        with other.open("ab") as stream:
            stream.write(b"x")
        with self.assertRaisesRegex(ValueError, "Archive checksum"):
            release.verify_bundle(self.root)

    def test_no_listed_archive_present_fails(self):
        self.write_bundle()
        self.archive.unlink()
        with self.assertRaisesRegex(ValueError, "No listed archive is present"):
            release.verify_bundle(self.root)

    def test_malformed_or_duplicate_lines_fail(self):
        self.write_bundle()
        line = (self.root / release.CHECKSUMS).read_text()
        for text in (line + "not a checksum line\n", line + line, ""):
            with self.subTest(text=text):
                (self.root / release.CHECKSUMS).write_text(text)
                with self.assertRaisesRegex(ValueError, "Invalid SHA256SUMS format"):
                    release.verify_bundle(self.root)


if __name__ == "__main__":
    unittest.main()
