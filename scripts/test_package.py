import base64
import csv
import hashlib
import json
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

import package
import release


def make_bundle(root, target, version="0.1.0", binary=b"test binary"):
    """Write a bundle directory the way `release.py build` lays one out."""
    name = f"iroute-{version}-{target}"
    bundle = Path(root) / name
    stage = Path(root) / f".stage-{name}"
    bundle.mkdir(parents=True)
    stage.mkdir()
    executable = stage / ("iroute.exe" if "-windows-" in target else "iroute")
    executable.write_bytes(binary)
    guide = stage / release.GUIDE
    guide.write_text("Test release guide")
    manifest = {
        "schema_version": 1,
        "version": version,
        "target": target,
        "binary": executable.name,
        "binary_sha256": release.file_hash(executable),
    }
    archive = bundle / f"{name}.tar.gz"
    release.archive_package(archive, executable, manifest, guide)
    (bundle / release.CHECKSUMS).write_text(f"{release.file_hash(archive)}  {archive.name}\n")
    return bundle


class PackageTestCase(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)


class WheelTests(PackageTestCase):
    def wheel_for(self, target, out="out"):
        bundle = package.load_bundle(make_bundle(self.root / f"bundles-{out}", target))
        return package.build_wheel(bundle, "readme", "license", self.root / out)

    def read(self, wheel, name):
        with zipfile.ZipFile(wheel) as archive:
            return archive.read(name).decode()

    def test_wheel_name_and_tag_per_target(self):
        for target, platform in (
            ("aarch64-apple-darwin", "macosx_11_0_arm64"),
            ("x86_64-apple-darwin", "macosx_10_12_x86_64"),
            ("x86_64-unknown-linux-gnu", "manylinux_2_28_x86_64"),
            ("aarch64-unknown-linux-gnu", "manylinux_2_28_aarch64"),
        ):
            with self.subTest(target=target):
                wheel = self.wheel_for(target, out=target)
                self.assertEqual(wheel.name, f"iroute-0.1.0-py3-none-{platform}.whl")
                self.assertIn(
                    f"Tag: py3-none-{platform}\n",
                    self.read(wheel, "iroute-0.1.0.dist-info/WHEEL"),
                )

    def test_wheel_layout_metadata_and_record(self):
        wheel = self.wheel_for("aarch64-apple-darwin")
        with zipfile.ZipFile(wheel) as archive:
            self.assertEqual(archive.namelist(), [
                "iroute-0.1.0.data/scripts/iroute",
                "iroute-0.1.0.dist-info/METADATA",
                "iroute-0.1.0.dist-info/WHEEL",
                "iroute-0.1.0.dist-info/licenses/LICENSE",
                "iroute-0.1.0.dist-info/RECORD",
            ])
            script = archive.getinfo("iroute-0.1.0.data/scripts/iroute")
            self.assertEqual(script.external_attr >> 16, 0o100755)
            self.assertEqual(archive.read(script), b"test binary")
            record = archive.read("iroute-0.1.0.dist-info/RECORD").decode()
            rows = list(csv.reader(record.splitlines()))
            self.assertEqual([row[0] for row in rows], archive.namelist())
            for name, digest, size in rows:
                if name.endswith("RECORD"):
                    self.assertEqual((digest, size), ("", ""))
                else:
                    data = archive.read(name)
                    expected = base64.urlsafe_b64encode(
                        hashlib.sha256(data).digest()
                    ).rstrip(b"=").decode()
                    self.assertEqual((digest, size), (f"sha256={expected}", str(len(data))))
        metadata = self.read(wheel, "iroute-0.1.0.dist-info/METADATA")
        for line in (
            "Metadata-Version: 2.4",
            "Name: iroute",
            "Version: 0.1.0",
            "Summary: Local-first model orchestration CLI",
            "License-Expression: Apache-2.0",
            "License-File: LICENSE",
            "Description-Content-Type: text/markdown",
        ):
            self.assertIn(line + "\n", metadata)
        self.assertTrue(metadata.endswith("\n\nreadme"))
        self.assertEqual(self.read(wheel, "iroute-0.1.0.dist-info/licenses/LICENSE"), "license")
        self.assertIn(
            "Root-Is-Purelib: false\n", self.read(wheel, "iroute-0.1.0.dist-info/WHEEL")
        )

    def test_wheel_is_deterministic(self):
        self.assertEqual(
            self.wheel_for("aarch64-apple-darwin", "a").read_bytes(),
            self.wheel_for("aarch64-apple-darwin", "b").read_bytes(),
        )

    def test_prerelease_wheel_uses_the_pep440_version(self):
        bundle = package.load_bundle(
            make_bundle(self.root, "aarch64-apple-darwin", version="0.2.0-rc.1")
        )
        wheel = package.build_wheel(bundle, "readme", "license", self.root / "out")
        self.assertEqual(wheel.name, "iroute-0.2.0rc1-py3-none-macosx_11_0_arm64.whl")
        self.assertIn("Version: 0.2.0rc1\n", self.read(wheel, "iroute-0.2.0rc1.dist-info/METADATA"))

    def test_pep440(self):
        for version, expected in (
            ("0.1.0", "0.1.0"),
            ("0.2.0-alpha.3", "0.2.0a3"),
            ("0.2.0-beta.1", "0.2.0b1"),
            ("0.2.0-rc.1", "0.2.0rc1"),
        ):
            self.assertEqual(package.pep440(version), expected)
        for version in ("0.2.0-nightly", "0.2", "v0.2.0", "0.2.0-rc"):
            with self.subTest(version=version):
                with self.assertRaisesRegex(ValueError, "Unsupported version"):
                    package.pep440(version)


class LoadBundleTests(PackageTestCase):
    def test_load_bundle_reads_version_target_and_binary(self):
        bundle = package.load_bundle(
            make_bundle(self.root, "x86_64-unknown-linux-gnu", binary=b"\x7fELF bytes")
        )
        self.assertEqual(
            (bundle.version, bundle.target, bundle.binary),
            ("0.1.0", "x86_64-unknown-linux-gnu", b"\x7fELF bytes"),
        )

    def test_load_bundle_rejects_tampered_and_unknown(self):
        bundle = make_bundle(self.root, "aarch64-apple-darwin")
        with next(bundle.glob("*.tar.gz")).open("ab") as stream:
            stream.write(b"x")
        with self.assertRaisesRegex(ValueError, "Archive checksum"):
            package.load_bundle(bundle)
        with self.assertRaisesRegex(ValueError, "Unsupported target x86_64-pc-windows-msvc"):
            package.load_bundle(make_bundle(self.root, "x86_64-pc-windows-msvc"))

    def test_load_bundle_requires_exactly_one_archive(self):
        bundle = make_bundle(self.root, "aarch64-apple-darwin")
        other = make_bundle(self.root / "other", "x86_64-apple-darwin")
        archive = next(other.glob("*.tar.gz"))
        archive.rename(bundle / archive.name)
        with (bundle / release.CHECKSUMS).open("a") as checksums:
            checksums.write((other / release.CHECKSUMS).read_text())
        with self.assertRaisesRegex(ValueError, "exactly one archive"):
            package.load_bundle(bundle)


HOST_TARGETS = {
    ("darwin", "arm64"): "aarch64-apple-darwin",
    ("darwin", "x86_64"): "x86_64-apple-darwin",
    ("linux", "x86_64"): "x86_64-unknown-linux-gnu",
    ("linux", "aarch64"): "aarch64-unknown-linux-gnu",
}


class NpmTests(PackageTestCase):
    def npm_for(self, *targets, out="out"):
        bundles = [
            package.load_bundle(make_bundle(self.root / f"bundles-{out}", target))
            for target in targets
        ]
        return package.build_npm(bundles, "readme", "license", "launcher", self.root / out)

    def test_npm_package_layout_and_manifest(self):
        tarball = self.npm_for("aarch64-apple-darwin", "x86_64-unknown-linux-gnu")
        self.assertEqual(tarball.name, "iroute-dev-cli-0.1.0.tgz")
        with tarfile.open(tarball) as tar:
            self.assertEqual(tar.getnames(), [
                "package/LICENSE",
                "package/README.md",
                "package/bin/iroute.js",
                "package/package.json",
                "package/vendor/aarch64-apple-darwin/iroute",
                "package/vendor/x86_64-unknown-linux-gnu/iroute",
            ])
            modes = {entry.name: entry.mode for entry in tar}
            contents = {
                name: tar.extractfile(name).read()
                for name in modes if name != "package/package.json"
            }
            manifest = json.load(tar.extractfile("package/package.json"))
        self.assertEqual(modes, {
            "package/LICENSE": 0o644,
            "package/README.md": 0o644,
            "package/bin/iroute.js": 0o755,
            "package/package.json": 0o644,
            "package/vendor/aarch64-apple-darwin/iroute": 0o755,
            "package/vendor/x86_64-unknown-linux-gnu/iroute": 0o755,
        })
        self.assertEqual(contents, {
            "package/LICENSE": b"license",
            "package/README.md": b"readme",
            "package/bin/iroute.js": b"launcher",
            "package/vendor/aarch64-apple-darwin/iroute": b"test binary",
            "package/vendor/x86_64-unknown-linux-gnu/iroute": b"test binary",
        })
        self.assertEqual(manifest, {
            "name": "@iroute-dev/cli",
            "version": "0.1.0",
            "description": "Local-first model orchestration CLI",
            "license": "Apache-2.0",
            "repository": {"type": "git", "url": "git+https://github.com/lazineziri/iRoute.git"},
            "bin": {"iroute": "bin/iroute.js"},
            "files": ["bin", "vendor", "README.md", "LICENSE"],
            "os": ["darwin", "linux"],
            "cpu": ["arm64", "x64"],
            "engines": {"node": ">=18"},
        })

    def test_npm_package_is_deterministic(self):
        self.assertEqual(
            self.npm_for("aarch64-apple-darwin", out="a").read_bytes(),
            self.npm_for("aarch64-apple-darwin", out="b").read_bytes(),
        )

    def test_npm_rejects_mixed_versions_and_duplicate_targets(self):
        one = package.load_bundle(make_bundle(self.root / "1", "aarch64-apple-darwin"))
        other = package.load_bundle(
            make_bundle(self.root / "2", "x86_64-apple-darwin", version="0.1.1")
        )
        with self.assertRaisesRegex(ValueError, "Bundles must share one version"):
            package.build_npm([one, other], "readme", "license", "launcher", self.root / "out")
        with self.assertRaisesRegex(ValueError, "Duplicate target aarch64-apple-darwin"):
            package.build_npm([one, one], "readme", "license", "launcher", self.root / "out")

    def test_packed_launcher_starts_the_packed_binary(self):
        target = HOST_TARGETS.get((sys.platform, platform.machine()))
        if target is None or shutil.which("node") is None:
            self.skipTest("needs Node.js on a supported host")
        script = b"#!/bin/sh\necho started \"$1\"\nexit 3\n"
        bundle = package.load_bundle(make_bundle(self.root, target, binary=script))
        launcher = (Path(package.__file__).parent / "npm" / "iroute.js").read_text()
        tarball = package.build_npm([bundle], "readme", "license", launcher, self.root / "out")
        with tarfile.open(tarball) as tar:
            tar.extractall(self.root / "installed", filter="data")
        result = subprocess.run(
            ["node", self.root / "installed" / "package" / "bin" / "iroute.js", "from npm"],
            capture_output=True, text=True,
        )
        self.assertEqual((result.stdout, result.returncode), ("started from npm\n", 3))


if __name__ == "__main__":
    unittest.main()
