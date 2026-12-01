//! 2.8l diagnostics, counters only: where a landing's hold of the card lock
//! goes (`VICTORY_LAND_SPLIT=1`, off by default; read once).
//!
//! Inside each take of the card lock the landing thread's per-tile work
//! (`land_tile`, `land_piece`) is cut in three: **prep** (the span copy of
//! "last sent", the `later` marks, `undo.retain`, the undo replay), **diff**
//! (`differing`) and **store** (the title-memory stores and the `sent`
//! updates; `land_fault_ms` already times the faults inside the stores).
//! They land on the budget line as `land_prep_ms`, `land_diff_ms`,
//! `land_store_ms`, with `land_span_bytes` (the lo..hi span bytes copied a
//! frame) and `land_undo_runs` (undo runs replayed a frame), `land_store_runs` (calls of the
//! title-memory store a frame) and `land_decode_ms` (a compare set's decode, sort
//! and tile spans: the part of `land_compared` before its first take; the three
//! parts above are strictly inside each take).
//!
//! The clock reads sit on the landing thread, under its own take of the card
//! lock, and only with the setting on: they lengthen the hold slightly (a
//! handful of clock reads a tile, one more a diff run's block), so read the
//! split as shares of the hold, not as the hold off. With the setting off
//! the cost is one cached bool test a tile.

use crate::budget::{self, Counter};
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::time::Instant;

/// 0 not read yet, 1 off, 2 on.
static SETTING: AtomicU8 = AtomicU8::new(0);

/// Whether `VICTORY_LAND_SPLIT=1`.
#[inline]
pub(crate) fn on() -> bool {
    match SETTING.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let v = std::env::var("VICTORY_LAND_SPLIT").is_ok_and(|v| v == "1");
            SETTING.store(if v { 2 } else { 1 }, Relaxed);
            v
        }
    }
}

/// (Tests) Forces the setting; `None` reads the environment again.
#[cfg(test)]
pub(crate) fn set(v: Option<bool>) {
    SETTING.store(v.map_or(0, |b| if b { 2 } else { 1 }), Relaxed);
}

pub(crate) const PREP: usize = 0;
pub(crate) const DIFF: usize = 1;
pub(crate) const STORE: usize = 2;

/// One tile's split: laps since the last lap go to a part; nothing runs
/// (no clock read) with the setting off.
pub(crate) struct Clock {
    at: Option<Instant>,
    ns: [u64; 3],
    pub span: u64,
    pub runs: u64,
    pub stores: u64,
}

impl Clock {
    #[inline]
    pub(crate) fn new() -> Clock {
        Clock { at: on().then(Instant::now), ns: [0; 3], span: 0, runs: 0, stores: 0 }
    }

    #[inline]
    pub(crate) fn on(&self) -> bool {
        self.at.is_some()
    }

    /// The time since the last lap (or the start) goes to `part`.
    #[inline]
    pub(crate) fn lap(&mut self, part: usize) {
        if let Some(t) = self.at {
            let now = Instant::now();
            self.ns[part] += now.duration_since(t).as_nanos() as u64;
            self.at = Some(now);
        }
    }

    /// Adds the tile's parts to the budget line.
    pub(crate) fn finish(self) {
        if self.at.is_some() {
            budget::add(Counter::LandPrepNs, self.ns[PREP]);
            budget::add(Counter::LandDiffNs, self.ns[DIFF]);
            budget::add(Counter::LandStoreNs, self.ns[STORE]);
            budget::add(Counter::LandSpanBytes, self.span);
            budget::add(Counter::LandUndoRuns, self.runs);
            budget::add(Counter::LandStoreRuns, self.stores);
        }
    }
}
