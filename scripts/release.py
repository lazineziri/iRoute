#!/usr/bin/env python3
"""Build and verify a native iRoute release bundle."""

import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile


WORKSPACE = Path(__file__).resolve().parents[1]
CHECKSUMS = "SHA256SUMS"
MANIFEST = "manifest.json"
GUIDE = "RELEASE.md"
FINGERPRINT = re.compile(r"[A-Fa-f0-9]{40}|[A-Fa-f0-9]{64}")
ARCHIVE_NAME = r"(iroute-[a-zA-Z0-9._+-]+)\.tar\.gz"


def sha256(stream):
    digest = hashlib.sha256()
    while chunk := stream.read(1024 * 1024):
        digest.update(chunk)
    return digest.hexdigest()


def file_hash(path):
    with path.open("rb") as stream:
        return sha256(stream)


def snapshot_sources(destination):
    shutil.copytree(
        WORKSPACE / "crates",
        destination / "crates",
        ignore=shutil.ignore_patterns("target", ".DS_Store"),
    )
    for name in ("Cargo.toml", "Cargo.lock", GUIDE):
        shutil.copyfile(WORKSPACE / name, destination / name)
    inventory = {
        path.relative_to(destination).as_posix(): file_hash(path)
        for path in sorted(destination.rglob("*"))
        if path.is_file()
    }
    return hashlib.sha256(json.dumps(inventory, sort_keys=True).encode()).hexdigest()


def build_binary(source, target_dir, target, executable, offline):
    env = os.environ.copy()
    rustflags = env.get("CARGO_ENCODED_RUSTFLAGS")
    flags = rustflags.split("\x1f") if rustflags else shlex.split(env.get("RUSTFLAGS", ""))
    flags.extend((
        f"--remap-path-prefix={source}=/iroute/source",
        f"--remap-path-prefix={target_dir}=/iroute/target",
    ))
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    command = [
        "cargo", "build", "--release", "--locked", "-p", "iroute-cli", "--bin", "iroute",
        "--target", target, "--target-dir", str(target_dir),
    ]
    if offline:
        command.append("--offline")
    subprocess.run(command, cwd=source, env=env, check=True)
    return target_dir / target / "release" / executable


def archive_package(archive, binary, manifest, guide):
    payload = json.dumps(manifest, indent=2, sort_keys=True).encode() + b"\n"
    with archive.open("wb") as output:
        with gzip.GzipFile(filename="", mode="wb", fileobj=output, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for path, mode in ((guide, 0o644), (binary, 0o755)):
                    entry = tarfile.TarInfo(path.name)
                    entry.mode = mode
                    entry.size = path.stat().st_size
                    with path.open("rb") as stream:
                        tar.addfile(entry, stream)
                entry = tarfile.TarInfo(MANIFEST)
                entry.size = len(payload)
                tar.addfile(entry, io.BytesIO(payload))


def verify_signature(checksums, fingerprint):
    result = subprocess.run(
        [
            "gpg", "--batch", "--no-auto-key-retrieve", "--status-fd=1", "--verify",
            str(checksums.with_suffix(".asc")), str(checksums),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    for line in result.stdout.splitlines():
        fields = line.split()
        if fields[:2] == ["[GNUPG:]", "VALIDSIG"] and fingerprint in (fields[2], fields[-1]):
            return
    raise ValueError("Checksum signature does not match the trusted key")


def verify_bundle(bundle, trusted_key=None):
    checksums = bundle / CHECKSUMS
    if trusted_key:
        verify_signature(checksums, trusted_key)
    text = checksums.read_text()
    line = rf"([a-f0-9]{{64}})  {ARCHIVE_NAME}\n"
    if not re.fullmatch(rf"(?:{line})+", text):
        raise ValueError("Invalid SHA256SUMS format")
    listed = {}
    for expected_hash, name in re.findall(line, text):
        if name in listed:
            raise ValueError("Invalid SHA256SUMS format")
        listed[name] = expected_hash
    archives = []
    for name, expected_hash in sorted(listed.items()):
        archive = bundle / f"{name}.tar.gz"
        if archive.is_file():
            verify_archive(archive, name, expected_hash)
            archives.append(archive)
    if not archives:
        raise ValueError("No listed archive is present")
    return archives


def verify_archive(archive, name, expected_hash):
    if file_hash(archive) != expected_hash:
        raise ValueError("Archive checksum does not match SHA256SUMS")
    with tarfile.open(archive, "r:gz") as tar:
        members = {}
        for entry in tar:
            if (
                not entry.isfile()
                or entry.name in members
                or entry.name not in (GUIDE, MANIFEST, "iroute", "iroute.exe")
            ):
                raise ValueError("Unexpected archive entry")
            members[entry.name] = entry
        if len(members) != 3 or GUIDE not in members or MANIFEST not in members:
            raise ValueError("Archive must contain the release guide, manifest and binary")
        if members[MANIFEST].size > 8192:
            raise ValueError("Release manifest exceeds 8 KiB")
        with tar.extractfile(members[MANIFEST]) as stream:
            manifest = json.load(stream)
        if not isinstance(manifest, dict):
            raise ValueError("Invalid release manifest")
        version = manifest.get("version")
        target = manifest.get("target")
        if (
            not isinstance(version, str)
            or not isinstance(target, str)
            or name != f"iroute-{version}-{target}"
            or manifest.get("schema_version") != 1
        ):
            raise ValueError("Release manifest does not match the archive name")
        executable = "iroute.exe" if "-windows-" in target else "iroute"
        if manifest.get("binary") != executable or executable not in members:
            raise ValueError("Archive binary does not match the release manifest")
        entry = members[executable]
        with tar.extractfile(entry) as stream:
            if entry.mode != 0o755 or manifest.get("binary_sha256") != sha256(stream):
                raise ValueError("Binary mode or checksum does not match the release manifest")


def cli_json(binary, *args, **kwargs):
    output = subprocess.check_output([binary, *args, "--json"], text=True, **kwargs)
    result = json.loads(output)
    if result["status"] != "ok":
        raise ValueError(f"CLI smoke check failed for {args[0]}")
    return result["data"]


def smoke_test(archive, executable, version, root):
    install = root / "install"
    install.mkdir()
    binary = install / executable
    with tarfile.open(archive, "r:gz") as tar, tar.extractfile(executable) as stream:
        with binary.open("wb") as output:
            shutil.copyfileobj(stream, output)
    binary.chmod(0o755)
    project = root / "project"
    project.mkdir()
    user_home = root / "home"
    user_home.mkdir()
    env = {key: value for key, value in os.environ.items() if not key.startswith("IROUTE_")}
    env.update(
        HOME=str(user_home),
        USERPROFILE=str(user_home),
        APPDATA=str(user_home),
        XDG_CONFIG_HOME=str(user_home),
    )
    if cli_json(binary, "version", env=env) != version:
        raise ValueError("Installed binary reports a different version")
    cli_json(binary, "help", env=env)
    for command in (("init",), ("setup", "--check"), ("cache", "stats")):
        cli_json(binary, "--project", str(project), *command, env=env, cwd=project)
    if not (project / ".iroute" / "config.toml").is_file():
        raise ValueError("Installed binary did not initialize the project")
    (project / "notes.txt").write_text("iRoute release smoke test\n", encoding="utf-8")
    report = cli_json(
        binary, "run", "Check the installed release",
        "--tool", "source-summary", "--input", "notes.txt",
        env=env, cwd=project,
    )
    if report["result"]["status"] != "completed":
        raise ValueError("Installed binary did not complete the source report")


def build_release(args):
    rustc = subprocess.check_output(["rustc", "-Vv"], text=True)
    cargo = subprocess.check_output(["cargo", "-V"], text=True).strip()
    target = next(line.removeprefix("host: ") for line in rustc.splitlines() if line.startswith("host: "))
    executable = "iroute.exe" if "-windows-" in target else "iroute"
    output = args.out_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="iroute-release-") as work_dir:
        work = Path(work_dir).resolve()
        source = work / "source-a"
        source_hash = snapshot_sources(source)
        binary = build_binary(source, work / "target-a", target, executable, args.offline)
        version = cli_json(binary, "version")
        name = f"iroute-{version['version']}-{target}"
        if not re.fullmatch(ARCHIVE_NAME, f"{name}.tar.gz"):
            raise ValueError("Build did not report a valid release version and target")
        destination = output / name
        if destination.exists() or destination.is_symlink():
            raise FileExistsError(f"Release bundle already exists at {destination}")
        manifest = {
            "schema_version": 1,
            "version": version["version"],
            "target": target,
            "binary": executable,
            "binary_sha256": file_hash(binary),
            "source_sha256": source_hash,
            "cargo_lock_sha256": file_hash(source / "Cargo.lock"),
            "cargo": cargo,
            "rustc": rustc.strip(),
        }
        with tempfile.TemporaryDirectory(prefix=".release-", dir=output) as stage:
            bundle = Path(stage) / name
            bundle.mkdir()
            archive = bundle / f"{name}.tar.gz"
            archive_package(archive, binary, manifest, source / GUIDE)
            checksum = file_hash(archive)
            (bundle / CHECKSUMS).write_text(f"{checksum}  {archive.name}\n", encoding="ascii")
            if args.check_reproducible:
                second_source = work / "source-b"
                shutil.copytree(source, second_source)
                second_binary = build_binary(
                    second_source, work / "target-b", target, executable, args.offline,
                )
                if file_hash(second_binary) != manifest["binary_sha256"]:
                    raise ValueError("Native binaries differ across independent builds")
                second_archive = work / archive.name
                archive_package(second_archive, second_binary, manifest, second_source / GUIDE)
                if file_hash(second_archive) != checksum:
                    raise ValueError("Release archives differ across independent builds")
                print("Reproducibility verified for the binary and archive", flush=True)
            if args.signing_key:
                subprocess.run(
                    [
                        "gpg", "--batch", "--local-user", args.signing_key, "--armor",
                        "--detach-sign", "--output", str(bundle / "SHA256SUMS.asc"),
                        str(bundle / CHECKSUMS),
                    ],
                    check=True,
                )
            if verify_bundle(bundle, args.signing_key) != [archive]:
                raise ValueError("Release bundle does not hold exactly the built archive")
            smoke_test(archive, executable, version, work)
            if destination.exists() or destination.is_symlink():
                raise FileExistsError(f"Release bundle already exists at {destination}")
            bundle.rename(destination)
    print(destination)


def key_fingerprint(value):
    if not FINGERPRINT.fullmatch(value):
        raise argparse.ArgumentTypeError("specify the full OpenPGP fingerprint")
    return value.upper()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    build = commands.add_parser("build", help="build, verify and smoke-test a native release")
    build.add_argument("--out-dir", type=Path, default=WORKSPACE / "dist")
    build.add_argument("--offline", action="store_true")
    build.add_argument("--check-reproducible", action="store_true")
    build.add_argument("--signing-key", type=key_fingerprint)
    verify = commands.add_parser("verify", help="verify a release bundle without running it")
    verify.add_argument("bundle", type=Path)
    verify.add_argument("--trusted-key", type=key_fingerprint)
    args = parser.parse_args()
    try:
        if args.command == "build":
            build_release(args)
        else:
            for archive in verify_bundle(args.bundle.resolve(), args.trusted_key):
                print(f"Verified {archive.name}" + (" with trusted signature" if args.trusted_key else ""))
    except (OSError, ValueError, tarfile.TarError, subprocess.CalledProcessError) as error:
        sys.exit(f"release: {error}")


if __name__ == "__main__":
    main()
