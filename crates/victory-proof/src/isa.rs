//! A few GFX10 instruction encoders, enough for the synthetic programs of [`crate::program`].
//! Encodings as the shader crate's own tests write them (`emit/*_tests.rs`).

/// Scalar source operands.
pub const ZERO: u32 = 128;
/// Inline integer constant `n` (0..=64).
pub const fn int(n: u32) -> u32 {
    128 + n
}
/// Vector register as a source operand.
pub const fn v(n: u32) -> u32 {
    256 + n
}

/// `s_mov_b32 sdst, src`.
pub const fn s_mov(dst: u32, src: u32) -> u32 {
    0xBE80_0300 | dst << 16 | src
}

/// SOP2 `op sdst, src0, src1`.
pub const fn sop2(op: u32, dst: u32, src0: u32, src1: u32) -> u32 {
    0x8000_0000 | op << 23 | dst << 16 | src1 << 8 | src0
}
pub const S_ADD_U32: u32 = 0x00;
pub const S_LSHL_B32: u32 = 0x1E;

/// `s_load_dwordx4 s[dst:dst+3], s[base:base+1], offset` (bytes).
pub const fn s_load_x4(dst: u32, base: u32, offset: u32) -> [u32; 2] {
    [0xF400_0000 | 2 << 18 | dst << 6 | (base / 2), 0xFA00_0000 | offset]
}

/// `s_load_dwordx4 s[dst:dst+3], s[base:base+1], s<soffset>` (the byte offset in an SGPR).
pub const fn s_load_x4_so(dst: u32, base: u32, soffset: u32) -> [u32; 2] {
    [0xF400_0000 | 2 << 18 | dst << 6 | (base / 2), soffset << 25]
}

/// `s_buffer_load_dword{,x2,x4}` (`dwords` 1, 2 or 4) from the descriptor at `s[rsrc:rsrc+3]`,
/// at a constant byte offset.
pub const fn s_buffer_load(dwords: u32, dst: u32, rsrc: u32, offset: u32) -> [u32; 2] {
    let op = match dwords {
        1 => 8,
        2 => 9,
        _ => 10,
    };
    [0xF400_0000 | op << 18 | dst << 6 | (rsrc / 2), 0xFA00_0000 | offset]
}

/// MUBUF ops.
pub const LOAD_DWORD: u32 = 0x0C;
pub const LOAD_DWORDX2: u32 = 0x0D;
pub const LOAD_DWORDX4: u32 = 0x0E;
pub const STORE_DWORD: u32 = 0x1C;
pub const STORE_DWORDX2: u32 = 0x1D;
/// (GFX10 numbers x4 before x3: 0x1E is x4, 0x1F x3; loads likewise 0x0E, 0x0F.)
pub const STORE_DWORDX4: u32 = 0x1E;

/// How a MUBUF instruction addresses: `off` (offset only), `offen` (vaddr is a byte offset),
/// `idxen` (vaddr is a record index).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Addr {
    Off,
    Offen(u32),
    Idxen(u32),
}

/// `buffer_{load,store}_* vdata, addr, s[rsrc:rsrc+3], 0 offset:offset`.
pub const fn mubuf(op: u32, vdata: u32, addr: Addr, rsrc: u32, offset: u32) -> [u32; 2] {
    let (bits, vaddr) = match addr {
        Addr::Off => (0, 0),
        Addr::Offen(r) => (1 << 12, r),
        Addr::Idxen(r) => (1 << 13, r),
    };
    [
        0xE000_0000 | op << 18 | bits | offset,
        ZERO << 24 | (rsrc / 4) << 16 | vdata << 8 | vaddr,
    ]
}

/// `v_mov_b32 vdst, src`.
pub const fn v_mov(dst: u32, src: u32) -> u32 {
    0x7E00_0200 | dst << 17 | src
}

/// VOP2 `op vdst, src0, vsrc1`.
pub const fn vop2(op: u32, dst: u32, src0: u32, vsrc1: u32) -> u32 {
    op << 25 | dst << 17 | vsrc1 << 9 | src0
}
pub const V_LSHLREV_B32: u32 = 0x1A;
pub const V_ADD_NC_U32: u32 = 0x25;

pub const S_ENDPGM: u32 = 0xBF81_0000;

/// GLOBAL ops (FLAT encoding, segment global).
pub const GLOBAL_LOAD_DWORD: u32 = 0x0C;
pub const GLOBAL_STORE_DWORD: u32 = 0x1C;

/// `global_{load,store}_dword vdst|vdata, v[addr:addr+1], off` (no scalar base).
pub const fn global(op: u32, vdst: u32, addr: u32, data: u32) -> [u32; 2] {
    [0xDC00_8000 | op << 18, vdst << 24 | 0x7D << 16 | data << 8 | addr]
}
