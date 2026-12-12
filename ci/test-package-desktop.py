#!/usr/bin/env python3
"""Portable checks for the macOS and Windows package layouts."""

import hashlib
import importlib.util
import json
from pathlib import Path
import plistlib
import stat
import tempfile
import unittest
from xml.etree import ElementTree as ET
import zipfile


SPEC = importlib.util.spec_from_file_location("package_desktop", Path(__file__).with_name("package-desktop.py"))
desktop = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(desktop)

MAC = "aarch64-apple-darwin"
WINDOWS = "x86_64-pc-windows-msvc"
VERSION = "1.2.3"
REPO = Path(__file__).resolve().parents[1]


def cargo_metadata(root):
    crate = root / "registry" / "support-2.0.0"
    crate.mkdir(parents=True)
    (crate / "LICENSE-MIT").write_text("Fixture notice text\n", encoding="utf-8")
    return {
        "workspace_root": str(REPO),
        "workspace_members": ["cli", "trainer"],
        "packages": [
            {"id": "cli", "source": None, "name": "kf-cli", "version": VERSION},
            {"id": "trainer", "source": None, "name": "kf-trainer", "version": VERSION},
            {"id": "support", "source": "registry+fixture", "name": "support", "version": "2.0.0",
             "license": "MIT", "license_file": None, "manifest_path": str(crate / "Cargo.toml")},
        ],
        "resolve": {"nodes": [{"id": "cli", "deps": [{"pkg": "support", "dep_kinds": [{"kind": None}]}]},
                             {"id": "trainer", "deps": []}, {"id": "support", "deps": []}]},
    }


def fixture(root, target):
    metadata = cargo_metadata(root)
    built = {package["id"] for package in metadata["packages"]}
    binaries = root / "binaries"
    binaries.mkdir()
    extension = ".exe" if target == WINDOWS else ""
    for name in ("kf-cli", "kf-trainer"):
        (binaries / (name + extension)).write_bytes(("fixture:" + name).encode("ascii"))
    stage = root / "stage"
    docs = desktop.stage_desktop(binaries, stage, target, VERSION, 42, metadata, built)
    return stage, docs


class DesktopPackageTests(unittest.TestCase):
    def test_exact_application_bundle_layout_and_sbom(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            stage, docs = fixture(root, MAC)
            info = plistlib.loads((docs.parent / "Info.plist").read_bytes())
            self.assertEqual(info["CFBundleVersion"], "42")
            self.assertEqual(info["CFBundleShortVersionString"], VERSION)
            self.assertEqual(info["CFBundlePackageType"], "APPL")
            self.assertEqual(info["CFBundleExecutable"], "kf-trainer")
            executable = docs.parent / "MacOS" / info["CFBundleExecutable"]
            self.assertEqual(executable.read_bytes(), b"fixture:kf-trainer")
            bill = json.loads((docs / "sbom.cdx.json").read_text(encoding="utf-8"))
            self.assertEqual(bill["metadata"]["component"]["version"], VERSION)
            self.assertIn("pkg:cargo/support@2.0.0", {p["bom-ref"] for p in bill["components"]})
            self.assertTrue((docs / "licenses" / "support-2.0.0" / "LICENSE-MIT").is_file())

            archive = root / "bundle.zip"
            desktop.make_zip(stage, archive, 0)
            with zipfile.ZipFile(archive) as zip_file:
                entry = zip_file.getinfo("KineForge.app/Contents/MacOS/kf-trainer")
                self.assertEqual(entry.create_system, 3)
                self.assertEqual(stat.S_IMODE(entry.external_attr >> 16), 0o755)
                self.assertEqual(entry.date_time, (1980, 1, 1, 0, 0, 0))
                notice = zip_file.getinfo("KineForge.app/Contents/Resources/THIRD_PARTY_NOTICES.md")
                self.assertEqual(stat.S_IMODE(notice.external_attr >> 16), 0o644)
                resources = "KineForge.app/Contents/Resources"
                for name in ("LICENSE-MIT", "LICENSE-APACHE", "NOTICE"):
                    self.assertEqual(zip_file.read(f"{resources}/{name}"), (REPO / name).read_bytes())
                self.assertEqual(zip_file.read(f"{resources}/ODD-LICENSE-MIT"),
                                 (REPO / "crates" / "kf-dirgain" / "LICENSE-MIT").read_bytes())

    def test_archive_reproducibility_and_artifact_checksums(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for target in (MAC, WINDOWS):
                builds = []
                for source in (root / "build one" / target, root / "build two" / target):
                    stage, docs = fixture(source, target)
                    artifacts = source / "artifacts"
                    artifacts.mkdir()
                    output = artifacts / "bundle.zip"
                    desktop.normalize_stage(stage, 1700000000)
                    desktop.make_zip(stage, output, 1700000000)
                    (artifacts / "bundle.sbom.cdx.json").write_bytes((docs / "sbom.cdx.json").read_bytes())
                    desktop.checksums(artifacts)
                    expected = (artifacts / "SHA256SUMS").read_text(encoding="utf-8")
                    checksum = hashlib.sha256(output.read_bytes()).hexdigest()
                    self.assertIn(f"{checksum}  bundle.zip\n", expected)
                    with zipfile.ZipFile(output) as zip_file:
                        self.assertEqual(zip_file.namelist(), sorted(zip_file.namelist()))
                        self.assertIsNone(zip_file.testzip())
                        if target == WINDOWS:
                            self.assertIn("kf-trainer.exe", zip_file.namelist())
                            self.assertIn("kf-cli.exe", zip_file.namelist())
                    builds.append(output.read_bytes())
                self.assertEqual(*builds)

    def test_wix_project_includes_each_staged_file(self):
        with tempfile.TemporaryDirectory() as temp:
            stage, _ = fixture(Path(temp), WINDOWS)
            namespace = {"w": desktop.WIX_NAMESPACE}
            source = desktop.wix_source(stage, VERSION, "x64")
            project = ET.fromstring(source)
            package = project.find("w:Package", namespace)
            self.assertEqual(package.get("Version"), VERSION)
            self.assertEqual(package.find("w:MediaTemplate", namespace).get("EmbedCab"), "yes")
            self.assertEqual(package.find("w:StandardDirectory", namespace).get("Id"), "ProgramFiles6432Folder")
            staged = {path.relative_to(stage).as_posix() for path in stage.rglob("*") if path.is_file()}
            files = {f.get("Source") for f in project.findall(".//w:File", namespace)}
            self.assertEqual(staged, files)
            references = {c.get("Id") for c in project.findall(".//w:ComponentRef", namespace)}
            components = {c.get("Id") for c in project.findall(".//w:Component", namespace)}
            self.assertEqual(components, references)
            self.assertEqual(desktop.wix_source(stage, VERSION, "x64"), source)
            self.assertNotEqual(desktop.wix_source(stage, VERSION, "arm64"), source)
            self.assertNotIn(str(stage).encode("utf-8"), source)
            with self.assertRaisesRegex(ValueError, "MSI requires a numeric Cargo version"):
                desktop.wix_source(stage, "1.2.3-preview", "x64")


if __name__ == "__main__":
    unittest.main()
