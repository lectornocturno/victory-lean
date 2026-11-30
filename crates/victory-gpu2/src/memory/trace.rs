//! Diagnostics (2.8b, for the run that settles the r4 crash): the last
//! [`SLOTS`] stores landings made into title memory, kept with no lock, and
//! shown when a fault nobody of ours handles comes by (`win`: the spine's
//! exception handler, at most twice a process) or on demand ([`dump`]).
//! Each line says where a landing stored, how much, for what kind of entry,
//! with which `through`, and by which branch (only what differed from "last
//! sent", or the chunk whole), and is marked when one of the fault's
//! addresses lies in it.
//!
//! A writer takes the next slot with one atomic add and stores four words;
//! a reader may see a slot half written (its line is then wrong, once). It
//! is a diagnostic, not a record.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Stores kept.
pub(crate) const SLOTS: usize = 4096;

/// What a landing's store was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    /// A written entry (card results of a declared range).
    Written = 0,
    /// A copy destination, from readback staging.
    CopyDest = 1,
    /// A copy destination, copied by the CPU from title memory.
    CopyCpu = 2,
}

struct Slot {
    at: AtomicU64,
    /// Length (low 48 bits), whole-chunk branch (bit 48), kind (bits 56..).
    how: AtomicU64,
    through: AtomicU64,
    /// The store's number, from 1 (0: never written).
    seq: AtomicU64,
}

static RING: [Slot; SLOTS] =
    [const { Slot { at: AtomicU64::new(0), how: AtomicU64::new(0), through: AtomicU64::new(0), seq: AtomicU64::new(0) } }; SLOTS];
static NEXT: AtomicU64 = AtomicU64::new(0);

/// Notes one store of `len` bytes at title address `at` by a landing.
/// `whole`: the chunk was stored whole (not only what differed from "last
/// sent").
pub(crate) fn note(at: u64, len: u64, kind: Kind, whole: bool, through: u64) {
    let n = NEXT.fetch_add(1, Relaxed);
    let s = &RING[(n % SLOTS as u64) as usize];
    s.seq.store(0, Relaxed);
    s.at.store(at, Relaxed);
    s.how.store((len & 0xFFFF_FFFF_FFFF) | (u64::from(whole) << 48) | ((kind as u64) << 56), Relaxed);
    s.through.store(through, Relaxed);
    s.seq.store(n + 1, Relaxed);
}

/// The stores kept, oldest first, one a line: its number, address, length,
/// kind, branch and `through`. A line is marked `<== holds 0x..` when a
/// value of `near` (a fault's address and registers) lies in its range; the
/// marked lines are counted in the first line.
pub fn dump(near: &[u64]) -> String {
    let mut rows: Vec<(u64, u64, u64, u64)> = RING
        .iter()
        .map(|s| (s.seq.load(Relaxed), s.at.load(Relaxed), s.how.load(Relaxed), s.through.load(Relaxed)))
        .filter(|r| r.0 != 0)
        .collect();
    rows.sort_unstable();
    let mut body = String::new();
    let mut hits = 0;
    for (seq, at, how, through) in &rows {
        let len = how & 0xFFFF_FFFF_FFFF;
        let kind = match how >> 56 {
            0 => "written",
            1 => "copy_dest",
            _ => "copy_cpu",
        };
        let branch = if how >> 48 & 1 == 1 { "whole" } else { "diff" };
        let _ = write!(body, "  #{seq} at {at:#x} len {len} kind {kind} branch {branch} through {through}");
        if let Some(v) = near.iter().find(|&&v| v >= *at && v - *at < len) {
            hits += 1;
            let _ = write!(body, " <== holds {v:#x}");
        }
        body.push('\n');
    }
    format!(
        "memory: the last {} stores of landings into title memory (of {} made; {} hold one of the fault's addresses)\n{body}",
        rows.len(),
        NEXT.load(Relaxed),
        hits
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_keeps_the_last_stores_and_marks_the_one_that_holds_an_address() {
        // (The ring is one for the process; no other test notes into it.)
        for k in 0..(SLOTS as u64 + 10) {
            note(0x7000_0000 + k * 0x100, 16, Kind::Written, false, k);
        }
        note(0x9000_0000, 64 << 10, Kind::CopyDest, true, 77);
        let d = dump(&[0x1234, 0x9000_0010]);
        let lines: Vec<&str> = d.lines().collect();
        assert_eq!(lines.len(), 1 + SLOTS, "a header and the last {SLOTS}");
        assert!(lines[0].contains(&format!("of {} made; 1 hold", SLOTS + 11)), "{}", lines[0]);
        assert_eq!(lines[1], format!("  #12 at {:#x} len 16 kind written branch diff through 11", 0x7000_0000u64 + 11 * 0x100), "the oldest kept");
        assert_eq!(
            *lines.last().unwrap(),
            format!("  #{} at 0x90000000 len 65536 kind copy_dest branch whole through 77 <== holds 0x90000010", SLOTS + 11)
        );
    }
}
