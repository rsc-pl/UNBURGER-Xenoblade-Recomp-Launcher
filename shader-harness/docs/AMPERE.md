# Ampere shader format

This page describes the NVN2 shader data the Ampere path handles and the decoder that turns it
into Ryujinx IR. It applies to Switch 2 titles such as Xenoblade 3. Xenoblade 2 does not use this
path: both its releases ship Maxwell shader data, which the harness routes to the Ryujinx Maxwell
translator.

The maintained code is `shader-harness/ampere/decoder` (SASS decode) and
`shader-harness/ampere/frontend` (Ryujinx emission). The translator itself lives in
`shader-harness/harness/translator` and is patched from the pinned Ryubing sources.

## 1. Containers

NVN2 titles store shaders in two container families.

### KTGL RDB

Some titles use a KTGL archive pair: `root.rdb`/`system.rdb` hold the index and
`root.rdx`/`system.rdx` map u16 indices to file data. Index magic is `_DRK0000`; entries start
with `IDRK0000`.

- `.fdata`: `PDRK0000`, a u64 at 0x10, then IDRK entries. `.file`: IDRK entries only.
- IDRK entry: `IDRK0000`, u64 entry length, u64 stored length, u64 inflated length, u32 flags,
  u32 file type, u32 data type, then parameter words. The stored payload is the entry's last
  *stored length* bytes.
- The common flag `0x400000` marks chunks of `{u16 stored length, 8 bytes, zlib stream}`; a zero
  length ends the sequence and each chunk inflates to at most 0x4000 bytes. `0x500000` selects
  LZ4 chunks and `0x100000` selects u32-length zlib chunks.

### nn::gfx BNSH

Other titles store shaders in `BNSH` files, often compressed as `.bfsha.zst` or inside SARC
archives. The header is `BNSH\0\0\0\0`, a u16 BOM `0xfeff` at 0x0c and the first block offset at
0x16 (`grsc`). All pointers are u64 offsets from the BNSH start. `grsc` holds a variation count at
0x1c and 0x40-byte variations at 0x20. A binary program has six ShaderCode pointers at 0x08
(vertex, hull, domain, geometry, pixel, compute); each ShaderCode points to a control section and
a code section with their sizes.

## 2. GLSLC output

An NVN2 GLSLC output is the translation unit for one shader stage. The header fields used by the
harness:

| Offset | Field |
|---|---|
| +0x00 | u32 magic `0x19866891` |
| +0x08 | u16 major, u16 minor (the NVN2 version; 0x15/0x22 is common) |
| +0x5c | u32 output length |
| +0x60 | u32 offset of the first section |
| +0x64 | u32 section count |
| +0xa8 + 0x98·i | section header: u32 size, u32 data offset, u32 type |
| GPU code header +0x30..+0x3c | control offset, code offset, code length, control length |

Section type 0 is the GPU code section (control data followed by the code area). Type 3 carries
reflection data; the harness reads only what it needs for bindings and leaves the rest opaque.

## 3. NVN2 control section

The control section starts with:

| Offset | Field |
|---|---|
| +0x00 | u32 magic `0x98761234` |
| +0x04 | u32 version, `0xc9` (201) for NVN2 |
| +0x08 | u32 version minor or compiler flavour |
| +0x38 | program end |
| +0x40, +0x3c | constant-buffer bounds |
| +0x44 | code size |
| +0x56 | u16 stage |

Switch 1 offsets such as +0x6f8 and +0x704 do not apply; the NVN2 control section is 0xd8 bytes
plus an optional tail. The compute table is described in §6.

## 4. Code area and SM version

Graphics stages begin with a 0x80-byte SPH v4 header (`SphType` 1 for VTG or 2 for PS, version 4,
shader type in bits 13:10) followed by instructions at +0x80. Compute stages have no SPH and start
with instructions at +0.

Instructions are 128-bit Volta-family encodings, ending with `EXIT` and a self-looping `BRA`,
padded with zero words. The encodings used here decode identically as SM86, SM87 and SM88. SM89
only changes the spelling of `F2FP.PACK_AB`/`MERGE_C`; Turing (SM75) rejects those Ampere
additions and SM90+ decode some words differently. The decoder therefore targets SM86.

## 5. Decoder

`AmpereDecoder` is a C# library with the shared model in `SassInst.cs`:

- `SassDecoder.Decode(lo, hi, addr)` decodes one instruction and `DecodeBlock(code, start, end)`
  decodes a range.
- Dispatch is a table lookup on the low 12 opcode bits, then the 9-bit ALU opcode. The form in
  bits 9..11 selects the operand shape (R,R,R; R,R,imm; R,R,const; R,imm,R; R,const,R; R,UR,R;
  R,R,UR).
- Handlers are grouped by unit in `SassDecoder.Float/Int/Half/Conv/Mem/Tex/Ctrl/Uniform/Tensor.cs`.
  Uniform-datapath operations reuse the vector handler with the UR/UP register files.
- `SassText.Format` prints nvdisasm-style text. Spelling rules include `.reuse` source slots,
  immediate formatting, packed half ordering and the IMAD aliases for MOV/SHL/IADD.

The decoder is derived from Mesa NAK's `sm70_encode.rs` (MIT) plus field layouts recovered from
nvdisasm output. The public tree contains the resulting tables; it does not contain the probe or
oracle tooling that produced them.

## 6. Front end

### Global memory

`LDG`, `STG`, `ATOMG` and `RED` become storage-buffer accesses. The address is traced back to a
`c[0]` word, which in NVN2 compute is the per-program table: a 0x10-byte header, then 0x10 bytes
per uniform block, then 0x10 bytes per storage buffer (`{address, size}`). The front end emits
each vector element as `(Ra + URb) + (imm + 4n)`, a single constant add, because GlobalToStorage
peels one constant before looking for the `c[0]` base.

### Images

`SULD`, `SUST`, `SUATOM` and `SURED` address an image handle in `c[2]` (bits 40..59 hold a 14-bit
constant-buffer word, or a UR at 40..45 plus an 8-bit immediate at 46..53); bindless forms carry
the handle in `R64`. The decoder exposes dimension (61..64), component mask (72..76), operation
(87..91), size (73..76) and eviction policy (84..87). The emitter maps them to Ryujinx
`ImageLoad`, `ImageStore` and `ImageAtomic`.

`SURED.D` (opcode `0x59f`) is the reduction form of `SUATOM`: the same image atomic without a
destination register or predicate, used as a fire-and-forget atomic. The emitter maps the spelled
operation and size and refuses forms no block exercises (byte-address `.BA`, 64-bit sizes and
floating-point sizes) rather than guessing. `0x79f`, which adds an 8-bit immediate, remains
undecoded because no block the project translates uses it.

### Compute tables and push constants

For NVN2 compute, the `c[0]` header is `0x10 + 4 * ctrl[0xa9]` bytes; the extra words are
application data. Uniform, storage, texture and image descriptors follow as in the table above.
The table size is the u16 at +0xba. Graphics stages read push constants from `c[0x18]`.

CUDA kernels in a title's `subsdk0` are handled by `harness/CudaKernel.cs`: the kernel `.text` is
the code block and the kernel descriptor is the control file.

## 7. Tests and limits

`spirv_harness --warp-tests` covers the synthetic Ampere regression programs, including compute
control flow, image atomics, constant-buffer addressing and fail-closed refusals. The real-title
shader comparison is an external probe because it needs a retail dump.

The decoder is not a general disassembler. It implements the instructions the translator needs
and reports an illegal or unknown word instead of emitting a guessed operation.
