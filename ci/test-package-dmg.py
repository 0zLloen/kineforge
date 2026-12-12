#!/usr/bin/env python3
"""Exercise the metadata normalizer without the macOS image tools."""

from contextlib import redirect_stderr
import io
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from package_dmg import HFS_TIME_OFFSET, build_dmg, canonicalize_apm, canonicalize_hfs, canonicalize_udif, create_apm


BLOCK_SIZE = 4096
LEAF_START = 3 * BLOCK_SIZE
RECORD_START = LEAF_START + 22
PAYLOAD = b"Mach-O fixture contents"


def hfs_fixture(seed):
    volume = bytearray(6 * BLOCK_SIZE)
    for header in (1024, len(volume) - 1024):
        struct.pack_into(">2sHI", volume, header, b"H+", 4, 0x100)
        struct.pack_into(">4I", volume, header + 16, seed, seed, 0, seed)
        struct.pack_into(">II", volume, header + 40, BLOCK_SIZE, len(volume) // BLOCK_SIZE)
        struct.pack_into(">Q", volume, header + 104, seed)
        struct.pack_into(">Q4xIII", volume, header + 272, 2 * BLOCK_SIZE, 2, 2, 2)
    tree = 2 * BLOCK_SIZE
    volume[tree + 8] = 1
    struct.pack_into(">IIIH", volume, tree + 20, 1, 1, 1, BLOCK_SIZE)
    struct.pack_into(">IIbBH", volume, LEAF_START, 0, 0, -1, 1, 1)
    struct.pack_into(">H", volume, LEAF_START + 14, 6)
    struct.pack_into(">HH", volume, LEAF_START + BLOCK_SIZE - 4, 22 + 248, 14)
    struct.pack_into(">HH", volume, RECORD_START, 2, 0x80)
    struct.pack_into(">5I", volume, RECORD_START + 12, seed, seed, seed, seed % 2, 0)
    struct.pack_into(">II", volume, RECORD_START + 32, seed, seed)
    struct.pack_into(">H", volume, RECORD_START + 42, 0o100755)
    struct.pack_into(">I", volume, RECORD_START + 68, seed)
    volume[4 * BLOCK_SIZE:4 * BLOCK_SIZE + len(PAYLOAD)] = PAYLOAD
    return volume


class ReproducibleDmgTests(unittest.TestCase):
    def test_create_retries_busy_volume_only(self):
        busy = b"hdiutil: create failed - Resource busy\n"
        with tempfile.TemporaryDirectory() as temporary, redirect_stderr(io.StringIO()) as diagnostics:
            scratch = Path(temporary)
            raw = scratch / "KineForge.cdr"
            raw.write_bytes(b"partial image")
            with (patch("package_dmg.subprocess.run", side_effect=[
                      subprocess.CompletedProcess([], 1, stderr=busy),
                      subprocess.CompletedProcess([], 0, stderr=b""),
                  ]) as run, patch("package_dmg.time.sleep") as sleep):
                create_apm(scratch / "stage", scratch, raw, {})
                self.assertEqual(run.call_count, 2)
                sleep.assert_called_once_with(1)
                self.assertFalse(raw.exists())
            self.assertEqual(diagnostics.getvalue(), busy.decode())

            unsupported = b"hdiutil: create failed - unsupported format\n"
            raw.write_bytes(b"evidence from failed creation")
            with (patch("package_dmg.subprocess.run", return_value=subprocess.CompletedProcess([], 1, stderr=unsupported)) as run,
                  patch("package_dmg.time.sleep") as sleep):
                with self.assertRaises(subprocess.CalledProcessError):
                    create_apm(scratch / "stage", scratch, raw, {})
                run.assert_called_once()
                sleep.assert_not_called()
                self.assertTrue(raw.exists())

    def test_busy_retries_are_bounded(self):
        busy = subprocess.CompletedProcess([], 1, stderr=b"hdiutil: create failed - Resource busy\n")
        with (tempfile.TemporaryDirectory() as temporary, redirect_stderr(io.StringIO()),
              patch("package_dmg.subprocess.run", return_value=busy) as run,
              patch("package_dmg.time.sleep")):
            scratch = Path(temporary)
            with self.assertRaises(subprocess.CalledProcessError):
                create_apm(scratch / "stage", scratch, scratch / "KineForge.cdr", {})
            self.assertEqual(run.call_count, 3)

    def test_hfs_metadata_changes_without_modifying_payload_or_mode(self):
        first, second = hfs_fixture(17), hfs_fixture(20)
        canonicalize_hfs(first, 42)
        canonicalize_hfs(second, 42)
        self.assertEqual(first, second)
        canonicalize_hfs(second, 42)
        self.assertEqual(first, second)
        self.assertEqual(struct.unpack_from(">5I", first, RECORD_START + 12), (HFS_TIME_OFFSET + 42,) * 4 + (0,))
        self.assertEqual(struct.unpack_from(">I", first, RECORD_START + 68), (42,))
        self.assertEqual(struct.unpack_from(">H", first, RECORD_START + 42), (0o100755,))
        self.assertEqual(first[4 * BLOCK_SIZE:4 * BLOCK_SIZE + len(PAYLOAD)], PAYLOAD)
        self.assertEqual(first[1024:1536], first[-1024:-512])

    def test_reject_unsupported_image_and_epoch(self):
        with self.assertRaisesRegex(ValueError, "out of range"):
            canonicalize_hfs(hfs_fixture(20), (1 << 32) - HFS_TIME_OFFSET)
        image = hfs_fixture(20)
        struct.pack_into(">I", image, LEAF_START, 1)
        with self.assertRaisesRegex(ValueError, "leaf link"):
            canonicalize_hfs(image, 0)
        image = hfs_fixture(20)
        image.extend(bytes(BLOCK_SIZE))
        with self.assertRaisesRegex(ValueError, "invalid HFS\\+ geometry"):
            canonicalize_hfs(image, 0)

    def test_partial_allocation_block_at_the_end_of_the_volume(self):
        first, second = hfs_fixture(17), hfs_fixture(20)
        for image in (first, second):
            image[-1024:] = bytes(1536) + image[-1024:]
            canonicalize_hfs(image, 42)
            self.assertEqual(image[1024:1536], image[-1024:-512])
        self.assertEqual(first, second)

    def test_normalizes_hfs_inside_partition_map(self):
        sectors = bytearray(3 * 512)
        struct.pack_into(">2sH", sectors, 0, b"ER", 512)
        struct.pack_into(">2s2xIII", sectors, 512, b"PM", 2, 1, 2)
        struct.pack_into(">2s2xIII", sectors, 1024, b"PM", 2, 3, 6 * BLOCK_SIZE // 512)
        sectors[1024 + 48:1024 + 57] = b"Apple_HFS"
        first, second = [sectors + hfs_fixture(seed) for seed in (17, 20)]
        for image in (first, second):
            canonicalize_apm(image, 0)
            self.assertEqual(image[:len(sectors)], sectors)
        self.assertEqual(first, second)

    def test_udif_normalizes_only_the_segment_id(self):
        footer = bytearray(512)
        struct.pack_into(">4sII", footer, 0, b"koly", 4, 512)
        struct.pack_into(">II", footer, 56, 1, 1)
        footer[64:80] = b"\x3a" * 16
        footer[80:84] = b"crc!"
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "fixture.dmg"
            path.write_bytes(PAYLOAD + footer)
            canonicalize_udif(path)
            footer[64:80] = bytes(16)
            self.assertEqual(path.read_bytes(), PAYLOAD + footer)

    @unittest.skipUnless(sys.platform == "darwin", "requires the macOS image tools")
    def test_native_image_rebuild(self):
        with tempfile.TemporaryDirectory() as temporary:
            images = []
            for name in ("first", "second"):
                scratch = Path(temporary) / name
                stage = scratch / "stage"
                stage.mkdir(parents=True)
                payload = stage / "payload"
                payload.write_bytes(PAYLOAD * 65536)
                payload.chmod(0o755)
                artifact = scratch / "KineForge.dmg"
                build_dmg(stage, scratch, artifact, 0, os.environ)
                images.append(artifact.read_bytes())
            self.assertEqual(images[0], images[1])


if __name__ == "__main__":
    unittest.main()
