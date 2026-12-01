//! 2.8l diagnostic, counters only: the per-frame trace (`VICTORY_FRAME_TRACE=1`,
//! off by default; read once).
//!
//! Why do frames alternate long and short with `VICTORY_HARVEST_REUSE=1`? At
//! each present (`line::order::present`, on the title thread, where
//! `present_wait_ms` is measured) the cumulative counters of the harvests,
//! the asks, reuse and its refusals, the worker's load and card waits, the
//! landing and the title's card waits are read (relaxed loads, no lock) and
//! the **difference to the last present** goes into a fixed ring, allocated
//! once. Nothing is formatted there. Once a second the thread that prints
//! the budget line flushes the ring as one `frame trace:` line per present
//! (target `budget`), compact `k v` pairs:
//!
//! `frame trace: n <seq> frame <frame> t_us <µs since start> present_wait_us <µs> harvests <n> ...`
//!
//! Every other field is a delta over the interval since the previous present
//! (time fields in µs, `_us`), left out when 0 (a missing field is 0): `harvests`, `asks`,
//! one field a reason (`a_nothing` ... `liveness`, `rb_send`), `reuse_a`,
//! `reuse_b2`, `refused_call`, `refused_translation`, `refused_cpu_wait`,
//! `refused_seen_at_unfold`, `refused_incomplete`, `harvest_busy_us`,
//! `harvest_card_wait_us` (and `_land_us`: of it, behind a landing),
//! `land_us` (the landing thread's wall), `land_hold_us`, `land_card_wait_us`,
//! `land_items`, `land_blocks`, `land_takes`, `title_card_wait_us`,
//! `rb_age_us` and `rb_age_sets` (their sum over sets: the mean age is the
//! quotient). `ftrace.py` reads them.
//!
//! The ring is shared by presenting threads (a slot is claimed with one
//! `fetch_add`), so a frame's row may hold another thread's part of the
//! interval; the line has one presenting title thread. A flush that finds
//! the ring lapped says `lost N`.

use crate::budget::{self, Counter};
use crate::memory::instr::{self, N};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::time::{Duration, Instant};

/// Rows kept (about 17 s at 60 fps; flushed every second).
const CAP: usize = 1024;

/// A cumulative counter the trace takes the delta of.
#[derive(Clone, Copy)]
enum Src {
    B(Counter),
    I(N),
}

/// The fixed fields: name, source, and whether it is nanoseconds (shown as µs).
const FIXED: [(&str, Src, bool); 24] = [
    ("harvests", Src::B(Counter::Harvests), false),
    ("asks", Src::I(N::Asks), false),
    ("reuse_a", Src::I(N::ReuseA), false),
    ("reuse_b2", Src::I(N::ReuseB2), false),
    ("refused_call", Src::I(N::RefusedCall), false),
    ("refused_translation", Src::I(N::RefusedTranslation), false),
    ("refused_cpu_wait", Src::I(N::RefusedCpuWait), false),
    ("refused_seen_at_unfold", Src::I(N::RefusedSeenAtUnfold), false),
    ("refused_incomplete", Src::I(N::RefusedIncomplete), false),
    ("harvest_busy_us", Src::B(Counter::HarvestBusyNs), true),
    ("harvest_card_wait_us", Src::B(Counter::HarvestCardWaitNs), true),
    ("harvest_card_wait_land_us", Src::B(Counter::HarvestCardWaitLandNs), true),
    ("land_us", Src::B(Counter::LandNs), true),
    ("land_hold_us", Src::B(Counter::LandCardHoldNs), true),
    ("land_card_wait_us", Src::B(Counter::LandCardWaitNs), true),
    ("land_items", Src::B(Counter::LandItems), false),
    ("land_blocks", Src::B(Counter::LandBlocks), false),
    ("land_takes", Src::B(Counter::LandTakes), false),
    ("title_card_wait_us", Src::B(Counter::TitleCardWaitNs), true),
    ("rb_age_us", Src::I(N::RbAgeUs), false),
    ("rb_age_sets", Src::I(N::RbAgeSets), false),
    ("harvest_card_wait_declare_us", Src::B(Counter::HarvestCardWaitDeclareNs), true),
    ("harvest_card_wait_fetch_us", Src::B(Counter::HarvestCardWaitFetchNs), true),
    ("event_lag_us", Src::B(Counter::EventLagNs), true),
];
const NF: usize = FIXED.len();
const WHYS: usize = instr::WHYS;
/// Values a row holds after its tag, time and wait: the fixed fields, then the asks by reason.
const NV: usize = NF + WHYS;
/// A row: tag (seq + 1, written last), frame, t µs, present wait µs, then the values.
const ROW: usize = 4 + NV;

/// The cumulative values now (relaxed loads).
fn sample() -> [u64; NV] {
    let mut v = [0u64; NV];
    for (i, &(_, src, _)) in FIXED.iter().enumerate() {
        v[i] = match src {
            Src::B(c) => budget::total(c),
            Src::I(n) => instr::total(n),
        };
    }
    for w in 0..WHYS {
        v[NF + w] = instr::why_total(w);
    }
    v
}

/// The ring: rows of deltas, a head (rows claimed) and what was flushed.
pub(crate) struct Ring {
    rows: Box<[AtomicU64]>,
    head: AtomicU64,
    flushed: AtomicU64,
    prev: Box<[AtomicU64]>,
}

impl Ring {
    pub(crate) fn new() -> Ring {
        let zeros = |n: usize| (0..n).map(|_| AtomicU64::new(0)).collect::<Vec<_>>().into_boxed_slice();
        Ring { rows: zeros(CAP * ROW), head: AtomicU64::new(0), flushed: AtomicU64::new(0), prev: zeros(NV) }
    }

    /// A present: the deltas of `now` to the last present's go into a row.
    /// No allocation, no lock.
    pub(crate) fn record(&self, now: &[u64; NV], frame: u64, t_us: u64, wait_us: u64) {
        let seq = self.head.fetch_add(1, Relaxed);
        let row = &self.rows[(seq as usize % CAP) * ROW..][..ROW];
        row[0].store(0, Relaxed);
        row[1].store(frame, Relaxed);
        row[2].store(t_us, Relaxed);
        row[3].store(wait_us, Relaxed);
        for (i, &v) in now.iter().enumerate() {
            let before = self.prev[i].swap(v, Relaxed);
            row[4 + i].store(v.saturating_sub(before), Relaxed);
        }
        row[0].store(seq + 1, Release);
    }

    /// Hands `emit` one formatted line for every row recorded since the last
    /// flush; returns the number of lines.
    pub(crate) fn flush(&self, mut emit: impl FnMut(&str)) -> usize {
        use std::fmt::Write as _;
        let head = self.head.load(Relaxed);
        let mut seq = self.flushed.load(Relaxed);
        let mut n = 0;
        if head.saturating_sub(seq) > CAP as u64 {
            let lost = head - CAP as u64 - seq;
            seq += lost;
            emit(&format!("frame trace: lost {lost}"));
        }
        let mut line = String::with_capacity(512);
        while seq < head {
            let row = &self.rows[(seq as usize % CAP) * ROW..][..ROW];
            if row[0].load(Acquire) != seq + 1 {
                break; // being written (or lapped by now): the next flush
            }
            let get = |i: usize| row[i].load(Relaxed);
            line.clear();
            let _ = write!(line, "frame trace: n {seq} frame {} t_us {} present_wait_us {}", get(1), get(2), get(3));
            for (i, &(name, _, ns)) in FIXED.iter().enumerate() {
                let v = if ns { get(4 + i) / 1000 } else { get(4 + i) };
                if v != 0 {
                    let _ = write!(line, " {name} {v}");
                }
            }
            for w in 0..WHYS {
                let v = get(4 + NF + w);
                if v != 0 {
                    let _ = write!(line, " {} {v}", instr::why_name(w));
                }
            }
            if row[0].load(Acquire) != seq + 1 {
                break;
            }
            emit(&line);
            n += 1;
            seq += 1;
        }
        self.flushed.store(seq, Relaxed);
        n
    }
}

static RING: OnceLock<Option<Ring>> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

fn ring() -> Option<&'static Ring> {
    RING.get_or_init(|| std::env::var("VICTORY_FRAME_TRACE").is_ok_and(|v| v == "1").then(Ring::new)).as_ref()
}

/// Starts the clock of `t_us` (the budget line's thread, at its start).
pub(crate) fn init() {
    START.get_or_init(Instant::now);
    let _ = ring();
}

/// A present went in; `wait` is its `PresentX` wait. The title thread's
/// whole cost with the setting off: one load of an initialised cell.
#[inline]
pub(crate) fn record(wait: Duration) {
    if let Some(r) = ring() {
        let t = START.get_or_init(Instant::now).elapsed().as_micros() as u64;
        r.record(&sample(), crate::frame::current(), t, wait.as_micros() as u64);
    }
}

/// Once a second, from the budget line's thread: the rows since the last call.
pub(crate) fn flush(emit: impl FnMut(&str)) {
    if let Some(r) = ring() {
        r.flush(emit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ring records the deltas between presents; the flush formats one
    /// line a present, leaves out zeros, and then has nothing more.
    #[test]
    fn the_ring_records_deltas_and_the_flush_formats_n_lines() {
        let r = Ring::new();
        let mut now = [0u64; NV];
        let harvests = 0;
        let busy = FIXED.iter().position(|f| f.0 == "harvest_busy_us").unwrap();
        let why = NF + 4;
        for k in 1..=5u64 {
            now[harvests] += 2; // two harvests a frame
            now[busy] += 3_000_000 * k; // ns: 3k ms
            now[why] += k % 2; // an ask on odd frames
            r.record(&now, 100 + k, k * 16_000, 7_000 + k);
        }
        let mut lines = Vec::new();
        assert_eq!(r.flush(|l| lines.push(l.to_string())), 5);
        assert_eq!(lines.len(), 5);
        assert_eq!(
            lines[1],
            format!("frame trace: n 1 frame 102 t_us 32000 present_wait_us 7002 harvests 2 harvest_busy_us 6000")
        );
        assert!(lines[0].contains(&format!(" {} 1", instr::why_name(4))), "{}", lines[0]);
        assert!(!lines[1].contains(instr::why_name(4)), "an ask on odd frames only: {}", lines[1]);
        assert_eq!(r.flush(|_| panic!("nothing more")), 0);
        // Lapped: only the last CAP rows are kept, and it says so.
        for k in 0..CAP as u64 + 10 {
            r.record(&now, k, k, 0);
        }
        let mut lines = Vec::new();
        assert_eq!(r.flush(|l| lines.push(l.to_string())), CAP);
        assert_eq!(lines[0], "frame trace: lost 10");
    }
}
