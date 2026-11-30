//! Tests of the narrow split's analysis ([`super::split`]): synthetic console wave64 compute
//! programs of 1024 threads with LDS, built from raw GFX10 words, analysed without a host GPU.
//! Nothing here is title data.

use std::collections::HashSet;

use super::split::{lds_access, lds_plan, loop_blocks, once_blocks};
use crate::native::{ComputeIo, HwStage, NativeProgram, StageIo};
use crate::{ir, structure};

const S_ENDPGM: u32 = 0xBF81_0000;
const S_BARRIER: u32 = 0xBF8A_0000;
const V_MOV_V1_0: u32 = 0x7E02_0280; // v_mov_b32 v1, 0
const V_MOV_V2_1: u32 = 0x7E04_0281; // v_mov_b32 v2, 1
const V_CMP_EQ_U32_VCC_0_V0: u32 = 0x7D84_0080; // v_cmp_eq_u32 vcc, 0, v0
const V_CMP_EQ_U32_VCC_1_V0: u32 = 0x7D84_0081; // v_cmp_eq_u32 vcc, 1, v0
const V_CMPX_EQ_U32_0_V0: u32 = 0x7DA4_0080; // v_cmpx_eq_u32 0, v0
const V_CMPX_EQ_U32_1_V0: u32 = 0x7DA4_0081; // v_cmpx_eq_u32 1, v0
const S_AND_SAVEEXEC_S12_VCC: u32 = 0xBE8C_246A; // s_and_saveexec_b64 s[12:13], vcc
const S_MOV_S12_EXEC: u32 = 0xBE8C_047E; // s_mov_b64 s[12:13], exec
const S_MOV_EXEC_S12: u32 = 0xBEFE_040C; // s_mov_b64 exec, s[12:13]
const S_CBRANCH_EXECZ: u32 = 0xBF88_0000; // | simm16 (dwords past the next instruction)
const S_CBRANCH_SCC1: u32 = 0xBF85_0000;
const S_BRANCH: u32 = 0xBF82_0000;

/// A DS instruction: `op`, `vdst`, `addr`, `data0`, `data1`, `offset0`, `offset1`.
const fn ds(op: u8, vdst: u8, addr: u8, data0: u8, data1: u8, offset: u16) -> [u32; 2] {
    [
        0x36 << 26 | (op as u32) << 18 | offset as u32,
        (vdst as u32) << 24 | (data1 as u32) << 16 | (data0 as u32) << 8 | addr as u32,
    ]
}

const DS_ADD_U32: u8 = 0x00;
const DS_WRITE_B32: u8 = 0x0D;
const DS_WRITE2_B32: u8 = 0x0E;
const DS_SWIZZLE_B32: u8 = 0x35;
const DS_READ_B32: u8 = 0x36;

/// `ds_write_b32 v1, v2`
const WRITE: [u32; 2] = ds(DS_WRITE_B32, 0, 1, 2, 0, 0);
/// `ds_write2_b32 v1, v2, v2 offset0:0 offset1:1`
const WRITE2: [u32; 2] = ds(DS_WRITE2_B32, 0, 1, 2, 2, 0x0100);
/// `ds_read_b32 v3, v1`
const READ: [u32; 2] = ds(DS_READ_B32, 3, 1, 0, 0, 0);

/// A wave64 compute program of `threads` threads with a kilobyte of LDS.
fn native(body: &[u32], threads: [u32; 3]) -> NativeProgram {
    let mut words = body.to_vec();
    words.push(S_ENDPGM);
    NativeProgram {
        stage: HwStage::Cs,
        wave64: true,
        vgprs: 16,
        layout: Vec::new(),
        used: Vec::new(),
        io: StageIo::Cs(ComputeIo {
            rsrc2: 1 << 15, // one 512-byte granule of LDS
            threads,
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

struct Case {
    p: ir::Program,
    st: structure::Structured,
    threads: [u32; 3],
}

impl Case {
    fn new(body: &[u32], threads: [u32; 3]) -> Case {
        let native = native(body, threads);
        let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
        let st = structure::structure(&p).expect("structure");
        Case { p, st, threads }
    }

    fn plan(&self, all: Option<&[bool]>, meet: Option<&[(bool, bool)]>) -> HashSet<(usize, usize)> {
        lds_plan(&self.p, &self.st, self.threads, all, meet)
    }

    /// The program's LDS accesses in code order.
    fn accesses(&self) -> Vec<(usize, usize)> {
        let mut v = Vec::new();
        for (b, blk) in self.p.blocks.iter().enumerate() {
            for (i, inst) in blk.insts.iter().enumerate() {
                if lds_access(inst).is_some() {
                    v.push((b, i));
                }
            }
        }
        v
    }

    /// Per LDS access in code order: whether its barrier can be left out.
    fn skips(&self, all: Option<&[bool]>, meet: Option<&[(bool, bool)]>) -> Vec<bool> {
        let plan = self.plan(all, meet);
        self.accesses().iter().map(|a| plan.contains(a)).collect()
    }
}

/// `words` for each instruction in `parts`, flattened.
fn cat(parts: &[&[u32]]) -> Vec<u32> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}

const ONE_ROW: [u32; 3] = [1024, 1, 1];

#[test]
fn lds_access_tells_reads_writes_atomics_and_lane_moves_apart() {
    let words = cat(&[
        &READ,                                  // ds_read_b32 v3, v1
        &WRITE,                                 // ds_write_b32 v1, v2
        &ds(DS_ADD_U32, 0, 1, 2, 0, 0),         // ds_add_u32 v1, v2
        &ds(DS_SWIZZLE_B32, 3, 1, 0, 0, 0),     // ds_swizzle_b32 v3, v1
        &[V_MOV_V1_0],                          // v_mov_b32 v1, 0
        &[S_BARRIER],                           // s_barrier
    ]);
    let c = Case::new(&words, ONE_ROW);
    let got: Vec<Option<bool>> = c.p.blocks.iter().flat_map(|b| &b.insts).map(lds_access).collect();
    assert_eq!(got, [Some(false), Some(true), Some(true), None, None, None, None]);
}

#[test]
fn reads_after_reads_need_no_barrier_but_the_first_after_a_write() {
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &WRITE, // ds_write_b32 v1, v2
        &READ,  // ds_read_b32 v3, v1
        &READ,  // ds_read_b32 v3, v1
        &READ,  // ds_read_b32 v3, v1
    ]);
    let c = Case::new(&words, ONE_ROW);
    // the write (the program's first access) and the second and third reads are left out;
    // the first read keeps its barrier
    assert_eq!(c.skips(None, None), [true, false, true, true]);
}

#[test]
fn a_write_after_a_read_and_a_write_after_a_write_keep_their_barriers() {
    let war = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &READ,  // ds_read_b32 v3, v1
        &WRITE, // ds_write_b32 v1, v2
        &WRITE, // ds_write_b32 v1, v2
    ]);
    // read (first access: none), write after read (keeps), write after write (keeps)
    assert_eq!(Case::new(&war, ONE_ROW).skips(None, None), [true, false, false]);
    let waw = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &WRITE, // ds_write_b32 v1, v2
        &WRITE, // ds_write_b32 v1, v2
    ]);
    assert_eq!(Case::new(&waw, ONE_ROW).skips(None, None), [true, false]);
    // an atomic is a write
    let atomic = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &READ,                          // ds_read_b32 v3, v1
        &ds(DS_ADD_U32, 0, 1, 2, 0, 0), // ds_add_u32 v1, v2
    ]);
    assert_eq!(Case::new(&atomic, ONE_ROW).skips(None, None), [true, false]);
}

#[test]
fn a_console_barrier_between_a_write_and_a_read_orders_them() {
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &WRITE,       // ds_write_b32 v1, v2
        &[S_BARRIER], // s_barrier
        &READ,        // ds_read_b32 v3, v1
        &WRITE,       // ds_write_b32 v1, v2
    ]);
    let c = Case::new(&words, ONE_ROW);
    // the write after the read still keeps its barrier (the read is pending)
    assert_eq!(c.skips(None, None), [true, true, false]);
}

/// `if (x == 0) { n writes }`, the branch on the lane mask: the condition is the block's `reach`.
/// Then, in the block every lane runs, `after`.
fn thread_zero_region(cmp: u32, writes: usize, after: &[u32]) -> Vec<u32> {
    let body: Vec<u32> = (0..writes).flat_map(|_| WRITE2).collect();
    cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[cmp],                                         // v_cmp_eq_u32 vcc, K, v0
        &[S_AND_SAVEEXEC_S12_VCC],                      // s_and_saveexec_b64 s[12:13], vcc
        &[S_CBRANCH_EXECZ | body.len() as u32],         // s_cbranch_execz L
        &body,                                          // ds_write2_b32 v1, v2, v2 ... (x writes)
        &[S_MOV_EXEC_S12],                              // L: s_mov_b64 exec, s[12:13]
        after,
    ])
}

/// `s_mov exec` save, `v_cmpx` (`cmp`), `body`, restore, `after`: one block, the one-thread
/// condition is the guard of the vector instructions in `body`.
fn guarded(cmp: u32, body: &[u32], after: &[u32]) -> Vec<u32> {
    cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[S_MOV_S12_EXEC], // s_mov_b64 s[12:13], exec
        &[cmp],            // v_cmpx_eq_u32 K, v0
        body,
        &[S_MOV_EXEC_S12], // s_mov_b64 exec, s[12:13]
        after,
    ])
}

#[test]
fn writes_by_one_thread_in_a_once_block_need_no_barrier_among_themselves() {
    // the condition is the guard of the writes: one block, every thread runs it once
    let words = guarded(V_CMPX_EQ_U32_0_V0, &cat(&[&WRITE2, &WRITE2, &WRITE2]), &READ);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.p.blocks.len(), 1);
    // three writes of thread 0 skip; the read by every thread after them keeps its barrier
    assert_eq!(c.skips(None, None), [true, true, true, false]);
}

#[test]
fn a_guard_proves_one_thread_for_writes_only() {
    // thread 0's write, then a guarded read: the read is performed by every thread that reaches
    // it (only the register write is masked), so it may be any thread's and keeps its barrier
    let words = guarded(V_CMPX_EQ_U32_0_V0, &cat(&[&WRITE2, &READ]), &[]);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.skips(None, None), [true, false]);
    // a guarded write after a guarded read: the read counts as any thread's, so the write
    // conflicts with it and keeps its barrier too
    let words = guarded(V_CMPX_EQ_U32_0_V0, &cat(&[&READ, &WRITE2]), &[]);
    assert_eq!(Case::new(&words, ONE_ROW).skips(None, None), [true, false]);
    // guarded writes after one thread's guarded write: none
    let words = guarded(V_CMPX_EQ_U32_0_V0, &cat(&[&WRITE2, &WRITE, &WRITE2]), &[]);
    assert_eq!(Case::new(&words, ONE_ROW).skips(None, None), [true, true, true]);
}

#[test]
fn accesses_behind_a_one_thread_branch_keep_their_barriers() {
    let words = thread_zero_region(V_CMP_EQ_U32_VCC_0_V0, 3, &READ);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.p.blocks.len(), 3, "head, region, join");
    let acc = c.accesses();
    assert_eq!(acc.len(), 4);
    // the region is entered by thread 0 only: not a block every thread runs, so none of its
    // accesses is left out (barriers are left out in once-blocks only), and the join's read
    // sees the region's writes pending
    assert_eq!(c.skips(None, None), [false, false, false, false]);
    // with the region marked a per-lane branch's: its accesses are not in the plan either
    let all = [true, false, true];
    let plan = c.plan(Some(&all), None);
    assert!(acc.iter().all(|a| !plan.contains(a)));
    // with a meeting at the join's start the read (in a once-block) is ordered by it
    let meet = [(false, false), (false, false), (true, false)];
    assert!(c.plan(Some(&all), Some(&meet)).contains(&acc[3]));
}

#[test]
fn a_v_cmpx_branch_region_is_no_once_block() {
    // v_cmpx_eq_u32 puts the condition in EXEC itself
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[S_MOV_S12_EXEC],                  // s_mov_b64 s[12:13], exec
        &[V_CMPX_EQ_U32_0_V0],              // v_cmpx_eq_u32 0, v0
        &[S_CBRANCH_EXECZ | 4],             // s_cbranch_execz L
        &WRITE2,                            // ds_write2_b32 v1, v2, v2 offset1:1
        &WRITE2,                            // ds_write2_b32 v1, v2, v2 offset1:1
        &[S_MOV_EXEC_S12],                  // L: s_mov_b64 exec, s[12:13]
        &READ,                              // ds_read_b32 v3, v1
    ]);
    let c = Case::new(&words, ONE_ROW);
    // (the branch makes the region a block not every thread runs: all kept, the read too)
    assert_eq!(c.skips(None, None), [false, false, false]);
}

#[test]
fn a_guard_on_a_block_every_lane_runs_names_one_thread_too() {
    // no branch: v_cmpx narrows EXEC for the writes only (the instruction's guard)
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[S_MOV_S12_EXEC],     // s_mov_b64 s[12:13], exec
        &[V_CMPX_EQ_U32_0_V0], // v_cmpx_eq_u32 0, v0
        &WRITE2,               // ds_write2_b32 v1, v2, v2 offset1:1
        &WRITE2,               // ds_write2_b32 v1, v2, v2 offset1:1
        &[S_MOV_EXEC_S12],     // s_mov_b64 exec, s[12:13]
        &READ,                 // ds_read_b32 v3, v1
    ]);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.p.blocks.len(), 1);
    assert_eq!(c.skips(None, None), [true, true, false]);
}

#[test]
fn two_different_single_threads_need_a_barrier_between_them() {
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[S_MOV_S12_EXEC],     // s_mov_b64 s[12:13], exec
        &[V_CMPX_EQ_U32_0_V0], // v_cmpx_eq_u32 0, v0
        &WRITE,                // ds_write_b32 v1, v2        (thread 0)
        &[S_MOV_EXEC_S12],     // s_mov_b64 exec, s[12:13]
        &[V_CMPX_EQ_U32_1_V0], // v_cmpx_eq_u32 1, v0
        &WRITE,                // ds_write_b32 v1, v2        (thread 1)
        &WRITE,                // ds_write_b32 v1, v2        (thread 1)
        &[S_MOV_EXEC_S12],     // s_mov_b64 exec, s[12:13]
    ]);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.p.blocks.len(), 1);
    // thread 0's write: first access. Thread 1's first write: another thread's write is pending,
    // so it keeps its barrier; its second is its own thread's after that.
    assert_eq!(c.skips(None, None), [true, false, true]);
    // the same thread twice: no barrier at all
    let mut same = words.clone();
    let at = same.iter().position(|&w| w == V_CMPX_EQ_U32_1_V0).unwrap();
    same[at] = V_CMPX_EQ_U32_0_V0;
    assert_eq!(Case::new(&same, ONE_ROW).skips(None, None), [true, true, true]);
    // behind two branches (v_cmp / s_and_saveexec / s_cbranch_execz) nothing is left out
    let branches = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[V_CMP_EQ_U32_VCC_0_V0],  // v_cmp_eq_u32 vcc, 0, v0
        &[S_AND_SAVEEXEC_S12_VCC], // s_and_saveexec_b64 s[12:13], vcc
        &[S_CBRANCH_EXECZ | 2],    // s_cbranch_execz L1
        &WRITE,                    // ds_write_b32 v1, v2        (thread 0)
        &[S_MOV_EXEC_S12],         // L1: s_mov_b64 exec, s[12:13]
        &[V_CMP_EQ_U32_VCC_1_V0],  // v_cmp_eq_u32 vcc, 1, v0
        &[S_AND_SAVEEXEC_S12_VCC], // s_and_saveexec_b64 s[12:13], vcc
        &[S_CBRANCH_EXECZ | 2],    // s_cbranch_execz L2
        &WRITE,                    // ds_write_b32 v1, v2        (thread 1)
        &[S_MOV_EXEC_S12],         // L2: s_mov_b64 exec, s[12:13]
    ]);
    assert_eq!(Case::new(&branches, ONE_ROW).skips(None, None), [false, false]);
}

#[test]
fn x_equals_zero_in_a_two_dimensional_group_names_several_threads() {
    let words = guarded(V_CMPX_EQ_U32_0_V0, &cat(&[&WRITE2, &WRITE2, &WRITE2]), &[]);
    // one row of threads: one thread, three writes without a barrier
    assert_eq!(Case::new(&words, ONE_ROW).skips(None, None), [true, true, true]);
    // 16 x 16 and 8 x 8: `x == 0` is a thread per row, any thread: the second write conflicts
    // with the first, and the third with the second
    for threads in [[16, 16, 1], [8, 8, 1], [8, 8, 16], [16, 1, 4]] {
        assert_eq!(Case::new(&words, threads).skips(None, None), [true, false, false], "{threads:?}");
    }
}

/// A loop of four passes over `body` (in one block), then `after` in the block that ends it.
fn loop_of(body: &[u32], after: &[u32]) -> Vec<u32> {
    cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[0xBE81_0384],                  // s_mov_b32 s1, 4
        body,                            // L: ...
        &[0x8081_8101],                  // s_sub_u32 s1, s1, 1
        &[0xBF07_8001],                  // s_cmp_lg_u32 s1, 0
        &[S_CBRANCH_SCC1 | (0x10000 - 3 - body.len() as u32)], // s_cbranch_scc1 L
        after,
    ])
}

#[test]
fn a_loop_body_is_no_once_block_and_keeps_all_its_barriers() {
    let c = Case::new(&loop_of(&cat(&[&READ, &WRITE]), &[]), ONE_ROW);
    assert_eq!(c.p.blocks.len(), 3, "setup, loop, end");
    // (the read is the program's first access, but the loop runs it again after the write)
    assert_eq!(c.skips(None, None), [false, false]);
    let c = Case::new(&loop_of(&cat(&[&READ, &READ]), &[]), ONE_ROW);
    assert_eq!(c.skips(None, None), [false, false]);
}

#[test]
fn a_pending_write_from_the_loop_reaches_a_read_after_it() {
    let after = cat(&[&READ, &READ]); // ds_read_b32 v3, v1 / ds_read_b32 v3, v1
    // loop { read; write }, then reads: the first read after the loop sees the write
    let c = Case::new(&loop_of(&cat(&[&READ, &WRITE]), &after), ONE_ROW);
    assert_eq!(c.skips(None, None), [false, false, false, true]);
    // loop { write; s_barrier }: the barrier at the end of the body orders it
    let c = Case::new(&loop_of(&cat(&[&WRITE, &[S_BARRIER]]), &after), ONE_ROW);
    assert_eq!(c.skips(None, None), [false, true, true]);
    // loop { read }: nothing is pending after it
    let c = Case::new(&loop_of(&READ, &after), ONE_ROW);
    assert_eq!(c.skips(None, None), [false, true, true]);
}

#[test]
fn a_write_before_a_loop_is_ordered_by_the_barrier_in_the_loop() {
    // write; loop { read; read }; read: the first read in the loop keeps its barrier (the write
    // is pending on entry), which orders everything after it; the read after the loop is free
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &WRITE,         // ds_write_b32 v1, v2
        &[0xBE81_0384], // s_mov_b32 s1, 4
        &READ,          // L: ds_read_b32 v3, v1
        &READ,          // ds_read_b32 v3, v1
        &[0x8081_8101], // s_sub_u32 s1, s1, 1
        &[0xBF07_8001], // s_cmp_lg_u32 s1, 0
        &[S_CBRANCH_SCC1 | (0x10000 - 7)], // s_cbranch_scc1 L
        &READ,          // ds_read_b32 v3, v1
    ]);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.skips(None, None), [true, false, false, true]);
}

#[test]
fn once_blocks_are_those_on_every_path_and_on_no_cycle() {
    // diamond: 0: test | 1: then | 2: else | 3: join
    let diamond = vec![
        0xBF06_8000,            // s_cmp_eq_u32 s0, 0
        S_CBRANCH_SCC1 | 2,     // s_cbranch_scc1 ELSE
        0x8002_8102,            // s_add_u32 s2, s2, 1
        S_BRANCH | 1,           // s_branch JOIN
        0x8003_8103,            // ELSE: s_add_u32 s3, s3, 1
        0xBE81_0384,            // JOIN: s_mov_b32 s1, 4
    ];
    let c = Case::new(&diamond, ONE_ROW);
    assert_eq!(c.p.blocks.len(), 4);
    assert_eq!(once_blocks(&c.p, &c.st), [true, false, false, true]);
    // loop: setup, body (on a cycle), the end after it
    let c = Case::new(&loop_of(&READ, &[]), ONE_ROW);
    assert_eq!(once_blocks(&c.p, &c.st), [true, false, true]);
    // a way out through an early end: 0 | 1: s_endpgm | 2: the rest, ended by the final s_endpgm
    let c = Case::new(&[0xBF06_8000, S_CBRANCH_SCC1 | 1, S_ENDPGM, 0xBE81_0384], ONE_ROW);
    assert_eq!(c.p.blocks.len(), 3);
    assert_eq!(once_blocks(&c.p, &c.st), [true, false, false]);
    // straight-line: all
    let c = Case::new(&[0xBE81_0384], ONE_ROW);
    assert_eq!(once_blocks(&c.p, &c.st), [true]);
}

#[test]
fn accesses_in_a_diamonds_arms_keep_their_barriers_and_the_join_does_not() {
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[0xBF06_8000],         // s_cmp_eq_u32 s0, 0
        &[S_CBRANCH_SCC1 | 3],  // s_cbranch_scc1 ELSE
        &READ,                  // ds_read_b32 v3, v1
        &[S_BRANCH | 2],        // s_branch JOIN
        &READ,                  // ELSE: ds_read_b32 v3, v1
        &WRITE,                 // JOIN: ds_write_b32 v1, v2
    ]);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.p.blocks.len(), 4);
    // reads in the arms are not once-blocks (kept); the join's write conflicts with either
    // arm's read, so it keeps its barrier too
    assert_eq!(c.skips(None, None), [false, false, false]);
    // with a write only in the join and nothing before it, the join's write is free
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[0xBF06_8000],         // s_cmp_eq_u32 s0, 0
        &[S_CBRANCH_SCC1 | 1],  // s_cbranch_scc1 JOIN
        &[0x8002_8102],         // s_add_u32 s2, s2, 1
        &WRITE,                 // JOIN: ds_write_b32 v1, v2
    ]);
    assert_eq!(Case::new(&words, ONE_ROW).skips(None, None), [true]);
}

#[test]
fn accesses_inside_a_whole_wave_section_are_passed_over() {
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &WRITE,            // ds_write_b32 v1, v2
        &[S_BARRIER],      // s_barrier
        &[0xBE84_25C1],    // s_or_saveexec_b64 s[4:5], -1
        &WRITE,            // ds_write_b32 v1, v2          (inside the section)
        &[0xBEFE_0404],    // s_mov_b64 exec, s[4:5]
        &READ,             // ds_read_b32 v3, v1
    ]);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(super::wave::sections(&c.p, 0).len(), 1, "the section is recognised");
    // the write inside is not in the plan and not pending: the read after the barrier is free
    assert_eq!(c.skips(None, None), [true, false, true]);
    let inside = c.accesses()[1];
    assert!(!c.plan(None, None).contains(&inside));
}

#[test]
fn loop_blocks_marks_exactly_the_blocks_on_a_cycle() {
    // 0: setup | 1: L: test | 2: the branch's side | 3: the join, the back edge | 4: end
    let words = vec![
        0xBE81_0384,           // s_mov_b32 s1, 4
        0xBF06_8000,           // L: s_cmp_eq_u32 s0, 0
        S_CBRANCH_SCC1 | 1,    // s_cbranch_scc1 M
        0x8002_8102,           // s_add_u32 s2, s2, 1
        0x8081_8101,           // M: s_sub_u32 s1, s1, 1
        0xBF07_8001,           // s_cmp_lg_u32 s1, 0
        S_CBRANCH_SCC1 | 0xFFFA, // s_cbranch_scc1 L
    ];
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.p.blocks.len(), 5);
    assert_eq!(loop_blocks(&c.p, &c.st), [false, true, true, true, false]);
    // no loop: none
    let c = Case::new(&[0xBF06_8000, S_CBRANCH_SCC1 | 1, 0x8002_8102, 0x8081_8101], ONE_ROW);
    assert!(loop_blocks(&c.p, &c.st).iter().all(|&l| !l));
    // a one-block loop
    let c = Case::new(&loop_of(&READ, &[]), ONE_ROW);
    assert_eq!(loop_blocks(&c.p, &c.st), [false, true, false]);
}

/// `write` in block 0, a jump, `read` in block 1, a jump, `write` and `read` in block 2.
fn three_blocks() -> Case {
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &WRITE,       // ds_write_b32 v1, v2
        &[S_BRANCH],  // s_branch next
        &READ,        // ds_read_b32 v3, v1
        &[S_BRANCH],  // s_branch next
        &READ,        // ds_read_b32 v3, v1
    ]);
    Case::new(&words, ONE_ROW)
}

#[test]
fn the_pending_set_flows_over_blocks_and_a_meeting_clears_it() {
    let c = three_blocks();
    assert_eq!(c.p.blocks.len(), 3);
    // write | read keeps | read after a read needs nothing
    assert_eq!(c.skips(None, None), [true, false, true]);
    // the host waves meet at the start of block 1 (after block 0's write): the read is ordered
    let meet = [(false, false), (true, false), (false, false)];
    assert_eq!(c.skips(None, Some(&meet)), [true, true, true]);
    // or before the exit of block 0
    let meet = [(false, true), (false, false), (false, false)];
    assert_eq!(c.skips(None, Some(&meet)), [true, true, true]);
    // a meeting before block 1's exit comes too late for its own read
    let meet = [(false, false), (false, true), (false, false)];
    assert_eq!(c.skips(None, Some(&meet)), [true, false, true]);
    // and a meeting at block 0's start does not clear block 0's own write for what follows
    let meet = [(true, false), (false, false), (false, false)];
    assert_eq!(c.skips(None, Some(&meet)), [true, false, true]);
}

#[test]
fn an_all_lane_block_after_a_lane_region_is_ordered_by_the_meeting_at_its_start() {
    // 0: write | 1: the region's write (not every lane) | 2: read
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &[S_BRANCH],  // s_branch next
        &WRITE,       // ds_write_b32 v1, v2
        &[S_BRANCH],  // s_branch next
        &READ,        // ds_read_b32 v3, v1
    ]);
    let c = Case::new(&words, ONE_ROW);
    assert_eq!(c.p.blocks.len(), 3);
    let all = [true, false, true];
    let acc = c.accesses();
    // the region's write counts as pending (any thread) and the read has to wait for it
    assert!(!c.plan(Some(&all), None).contains(&acc[1]));
    // the region's accesses are never in the plan; with the meeting at block 2's start the read is
    let meet = [(false, false), (false, false), (true, false)];
    let plan = c.plan(Some(&all), Some(&meet));
    assert!(!plan.contains(&acc[0]));
    assert!(plan.contains(&acc[1]));
}

#[test]
fn an_indirect_exit_keeps_every_barrier() {
    // s_setpc_b64 s[12:13]
    let words = cat(&[&[V_MOV_V1_0, V_MOV_V2_1], &READ, &READ, &[0xBE80_200C]]);
    let native = native(&words, ONE_ROW);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("the IR takes s_setpc_b64");
    let st = structure::structure(&p).expect("the structurer takes an indirect exit");
    assert!(lds_plan(&p, &st, ONE_ROW, None, None).is_empty());
    assert!(loop_blocks(&p, &st).iter().all(|&l| l));
}

/// The lowering of a console wave64 program of 1024 threads with LDS on a host of 32-lane waves
/// (the narrow split) still succeeds.
#[test]
fn the_narrow_split_lowers_through_the_whole_translation() {
    let words = cat(&[
        &[V_MOV_V1_0, V_MOV_V2_1],
        &WRITE,       // ds_write_b32 v1, v2
        &READ,        // ds_read_b32 v3, v1
        &READ,        // ds_read_b32 v3, v1
        &[S_BARRIER], // s_barrier
        &WRITE,       // ds_write_b32 v1, v2
        &[S_BARRIER], // s_barrier
        &READ,        // ds_read_b32 v3, v1
    ]);
    let native = native(&words, ONE_ROW);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resource::track");
    let io = crate::io::raise(&p, &native).expect("io::raise");
    let was = super::lower::TEST_HOST_WAVE.replace(Some(32));
    let lowered = super::lower::lower_counted(
        &super::lower::Parts {
            native: &native,
            p: &p,
            st: &st,
            io: &io,
            res: &res,
            inputs: Vec::new(),
            outputs: Vec::new(),
            prims: Vec::new(),
            mesh_stride: 0,
        },
        false,
    );
    super::lower::TEST_HOST_WAVE.set(was);
    let lowered = lowered.expect("lower");
    assert!(!lowered.dxil.is_empty());
}
