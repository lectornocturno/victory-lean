//! `ExecuteIndirect` and indirect mesh dispatches (session C4; the old
//! core's `draw.rs` `execute_indirect` and `batched`, read only): every
//! record is bounded on the card by a pass of ours before the execution
//! reads it (`crate::indirect`), in batches whose ends [`Batching`] keeps.
//!
//! Per execution nothing is made: a job is written into the open pass's
//! table (upload memory of the arena), the draw state is bound as for a
//! direct draw, and `ExecuteIndirect` reads the bounded record from the
//! arena's scratch buffer with one of four command signatures made once.
//! A pass is recorded per batch (a compute dispatch of ours, card work kept
//! by the design); its chunk of the arena is held with the translation.
//!
//! What is left out, counted on the translate line (`indirect` is all of
//! them): `VICTORY_INDIRECT=0`; no clamp (the pass or the arena could not be
//! made, or every chunk is held: `arena full`); a layout the clamp cannot
//! take (a signature of more than one argument or another kind, a count
//! buffer, more records than a pass holds, a stride under the record, not on
//! 4 bytes, records past their buffer); records not mirrored or past the
//! mirror's first 16 GiB. shortcut: executions with a count buffer (the
//! title passes none) are left out (ledger, C4).

use super::*;
use crate::indirect::{Batching, DISPATCH, DISPATCH_SINGLE, DRAW, INDEXED, JOBS, MESH, STATE_INDIRECT, STATE_REST, Table, words};

/// The indirect state of a recorder.
#[derive(Default)]
pub(super) struct Ind {
    pub(super) batching: Batching,
    /// What the draw or dispatch prepared last is: compute, storing (for
    /// [`Batching::work`] at its commit).
    pub(super) compute: bool,
    pub(super) stores: bool,
    /// The open pass's table.
    table: Option<Table>,
    /// The open piece's chunks (given back if the piece never closes).
    chunks: Chunks,
    /// The chunk of the open piece's budget (its first pass's).
    budget: Option<u32>,
    /// The scratch buffer is readable as arguments in the open piece.
    readable: bool,
    /// Whether the open piece's passes are stamped (`crate::indirect::stamp_list`, at its first pass).
    stamped: Option<bool>,
}

/// Chunks of the arena held by a piece being recorded: given back when
/// dropped (a piece that never closed runs nothing).
#[derive(Default)]
struct Chunks(Vec<u32>);

impl Drop for Chunks {
    fn drop(&mut self) {
        if !self.0.is_empty()
            && let Some(c) = crate::indirect::core()
        {
            c.arena.give(&self.0);
        }
    }
}

/// Which indirect executions run, by kind: `VICTORY_INDIRECT` `1`: all;
/// `0`: none (as before C4); else a list of `draw` (draws and indexed
/// draws), `mesh`, `dispatch`; the others are left out, counted `off`.
/// Unset: all while the view heap fold is on (I1), else draws and meshes.
/// (Indirect dispatches were left out by default from C4 to I1: they hung the
/// card at the house; the cause was their tables past the host heap's cap,
/// digest 49, gone with D2's fold, digest 51. With the fold off,
/// `VICTORY_HEAP_FOLD=0` or a card too small for it, the cap is back, and so
/// is the hang.)
fn on(kind: u32) -> bool {
    static KINDS: OnceLock<[bool; 3]> = OnceLock::new();
    let k = KINDS.get_or_init(|| match std::env::var("VICTORY_INDIRECT").as_deref() {
        Ok("1") => [true; 3],
        Err(_) if crate::descriptor::fold::fold().is_some() => [true; 3],
        Err(_) => {
            tracing::warn!("translate: indirect dispatches are left out: the view heap fold is off (tables past the host's cap hang them; VICTORY_INDIRECT=1 runs them anyway)");
            [true, true, false]
        }
        Ok(v) => ["draw", "mesh", "dispatch"].map(|n| v.split(',').any(|x| x.trim() == n)),
    });
    match kind {
        DRAW | INDEXED => k[0],
        MESH => k[1],
        _ => k[2],
    }
}

impl Recorder {
    /// An indirect execution left out, for `why` (counted, said once each).
    fn left_out(&mut self, why: C, what: &'static str) {
        count(C::Indirect, 1);
        count(why, 1);
        static SAID: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.contains(&what) {
            said.push(what);
            tracing::warn!("translate: an indirect execution is left out: {what} (counted)");
        }
    }

    /// `DispatchMeshX(x, flags, indirect, payload)`: with `indirect`, the
    /// group counts are the three words there (a mesh dispatch record).
    /// shortcut: `x` and the payload are not read (ledger, C4).
    pub(super) fn dispatch_mesh_x(&mut self, w: &[u64]) {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        if word(2) == 0 {
            self.dispatch_mesh(word(0) as u32, 1, 1);
            return;
        }
        count(C::IndirectMeshX, 1);
        self.indirect(MESH, 12, 1, word(2), 12);
    }

    /// `ExecuteIndirect(signature, max, arguments, offset, count, count offset)`.
    pub(super) fn execute_indirect(&mut self, w: &[u64]) {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        // The title's signatures hold one argument each (the old core's
        // `execute_indirect`: draw 16, indexed 20, dispatch 12, mesh 12, the
        // single-pass dispatch 105 at 12).
        let Some((stride, arguments)) = crate::signature::layout(word(0) as usize as crate::object::This) else {
            return self.left_out(C::IndirectLayout, "no command signature");
        };
        let &[[kind, ..]] = arguments else {
            return self.left_out(C::IndirectLayout, "a command signature of other than one argument");
        };
        let kind = if kind == DISPATCH_SINGLE { DISPATCH } else { kind };
        if word(4) != 0 {
            // shortcut: a count buffer (the title passes none; ledger, C4).
            return self.left_out(C::IndirectLayout, "a count buffer");
        }
        let Some((address, len)) = Self::buffer_address(word(2)) else {
            return self.left_out(C::IndirectLayout, "arguments not in a buffer");
        };
        let offset = word(3);
        if offset >= len {
            return self.left_out(C::IndirectLayout, "arguments past their buffer");
        }
        self.indirect(kind, stride, word(1) as u32, address + offset, len - offset);
    }

    /// Runs `max` records of `kind`, `stride` bytes apart, at title address
    /// `at` (`room` bytes of buffer from there), each bounded by a pass.
    fn indirect(&mut self, kind: u32, stride: u32, max: u32, at: u64, room: u64) {
        if !on(kind) {
            return self.left_out(C::IndirectOff, "VICTORY_INDIRECT leaves this kind out");
        }
        let Some(w) = words(kind) else {
            return self.left_out(C::IndirectLayout, "an argument kind the clamp does not know");
        };
        if max == 0 {
            // Nothing to run.
            return;
        }
        if max > JOBS || stride < w * 4 || !stride.is_multiple_of(4) || !at.is_multiple_of(4) {
            return self.left_out(C::IndirectLayout, "more records than a pass holds, a stride under the record, or not on 4 bytes");
        }
        let len = u64::from(stride) * u64::from(max - 1) + u64::from(w) * 4;
        if len > room {
            return self.left_out(C::IndirectLayout, "records past their buffer");
        }
        let Some(core) = crate::indirect::core() else {
            return self.left_out(C::IndirectNoClamp, "no argument clamp");
        };
        let Some(signature) = core.arena.signature(kind) else {
            return self.left_out(C::IndirectNoClamp, "no host command signature");
        };
        // The records in the mirror (bound now if they are not: they go up
        // with the batch's harvest, or the card wrote them there).
        let Some((gpu, got)) = self.mirror(at, len, crate::memory::asks::Asker::Indirect) else {
            return self.left_out(C::IndirectUnmirrored, "arguments not mirrored");
        };
        if got < len {
            return self.left_out(C::IndirectUnmirrored, "arguments past their mirror region");
        }
        let from = gpu - core.mirror;
        let (window, offset) = ((from >> 32) as u32, from as u32);
        if window as usize >= crate::indirect::WINDOWS || u64::from(offset) + len > 1 << 32 {
            return self.left_out(C::IndirectUnmirrored, "arguments past the mirror's first 16 GiB, or across a 4 GiB window");
        }
        let Some(l) = self.list() else { return };
        let place = match self.place(window, offset, stride, kind, max) {
            Some(p) => p,
            None => {
                // A pass of its own (none open, or the open one is full).
                if !self.open_pass(&l, core) {
                    return self.left_out(C::IndirectNoClamp, "every chunk of the arena is held (arena full)");
                }
                match self.place(window, offset, stride, kind, max) {
                    Some(p) => p,
                    None => return self.left_out(C::IndirectLayout, "records a pass cannot take"),
                }
            }
        };
        // The draw state, as for a direct draw or dispatch (after the pass,
        // which replaced the compute root signature and pipeline).
        let p = match kind {
            DRAW | INDEXED => {
                let Some((l, p)) = self.prepare(false, false, None) else { return count(C::IndirectNotRun, 1) };
                if !self.graphics(&l, &p, kind == INDEXED, false) {
                    return count(C::IndirectNotRun, 1);
                }
                p
            }
            MESH => {
                let Some((l, p)) = self.prepare(false, true, None) else { return count(C::IndirectNotRun, 1) };
                if !self.graphics(&l, &p, false, false) {
                    return count(C::IndirectNotRun, 1);
                }
                p
            }
            _ => {
                let Some((_, p)) = self.prepare(true, false, None) else { return count(C::IndirectNotRun, 1) };
                if super::draw::hang_chain(&p) {
                    count(C::HangChain, 1);
                    count(C::IndirectNotRun, 1);
                    once!(pipeline = p.name, "translate: VICTORY_HANG_CHAIN_OFF: an indirect dispatch of the hanging compute chain is left out");
                    return;
                }
                p
            }
        };
        #[cfg(feature = "diagnostics")]
        let mark = (kind == DISPATCH).then(|| {
            self.marks.1 += 1;
            crate::list::marks::before(&self.device, &l, self.marks.0, self.marks.1, &p.name, [0; 3])
        });
        let _ = &p;
        // SAFETY: an open list with everything set; the scratch buffer is
        // readable as arguments (the pass left it so) and lives with the
        // core; the signature is the core's.
        unsafe { l.ExecuteIndirect(&signature, max, core.arena.scratch(), u64::from(place), None, 0) };
        #[cfg(feature = "diagnostics")]
        if let Some(mark) = mark {
            crate::list::marks::after(&l, mark);
        }
        self.commit();
        count(C::IndirectRan, 1);
        count(if kind == DISPATCH { C::Dispatches } else { C::Draws }, 1);
    }

    /// The place of the records in the open pass, if one is open and may be
    /// read by an execution of `kind` here, and has room.
    fn place(&mut self, window: u32, offset: u32, stride: u32, kind: u32, max: u32) -> Option<u32> {
        if !self.ind.batching.execution(kind) {
            return None;
        }
        let t = self.ind.table.as_mut()?;
        let at = if max == 1 { t.place(window, offset, kind) } else { t.place_run(window, offset, stride, kind, max) }?;
        count(C::ClampJobs, 1);
        Some(at)
    }

    /// Records a pass at this point of `l` with a chunk of its own: false
    /// if the arena has none free.
    fn open_pass(&mut self, l: &ID3D12GraphicsCommandList, core: &crate::indirect::Core) -> bool {
        let Some(chunk) = core.arena.take() else {
            count(C::ArenaFull, 1);
            return false;
        };
        self.ind.chunks.0.push(chunk);
        let first = self.ind.budget.is_none();
        let budget = *self.ind.budget.get_or_insert(chunk);
        let stamped = *self.ind.stamped.get_or_insert_with(crate::indirect::stamp_list);
        let before = if self.ind.readable { STATE_INDIRECT } else { STATE_REST };
        // SAFETY: our chunks; the table's lists before have landed (a chunk
        // is free only then); an open list.
        unsafe {
            self.ind.table = Some(core.arena.table(chunk));
            core.arena.record_pass(&core.pass, l, (chunk, budget, first), before, core.sources, stamped);
        }
        self.ind.readable = true;
        self.ind.batching.opened();
        // The pass bound a compute root signature and pipeline of its own.
        self.set.signatures[1] = 0;
        self.set.pso = 0;
        count(C::ClampPasses, 1);
        true
    }

    /// The piece ends in `l` (open): if it ran passes, the scratch buffer
    /// goes back to rest, the passes' notes and stamps are kept for the
    /// landing (returned), and its chunks go with the translation.
    pub(super) fn indirect_end(&mut self, l: &ID3D12GraphicsCommandList) -> Option<Landing> {
        self.ind.batching.close();
        self.ind.table = None;
        self.ind.readable = false;
        let stamped = self.ind.stamped.take().unwrap_or(false);
        let budget = self.ind.budget.take()?;
        let chunks = std::mem::take(&mut self.ind.chunks.0);
        let core = crate::indirect::core()?;
        // SAFETY: an open list; our chunks.
        unsafe { core.arena.end(l, &chunks, budget, stamped) };
        let (id, lease) = crate::indirect::register(chunks, budget, stamped);
        self.kept.push(Box::new(lease));
        Some(Landing::Clamps(id))
    }
}
