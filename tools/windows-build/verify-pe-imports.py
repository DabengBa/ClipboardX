#!/usr/bin/env python3
"""Verify Windows PE32/PE32+ Import Directory against forbidden dynamic MSVC runtime DLLs.

Parses the real PE Optional Header Import Table (`DataDirectory[1]`) and section headers
instead of scanning raw ASCII bytes so debug strings never cause false positives and real
dynamic runtime imports (`VCRUNTIME140*.dll`, `MSVCP140*.dll`, `CONCRT140*.dll`,
`ucrtbase*.dll`) are reliably rejected.
"""

from __future__ import annotations

import argparse
import re
import struct
import sys
from pathlib import Path
from typing import List, Tuple

FORBIDDEN_DLL_PATTERNS = (
    re.compile(r"^vcruntime140(_1)?\.dll$", re.IGNORECASE),
    re.compile(r"^msvcp140(_\d+|_atomic_wait|_codecvt_ids)?\.dll$", re.IGNORECASE),
    re.compile(r"^concrt140\.dll$", re.IGNORECASE),
    re.compile(r"^ucrtbase(d)?\.dll$", re.IGNORECASE),
    re.compile(r"^api-ms-win-crt-.*\.dll$", re.IGNORECASE),
)


def rva_to_offset(rva: int, sections: List[Tuple[int, int, int, int]]) -> int:
    for virt_addr, virt_size, raw_size, raw_ptr in sections:
        span = max(virt_size, raw_size)
        if virt_addr <= rva < virt_addr + span:
            offset = raw_ptr + (rva - virt_addr)
            if raw_size > 0 and (rva - virt_addr) >= raw_size:
                raise ValueError(f"RVA 0x{rva:x} falls in zero-initialized section tail")
            return offset
    raise ValueError(f"RVA 0x{rva:x} does not map into any PE section")


def read_c_string(data: bytes, offset: int) -> str:
    if offset < 0 or offset >= len(data):
        raise ValueError(f"string offset 0x{offset:x} out of bounds")
    end = data.find(b"\x00", offset)
    if end == -1:
        raise ValueError(f"unterminated C string at 0x{offset:x}")
    return data[offset:end].decode("ascii", errors="replace")


def parse_pe_imports(data: bytes) -> List[str]:
    if len(data) < 0x40 or data[:2] != b"MZ":
        raise ValueError("not a valid MZ/PE executable")
    pe_offset = struct.unpack_from("<I", data, 0x3C)[0]
    if pe_offset + 24 > len(data) or data[pe_offset : pe_offset + 4] != b"PE\x00\x00":
        raise ValueError("missing PE signature")

    coff_off = pe_offset + 4
    _machine, num_sections, _ts, _sym_ptr, _sym_cnt, opt_size, _chars = struct.unpack_from(
        "<HHIIIHH", data, coff_off
    )
    opt_off = coff_off + 20
    if opt_off + opt_size > len(data) or opt_size < 96:
        raise ValueError("truncated PE Optional Header")

    magic = struct.unpack_from("<H", data, opt_off)[0]
    if magic == 0x10B:  # PE32
        dd_off = opt_off + 96
        num_rva_off = opt_off + 92
    elif magic == 0x20B:  # PE32+
        dd_off = opt_off + 112
        num_rva_off = opt_off + 108
    else:
        raise ValueError(f"unsupported PE optional header magic 0x{magic:04x}")

    num_rva = struct.unpack_from("<I", data, num_rva_off)[0]
    if num_rva < 2 or dd_off + 16 > opt_off + opt_size:
        return []

    import_rva, import_size = struct.unpack_from("<II", data, dd_off + 8)
    if import_rva == 0 or import_size == 0:
        return []

    sec_off = opt_off + opt_size
    sections: List[Tuple[int, int, int, int]] = []
    for i in range(num_sections):
        entry_off = sec_off + i * 40
        if entry_off + 40 > len(data):
            raise ValueError("truncated PE section table")
        virt_size, virt_addr, raw_size, raw_ptr = struct.unpack_from("<IIII", data, entry_off + 8)
        sections.append((virt_addr, virt_size, raw_size, raw_ptr))

    imp_off = rva_to_offset(import_rva, sections)
    dlls: List[str] = []
    pos = imp_off
    while pos + 20 <= len(data):
        orig_first_thunk, _td, _fwd, name_rva, first_thunk = struct.unpack_from("<IIIII", data, pos)
        if orig_first_thunk == 0 and name_rva == 0 and first_thunk == 0:
            break
        if name_rva != 0:
            name_off = rva_to_offset(name_rva, sections)
            dlls.append(read_c_string(data, name_off))
        pos += 20
    return dlls


def find_forbidden_imports(dlls: List[str]) -> List[str]:
    bad: List[str] = []
    for dll in dlls:
        if any(p.match(dll) for p in FORBIDDEN_DLL_PATTERNS):
            bad.append(dll)
    return bad


def _build_synthetic_pe64(dll_names: List[str]) -> bytes:
    """Builds a minimal valid PE32+ image containing an Import Directory with `dll_names`."""
    pe_off = 0x80
    opt_size = 0xF0  # 240 bytes standard PE32+ optional header
    sec_rva = 0x1000
    sec_raw = 0x200

    # Build .rdata section containing IMAGE_IMPORT_DESCRIPTOR table + NUL-terminated DLL names.
    desc_bytes = bytearray()
    name_bytes = bytearray()
    names_base_rva = sec_rva + (len(dll_names) + 1) * 20
    for name in dll_names:
        name_rva = names_base_rva + len(name_bytes)
        desc_bytes.extend(struct.pack("<IIIII", 0, 0, 0, name_rva, 0))
        name_bytes.extend(name.encode("ascii") + b"\x00")
    desc_bytes.extend(b"\x00" * 20)
    rdata = bytes(desc_bytes + name_bytes)
    rdata_padded = rdata.ljust(0x200, b"\x00")

    img = bytearray(sec_raw)
    img[0:2] = b"MZ"
    struct.pack_into("<I", img, 0x3C, pe_off)
    img[pe_off : pe_off + 4] = b"PE\x00\x00"
    struct.pack_into("<HHIIIHH", img, pe_off + 4, 0x8664, 1, 0, 0, 0, opt_size, 0x0022)
    opt_off = pe_off + 24
    struct.pack_into("<H", img, opt_off, 0x20B)
    struct.pack_into("<I", img, opt_off + 108, 16)
    struct.pack_into("<II", img, opt_off + 112 + 8, sec_rva, len(desc_bytes))
    sec_off = opt_off + opt_size
    img[sec_off : sec_off + 8] = b".rdata\x00\x00"
    struct.pack_into("<IIII", img, sec_off + 8, len(rdata), sec_rva, len(rdata_padded), sec_raw)
    img.extend(rdata_padded)
    return bytes(img)


def run_self_test() -> int:
    clean = _build_synthetic_pe64(["KERNEL32.dll", "USER32.dll", "GDI32.dll"])
    clean_imports = parse_pe_imports(clean)
    assert clean_imports == ["KERNEL32.dll", "USER32.dll", "GDI32.dll"], clean_imports
    assert find_forbidden_imports(clean_imports) == []

    # Embedded string outside the import table must NOT trigger false positives.
    clean_with_literal = clean + b"VCRUNTIME140.dll\x00"
    assert find_forbidden_imports(parse_pe_imports(clean_with_literal)) == []

    # Real dynamic import of VCRUNTIME140.dll MUST be detected and rejected.
    dirty = _build_synthetic_pe64(["KERNEL32.dll", "VCRUNTIME140.dll", "api-ms-win-crt-runtime-l1-1-0.dll"])
    dirty_bad = find_forbidden_imports(parse_pe_imports(dirty))
    assert dirty_bad == ["VCRUNTIME140.dll", "api-ms-win-crt-runtime-l1-1-0.dll"], dirty_bad
    print("verify-pe-imports.py self-test OK")
    return 0


def main(argv: List[str]) -> int:
    parser = argparse.ArgumentParser(description="Verify PE import table has zero dynamic MSVC CRT DLLs.")
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit self-tests.")
    parser.add_argument("binaries", nargs="*", help="Paths to Windows PE binaries (.exe/.dll).")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()
    if not args.binaries:
        parser.error("provide at least one PE binary path or --self-test")

    failed = False
    for raw_path in args.binaries:
        path = Path(raw_path)
        data = path.read_bytes()
        imports = parse_pe_imports(data)
        forbidden = find_forbidden_imports(imports)
        if forbidden:
            print(
                f"ERROR: {path} dynamically imports forbidden CRT DLL(s): {', '.join(forbidden)} "
                "(verify +crt-static in .cargo/config.toml)",
                file=sys.stderr,
            )
            failed = True
        else:
            print(f"OK: {path} ({len(imports)} PE imports verified, zero dynamic MSVC CRT DLLs)")
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
