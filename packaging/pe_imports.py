"""Print the DLL names a Windows PE executable imports, one per line.

Usage: python -I pe_imports.py <file.exe>

Standard library only, so it runs where objdump and dumpbin are absent.
"""

import struct
import sys


def main():
    data = open(sys.argv[1], "rb").read()
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if data[pe:pe + 4] != b"PE\0\0":
        sys.exit("not a PE file")
    sections = struct.unpack_from("<H", data, pe + 6)[0]
    opt_size = struct.unpack_from("<H", data, pe + 20)[0]
    opt = pe + 24
    magic = struct.unpack_from("<H", data, opt)[0]
    dirs = opt + (112 if magic == 0x20B else 96)
    import_rva = struct.unpack_from("<I", data, dirs + 8)[0]
    table = opt + opt_size
    spans = []
    for i in range(sections):
        base = table + 40 * i
        vsize, vaddr, rsize, raw = struct.unpack_from("<IIII", data, base + 8)
        spans.append((vaddr, max(vsize, rsize), raw))

    def offset(rva):
        for vaddr, size, raw in spans:
            if vaddr <= rva < vaddr + size:
                return rva - vaddr + raw
        raise ValueError(f"RVA {rva:#x} outside every section")

    entry = offset(import_rva)
    names = []
    while True:
        fields = struct.unpack_from("<IIIII", data, entry)
        if not any(fields):
            break
        start = offset(fields[3])
        names.append(data[start:data.index(b"\0", start)].decode("ascii"))
        entry += 20
    for name in sorted(names, key=str.lower):
        print(name)


if __name__ == "__main__":
    main()
