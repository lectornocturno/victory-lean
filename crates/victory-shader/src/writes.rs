//! The views a console program can store through (session 2.8b, an
//! instrument: the new core counts with it and declares nothing by it yet).
//!
//! [`resource::track`](crate::resource::track) traces the descriptor of
//! every buffer instruction to the root signature. For the stores and
//! atomics among them that gives the table entries and root descriptors the
//! program can write through. Whatever cannot be placed makes the set
//! [`unknown`](WriteSet::unknown): then every unordered view the program is
//! bound counts as written, which is the rule without this set.
//!
//! Only buffer memory counts, as in the new core's `stores` test: image
//! stores write textures, scratch stores the program's own memory.

use crate::gfx10::Encoding;
use crate::native::{NativeProgram, ResourceType, RootType};
use crate::resource::{self, CODE, MEMORY, Role, Source};

/// What a program can write of the buffers it is bound.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteSet {
    /// A store's target could not be placed (a descriptor picked by a
    /// computed index or per lane, built from numbers, a raw address, code
    /// that is not all known, a program that does not trace): every
    /// unordered view counts as written.
    pub unknown: bool,
    /// Table entries stored through: the root parameter (`slot`) and the
    /// entry's `table_offset_dwords`, as [`crate::UsedResource`] names them.
    pub tables: Vec<(u8, u32)>,
    /// Root descriptors stored through: root parameter indices.
    pub roots: Vec<u8>,
}

impl WriteSet {
    /// The set that says nothing: everything counts as written.
    pub fn all() -> WriteSet {
        WriteSet { unknown: true, ..WriteSet::default() }
    }

    /// Whether the entry at `table_offset_dwords` of table `slot` is written.
    pub fn table(&self, slot: u8, table_offset_dwords: u32) -> bool {
        self.unknown || self.tables.contains(&(slot, table_offset_dwords))
    }

    /// Whether root descriptor `slot` is written.
    pub fn root(&self, slot: u8) -> bool {
        self.unknown || self.roots.contains(&slot)
    }
}

/// Whether an instruction name is a store or an atomic of memory other than
/// the program's scratch.
fn storing(name: &str) -> bool {
    (name.contains("store") || name.contains("atomic")) && !name.contains("scratch")
}

/// The write set of `native`. Never fails: what does not build, structure
/// or trace is [`WriteSet::all`].
pub fn write_set(native: &NativeProgram) -> WriteSet {
    let Ok(p) = crate::spill::build(native) else {
        return WriteSet::all();
    };
    let st = crate::structure::structure(&p);
    let Ok(res) = resource::track(&p, &native.layout, native.stage, st.as_ref().ok()) else {
        return WriteSet::all();
    };
    let mut out = WriteSet::default();
    for (b, block) in p.blocks.iter().enumerate() {
        if matches!(block.exit, crate::ir::Exit::Indirect) {
            // Code reached by an indirect jump is not all known.
            return WriteSet::all();
        }
        for (i, inst) in block.insts.iter().enumerate() {
            let known = inst.machine.name();
            match inst.machine.encoding {
                Encoding::Mubuf | Encoding::Mtbuf => match known {
                    Some(name) if !storing(name) => {}
                    Some(_) => {
                        // Its descriptor, traced.
                        let Some(d) = res.descriptors.iter().find(|d| d.site == (b, i) && d.role == Role::Resource) else {
                            return WriteSet::all();
                        };
                        for leaf in d.source.leaves() {
                            if !place(native, &res, leaf, &mut out) {
                                return WriteSet::all();
                            }
                        }
                    }
                    None => return WriteSet::all(),
                },
                // Stores by address (scalar, flat, global): not placed.
                Encoding::Smem | Encoding::Flat | Encoding::Global => {
                    if known.is_none_or(storing) {
                        return WriteSet::all();
                    }
                }
                Encoding::Sop1 => {
                    if known.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")) {
                        return WriteSet::all();
                    }
                }
                _ => {}
            }
        }
    }
    out.tables.sort_unstable();
    out.tables.dedup();
    out.roots.sort_unstable();
    out.roots.dedup();
    out
}

/// Adds the view descriptor source `leaf` names to `out`; false if it
/// cannot be placed.
fn place(native: &NativeProgram, res: &resource::Resources, leaf: &Source, out: &mut WriteSet) -> bool {
    match leaf {
        Source::Loaded { load, first } => {
            let Some(&(_, a)) = res.scalar.iter().find(|s| s.0 == *load) else {
                return false;
            };
            if a.dynamic.is_some() || a.param == CODE || a.param == MEMORY {
                return false;
            }
            let Some(rp) = native.layout.get(a.param) else {
                return false;
            };
            if rp.root != RootType::Table {
                return false;
            }
            // The entry that holds the dword (as the lowering finds it).
            let dword = a.offset / 4 + u32::from(*first);
            let used = native
                .used
                .iter()
                .filter(|u| u.root == RootType::Table && u.user_data == rp.user_data && u.table_offset_dwords <= dword)
                .max_by_key(|u| u.table_offset_dwords);
            match used {
                // An entry of one descriptor, read from its start.
                Some(u) if dword - u.table_offset_dwords < u32::from(u.dwords.max(1)) => {
                    if u.kind == ResourceType::Uav {
                        out.tables.push((u.slot, u.table_offset_dwords));
                    }
                    // (A store through a view that is not unordered writes
                    // nothing the host lets it write.)
                    true
                }
                _ => false,
            }
        }
        Source::Built { address, .. } => {
            if address.param == CODE || address.param == MEMORY {
                return false;
            }
            match native.layout.get(address.param) {
                Some(rp) if rp.root == RootType::Descriptor => {
                    out.roots.push(rp.slot);
                    true
                }
                _ => false,
            }
        }
        // Fixed numbers, per-lane fetches, and the choices `leaves` already
        // took apart (never met here).
        Source::Constant(_) | Source::Fetched { .. } | Source::Phi { .. } | Source::Select { .. } | Source::Lanes { .. } | Source::LanePhi { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unknown_set_writes_everything() {
        let all = WriteSet::all();
        assert!(all.table(3, 8) && all.root(0));
        let some = WriteSet { unknown: false, tables: vec![(3, 8)], roots: vec![2] };
        assert!(some.table(3, 8) && !some.table(3, 16) && !some.table(4, 8));
        assert!(some.root(2) && !some.root(0));
    }

    /// A compute program with an SRV at table dword 0 and a UAV at dword 8
    /// of root parameter 1; `store`: it stores a dword through the UAV.
    fn program(store: bool) -> NativeProgram {
        let mut words: Vec<u32> = vec![
            0xBE85_0380, // s_mov_b32 s5, 0
            0xF408_0202,
            0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0 (the SRV)
            0xF408_0302,
            0xFA00_0020, // s_load_dwordx4 s[12:15], s[4:5], 0x20 (the UAV)
            0xF428_0604,
            0xFA00_0008, // s_buffer_load_dwordx4 s[24:27], s[8:11], 0x8
            0x7E00_0000 | 1 << 17 | 0x001 << 9 | 24, // v_mov_b32 v1, s24
        ];
        if store {
            // buffer_store_dword v1, s[12:15], offset 0
            words.push(0x38 << 26 | 0x1C << 18);
            words.push(0x80 << 24 | (12 >> 2) << 16 | 1 << 8);
        }
        words.push(0xBF81_0000); // s_endpgm
        let table = |kind, at| crate::UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords: at,
            lower_bound: 0,
            stride: 4,
            dwords: 4,
            user_data: 4,
            slot: 1,
        };
        NativeProgram {
            stage: crate::HwStage::Cs,
            wave64: false,
            vgprs: 4,
            layout: vec![
                crate::RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 4, base_register: 0, user_data: 0, slot: 0 },
                crate::RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 4, slot: 1 },
            ],
            used: vec![table(ResourceType::Srv, 0), table(ResourceType::Uav, 8)],
            io: crate::native::StageIo::Cs(crate::native::ComputeIo { rsrc2: 5 << 1, threads: [1, 1, 1] }),
            code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        }
    }

    #[test]
    fn a_store_through_a_table_entry_names_that_entry_alone() {
        let w = write_set(&program(true));
        assert_eq!(w, WriteSet { unknown: false, tables: vec![(1, 8)], roots: Vec::new() });
        assert!(w.table(1, 8) && !w.table(1, 0), "the view it only loads from is not written");
    }

    #[test]
    fn a_program_that_only_loads_writes_nothing() {
        assert_eq!(write_set(&program(false)), WriteSet::default());
    }

    #[test]
    fn code_that_does_not_decode_writes_everything() {
        let mut p = program(true);
        p.code = vec![0xFF; 6];
        assert!(write_set(&p).unknown);
    }

    #[test]
    fn stores_and_atomics_count_and_scratch_does_not() {
        assert!(storing("buffer_store_dword") && storing("buffer_atomic_add"));
        assert!(!storing("buffer_load_dword") && !storing("scratch_store_dword"));
    }
}
