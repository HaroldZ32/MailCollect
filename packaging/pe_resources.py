"""Read the icon group from either native Windows PE without running it."""
from __future__ import annotations

from pathlib import Path
import struct

from installer_native import ReceiptError, expect


def icon_group(path: Path, group_id: int) -> bytes:
    """Locate a numbered RT_GROUP_ICON resource in the PE resource section."""
    with path.open("rb") as data:
        dos = data.read(64)
        expect(len(dos) == 64 and dos.startswith(b"MZ"), "icon lookup requires a PE file")
        pe_offset = struct.unpack_from("<I", dos, 60)[0]
        data.seek(pe_offset)
        pe = data.read(24)
        expect(len(pe) == 24 and pe.startswith(b"PE\0\0"), "invalid PE icon source")
        section_count = struct.unpack_from("<H", pe, 6)[0]
        optional_size = struct.unpack_from("<H", pe, 20)[0]
        data.seek(pe_offset + 24 + optional_size)
        for _ in range(section_count):
            section = data.read(40)
            if section.startswith(b".rsrc\0") and len(section) == 40:
                _, virtual, size, start = struct.unpack_from("<IIII", section, 8)
                data.seek(start)
                resources = data.read(size)
                break
        else:
            raise ReceiptError(f"{path.name} has no PE resource section")

    def entry(directory: int, wanted: int | None) -> int:
        named, count = struct.unpack_from("<HH", resources, directory + 12)
        for index in range(named, named + count):
            name, offset = struct.unpack_from("<II", resources, directory + 16 + 8 * index)
            if wanted is None or name == wanted:
                return offset
        raise ReceiptError(f"{path.name} lacks the expected icon resource")

    try:
        icon_type = entry(0, 14) & 0x7FFF_FFFF
        group = entry(icon_type, group_id) & 0x7FFF_FFFF
        language = entry(group, None)
        rva, size = struct.unpack_from("<II", resources, language)
    except struct.error as error:
        raise ReceiptError(f"{path.name} has a malformed PE resource table") from error
    offset = rva - virtual
    value = resources[offset : offset + size]
    expect(offset >= 0 and len(value) == size and size > 6 and value.startswith(b"\0\0\x01\0"),
           f"{path.name} has an invalid icon group")
    return value
