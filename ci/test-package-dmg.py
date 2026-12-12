#!/usr/bin/env python3
"""Exercise the metadata normalizer without the macOS image tools."""

from pathlib import Path
import struct
import tempfile
import unittest

from package_dmg import HFS_TIME_OFFSET, canonicalize_hfs, canonicalize_udif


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


if __name__ == "__main__":
    unittest.main()
