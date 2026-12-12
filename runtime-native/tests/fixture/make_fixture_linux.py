#!/usr/bin/env python3
"""Build tests/data/fixture_tlsdesc_ifunc.elf.

The image is a synthetic AArch64 PIE shaped like an nx2elf module:

  * R_AARCH64_TLSDESC for two global-dynamic TLS variables (16-byte descriptors),
  * R_AARCH64_IRELATIVE for an IFUNC pointer,
  * one .init_array entry so the test can observe that the loader resolves the IFUNC
    slots before running init code.

lld resolves the IFUNC at link time and emits a plain R_AARCH64_RELATIVE for the
`ifunc_ptr` slot. make_fixture_linux.py rewrites that one relocation into
R_AARCH64_IRELATIVE (symbol 0, addend = resolver address), which is the shape a
preemptible module carries and the only way to exercise the loader's deferred
IRELATIVE path with a self-contained fixture.

Requirements: clang with the AArch64 backend and ld.lld (both from LLVM >= 15).
Run from anywhere; paths are resolved relative to this file. The resulting ELF and
its facts file are written to ../data/.
"""
import os
import struct
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
DATA = os.path.normpath(os.path.join(HERE, "..", "data"))
SRC = os.path.join(HERE, "fixture_tlsdesc_ifunc.c")
ELF = os.path.join(DATA, "fixture_tlsdesc_ifunc.elf")
FACTS = os.path.join(DATA, "fixture_tlsdesc_ifunc.txt")

R_AARCH64_RELATIVE = 1027
R_AARCH64_TLSDESC = 1031
R_AARCH64_IRELATIVE = 1032


def elf_sections(data):
    """Yield (name, type, offset, size, link, entsize) for every section."""
    e_shoff, = struct.unpack_from("<Q", data, 0x28)
    e_shentsize, = struct.unpack_from("<H", data, 0x3A)
    e_shnum, = struct.unpack_from("<H", data, 0x3C)
    e_shstrndx, = struct.unpack_from("<H", data, 0x3E)
    strtab_off, = struct.unpack_from("<Q", data, e_shoff + e_shstrndx * e_shentsize + 0x18)
    strtab_size, = struct.unpack_from("<Q", data, e_shoff + e_shstrndx * e_shentsize + 0x20)
    strtab = data[strtab_off:strtab_off + strtab_size]
    for i in range(e_shnum):
        base = e_shoff + i * e_shentsize
        name_off, = struct.unpack_from("<I", data, base)
        name = strtab[name_off:strtab.find(b"\0", name_off)].decode()
        sh_type, = struct.unpack_from("<I", data, base + 4)
        sh_offset, = struct.unpack_from("<Q", data, base + 0x18)
        sh_size, = struct.unpack_from("<Q", data, base + 0x20)
        sh_link, = struct.unpack_from("<I", data, base + 0x28)
        sh_entsize, = struct.unpack_from("<Q", data, base + 0x38)
        yield name, sh_type, sh_offset, sh_size, sh_link, sh_entsize


def symbols(data):
    """Return {name: (value, size, shndx)} from every SHT_SYMTAB/SHT_DYNSYM section."""
    out = {}
    sections = list(elf_sections(data))
    for name, sh_type, sh_offset, sh_size, sh_link, sh_entsize in sections:
        if sh_type not in (2, 11):  # SYMTAB, DYNSYM
            continue
        strtab = sections[sh_link]
        strtab_data = data[strtab[2]:strtab[2] + strtab[3]]
        for off in range(sh_offset, sh_offset + sh_size, sh_entsize):
            st_name, st_info, st_other, st_shndx, st_value, st_size = struct.unpack_from("<IBBHQQ", data, off)
            sym = strtab_data[st_name:strtab_data.find(b"\0", st_name)].decode()
            if sym:
                out.setdefault(sym, (st_value, st_size, st_shndx))
    return out


def main():
    for tool in ("clang", "ld.lld"):
        if subprocess.run(["which", tool], capture_output=True).returncode != 0:
            sys.exit(f"error: {tool} not found (LLVM toolchain required)")
    os.makedirs(DATA, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="nxrt-fixture-") as tmp:
        obj = os.path.join(tmp, "fixture_tlsdesc_ifunc.o")
        subprocess.run([
            "clang", "--target=aarch64-linux-gnu", "-O1", "-fPIC", "-ffreestanding", "-nostdlib",
            "-fno-stack-protector", "-fno-unwind-tables", "-fno-asynchronous-unwind-tables",
            "-ftls-model=global-dynamic", "-c", SRC, "-o", obj,
        ], check=True)
        subprocess.run([
            "ld.lld", "-shared", "-Bsymbolic", "-z", "relro", "-z", "max-page-size=4096",
            "-z", "separate-code", "-e", "order_check", "--hash-style=both", obj, "-o", ELF,
        ], check=True)

    data = bytearray(open(ELF, "rb").read())
    syms = symbols(data)
    for need in ("ifunc_ptr", "ifunc_resolver", "order_check", "tls_desc_a", "tls_desc_b"):
        if need not in syms:
            sys.exit(f"error: {need} missing from the linked image")
    target = syms["ifunc_ptr"][0]
    resolver = syms["ifunc_resolver"][0]

    patched = False
    tlsdesc = []
    for name, sh_type, sh_offset, sh_size, _link, _entsize in elf_sections(data):
        if sh_type != 4 or name != ".rela.dyn":  # SHT_RELA
            continue
        for off in range(sh_offset, sh_offset + sh_size, 24):
            r_offset, r_info, r_addend = struct.unpack_from("<QQq", data, off)
            r_type = r_info & 0xFFFFFFFF
            if r_type == R_AARCH64_TLSDESC:
                tlsdesc.append((r_offset, r_addend))
            if r_offset == target and r_type == R_AARCH64_RELATIVE:
                struct.pack_into("<Q", data, off + 8, (r_info & 0xFFFFFFFF00000000) | R_AARCH64_IRELATIVE)
                struct.pack_into("<q", data, off + 16, resolver)
                patched = True
    if not patched:
        sys.exit("error: no RELATIVE relocation found for ifunc_ptr to rewrite into IRELATIVE")
    if len(tlsdesc) != 2:
        sys.exit(f"error: expected 2 TLSDESC relocations, found {len(tlsdesc)}")
    open(ELF, "wb").write(data)
    os.chmod(ELF, 0o644)

    # Facts file: only what the test hard-codes, so a future rebuild is easy to audit.
    lines = [
        "fixture_tlsdesc_ifunc.txt - facts about tests/data/fixture_tlsdesc_ifunc.elf",
        "Built by tests/fixture/make_fixture_linux.py (clang + ld.lld, then the ifunc_ptr",
        "RELATIVE relocation is rewritten to R_AARCH64_IRELATIVE).",
        "",
        "[symbols]",
    ]
    for n in ("order_check", "ifunc_resolver", "ifunc_ptr", "tls_desc_a", "tls_desc_b", "get_tls_desc"):
        v, sz, shndx = syms[n]
        lines.append(f"  {n} = 0x{v:x} (size 0x{sz:x}, section {shndx})")
    lines += ["", "[relocations]", "  .rela.dyn:"]
    for r_offset, r_addend in sorted(tlsdesc):
        lines.append(f"    R_AARCH64_TLSDESC at 0x{r_offset:x} addend 0x{r_addend:x}")
    lines.append(f"    R_AARCH64_IRELATIVE at 0x{target:x} -> resolver 0x{resolver:x}")
    lines += ["", "[tls]", f"  TLS segment: .tdata 0x14 bytes; tp_offset = align_up(16, 4) = 16", ""]
    open(FACTS, "w").write("\n".join(lines))
    print(f"wrote {ELF} and {FACTS}")
    print(f"  TLSDESC descriptors: {[hex(o) for o, _ in sorted(tlsdesc)]}")
    print(f"  IRELATIVE slot 0x{target:x} -> resolver 0x{resolver:x}")


if __name__ == "__main__":
    main()
