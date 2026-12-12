"""Normalize metadata in an HFS+ disk image built by hdiutil."""

import hashlib
from pathlib import Path
import struct
import subprocess
import sys
import time


HFS_TIME_OFFSET = 2_082_844_800  # Seconds from 1904-01-01 to the Unix epoch.
HAS_DATE_ADDED = 0x0080
HAS_LINK_CHAIN = 0x0020
EXPANDED_TIMESTAMPS = 0x1000


def canonicalize_hfs(volume, epoch):
    """Change only metadata fields in the fresh, unjournaled installer volume."""
    if not 0 <= epoch < (1 << 32) - HFS_TIME_OFFSET:
        raise ValueError("SOURCE_DATE_EPOCH is out of range for HFS+ timestamps")
    if len(volume) < 4096 or volume[1024:1028] != b"H+\0\x04":
        raise ValueError("hdiutil did not create an unpartitioned HFS+ volume")

    primary = 1024
    attributes = struct.unpack_from(">I", volume, primary + 4)[0]
    block_size, block_count = struct.unpack_from(">II", volume, primary + 40)
    if attributes & 0x2900 != 0x0100:
        raise ValueError(f"expected a clean, unjournaled HFS+ volume (attributes 0x{attributes:08x})")
    # TN1150 allows trailing sectors that don't fill an allocation block. The
    # alternate volume header is measured from the end of the image regardless.
    if (block_size < 512 or block_size & (block_size - 1) or not block_count or len(volume) % 512
            or not 0 <= len(volume) - block_size * block_count < block_size):
        raise ValueError(f"invalid HFS+ geometry: {len(volume)} bytes, {block_count} blocks of {block_size} bytes")
    alternate = len(volume) - 1024
    if volume[primary:primary + 512] != volume[alternate:alternate + 512]:
        raise ValueError("HFS+ volume header copies differ")

    # Apple TN1150 lists the catalog fork third among the allocation, extents,
    # catalog, attributes and startup forks in the volume header.
    fork = primary + 272
    length, total_blocks, first_block, extent_blocks = struct.unpack_from(">Q4xIII", volume, fork)
    if not (first_block and 0 < extent_blocks == total_blocks <= block_count - first_block
            and 4096 <= length <= extent_blocks * block_size):
        raise ValueError("expected one contiguous HFS+ catalog extent")
    tree = first_block * block_size
    if volume[tree + 8] != 1:
        raise ValueError("missing HFS+ catalog header node")
    record_count, first_leaf, last_leaf, node_size = struct.unpack_from(">IIIH", volume, tree + 20)
    if (node_size < 4096 or node_size & (node_size - 1) or length % node_size
            or not (0 < first_leaf < length // node_size and 0 < last_leaf < length // node_size)):
        raise ValueError("invalid HFS+ catalog node layout")

    stamp = epoch + HFS_TIME_OFFSET
    leaf = first_leaf
    previous = 0
    seen = set()
    counted_records = 0
    while leaf:
        if leaf in seen or leaf >= length // node_size:
            raise ValueError("invalid HFS+ catalog leaf link")
        seen.add(leaf)
        start = tree + leaf * node_size
        following, backward, kind, height, count = struct.unpack_from(">IIbBH", volume, start)
        if (kind, height, backward) != (-1, 1, previous) or not 0 < count < node_size // 2 - 7:
            raise ValueError("invalid HFS+ catalog leaf descriptor")
        end = start + node_size
        offsets = [struct.unpack_from(">H", volume, end - 2 * (record + 1))[0] for record in range(count + 1)]
        if (offsets[0] < 14 or offsets[-1] > node_size - 2 * (count + 1)
                or any(right - left < 10 for left, right in zip(offsets, offsets[1:]))):
            raise ValueError("invalid HFS+ catalog record offsets")
        for left, right in zip(offsets, offsets[1:]):
            key_size = struct.unpack_from(">H", volume, start + left)[0]
            record = start + left + 2 + key_size
            if not (6 <= key_size <= 516 and key_size % 2 == 0 and record + 2 <= start + right):
                raise ValueError("invalid HFS+ catalog key")
            entry_type = struct.unpack_from(">H", volume, record)[0]
            if entry_type in (3, 4):  # Folder and file threads carry names only.
                continue
            sizes = {1: 88, 2: 248}
            if entry_type not in sizes or record + sizes[entry_type] != start + right:
                raise ValueError("invalid HFS+ folder or file record")
            flags = struct.unpack_from(">H", volume, record + 2)[0]
            if flags & (HAS_LINK_CHAIN | EXPANDED_TIMESTAMPS):
                raise ValueError("unexpected hardlink or expanded time in the HFS+ catalog")
            # Creation, modification, metadata changes, access, and no backup.
            struct.pack_into(">5I", volume, record + 12, stamp, stamp, stamp, stamp, 0)
            # A release image has no machine-local file owners. Keep mode bits.
            struct.pack_into(">II", volume, record + 32, 0, 0)
            if flags & HAS_DATE_ADDED:
                # Apple's extended FinderInfo stores date_added in Unix seconds.
                struct.pack_into(">I", volume, record + 68, epoch)
        counted_records += count
        previous, leaf = leaf, following
    if previous != last_leaf or counted_records != record_count:
        raise ValueError("incomplete HFS+ catalog leaf chain")

    for header in (primary, alternate):
        struct.pack_into(">4I", volume, header + 16, stamp, stamp, 0, stamp)
        volume[header + 104:header + 112] = bytes(8)
    volume_id = hashlib.sha256(volume).digest()[:8]
    for header in (primary, alternate):
        volume[header + 104:header + 112] = volume_id


def canonicalize_apm(image, epoch):
    """Use the GUID-free Apple partition map to locate the sole HFS+ volume."""
    if image[:2] != b"ER":
        raise ValueError("missing Apple partition map driver descriptor")
    sector_size = struct.unpack_from(">H", image, 2)[0]
    if sector_size not in (512, 1024, 2048, 4096) or len(image) < 2 * sector_size:
        raise ValueError(f"unsupported Apple partition map sector size: {sector_size}")
    count = struct.unpack_from(">I", image, sector_size + 4)[0]
    if not 1 <= count < len(image) // sector_size:
        raise ValueError("invalid Apple partition map entry count")
    partitions = []
    for index in range(1, count + 1):
        offset = index * sector_size
        if image[offset:offset + 2] != b"PM":
            raise ValueError("invalid Apple partition map entry")
        kind = image[offset + 48:offset + 80].split(b"\0", 1)[0]
        if kind == b"Apple_HFS":
            start, blocks = struct.unpack_from(">II", image, offset + 8)
            if not (count < start and blocks and (start + blocks) * sector_size <= len(image)):
                raise ValueError("Apple HFS+ partition lies outside the image")
            partitions.append((start * sector_size, (start + blocks) * sector_size))
    if len(partitions) != 1:
        raise ValueError("expected one Apple HFS+ partition in the disk image")
    start, end = partitions[0]
    volume = image[start:end]
    canonicalize_hfs(volume, epoch)
    image[start:end] = volume


def canonicalize_udif(artifact):
    """Clear the optional segment identifier in a single-segment UDIF trailer."""
    with artifact.open("r+b") as image:
        image.seek(-512, 2)
        footer = image.read(512)
        if (footer[:12] != struct.pack(">4sII", b"koly", 4, 512)
                or struct.unpack_from(">II", footer, 56) not in ((0, 0), (1, 1))):
            raise ValueError("hdiutil did not produce a single-segment UDIF image")
        image.seek(-512 + 64, 2)
        image.write(bytes(16))


def create_apm(stage, scratch, raw, env):
    command = ["hdiutil", "create", "-srcfolder", stage, "-volname", "KineForge", "-fs", "HFS+",
               "-layout", "SPUD", "-format", "UDTO", raw]
    for attempt in range(3):
        result = subprocess.run(command, cwd=scratch, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if result.stderr:
            sys.stderr.write(result.stderr.decode("utf-8", errors="replace"))
        busy = result.stderr.rstrip().splitlines()[-1:] == [b"hdiutil: create failed - Resource busy"]
        if result.returncode and busy and attempt < 2:
            # DiskImages can briefly keep its private build volume busy.
            raw.unlink(missing_ok=True)
            time.sleep(attempt + 1)
            continue
        result.check_returncode()
        return


def build_dmg(stage, scratch, artifact, epoch, env):
    """Build and validate a compressed macOS disk image without mounting it."""
    env = {**env, "LC_ALL": "C", "TZ": "UTC"}

    def hdiutil(*args):
        subprocess.run(["hdiutil", *args], cwd=scratch, env=env, check=True, stdout=subprocess.PIPE)

    raw = Path(scratch) / "KineForge.cdr"
    create_apm(stage, scratch, raw, env)
    image = bytearray(raw.read_bytes())
    canonicalize_apm(image, epoch)
    raw.write_bytes(image)
    hdiutil("convert", raw, "-format", "UDZO", "-tasks", "1", "-o", artifact)
    canonicalize_udif(artifact)
    hdiutil("verify", artifact)
