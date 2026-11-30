//! The narrow split: which group barriers a console wave64 compute program run as two host
//! waves of 32 needs, and which it can leave out.
//!
//! The console runs a wave's 64 lanes in step, so its compiler orders the wave's LDS accesses
//! without barriers. Run as two host waves, the halves are not in step, and the translation puts
//! a group barrier before every LDS access in blocks every lane runs (`split_lds`). That is more
//! than the order needs. Two accesses need a barrier between them only if
//! - at least one of them writes (two reads see the same memory in either order), and
//! - they can be made by different threads (one thread's accesses keep its program order, as
//!   every memory model promises), and
//! - no group barrier already stands between them on some path from the one to the other.
//!
//! [`lds_plan`] follows that through the program: per LDS access, whether something it
//! conflicts with may still be pending since the last group barrier. "Made by one thread" is
//! proved only one way: the lane condition of the access (its block's `reach` or its guard)
//! implies `thread id x == k` for a constant `k`, in a group that is one row of threads
//! (`[x, 1, 1]`), where that names exactly one thread. Every other access counts as made by any
//! thread. Addresses are not looked at. A guard proves it only for writes: the lowering
//! predicates writes by their guard, but every thread that reaches a read performs it (only the
//! register write is masked), so a read counts as one thread's only by its block's `reach`.
//! Instructions inside whole-wave sections ([`super::wave::sections`]) are not emitted as
//! themselves (no LDS access, no barrier there), so the plan passes over them.
//!
//! Barriers are left out only in blocks every thread runs exactly once ([`once_blocks`]). The
//! console waves of a group need not take the same way through the program (a branch the same in
//! every lane of a console wave can differ between console waves), and a host matches group
//! barriers by count; changing the count only on ways every thread takes changes it the same for
//! every wave, so whatever matching held before still holds.
//!
//! Not done here: leaving out the second barrier of an exchange between the halves
//! (`exchange_halves` in lower.rs) where the exchange runs once, with dwords of its own. Tried
//! on capture C (2026-11-29): no measurable card time, and the replay's picture changed
//! repeatably in the same places, for a reason not found.

use std::collections::{HashMap, HashSet};

use crate::gfx10::{Fields, Operand};
use crate::ir::{Inst, Program, Reg, Value};
use crate::structure::{Atom, Bool, LaneExit, Structured};

/// Who may make an access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Who {
    /// Only the thread with this x id (the group is one row).
    One(u32),
    /// Any thread.
    Any,
}

/// The threads behind the accesses pending since the last group barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Set {
    #[default]
    Empty,
    One(u32),
    Many,
}

impl Set {
    fn join(self, o: Set) -> Set {
        match (self, o) {
            (Set::Empty, x) | (x, Set::Empty) => x,
            (Set::One(a), Set::One(b)) if a == b => Set::One(a),
            _ => Set::Many,
        }
    }

    fn add(self, w: Who) -> Set {
        self.join(match w {
            Who::One(t) => Set::One(t),
            Who::Any => Set::Many,
        })
    }

    /// Whether an access by `w` may be made by another thread than one of these.
    fn other(self, w: Who) -> bool {
        match (self, w) {
            (Set::Empty, _) => false,
            (Set::One(a), Who::One(b)) => a != b,
            _ => true,
        }
    }
}

/// LDS reads and writes pending since the last group barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Pending {
    reads: Set,
    writes: Set,
}

impl Pending {
    fn join(self, o: Pending) -> Pending {
        Pending {
            reads: self.reads.join(o.reads),
            writes: self.writes.join(o.writes),
        }
    }

    /// An access by `who`: whether it needs a barrier before it; then it is pending.
    fn access(&mut self, who: Who, writes: bool) -> bool {
        let against = if writes {
            self.reads.join(self.writes)
        } else {
            self.writes
        };
        let need = against.other(who);
        if need {
            *self = Pending::default();
        }
        if writes {
            self.writes = self.writes.add(who);
        } else {
            self.reads = self.reads.add(who);
        }
        need
    }
}

/// An LDS access of the program's own (not `ds_swizzle` or a permute, which only move lanes'
/// values), and whether it writes. Anything but a plain read counts as a write (atomics too).
pub(super) fn lds_access(inst: &Inst) -> Option<bool> {
    let name = inst.name();
    if !matches!(inst.fields, Fields::Ds { .. }) || name.starts_with("ds_swizzle") || name.contains("permute") {
        return None;
    }
    Some(!name.starts_with("ds_read"))
}

/// Successors of block `b` over both the machine CFG and the lane structure (a superset of the
/// paths the lowering emits); `None` for an indirect exit.
fn successors(p: &Program, st: &Structured, b: usize) -> Option<Vec<usize>> {
    let mut s = p.blocks[b].exit.successors();
    match st.exits.get(b)? {
        LaneExit::Jump(t) => s.push(*t),
        LaneExit::Branch { taken, not_taken, .. } => s.extend([*taken, *not_taken]),
        LaneExit::End => {}
        LaneExit::Indirect => return None,
    }
    s.sort_unstable();
    s.dedup();
    Some(s)
}

/// Per IR block, whether every thread runs it exactly once: on no cycle ([`loop_blocks`]), and on
/// every way from the entry to an end (removing it cuts the entry off from every block that
/// ends the program). None with an indirect exit.
pub(super) fn once_blocks(p: &Program, st: &Structured) -> Vec<bool> {
    let n = p.blocks.len();
    let Some(succ) = (0..n).map(|b| successors(p, st, b)).collect::<Option<Vec<_>>>() else {
        return vec![false; n];
    };
    let loops = loop_blocks(p, st);
    let ends: Vec<bool> = succ.iter().map(|s| s.is_empty()).collect();
    // the entry is block 0 (the IR refuses branches to it)
    let reaches_end_without = |cut: Option<usize>| -> bool {
        if cut == Some(0) {
            return false;
        }
        let mut seen = vec![false; n];
        let mut work = vec![0usize];
        seen[0] = true;
        while let Some(x) = work.pop() {
            if ends[x] {
                return true;
            }
            for &t in &succ[x] {
                if t < n && Some(t) != cut && !std::mem::replace(&mut seen[t], true) {
                    work.push(t);
                }
            }
        }
        false
    };
    if n == 0 || !reaches_end_without(None) {
        return vec![false; n];
    }
    (0..n).map(|b| !loops[b] && !reaches_end_without(Some(b))).collect()
}

/// Per IR block, whether it can run more than once in a thread (it is on a cycle of the CFG,
/// [`successors`]). All blocks with an indirect exit anywhere.
pub(super) fn loop_blocks(p: &Program, st: &Structured) -> Vec<bool> {
    let n = p.blocks.len();
    let Some(succ) = (0..n).map(|b| successors(p, st, b)).collect::<Option<Vec<_>>>() else {
        return vec![true; n];
    };
    // b is on a cycle if b is reachable from one of its successors
    (0..n)
        .map(|b| {
            let mut seen = vec![false; n];
            let mut work: Vec<usize> = succ[b].clone();
            while let Some(x) = work.pop() {
                if x == b {
                    return true;
                }
                if x < n && !std::mem::replace(&mut seen[x], true) {
                    work.extend(&succ[x]);
                }
            }
            false
        })
        .collect()
}

/// The thread x id `k` if `v` is a compare `x == k` of the thread id x (`v_cmp_eq_u32` /
/// `v_cmpx_eq_u32`, no modifiers) with a constant.
fn thread_eq(defs: &HashMap<Value, &Inst>, tid_x: Value, v: Value) -> Option<u32> {
    let inst = defs.get(&v)?;
    if !matches!(inst.name(), "v_cmp_eq_u32" | "v_cmpx_eq_u32") {
        return None;
    }
    let Fields::Valu(valu) = &inst.fields else { return None };
    if valu.abs != 0 || valu.neg != 0 || valu.opsel != 0 || valu.sdwa.is_some() || valu.dpp.is_some() {
        return None;
    }
    let [a, b] = valu.src.as_slice() else { return None };
    let constant = |o: &Operand| match *o {
        Operand::Const(c) => crate::resource::inline(c),
        Operand::Literal(n) => Some(n),
        _ => None,
    };
    let is_tid = |o: &Operand| match *o {
        Operand::Vector { reg, .. } => inst.read(Reg::V(reg)) == Some(tid_x),
        _ => false,
    };
    match (constant(a), constant(b)) {
        (Some(k), None) if is_tid(b) => Some(k),
        (None, Some(k)) if is_tid(a) => Some(k),
        _ => None,
    }
}

/// What every lane satisfying a condition has in common: no lane at all, one thread, or not
/// known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Only {
    Nobody,
    Thread(u32),
    Unknown,
}

impl Only {
    fn or(self, o: Only) -> Only {
        match (self, o) {
            (Only::Nobody, x) | (x, Only::Nobody) => x,
            (Only::Thread(a), Only::Thread(b)) if a == b => Only::Thread(a),
            _ => Only::Unknown,
        }
    }
}

/// Whether every lane satisfying `b` is one thread: every path to true in its decision
/// diagram passes a `thread id x == k` atom on its true side, the same `k` on all paths.
fn only_thread(
    st: &Structured,
    defs: &HashMap<Value, &Inst>,
    tid_x: Value,
    b: Bool,
    memo: &mut HashMap<Bool, Only>,
) -> Only {
    if b == Bool::FALSE {
        return Only::Nobody;
    }
    if b == Bool::TRUE {
        return Only::Unknown;
    }
    if let Some(&r) = memo.get(&b) {
        return r;
    }
    let r = match st.bools.node(b) {
        None => Only::Unknown,
        Some((atom, lo, hi)) => {
            let low = only_thread(st, defs, tid_x, lo, memo);
            let high = match atom {
                Atom::Lane(v) => match thread_eq(defs, tid_x, v) {
                    // below the true side of `x == k` only thread k is left (or nobody)
                    Some(k) if hi != Bool::FALSE => Only::Thread(k),
                    _ => only_thread(st, defs, tid_x, hi, memo),
                },
                _ => only_thread(st, defs, tid_x, hi, memo),
            };
            low.or(high)
        }
    };
    memo.insert(b, r);
    r
}

/// Per LDS access `(block, instruction)` of the blocks every lane runs: whether a group barrier
/// before it can be left out (see the module notes). `threads` is the group's size, `all` the
/// blocks every lane runs (`None`: every block with LDS accesses is one), `meet` where the host
/// waves meet at a block's start and before its exit ([`super::lower`]'s `lds_meetings`).
/// Empty (every barrier stays) where the program has an indirect exit.
pub(super) fn lds_plan(
    p: &Program,
    st: &Structured,
    threads: [u32; 3],
    all: Option<&[bool]>,
    meet: Option<&[(bool, bool)]>,
) -> HashSet<(usize, usize)> {
    let n = p.blocks.len();
    let Some(succ) = (0..n).map(|b| successors(p, st, b)).collect::<Option<Vec<_>>>() else {
        return HashSet::new();
    };
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (b, s) in succ.iter().enumerate() {
        for &t in s {
            if t < n {
                preds[t].push(b);
            }
        }
    }
    let defs: HashMap<Value, &Inst> = p
        .blocks
        .iter()
        .flat_map(|blk| &blk.insts)
        .flat_map(|i| i.writes.iter().map(move |&(_, v)| (v, i)))
        .collect();
    // one row of threads: `x == k` names one thread
    let tid_x = (threads[1] == 1 && threads[2] == 1)
        .then(|| p.inputs.iter().find(|(r, _)| *r == Reg::V(0)).map(|&(_, v)| v))
        .flatten();
    let mut memo = HashMap::new();
    let mut who = |b: usize, i: usize| -> Who {
        let Some(tid_x) = tid_x else { return Who::Any };
        let mut only = only_thread(st, &defs, tid_x, st.reach[b], &mut memo);
        let writes = lds_access(&p.blocks[b].insts[i]) == Some(true);
        // (a guard holds back writes only: a read is made by every thread that gets there)
        if writes && let Some(Some(g)) = st.guards.get(b).and_then(|g| g.get(i)) {
            // both hold: one thread if either says so
            only = match (only, only_thread(st, &defs, tid_x, *g, &mut memo)) {
                (Only::Thread(k), _) | (_, Only::Thread(k)) => Only::Thread(k),
                _ => Only::Unknown,
            };
        }
        match only {
            Only::Thread(k) => Who::One(k),
            _ => Who::Any,
        }
    };
    let whos: HashMap<(usize, usize), Who> = (0..n)
        .flat_map(|b| (0..p.blocks[b].insts.len()).map(move |i| (b, i)))
        .filter(|&(b, i)| lds_access(&p.blocks[b].insts[i]).is_some())
        .map(|(b, i)| ((b, i), who(b, i)))
        .collect();
    let all_lanes = |b: usize| all.is_none_or(|a| a.get(b).copied().unwrap_or(false));
    // instructions inside whole-wave sections, which the lowering does not emit as themselves
    let inside: HashSet<(usize, usize)> = (0..n)
        .flat_map(|b| {
            super::wave::sections(p, b)
                .into_iter()
                .flat_map(move |(start, sec)| (start + 1..sec.end).map(move |i| (b, i)))
        })
        .collect();
    let once = once_blocks(p, st);
    let met = |b: usize| meet.and_then(|m| m.get(b).copied()).unwrap_or((false, false));
    // one block: the state at its exit, and its accesses that need a barrier
    let run = |b: usize, mut s: Pending, needs: &mut Vec<(usize, usize)>| -> Pending {
        if met(b).0 {
            s = Pending::default();
        }
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            if inside.contains(&(b, i)) {
                continue;
            }
            if inst.name() == "s_barrier" {
                s = Pending::default();
            } else if let Some(writes) = lds_access(inst) {
                let w = whos[&(b, i)];
                if all_lanes(b) {
                    if s.access(w, writes) {
                        needs.push((b, i));
                    }
                } else {
                    // (in a lane branch: no barrier there; the meetings around it order it)
                    if writes {
                        s.writes = s.writes.add(Who::Any);
                    } else {
                        s.reads = s.reads.add(Who::Any);
                    }
                }
            }
        }
        if met(b).1 {
            s = Pending::default();
        }
        s
    };
    let mut out = vec![Pending::default(); n];
    let mut changed = true;
    let mut rounds = 0;
    while changed {
        changed = false;
        rounds += 1;
        if rounds > 4 * n + 16 {
            return HashSet::new();
        }
        for b in 0..n {
            let s = preds[b].iter().fold(Pending::default(), |s, &q| s.join(out[q]));
            let o = run(b, s, &mut Vec::new());
            if o != out[b] {
                out[b] = o;
                changed = true;
            }
        }
    }
    let mut needs = Vec::new();
    for b in 0..n {
        let s = preds[b].iter().fold(Pending::default(), |s, &q| s.join(out[q]));
        run(b, s, &mut needs);
    }
    let needs: HashSet<(usize, usize)> = needs.into_iter().collect();
    whos.keys()
        .filter(|&&(b, i)| all_lanes(b) && once[b] && !inside.contains(&(b, i)))
        .filter(|k| !needs.contains(k))
        .copied()
        .collect()
}
