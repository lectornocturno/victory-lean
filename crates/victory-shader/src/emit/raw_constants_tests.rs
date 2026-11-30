//! Tests of constant buffers read as raw views (`shader::RAW_CONSTANTS`, T2): synthetic wave32
//! compute programs built from raw GFX10 words, lowered without a host GPU, and the `dx.op` calls
//! of the result inspected (`Module::calls`). Nothing here is title data.

use super::lower;
use super::shader::{LAST_CALLS, RAW_CONSTANT_LOAD, RAW_CONSTANTS_HERE, RAW_VIEWS_HERE};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

type Calls = Vec<(String, Vec<Option<u64>>)>;

/// What a lowering gives that these tests look at.
struct Out {
    calls: Calls,
    root_cbvs: Vec<u8>,
    root_srvs: Vec<u8>,
}

/// The table at s[2:3] (from s0), its raw UAV's descriptor in s[20:23] (table byte 64).
const TABLE: &[u32] = &[
    0xBE82_0300, // s_mov_b32 s2, s0
    0xBE83_0380, // s_mov_b32 s3, 0
    0xF408_0501, // s_load_dwordx4 s[20:23], s[2:3], 64
    0xFA00_0040,
];

/// The constant buffer's descriptor in s[8:11], from the table's first entry.
const TABLE_CBV: &[u32] = &[
    0xF408_0201, // s_load_dwordx4 s[8:11], s[2:3], 0
    0xFA00_0000,
];

/// The root constant buffer's descriptor in s[8:11], built around the address in s[10:11].
const ROOT_CBV: &[u32] = &[
    0x8809_FF0B, // s_or_b32 s9, s11, 0x100000
    0x0010_0000,
    0xBE88_030A, // s_mov_b32 s8, s10
    0xBE8A_03C1, // s_mov_b32 s10, -1
    0xBE8B_03FF, // s_mov_b32 s11, 0x11014fac
    0x1101_4FAC,
];

/// `s_buffer_load_dwordx4 s[4:7], s[8:11], 16`: the constants' second row.
const ROW: &[u32] = &[0xF428_0104, 0xFA00_0010];

/// s5 from the constants' dword at a byte the program computes (lane 0's thread id).
const COMPUTED: &[u32] = &[
    0x7E18_0500, // v_readfirstlane_b32 s12, v0
    0xF420_0144, // s_buffer_load_dword s5, s[8:11], s12
    0x1800_0000,
];

/// s5 from the constants' dword at each lane's own byte (a dynamically indexed array).
const PER_LANE: &[u32] = &[
    0xE030_1000, // buffer_load_dword v5, v0, s[8:11], 0 offen
    0x8002_0500,
    0x7E0A_0505, // v_readfirstlane_b32 s5, v5
];

/// Stores s4 and s5 at bytes 0 and 4 of the UAV.
const STORE: &[u32] = &[
    0x7E08_0204, // v_mov_b32 v4, s4
    0x7E0A_0205, // v_mov_b32 v5, s5
    0xE070_0000, // buffer_store_dword v4, off, s[20:23], 0
    0x8005_0400,
    0xE070_0004, // buffer_store_dword v5, off, s[20:23], 0 offset:4
    0x8005_0500,
];

const S_ENDPGM: u32 = 0xBF81_0000;

/// Lowers `parts` (joined, then `s_endpgm`) as a one-thread wave32 compute program: the table at
/// s0 (a constant buffer at its first entry, a raw UAV at byte 64), a root constant buffer at
/// s[10:11] (root parameter 3). `raw`: constants as raw views; `twins`: where the host's raw
/// twins start (0: none).
fn lower(parts: &[&[u32]], raw: bool, twins: u32) -> Result<Out, crate::ShaderError> {
    let mut words: Vec<u32> = parts.concat();
    words.push(S_ENDPGM);
    let param = |root, sgprs, user_data, slot| RootParam {
        root,
        table_offset_dwords: 0,
        sgprs,
        base_register: 0,
        user_data,
        slot,
    };
    let used = |kind, root, table_offset_dwords, user_data| UsedResource {
        kind,
        root,
        table_offset_dwords,
        lower_bound: 0,
        stride: 0,
        dwords: 4,
        user_data,
        slot: 0,
    };
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 32,
        layout: vec![param(RootType::Table, 1, 0, 0), param(RootType::Descriptor, 2, 10, 3)],
        used: vec![
            used(ResourceType::Cbv, RootType::Table, 0, 0),
            used(ResourceType::Uav, RootType::Table, 16, 0),
            used(ResourceType::Cbv, RootType::Descriptor, 0, 10),
        ],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2 << 1,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    RAW_CONSTANTS_HERE.set(Some(raw));
    RAW_VIEWS_HERE.set(Some(twins));
    let lowered = (|| {
        let p = ir::build(&native.code, native.wave64, native.vgprs)?;
        let st = structure::structure(&p)?;
        let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
        let io = io::raise(&p, &native)?;
        lower::lower(&lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        })
    })();
    RAW_CONSTANTS_HERE.set(None);
    RAW_VIEWS_HERE.set(None);
    let lowered = lowered?;
    #[cfg(windows)]
    if let Ok(mut v) = super::validator::Validator::load(super::validator::Validator::default_path().as_deref()) {
        v.validate(&mut lowered.dxil.clone()).expect("DXIL validation failed");
    }
    Ok(Out {
        calls: LAST_CALLS.take(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
    })
}

fn named<'a>(calls: &'a Calls, name: &str) -> Vec<&'a [Option<u64>]> {
    calls.iter().filter(|c| c.0 == name).map(|c| &c.1[..]).collect()
}

/// The `cbufferLoadLegacy` calls that read a constant buffer: a handle annotated as one of 64 KiB
/// (the title's, from a table or the heap, or a root CBV), not the user data's root constants.
fn legacy(calls: &Calls) -> Vec<&[Option<u64>]> {
    named(calls, "cbufferLoadLegacy.i32")
        .into_iter()
        .filter(|a| a[1] == Some(13 << 32 | 0x1_0000))
        .collect()
}

/// `rawBufferLoad` arguments after the opcode: handle, offset, (unused), mask, alignment.
const OFFSET: usize = 2;
const MASK: usize = 4;
const ALIGN: usize = 5;

/// What every raw constant load must hold, whatever the program: a 16-byte load only at an offset
/// the code fixes on 16 (the view begins on 16, so the load does too), anything else one dword on
/// 4. Nothing relies on more than 16 bytes.
fn loads_stay_on_their_width(calls: &Calls) {
    for args in named(calls, RAW_CONSTANT_LOAD) {
        match (args[MASK], args[ALIGN]) {
            (Some(0xF), Some(16)) => {
                let off = args[OFFSET].expect("a row's offset is fixed");
                assert_eq!(off % 16, 0, "a row on 16");
            }
            (Some(1), Some(4)) => {}
            other => panic!("a raw constant load of mask and alignment {other:?}"),
        }
    }
}

#[test]
fn a_tables_constants_at_fixed_offsets_are_read_a_row_at_a_time() {
    let out = lower(&[TABLE, TABLE_CBV, ROW, STORE], true, 0).expect("translates");
    assert!(legacy(&out.calls).is_empty());
    let loads = named(&out.calls, RAW_CONSTANT_LOAD);
    assert_eq!(loads.len(), 1, "one row for four dwords: {loads:?}");
    assert_eq!((loads[0][OFFSET], loads[0][MASK], loads[0][ALIGN]), (Some(16), Some(0xF), Some(16)));
    loads_stay_on_their_width(&out.calls);
    assert!(out.root_cbvs.is_empty() && out.root_srvs.is_empty());
}

#[test]
fn constants_at_a_computed_offset_are_read_a_dword_at_a_time() {
    let out = lower(&[TABLE, TABLE_CBV, ROW, COMPUTED, STORE], true, 0).expect("translates");
    assert!(legacy(&out.calls).is_empty());
    let dwords: Vec<_> = named(&out.calls, RAW_CONSTANT_LOAD)
        .into_iter()
        .filter(|a| a[ALIGN] == Some(4))
        .collect();
    assert_eq!(dwords.len(), 1, "{:?}", out.calls);
    assert_eq!(dwords[0][MASK], Some(1));
    assert_eq!(dwords[0][OFFSET], None, "the offset is the program's");
    loads_stay_on_their_width(&out.calls);
}

#[test]
fn constants_read_per_lane_are_read_a_dword_at_a_time() {
    let out = lower(&[TABLE, TABLE_CBV, PER_LANE, STORE], true, 0).expect("translates");
    assert!(legacy(&out.calls).is_empty());
    let loads = named(&out.calls, RAW_CONSTANT_LOAD);
    assert!(!loads.is_empty(), "{:?}", out.calls);
    assert!(loads.iter().all(|a| a[MASK] == Some(1) && a[ALIGN] == Some(4)));
    loads_stay_on_their_width(&out.calls);
}

#[test]
fn a_root_constant_buffer_becomes_a_root_srv() {
    let out = lower(&[TABLE, ROOT_CBV, ROW, STORE], true, 0).expect("translates");
    assert_eq!(out.root_cbvs, Vec::<u8>::new());
    assert_eq!(out.root_srvs, vec![3]);
    assert!(legacy(&out.calls).is_empty());
    let loads = named(&out.calls, RAW_CONSTANT_LOAD);
    assert_eq!(loads.len(), 1);
    assert_eq!((loads[0][OFFSET], loads[0][ALIGN]), (Some(16), Some(16)));
    loads_stay_on_their_width(&out.calls);
}

#[test]
fn without_the_setting_constants_stay_constant_buffers() {
    let table = lower(&[TABLE, TABLE_CBV, ROW, COMPUTED, STORE], false, 0).expect("translates");
    assert!(!legacy(&table.calls).is_empty());
    assert!(named(&table.calls, RAW_CONSTANT_LOAD).is_empty());
    let root = lower(&[TABLE, ROOT_CBV, ROW, STORE], false, 0).expect("translates");
    assert_eq!((root.root_cbvs, root.root_srvs), (vec![3], vec![]));
    // And with the host's raw twins, as the old core runs.
    let twins = lower(&[TABLE, TABLE_CBV, ROW, STORE], false, 4).expect("translates");
    assert!(named(&twins.calls, RAW_CONSTANT_LOAD).is_empty());
}

#[test]
fn raw_constants_do_not_go_with_raw_twins() {
    // A twin of a constant buffer's slot is a constant buffer view: a raw read there is wrong.
    assert!(lower(&[TABLE, TABLE_CBV, ROW, STORE], true, 4).is_err());
}

#[test]
fn a_row_read_twice_is_loaded_once() {
    // A store between the two reads: the clean-up still knows constants do not change.
    let out = lower(&[TABLE, TABLE_CBV, ROW, STORE, ROW, STORE], true, 0).expect("translates");
    let loads = named(&out.calls, RAW_CONSTANT_LOAD);
    assert_eq!(loads.len(), 1, "{loads:?}");
    let old = lower(&[TABLE, TABLE_CBV, ROW, STORE, ROW, STORE], false, 0).expect("translates");
    assert_eq!(legacy(&old.calls).len(), 1, "as constant buffers are");
}
