#!/usr/bin/env python3
"""Wrap verified iRoute release bundles for PyPI and npm."""

import argparse
import base64
from dataclasses import dataclass
import gzip
import hashlib
import io
import json
from pathlib import Path
import re
import sys
import tarfile
import zipfile

import release


WORKSPACE = Path(__file__).resolve().parents[1]
SUMMARY = "Local-first model orchestration CLI"
REPOSITORY = "https://github.com/lazineziri/iRoute"
NPM_NAME = "@iroute-dev/cli"
NPM_SOURCES = Path(__file__).resolve().parent / "npm"
# npm stamps every packed file with this time; a fixed value keeps the tarball repeatable.
NPM_MTIME = 499162500
ZIP_EPOCH = (1980, 1, 1, 0, 0, 0)
VERSION = re.compile(r"(\d+\.\d+\.\d+)(?:-(alpha|beta|rc)\.(\d+))?")
PRERELEASE = {"alpha": "a", "beta": "b", "rc": "rc"}


@dataclass(frozen=True)
class Target:
    npm_os: str
    npm_cpu: str
    wheel_platform: str


TARGETS = {
    "aarch64-apple-darwin": Target("darwin", "arm64", "macosx_11_0_arm64"),
    "x86_64-apple-darwin": Target("darwin", "x64", "macosx_10_12_x86_64"),
    "x86_64-unknown-linux-gnu": Target("linux", "x64", "manylinux_2_28_x86_64"),
    "aarch64-unknown-linux-gnu": Target("linux", "arm64", "manylinux_2_28_aarch64"),
}


@dataclass(frozen=True)
class Bundle:
    version: str
    target: str
    binary: bytes


def load_bundle(bundle):
    """Verify a bundle directory and read what the packages need from it."""
    archives = release.verify_bundle(Path(bundle))
    if len(archives) != 1:
        raise ValueError(f"{bundle} must hold exactly one archive")
    with tarfile.open(archives[0], "r:gz") as tar:
        with tar.extractfile(release.MANIFEST) as stream:
            manifest = json.load(stream)
        if manifest["target"] not in TARGETS:
            raise ValueError(f"Unsupported target {manifest['target']}")
        with tar.extractfile(manifest["binary"]) as stream:
            binary = stream.read()
    return Bundle(manifest["version"], manifest["target"], binary)


def pep440(version):
    match = VERSION.fullmatch(version)
    if not match:
        raise ValueError(f"Unsupported version {version}")
    base, label, number = match.groups()
    return base + (PRERELEASE[label] + number if label else "")


def header(*lines):
    return "".join(f"{line}\n" for line in lines)


def build_wheel(bundle, readme, license_text, out_dir):
    version = pep440(bundle.version)
    tag = f"py3-none-{TARGETS[bundle.target].wheel_platform}"
    info = f"iroute-{version}.dist-info"
    metadata = header(
        "Metadata-Version: 2.4",
        "Name: iroute",
        f"Version: {version}",
        f"Summary: {SUMMARY}",
        "License-Expression: Apache-2.0",
        "License-File: LICENSE",
        f"Project-URL: Repository, {REPOSITORY}",
        "Requires-Python: >=3.8",
        "Description-Content-Type: text/markdown",
    ) + "\n" + readme
    wheel_info = header(
        "Wheel-Version: 1.0",
        "Generator: iroute-package",
        "Root-Is-Purelib: false",
        f"Tag: {tag}",
    )
    members = [
        (f"iroute-{version}.data/scripts/iroute", bundle.binary, 0o755),
        (f"{info}/METADATA", metadata.encode(), 0o644),
        (f"{info}/WHEEL", wheel_info.encode(), 0o644),
        (f"{info}/licenses/LICENSE", license_text.encode(), 0o644),
    ]
    record = "".join(
        "{},sha256={},{}\n".format(
            name,
            base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode(),
            len(data),
        )
        for name, data, _ in members
    ) + f"{info}/RECORD,,\n"
    members.append((f"{info}/RECORD", record.encode(), 0o644))

    out_dir.mkdir(parents=True, exist_ok=True)
    wheel = out_dir / f"iroute-{version}-{tag}.whl"
    with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, data, mode in members:
            entry = zipfile.ZipInfo(name, ZIP_EPOCH)
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.create_system = 3
            entry.external_attr = (0o100000 | mode) << 16
            archive.writestr(entry, data)
    return wheel


def build_npm(bundles, readme, license_text, launcher, out_dir):
    versions = {bundle.version for bundle in bundles}
    if len(versions) != 1:
        raise ValueError("Bundles must share one version")
    version = versions.pop()
    pep440(version)
    members = {
        "package/LICENSE": (license_text.encode(), 0o644),
        "package/README.md": (readme.encode(), 0o644),
        "package/bin/iroute.js": (launcher.encode(), 0o755),
    }
    for bundle in bundles:
        name = f"package/vendor/{bundle.target}/iroute"
        if name in members:
            raise ValueError(f"Duplicate target {bundle.target}")
        members[name] = (bundle.binary, 0o755)
    targets = [TARGETS[bundle.target] for bundle in bundles]
    manifest = {
        "name": NPM_NAME,
        "version": version,
        "description": SUMMARY,
        "license": "Apache-2.0",
        "repository": {"type": "git", "url": f"git+{REPOSITORY}.git"},
        "bin": {"iroute": "bin/iroute.js"},
        "files": ["bin", "vendor", "README.md", "LICENSE"],
        "os": sorted({target.npm_os for target in targets}),
        "cpu": sorted({target.npm_cpu for target in targets}),
        "engines": {"node": ">=18"},
    }
    members["package/package.json"] = ((json.dumps(manifest, indent=2) + "\n").encode(), 0o644)

    out_dir.mkdir(parents=True, exist_ok=True)
    tarball = out_dir / f"iroute-dev-cli-{version}.tgz"
    with tarball.open("wb") as output:
        with gzip.GzipFile(filename="", mode="wb", fileobj=output, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for name in sorted(members):
                    data, mode = members[name]
                    entry = tarfile.TarInfo(name)
                    entry.mode = mode
                    entry.mtime = NPM_MTIME
                    entry.size = len(data)
                    tar.addfile(entry, io.BytesIO(data))
    return tarball


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    wheel = commands.add_parser("wheel", help="write a Python wheel from one bundle")
    wheel.add_argument("bundle", type=Path)
    wheel.add_argument("--out", type=Path, required=True)
    npm = commands.add_parser("npm", help="write the npm package from one bundle per target")
    npm.add_argument("bundles", type=Path, nargs="+")
    npm.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        license_text = (WORKSPACE / "LICENSE").read_text(encoding="utf-8")
        if args.command == "wheel":
            readme = (WORKSPACE / "README.md").read_text(encoding="utf-8")
            bundle = load_bundle(args.bundle.resolve())
            print(build_wheel(bundle, readme, license_text, args.out))
        else:
            readme = (NPM_SOURCES / "README.md").read_text(encoding="utf-8")
            launcher = (NPM_SOURCES / "iroute.js").read_text(encoding="utf-8")
            bundles = [load_bundle(bundle.resolve()) for bundle in args.bundles]
            print(build_npm(bundles, readme, license_text, launcher, args.out))
    except (OSError, ValueError, KeyError, tarfile.TarError) as error:
        sys.exit(f"package: {error}")


if __name__ == "__main__":
    main()
