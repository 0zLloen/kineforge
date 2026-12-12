#!/usr/bin/env python3
"""Build local unsigned KineForge packages on native macOS or Windows."""

import argparse
from datetime import datetime, timezone
import hashlib
import importlib.util
import os
from pathlib import Path
import plistlib
import re
import shlex
import shutil
import stat
import subprocess
import tempfile
from uuid import NAMESPACE_URL, uuid5
from xml.etree import ElementTree as ET
import zipfile

from package_dmg import build_dmg
from package_msi import normalize_msi


def load_linux_helpers():
    location = Path(__file__).with_name("package-linux.py")
    spec = importlib.util.spec_from_file_location("package_linux", location)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


linux = load_linux_helpers()
MAC_TARGETS = {"aarch64-apple-darwin", "x86_64-apple-darwin"}
WINDOWS_ARCHITECTURES = {"aarch64-pc-windows-msvc": "arm64", "x86_64-pc-windows-msvc": "x64"}
SEMVER = re.compile(r"([0-9]+)\.([0-9]+)\.([0-9]+)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?")
ZIP_EPOCH = 315_532_800  # DOS timestamps begin in 1980.
WIX_NAMESPACE = "http://wixtoolset.org/schemas/v4/wxs"


def version_parts(version):
    match = SEMVER.fullmatch(version)
    if not match:
        raise ValueError(f"unsupported package version {version!r}")
    return tuple(map(int, match.groups()))


def package_version(metadata):
    members = set(metadata["workspace_members"])
    versions = {p["name"]: p["version"] for p in metadata["packages"]
                if p["id"] in members and p["name"] in linux.BINARIES}
    if set(versions) != set(linux.BINARIES) or len(set(versions.values())) != 1:
        raise ValueError("the CLI and trainer must share a release version")
    version = next(iter(versions.values()))
    version_parts(version)
    return version


def stage_desktop(binaries, stage, target, version, build_number, metadata, built):
    mac = target in MAC_TARGETS
    contents = stage / "KineForge.app" / "Contents" if mac else stage
    executable_dir = contents / "MacOS" if mac else contents
    docs = contents / ("Resources" if mac else "docs")
    executable_dir.mkdir(parents=True)
    docs.mkdir()
    for binary in linux.BINARIES:
        name = binary if mac else f"{binary}.exe"
        staged = executable_dir / name
        shutil.copyfile(binaries / name, staged)
        staged.chmod(0o755)
    if mac:
        (contents / "Info.plist").write_bytes(plistlib.dumps({
            "CFBundleDisplayName": "KineForge",
            "CFBundleExecutable": "kf-trainer",
            "CFBundleIdentifier": "org.kineforge.local",
            "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleName": "KineForge",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": ".".join(map(str, version_parts(version))),
            "CFBundleVersion": str(build_number),
            "KineForgeWorkspaceVersion": version,
            "NSHighResolutionCapable": True,
        }))
    launch = "Open KineForge.app. The CLI is in KineForge.app/Contents/MacOS.\n" if mac else (
        "Open kf-trainer.exe. Run kf-cli.exe help from a terminal for the session tools.\n"
    )
    (docs / "README.txt").write_text(
        "KineForge local unsigned build\n\n" + launch,
        encoding="utf-8", newline="\n",
    )
    linux.copy_project_notices(Path(metadata["workspace_root"]), docs)
    linux.dependency_metadata(metadata, built, docs, target, version)
    return docs


def make_zip(stage, artifact, epoch):
    date_time = datetime.fromtimestamp(max(epoch, ZIP_EPOCH), timezone.utc).timetuple()[:6]
    paths = sorted(stage.rglob("*"), key=lambda path: path.relative_to(stage).as_posix())
    with zipfile.ZipFile(artifact, "x", compression=zipfile.ZIP_DEFLATED) as archive:
        for path in paths:
            relative = path.relative_to(stage).as_posix()
            if path.is_dir():
                entry = zipfile.ZipInfo(relative + "/", date_time)
                entry.create_system = 3  # Store POSIX modes even when produced on Windows.
                entry.external_attr = (stat.S_IFDIR | 0o755) << 16 | 0x10
                archive.writestr(entry, b"")
            else:
                entry = zipfile.ZipInfo(relative, date_time)
                entry.create_system = 3
                entry.external_attr = (stat.S_IFREG | stage_mode(path)) << 16
                entry.compress_type = zipfile.ZIP_DEFLATED
                with path.open("rb") as source, archive.open(entry, "w") as target:
                    shutil.copyfileobj(source, target)


def stage_mode(path):
    return 0o755 if path.is_dir() or path.suffix == ".exe" or path.parent.name == "MacOS" else 0o644


def normalize_stage(stage, epoch):
    for path in [*stage.rglob("*"), stage]:
        path.chmod(stage_mode(path))
        os.utime(path, (epoch, epoch))


def checksums(artifacts):
    hashes = []
    for path in sorted(artifacts.iterdir()):
        with path.open("rb") as content:
            hashes.append(f"{hashlib.file_digest(content, 'sha256').hexdigest()}  {path.name}\n")
    (artifacts / "SHA256SUMS").write_text("".join(hashes), encoding="ascii", newline="\n")


def installer_guid(key):
    return "{" + str(uuid5(NAMESPACE_URL, "urn:kineforge:local-msi:" + key)).upper() + "}"


def wix_source(stage, version, architecture):
    major, minor, patch = version_parts(version)
    if (major > 255 or minor > 255 or patch > 65535) or version != f"{major}.{minor}.{patch}":
        raise ValueError("MSI requires a numeric Cargo version fitting 255.255.65535")
    project = ET.Element("Wix", {"xmlns": WIX_NAMESPACE})
    package = ET.SubElement(project, "Package", {
        "Name": "KineForge", "Manufacturer": "KineForge", "Version": version,
        "ProductCode": installer_guid(f"product/{architecture}/{version}"),
        "UpgradeCode": installer_guid("upgrades"),
    })
    ET.SubElement(package, "MajorUpgrade", {"DowngradeErrorMessage": "A newer KineForge build is already installed."})
    ET.SubElement(package, "MediaTemplate", {"EmbedCab": "yes"})
    programs = ET.SubElement(package, "StandardDirectory", {"Id": "ProgramFiles6432Folder"})
    install = ET.SubElement(programs, "Directory", {"Id": "INSTALLFOLDER", "Name": "KineForge"})
    feature = ET.SubElement(package, "Feature", {"Id": "KineForge", "Title": "KineForge", "Level": "1"})

    def stage_directory(path, parent):
        for child in sorted(path.iterdir(), key=lambda entry: entry.name.casefold()):
            relative = child.relative_to(stage).as_posix()
            identifier = hashlib.sha256(relative.casefold().encode("utf-8")).hexdigest()[:32]
            if child.is_dir():
                directory = ET.SubElement(parent, "Directory", {"Id": "D_" + identifier, "Name": child.name})
                stage_directory(child, directory)
            else:
                component_id = "C_" + identifier
                component = ET.SubElement(parent, "Component", {
                    "Id": component_id, "Guid": installer_guid("file/" + relative.casefold()),
                })
                ET.SubElement(component, "File", {"Id": "F_" + identifier, "Name": child.name,
                                                  "Source": relative, "KeyPath": "yes"})
                ET.SubElement(feature, "ComponentRef", {"Id": component_id})

    stage_directory(stage, install)
    ET.indent(project)
    return ET.tostring(project, encoding="utf-8", xml_declaration=True)


def native_optional_installer(stage, scratch, artifacts, prefix, version, target, args, env):
    epoch = int(env["SOURCE_DATE_EPOCH"])
    if args.dmg:
        build_dmg(stage, scratch, artifacts / f"{prefix}.dmg", epoch, env)
    if args.msi:
        architecture = WINDOWS_ARCHITECTURES[target]
        (scratch / "KineForge.wxs").write_bytes(wix_source(stage, version, architecture))
        installer_name = f"{prefix}.msi"
        linux.command(["wix", "build", "-arch", architecture, "-bindpath", str(stage),
                       "-out", installer_name, "KineForge.wxs"], cwd=scratch, env=env)
        installer = scratch / installer_name
        normalize_msi(installer, epoch)
        installer.rename(artifacts / installer_name)


def package(args):
    root = Path(__file__).resolve().parents[1]
    if args.output.exists() or args.output.is_symlink():
        raise ValueError(f"output already exists: {args.output}")
    output = args.output.resolve()
    env = os.environ.copy()
    epoch = int(env.get("SOURCE_DATE_EPOCH", "0"))
    if not 0 <= epoch < 2**32:
        raise ValueError("SOURCE_DATE_EPOCH must fit in an unsigned 32-bit timestamp")
    if not 1 <= args.build_number <= 9999:
        raise ValueError("--build-number must be between 1 and 9999")
    env.update(SOURCE_DATE_EPOCH=str(epoch), CARGO_INCREMENTAL="0")
    rust_info = linux.command(["rustc", "-vV"], cwd=root, env=env)
    target = next((line[6:] for line in rust_info.splitlines() if line.startswith("host: ")), None)
    mac = target in MAC_TARGETS
    windows = target in WINDOWS_ARCHITECTURES
    if not (mac or windows):
        raise ValueError(f"expected a supported native macOS or Windows MSVC host, found {target}")
    if args.dmg and (not mac or not shutil.which("hdiutil")):
        raise ValueError("--dmg requires the macOS hdiutil command")
    if args.msi and (not windows or not shutil.which("wix")):
        raise ValueError("--msi requires Windows and preinstalled WiX 4 or newer")

    cargo_home = Path(env.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    target_dir = (root / env.get("CARGO_TARGET_DIR", "target/release-package")).resolve()
    remaps = [(root, "/kineforge"), (cargo_home, "/cargo"), (target_dir, "/kf-target")]
    rustflags = [f"--remap-path-prefix={src}={dest}" for src, dest in remaps]
    if windows:
        rustflags.extend(["-Ctarget-feature=+crt-static", "-Clink-arg=/Brepro"])
    if mac:
        env["CFLAGS"] = shlex.join([f"-ffile-prefix-map={src}={dest}" for src, dest in remaps])
        env["CC_SHELL_ESCAPED_FLAGS"] = "1"
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(rustflags)
    metadata, built = linux.build(root, target_dir, target, env, args.offline)
    version = package_version(metadata)
    prefix = f"kineforge-{version}-{target}"
    output.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="kf-package-", dir=output.parent) as temp:
        scratch = Path(temp)
        stage, artifacts = scratch / "stage", scratch / "out"
        artifacts.mkdir()
        docs = stage_desktop(target_dir / target / "release", stage, target, version,
                             args.build_number, metadata, built)
        normalize_stage(stage, epoch)
        make_zip(stage, artifacts / f"{prefix}.zip", epoch)
        shutil.copyfile(docs / "sbom.cdx.json", artifacts / f"{prefix}.sbom.cdx.json")
        native_optional_installer(stage, scratch, artifacts, prefix, version, target, args, env)
        checksums(artifacts)
        if output.exists() or output.is_symlink():
            raise ValueError(f"output already exists: {output}")
        artifacts.rename(output)
    print(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for ZIP, SBOM, and SHA256SUMS")
    parser.add_argument("--offline", action="store_true", help="Use dependencies already in the Cargo cache")
    parser.add_argument("--dmg", action="store_true", help="Also build a local macOS disk image")
    parser.add_argument("--msi", action="store_true", help="Also build a local Windows MSI")
    parser.add_argument("--build-number", type=int, default=1, help="macOS CFBundleVersion (default: 1)")
    args = parser.parse_args()
    try:
        package(args)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"package-desktop: {error}\n")


if __name__ == "__main__":
    main()
