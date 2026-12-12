#!/usr/bin/env python3
"""Exercise the metadata fields changed by the WiX normalizer."""

import struct
import unittest

from package_msi import SUMMARY_FORMAT, normalize_cabinet, normalize_summary


def summary_fixture(code, time):
    # One OLEPS property section with an LPSTR package code and two FILETIMEs.
    record = struct.pack("<II", 30, 39) + code + b"\x00\x00"
    timestamp = struct.pack("<IQ", 64, time)
    header = b"\xfe\xff" + bytes(22) + struct.pack("<I", 1) + SUMMARY_FORMAT + struct.pack("<I", 48)
    entries = struct.pack("<6I", 9, 32, 12, 80, 13, 92)
    section = struct.pack("<2I", 104, 3) + entries + record + timestamp * 2
    return bytearray(header + section)


def cabinet_fixture(date, time):
    content = b"Test data."
    name = b"fixture.txt\x00"
    folder_offset = 44 + 16 + len(name)
    header = struct.pack("<4s5I2B5H", b"MSCF", 0, folder_offset + 8 + len(content), 0, 44, 0,
                         3, 1, 1, 1, 0, 0, 0)
    folder = struct.pack("<IHH", folder_offset, 1, 0)
    entry = struct.pack("<II4H", len(content), 0, 0, date, time, 0x20) + name
    block = struct.pack("<IHH", 0, len(content), len(content)) + content
    return bytearray(header + folder + entry + block)


class ReproducibleMsiTest(unittest.TestCase):
    def test_summary_rewrites_only_package_code_and_two_timestamps(self):
        first = summary_fixture(b"{12345678-9ABC-1234-ABCD-1234567890AB}", 5)
        second = summary_fixture(b"{FFFFFFFF-0000-0000-0000-EEEEEEEEEEEE}", 17)
        self.assertEqual(normalize_summary(first, 77), slice(88, 126))
        self.assertEqual(normalize_summary(second, 77), slice(88, 126))
        self.assertEqual(first, second)
        self.assertEqual(first, summary_fixture(b"{00000000-0000-0000-0000-000000000000}", 77))

    def test_cabinet_clamps_default_epoch_and_preserves_every_other_byte(self):
        first = cabinet_fixture(0x5D8C, 0x3AB4)
        second = cabinet_fixture(0x5D8B, 0xBA66)
        normalize_cabinet(first, 0)
        normalize_cabinet(second, 0)
        self.assertEqual(first, second)
        self.assertEqual(first, cabinet_fixture(0x0021, 0))

    def test_cabinet_uses_fixed_utc_timestamp(self):
        cabinet = cabinet_fixture(0, 0)
        normalize_cabinet(cabinet, 1_767_323_045)  # 2026-01-02T03:04:05Z.
        self.assertEqual(cabinet, cabinet_fixture((46 << 9) | (1 << 5) | 2, (3 << 11) | (4 << 5) | 2))


if __name__ == "__main__":
    unittest.main()
