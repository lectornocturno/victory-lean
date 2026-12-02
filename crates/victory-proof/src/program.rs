//! Synthetic console compute programs, translated by the shader crate as the title's are.
//!
//! Every program here has one descriptor table at user data 0 (`s0`): entry 0 at table byte 0 is the
//! buffer the program reads, entry 1 at byte 32 the raw UAV it writes. The group id follows in
//! `s1`. The host binds the table as the byte offset of entry 0 in its view heap (index × 32).

use victory_shader::emit::{self, HostShader};
use victory_shader::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use victory_shader::{Container, ShaderError, io, resource, spill, structure};

use crate::isa::*;

/// Threads per group of the vector programs.
pub const GROUP: u32 = 64;

/// How a program reads its buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    /// Dword loads at byte offsets: the host view is raw.
    Raw,
    /// Dword 0 of record `i` by index: the host view is structured with this stride.
    Structured(u32),
}

fn native(read: (ResourceType, u32), threads: u32, words: &[u32]) -> NativeProgram {
    native_with(read, &[], threads, words)
}

/// As [`native`], with more raw SRV entries read: each `(table byte offset / 4)`.
fn native_with(read: (ResourceType, u32), more: &[u32], threads: u32, words: &[u32]) -> NativeProgram {
    let range = |kind, table_offset_dwords, stride| UsedResource {
        kind,
        root: RootType::Table,
        table_offset_dwords,
        lower_bound: 0,
        stride,
        dwords: 4,
        user_data: 0,
        slot: 0,
    };
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 32,
        layout: vec![RootParam {
            root: RootType::Table,
            table_offset_dwords: 0,
            sgprs: 1,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: [range(read.0, 0, read.1), range(ResourceType::Uav, 8, 0)]
            .into_iter()
            .chain(more.iter().map(|&o| range(ResourceType::Srv, o, 0)))
            .collect(),
        // One user SGPR, then the group id in x.
        io: StageIo::Cs(ComputeIo { rsrc2: 1 << 1 | 1 << 7, threads: [threads, 1, 1] }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// Translates a program as pipeline creation does (`emit::translate` without a container).
pub fn translate(native: &NativeProgram) -> Result<HostShader, ShaderError> {
    let c = Container { digest: [0; 16], version: (1, 0), parts: Vec::new() };
    let p = spill::build(native)?;
    let st = structure::structure(&p)?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
    let io = io::raise(&p, native)?;
    emit::emit(&c, native, &p, &st, &io, &res)
}

/// `s[2:3]` = the table, `s[8:11]` = the read buffer, `s[12:15]` = the UAV.
fn prologue() -> Vec<u32> {
    let mut w = vec![s_mov(2, 0), s_mov(3, ZERO)];
    w.extend(s_load_x4(8, 2, 0));
    w.extend(s_load_x4(12, 2, 32));
    w
}

/// Copy: thread `i` (global) reads dword `i` of the buffer (raw: at byte `4i`; structured: dword 0
/// of record `i`) and stores it at byte `4i` of the UAV. `GROUP` threads per group.
pub fn copy(read: Read) -> NativeProgram {
    let mut w = prologue();
    w.extend([
        sop2(S_LSHL_B32, 4, 1, int(6)),     // s4 = group * 64
        vop2(V_ADD_NC_U32, 1, 4, 0),        // v1 = s4 + v0 (global thread)
        vop2(V_LSHLREV_B32, 2, int(2), 1), // v2 = v1 * 4
    ]);
    let (kind, addr) = match read {
        Read::Raw => ((ResourceType::Srv, 0), Addr::Offen(2)),
        Read::Structured(stride) => ((ResourceType::Srv, stride), Addr::Idxen(1)),
    };
    w.extend(mubuf(LOAD_DWORD, 3, addr, 8, 0));
    w.extend(mubuf(STORE_DWORD, 3, Addr::Offen(2), 12, 0));
    w.push(S_ENDPGM);
    native(kind, GROUP, &w)
}

/// Copy by 16-byte loads: thread `i` reads bytes `16i..16i+16` (one `buffer_load_dwordx4`) and
/// stores them at the same place of the UAV (one `buffer_store_dwordx4`).
pub fn copy4() -> NativeProgram {
    copy_wide(4)
}

/// As [`copy4`] with `dwords` (2 or 4) per load and store.
pub fn copy_wide(dwords: u32) -> NativeProgram {
    let (load, store, shift) = if dwords == 2 { (LOAD_DWORDX2, STORE_DWORDX2, 3) } else { (LOAD_DWORDX4, STORE_DWORDX4, 4) };
    let mut w = prologue();
    w.extend([
        sop2(S_LSHL_B32, 4, 1, int(6)),         // s4 = group * 64
        vop2(V_ADD_NC_U32, 1, 4, 0),            // v1 = s4 + v0
        vop2(V_LSHLREV_B32, 2, int(shift), 1), // v2 = v1 * 4·dwords
    ]);
    w.extend(mubuf(load, 4, Addr::Offen(2), 8, 0));
    w.extend(mubuf(store, 4, Addr::Offen(2), 12, 0));
    w.push(S_ENDPGM);
    native((ResourceType::Srv, 0), GROUP, &w)
}

/// Gather: thread `i` reads the byte offset at dword `i` of the index buffer (table entry 2, byte
/// 64), loads the dword at that offset of the read buffer and stores it at byte `4i` of the UAV:
/// one dependent, uncoalesced load per thread (latency and address translation, not bandwidth).
pub fn gather() -> NativeProgram {
    let mut w = prologue();
    w.extend(s_load_x4(16, 2, 64));
    w.extend([
        sop2(S_LSHL_B32, 4, 1, int(6)),     // s4 = group * 64
        vop2(V_ADD_NC_U32, 1, 4, 0),        // v1 = s4 + v0
        vop2(V_LSHLREV_B32, 2, int(2), 1), // v2 = v1 * 4
    ]);
    w.extend(mubuf(LOAD_DWORD, 3, Addr::Offen(2), 16, 0)); // v3 = index[i]
    w.extend(mubuf(LOAD_DWORD, 4, Addr::Offen(3), 8, 0)); // v4 = data[v3]
    w.extend(mubuf(STORE_DWORD, 4, Addr::Offen(2), 12, 0));
    w.push(S_ENDPGM);
    native_with((ResourceType::Srv, 0), &[16], GROUP, &w)
}

/// Bytes one group of [`sum`] reads.
pub const SUM_GROUP_BYTES: u64 = 4096;

/// Read cost: each thread reads four 16-byte loads 1 KiB apart (a group covers 4 KiB, coalesced),
/// sums their sixteen dwords and stores the sum at byte `4i` of the UAV.
pub fn sum() -> NativeProgram {
    let mut w = prologue();
    w.extend([
        sop2(S_LSHL_B32, 4, 1, int(12)),    // s4 = group * 4096
        vop2(V_LSHLREV_B32, 2, int(4), 0), // v2 = v0 * 16
        vop2(V_ADD_NC_U32, 2, 4, 2),        // v2 += s4
    ]);
    for (k, base) in [4u32, 8, 12, 16].into_iter().enumerate() {
        w.extend(mubuf(LOAD_DWORDX4, base, Addr::Offen(2), 8, 1024 * k as u32));
    }
    for r in 5..20 {
        w.push(vop2(V_ADD_NC_U32, 4, v(r), 4)); // v4 += vr
    }
    w.extend([
        sop2(S_LSHL_B32, 5, 1, int(6)),     // s5 = group * 64
        vop2(V_ADD_NC_U32, 1, 5, 0),        // v1 = s5 + v0
        vop2(V_LSHLREV_B32, 3, int(2), 1), // v3 = v1 * 4
    ]);
    w.extend(mubuf(STORE_DWORD, 4, Addr::Offen(3), 12, 0));
    w.push(S_ENDPGM);
    native((ResourceType::Srv, 0), GROUP, &w)
}

/// As [`sum`] with the sixteen dwords read by sixteen dword loads (what splitting 16-byte loads
/// would cost).
pub fn sum_dwords() -> NativeProgram {
    let mut w = prologue();
    w.extend([
        sop2(S_LSHL_B32, 4, 1, int(12)),
        vop2(V_LSHLREV_B32, 2, int(4), 0),
        vop2(V_ADD_NC_U32, 2, 4, 2),
    ]);
    for k in 0..4u32 {
        for j in 0..4u32 {
            w.extend(mubuf(LOAD_DWORD, 4 + 4 * k + j, Addr::Offen(2), 8, 1024 * k + 4 * j));
        }
    }
    for r in 5..20 {
        w.push(vop2(V_ADD_NC_U32, 4, v(r), 4));
    }
    w.extend([
        sop2(S_LSHL_B32, 5, 1, int(6)),
        vop2(V_ADD_NC_U32, 1, 5, 0),
        vop2(V_LSHLREV_B32, 3, int(2), 1),
    ]);
    w.extend(mubuf(STORE_DWORD, 4, Addr::Offen(3), 12, 0));
    w.push(S_ENDPGM);
    native((ResourceType::Srv, 0), GROUP, &w)
}

/// Dwords [`constants`] stores.
pub const CONSTANT_DWORDS: usize = 9;

/// Constants as the title reads them: scalar buffer loads of the buffer at bytes 0..16, 16..32 and
/// the dword at byte 36, stored at dwords 0..9 of the UAV. One thread. `kind`: how the title's
/// descriptor declares the buffer (`Srv`: the translation reads it raw; `Cbv`: as a constant
/// buffer).
pub fn constants(kind: ResourceType) -> NativeProgram {
    let mut w = prologue();
    w.extend(s_buffer_load(4, 16, 8, 0));
    w.extend(s_buffer_load(4, 20, 8, 16));
    w.extend(s_buffer_load(1, 24, 8, 36));
    for i in 0..9 {
        w.push(v_mov(4 + i, 16 + i));
    }
    w.extend(mubuf(STORE_DWORDX4, 4, Addr::Off, 12, 0));
    w.extend(mubuf(STORE_DWORDX4, 8, Addr::Off, 12, 16));
    w.extend(mubuf(STORE_DWORD, 12, Addr::Off, 12, 32));
    w.push(S_ENDPGM);
    native((kind, 0), 1, &w)
}

/// Copy from a buffer the program picks from the view heap at an index it reads from memory (D2: a
/// heap index the program computes, root type `ResourceHeap`): the table at `s0` (entry 0 at byte 0
/// a buffer whose dword 0 is the picked buffer's byte offset in the heap, entry 1 at byte 32 the
/// raw UAV), the view heap at `s1`, the group id in `s2`. Thread `i` stores dword `i` of the picked
/// buffer at byte `4i`.
pub fn heap_copy() -> NativeProgram {
    let param = |root, user_data| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot: 0 };
    let range = |kind, table_offset_dwords| UsedResource {
        kind,
        root: RootType::Table,
        table_offset_dwords,
        lower_bound: 0,
        stride: 0,
        dwords: 4,
        user_data: 0,
        slot: 0,
    };
    let mut w = vec![s_mov(20, 0), s_mov(21, ZERO)];
    w.extend(s_load_x4(16, 20, 0)); // s[16:19] = table entry 0 (the index buffer)
    w.extend(s_load_x4(12, 20, 32)); // s[12:15] = table entry 1 (the UAV)
    w.extend(s_buffer_load(1, 5, 16, 0)); // s5 = the byte offset in the heap
    w.extend([s_mov(6, 1), s_mov(7, ZERO)]);
    w.extend(s_load_x4_so(8, 6, 5)); // s[8:11] = heap[s5]
    w.extend([
        sop2(S_LSHL_B32, 4, 2, int(6)),     // s4 = group * 64
        vop2(V_ADD_NC_U32, 1, 4, 0),        // v1 = s4 + v0
        vop2(V_LSHLREV_B32, 2, int(2), 1), // v2 = v1 * 4
    ]);
    w.extend(mubuf(LOAD_DWORD, 3, Addr::Offen(2), 8, 0));
    w.extend(mubuf(STORE_DWORD, 3, Addr::Offen(2), 12, 0));
    w.push(S_ENDPGM);
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 32,
        layout: vec![param(RootType::Table, 0), param(RootType::ResourceHeap, 1)],
        used: vec![range(ResourceType::Srv, 0), range(ResourceType::Uav, 8)],
        io: StageIo::Cs(ComputeIo { rsrc2: 2 << 1 | 1 << 7, threads: [GROUP, 1, 1] }),
        code: w.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// Title memory by address (M3): thread `i` reads a 40-bit title address from dwords `2i, 2i+1` of
/// the buffer and loads the dword there by address (`global_load_dword`, through the directory:
/// `emit::SLOT_MEMORY`), storing it at byte `4i` of the UAV; with `store`, it stores `i + 0xA000`
/// there by address instead (`global_store_dword`).
pub fn by_address(store: bool) -> NativeProgram {
    let mut w = prologue();
    w.extend([
        sop2(S_LSHL_B32, 4, 1, int(6)),     // s4 = group * 64
        vop2(V_ADD_NC_U32, 1, 4, 0),        // v1 = s4 + v0 (global thread)
        vop2(V_LSHLREV_B32, 2, int(3), 1), // v2 = v1 * 8
        vop2(V_LSHLREV_B32, 6, int(2), 1), // v6 = v1 * 4
    ]);
    w.extend(mubuf(LOAD_DWORDX2, 4, Addr::Offen(2), 8, 0)); // v[4:5] = the address
    if store {
        w.push(v_mov(7, 0xFF)); // v7 = literal
        w.push(0xA000);
        w.push(vop2(V_ADD_NC_U32, 7, v(1), 7)); // v7 = i + 0xA000
        w.extend(global(GLOBAL_STORE_DWORD, 0, 4, 7)); // [v4:v5] = v7
        w.extend(mubuf(STORE_DWORD, 7, Addr::Offen(6), 12, 0));
    } else {
        w.extend(global(GLOBAL_LOAD_DWORD, 3, 4, 0)); // v3 = [v4:v5]
        w.extend(mubuf(STORE_DWORD, 3, Addr::Offen(6), 12, 0));
    }
    w.push(S_ENDPGM);
    native((ResourceType::Srv, 0), GROUP, &w)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every program translates (no device needed).
    #[test]
    fn programs_translate() {
        for (name, p) in [
            ("copy raw", copy(Read::Raw)),
            ("copy structured", copy(Read::Structured(12))),
            ("sum", sum()),
            ("copy4", copy4()),
            ("gather", gather()),
            ("copy2", copy_wide(2)),
            ("sum dwords", sum_dwords()),
            ("constants srv", constants(ResourceType::Srv)),
            ("constants cbv", constants(ResourceType::Cbv)),
            ("heap copy", heap_copy()),
        ] {
            let s = translate(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
            if name != "heap copy" {
                assert!(s.user_data.iter().all(|u| u.root == RootType::Table), "{name}: {:?}", s.user_data);
            }
        }
    }

    /// D2: a program that picks a view from the heap at a computed index is translated with the
    /// fold's compares and the hole alarm (root UAV `SLOT_HEAP_GUARD`) while a fold is set, and
    /// without them when none is; a program that reads tables only never gets the alarm.
    #[test]
    fn the_fold_reaches_computed_indices_only() {
        use victory_shader::emit::{HeapFold, SLOT_HEAP_GUARD, set_view_heap_fold};
        let f = HeapFold::new(1_245_184, 1_041_450, 1_041_450, &[(0x21000, 192_512), (0x53800, 18_432)], 2048, 257).unwrap();
        use victory_shader::emit::take_fold_stats;
        set_view_heap_fold(Some(f));
        take_fold_stats();
        let folded = translate(&heap_copy()).expect("translates folded");
        let folded_stats = take_fold_stats();
        let table = translate(&copy(Read::Raw)).expect("copy translates folded");
        let table_stats = take_fold_stats();
        set_view_heap_fold(None);
        let plain = translate(&heap_copy()).expect("translates");
        let plain_stats = take_fold_stats();
        // The computed index (the read buffer's) folded (once per place it is computed) and its
        // alarm placed in a branch at an instruction boundary; the table's own entries are not
        // folded in the shader.
        assert!(folded_stats[0] >= 1 && folded_stats[1] >= 1 && folded_stats[2] == 0, "folded: {folded_stats:?}");
        assert_eq!(table_stats, [0, 0, 0], "table only");
        assert_eq!(plain_stats, [0, 0, 0], "no fold");
        assert!(folded.root_uavs.contains(&SLOT_HEAP_GUARD), "{:?}", folded.root_uavs);
        assert!(!plain.root_uavs.contains(&SLOT_HEAP_GUARD));
        assert!(!table.root_uavs.contains(&SLOT_HEAP_GUARD));
        assert!(folded.dxil.len() > plain.dxil.len());
        assert!(folded.user_data.iter().any(|u| u.root == RootType::ResourceHeap) || folded.user_data.iter().all(|u| u.root == RootType::Table));
    }

    /// The by-address programs go through the directory, the faults and the run's slot.
    #[test]
    fn by_address_programs_read_and_store_through_the_directory() {
        use victory_shader::emit::{SLOT_FAULTS, SLOT_MEMORY, USER_MEMORY_BASE};
        for store in [false, true] {
            let s = translate(&by_address(store)).unwrap_or_else(|e| panic!("store {store}: {e}"));
            assert!(s.root_srvs.contains(&SLOT_MEMORY), "store {store}: {:?}", s.root_srvs);
            assert!(s.root_uavs.contains(&SLOT_FAULTS), "store {store}: {:?}", s.root_uavs);
            assert!(s.user_data.iter().any(|u| u.root == RootType::Other(USER_MEMORY_BASE)), "store {store}: {:?}", s.user_data);
        }
    }
}
