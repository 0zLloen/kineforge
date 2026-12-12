#!/usr/bin/env python3
"""Verify native KineForge artifacts and run the extracted programs' help commands."""

import argparse
import hashlib
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import zipfile


CHECKSUM_LINE = re.compile(r"([0-9a-f]{64})  ([a-zA-Z0-9_.+-]+)")


def verify(directory, suffixes):
    expected_artifacts = set()
    for suffix in suffixes:
        paths = list(directory.glob(f"*{suffix}"))
        if len(paths) != 1:
            raise ValueError(f"expected exactly one {suffix} artifact")
        expected_artifacts.add(paths[0])
    if set(directory.iterdir()) != expected_artifacts | {directory / "SHA256SUMS"}:
        raise ValueError("unexpected entries in the artifact directory")
    for path in directory.iterdir():
        if not path.is_file() or path.is_symlink():
            raise ValueError(f"expected a regular file: {path.name}")

    listed = set()
    for line in (directory / "SHA256SUMS").read_text(encoding="ascii").splitlines():
        match = CHECKSUM_LINE.fullmatch(line)
        if not match:
            raise ValueError(f"invalid checksum line: {line!r}")
        digest, name = match.groups()
        path = directory / name
        if path not in expected_artifacts or path in listed:
            raise ValueError(f"unexpected or duplicate checksum entry: {name}")
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                raise ValueError(f"checksum mismatch: {name}")
        listed.add(path)
    if listed != expected_artifacts:
        raise ValueError("SHA256SUMS must cover every artifact")
    print(f"Verified SHA-256 for {len(listed)} artifacts.", flush=True)
    return sorted(listed - set(directory.glob("*.sbom.cdx.json")))


def smoke_programs(root):
    extension = ".exe" if sys.platform == "win32" else ""
    for name in ("kf-cli", "kf-trainer"):
        paths = list(root.rglob(f"{name}{extension}"))
        if len(paths) != 1 or not paths[0].is_file():
            raise ValueError(f"expected exactly one packaged {name}{extension}")
        output = subprocess.run(
            [paths[0], "--help"], cwd=root, check=True, timeout=30,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, encoding="utf-8",
        ).stdout
        if name not in output:
            raise ValueError(f"unexpected --help output from packaged {name}: {output!r}")


def smoke(artifact):
    with tempfile.TemporaryDirectory(prefix="kf-package-smoke-") as temp:
        root = Path(temp)
        if artifact.suffix == ".dmg":
            subprocess.run(["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", root, artifact], check=True)
            try:
                smoke_programs(root)
            finally:
                subprocess.run(["hdiutil", "detach", root], check=True)
        else:
            if artifact.suffix == ".deb":
                subprocess.run(["dpkg-deb", "--extract", artifact, root], check=True)
            elif artifact.suffix == ".msi":
                subprocess.run(["msiexec.exe", "/a", artifact, f"TARGETDIR={root}", "/qn", "/norestart"], check=True)
            elif artifact.suffix == ".zip" and sys.platform == "darwin":
                subprocess.run(["ditto", "-x", "-k", artifact, root], check=True)
            elif artifact.suffix == ".zip":
                with zipfile.ZipFile(artifact) as archive:
                    archive.extractall(root)
            else:
                with tarfile.open(artifact, "r:gz") as archive:
                    archive.extractall(root, filter="data")
            smoke_programs(root)
    print(f"Both programs passed --help from {artifact.name}.", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="directory of staged release artifacts")
    parser.add_argument("--msi", action="store_true", help="also require and extract the Windows MSI")
    args = parser.parse_args()
    suffixes = {
        "linux": [".tar.gz", ".deb"],
        "darwin": [".zip", ".dmg"],
        "win32": [".zip"],
    }.get(sys.platform)
    if suffixes is None or (args.msi and sys.platform != "win32"):
        parser.error("requires a supported native host and --msi applies only on Windows")
    if args.msi:
        suffixes.append(".msi")
    try:
        for artifact in verify(args.directory.resolve(), [*suffixes, ".sbom.cdx.json"]):
            smoke(artifact)
    except (OSError, ValueError, subprocess.SubprocessError, tarfile.TarError, zipfile.BadZipFile) as error:
        parser.exit(1, f"smoke-package: {error}\n")


if __name__ == "__main__":
    main()
