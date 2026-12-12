"""Normalize the variable metadata in unsigned WiX installer databases."""

from datetime import datetime, timezone
import hashlib
import re
import struct
from uuid import NAMESPACE_URL, uuid5


COMPOUND_MAGIC = bytes.fromhex("d0cf11e0a1b11ae1")
SUMMARY_FORMAT = bytes.fromhex("e0859ff2f94f6810ab9108002b27b3d9")
END_OF_CHAIN = 0xFFFFFFFE
DIRECTORY_ENTRY_SIZE = 128
SUMMARY_NAME = "\x05SummaryInformation"
MSI_ALPHABET = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz._"
UNIX_EPOCH_FILETIME = 116_444_736_000_000_000
DOS_EPOCH = 315_532_800
PACKAGE_CODE = re.compile(rb"\{[0-9A-Fa-f]{8}-(?:[0-9A-Fa-f]{4}-){3}[0-9A-Fa-f]{12}\}\x00")


def require(condition, message):
    if not condition:
        raise ValueError(f"cannot normalize WiX MSI: {message}")


def uint(data, offset):
    require(0 <= offset <= len(data) - 4, "truncated metadata")
    return struct.unpack_from("<I", data, offset)[0]


def integers(data):
    return [value for (value,) in struct.iter_unpack("<I", data)]


def sector_chain(first, table):
    seen = set()
    while first != END_OF_CHAIN:
        require(first < len(table) and first not in seen, "invalid sector chain")
        seen.add(first)
        yield first
        first = table[first]


class CompoundFile:
    """Find the directory and stream sectors in WiX's MS-CFB container."""

    def __init__(self, data):
        self.data = data
        require(len(data) >= 512 and data[:8] == COMPOUND_MAGIC, "invalid compound file signature")
        version, endianness, shift, mini_shift = struct.unpack_from("<4H", data, 26)
        require((version, shift) in ((3, 9), (4, 12)) and endianness == 0xFFFE and mini_shift == 6,
                "unsupported compound file geometry")
        self.sector_size = 1 << shift
        self.mini_size = 1 << mini_shift
        fat_count = uint(data, 44)
        require(0 < fat_count <= 109 and uint(data, 72) == 0, "unsupported extended sector allocation table")
        self.fat = integers(b"".join(self.sector(index) for index in integers(data[76:76 + 4 * fat_count])))
        self.directory = {}
        for index in sector_chain(uint(data, 48), self.fat):
            start = (index + 1) * self.sector_size
            directory = self.sector(index)
            for entry in range(0, len(directory), DIRECTORY_ENTRY_SIZE):
                length, kind = struct.unpack_from("<HB", directory, entry + 64)
                if kind:
                    require(2 <= length <= 64 and length % 2 == 0, "invalid directory name")
                    name = directory[entry:entry + length - 2].decode("utf-16le")
                    require(name not in self.directory, "duplicate directory name")
                    self.directory[name] = (kind, start + entry)
        require(self.directory.get("Root Entry", (None,))[0] == 5, "missing root directory entry")
        self.root_entry = self.directory["Root Entry"][1]
        self.mini_fat = integers(b"".join(self.sector(index)
                                         for index in sector_chain(uint(data, 60), self.fat)))
        root_start, self.mini_length = struct.unpack_from("<IQ", data, self.root_entry + 116)
        self.mini_sectors = list(sector_chain(root_start, self.fat))
        self.mini_cutoff = uint(data, 56)

    def sector(self, index):
        offset = (index + 1) * self.sector_size
        require(offset + self.sector_size <= len(self.data), "missing allocation sector")
        return self.data[offset:offset + self.sector_size]

    def stream(self, name):
        kind, entry = self.directory.get(name, (None, None))
        require(kind == 2, f"missing stream {name!r}")
        first, length = struct.unpack_from("<IQ", self.data, entry + 116)
        require(0 < length <= len(self.data), "invalid stream length")
        if length >= self.mini_cutoff:
            offsets = [(index + 1) * self.sector_size for index in sector_chain(first, self.fat)]
            sector_size = self.sector_size
        else:
            offsets = []
            for index in sector_chain(first, self.mini_fat):
                mini_offset = index * self.mini_size
                sector, offset = divmod(mini_offset, self.sector_size)
                require(mini_offset < self.mini_length and sector < len(self.mini_sectors), "invalid mini sector")
                offsets.append((self.mini_sectors[sector] + 1) * self.sector_size + offset)
            sector_size = self.mini_size
        require(len(offsets) == (length + sector_size - 1) // sector_size, "invalid stream allocation length")
        spans = [(offset, min(sector_size, length - index * sector_size)) for index, offset in enumerate(offsets)]
        require(all(offset + count <= len(self.data) for offset, count in spans), "truncated stream sector")
        return spans

    def read(self, spans):
        return bytearray().join(self.data[offset:offset + count] for offset, count in spans)

    def write(self, spans, stream):
        for offset, count in spans:
            self.data[offset:offset + count] = stream[:count]
            stream = memoryview(stream)[count:]


def msi_stream_name(name):
    characters = []
    for character in name:
        code = ord(character)
        if 0x3800 <= code < 0x4800:
            first = (code - 0x3800) & 63
            second = (code - 0x3800) >> 6
            characters.extend((MSI_ALPHABET[first], MSI_ALPHABET[second]))
        elif 0x4800 <= code < 0x4840:
            characters.append(MSI_ALPHABET[code - 0x4800])
        else:
            characters.append(character)
    return "".join(characters)


def normalize_summary(summary, filetime):
    # MS-OLEPS property-set stream and MSI Summary Information Stream property IDs.
    require(summary[:2] == b"\xfe\xff" and uint(summary, 24) == 1 and summary[28:44] == SUMMARY_FORMAT,
            "unexpected summary property set")
    section = uint(summary, 44)
    section_end = section + uint(summary, section)
    count = uint(summary, section + 4)
    values = section + 8 + count * 8
    require(values <= section_end <= len(summary), "invalid summary property section")
    properties = {}
    for entry in range(section + 8, values, 8):
        pid, offset = struct.unpack_from("<II", summary, entry)
        absolute = section + offset
        require(pid not in properties and values <= absolute <= section_end - 4, "invalid summary property")
        properties[pid] = absolute

    for pid in (12, 13):
        offset = properties.get(pid, -1)
        require(offset >= 0 and offset + 12 <= section_end and uint(summary, offset) == 64,
                "unexpected summary timestamp field")
        struct.pack_into("<Q", summary, offset + 4, filetime)

    offset = properties.get(9, -1)
    require(offset >= 0 and offset + 47 <= section_end and uint(summary, offset) == 30
            and uint(summary, offset + 4) == 39 and PACKAGE_CODE.fullmatch(summary[offset + 8:offset + 47]),
            "unexpected package code field")
    code = slice(offset + 8, offset + 46)
    summary[code] = b"{00000000-0000-0000-0000-000000000000}"
    return code


def normalize_cabinet(cabinet, epoch):
    # MS-CAB CFHEADER.coffFiles and CFFILE date/time fields; compressed blocks stay untouched.
    require(cabinet[:4] == b"MSCF" and uint(cabinet, 8) == len(cabinet) and len(cabinet) >= 36,
            "invalid embedded cabinet")
    file_entry = uint(cabinet, 16)
    folders, files, flags = struct.unpack_from("<HHH", cabinet, 26)
    require(folders > 0 and files > 0 and flags == 0 and file_entry >= 36 + folders * 8,
            "unsupported embedded cabinet layout")
    first_block = min(uint(cabinet, 36 + folder * 8) for folder in range(folders))
    require(file_entry <= first_block <= len(cabinet), "invalid embedded cabinet file table")

    date = datetime.fromtimestamp(max(epoch, DOS_EPOCH), timezone.utc)
    dos_date = (date.year - 1980) << 9 | date.month << 5 | date.day
    dos_time = date.hour << 11 | date.minute << 5 | date.second // 2
    for _ in range(files):
        require(file_entry + 16 < first_block, "truncated embedded cabinet file entry")
        name_end = cabinet.find(b"\x00", file_entry + 16, first_block)
        require(name_end > file_entry + 16, "invalid embedded cabinet file name")
        struct.pack_into("<HH", cabinet, file_entry + 10, dos_date, dos_time)
        file_entry = name_end + 1
    require(file_entry == first_block, "unexpected data between cabinet file metadata and payload")


def normalize_msi(path, epoch):
    """Derive installer metadata from the canonical unsigned package and timestamp."""
    require(0 <= epoch < 2**32, "SOURCE_DATE_EPOCH outside the supported range")
    compound = CompoundFile(bytearray(path.read_bytes()))
    require(not {"\x05DigitalSignature", "\x05MsiDigitalSignatureEx"} & compound.directory.keys(),
            "installer already has a signature")
    filetime = UNIX_EPOCH_FILETIME + epoch * 10_000_000
    struct.pack_into("<Q", compound.data, compound.root_entry + 108, filetime)

    summary_spans = compound.stream(SUMMARY_NAME)
    summary = compound.read(summary_spans)
    package_code = normalize_summary(summary, filetime)
    compound.write(summary_spans, summary)

    cabinets = [name for name in compound.directory if re.fullmatch(r"cab\d+\.cab", msi_stream_name(name))]
    require(cabinets, "no embedded cabinets")
    for name in cabinets:
        spans = compound.stream(name)
        cabinet = compound.read(spans)
        normalize_cabinet(cabinet, epoch)
        compound.write(spans, cabinet)

    # Windows Installer requires a new package code when package contents change.
    digest = hashlib.sha256(compound.data).hexdigest()
    package_id = uuid5(NAMESPACE_URL, f"urn:kineforge:msi-package:sha256:{digest}")
    summary[package_code] = f"{{{str(package_id).upper()}}}".encode("ascii")
    compound.write(summary_spans, summary)
    path.write_bytes(compound.data)
