//! Checks of the readback protocol (digest section 17; plan "Carried into
//! 2.8"): the readback module cannot enforce it, so the line, the landing
//! and translation report each step here and a violation is counted and
//! said (once per kind, then counted). Platform-free; each check is shown to
//! fail once by an injected violation in the tests below.
//!
//! What is checked:
//! - **release before landing** (rule 4): an entry released while a batch
//!   that names it is sent and not landed;
//! - **landing out of order** (rule 3): batches land in send order, and in a
//!   batch the entries land in recording order (the order they were sent in);
//! - **take and send on different threads** (rule 2);
//! - **a written range with no entry** (rule 1): a range a list told
//!   `card_writes` that no readback entry of the list covers;
//! - **shared staging** (rule 4b): a batch sent while an earlier batch that
//!   names the same entry is still in flight (the resubmitted list). Counted
//!   and said. shortcut: not fixed (2.9).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// A protocol violation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Violation {
    ReleaseBeforeLanding,
    LandingOutOfOrder,
    TakeAndSendThreads,
    WrittenWithoutEntry,
    SharedStaging,
}

const KINDS: usize = 5;

impl Violation {
    fn index(self) -> usize {
        self as usize
    }
}

/// One batch as the line sends it: its number and the readback entries it
/// names, in recording order.
#[derive(Debug, Default)]
pub struct Protocol {
    /// Batches in flight naming each entry.
    in_flight: HashMap<u16, u32>,
    /// The last batch sent and the last landed.
    sent: u64,
    landed: u64,
    /// The thread that takes harvests.
    taker: Option<u64>,
    /// Each batch in flight's entries, in the order sent.
    order: HashMap<u64, Vec<u16>>,
}

impl Protocol {
    /// The line took a harvest on thread `thread`.
    pub fn took(&mut self, thread: u64) -> Result<(), Violation> {
        self.taker = Some(thread);
        Ok(())
    }

    /// The line sent batch `batch` on thread `thread`, naming `entries`.
    pub fn sent(&mut self, batch: u64, thread: u64, entries: &[u16]) -> Result<(), Violation> {
        let mut result = Ok(());
        if self.taker.is_some_and(|t| t != thread) {
            result = Err(Violation::TakeAndSendThreads);
        }
        self.sent = self.sent.max(batch);
        self.order.insert(batch, entries.to_vec());
        for e in entries {
            let n = self.in_flight.entry(*e).or_insert(0);
            if *n > 0 && result.is_ok() {
                result = Err(Violation::SharedStaging);
            }
            *n += 1;
        }
        result
    }

    /// Batch `batch` lands, its entries in the order given.
    pub fn landed(&mut self, batch: u64, entries: &[u16]) -> Result<(), Violation> {
        let mut result = Ok(());
        if batch < self.landed {
            result = Err(Violation::LandingOutOfOrder);
        }
        self.landed = self.landed.max(batch);
        let sent = self.order.remove(&batch).unwrap_or_default();
        if entries != sent.as_slice() && result.is_ok() {
            result = Err(Violation::LandingOutOfOrder);
        }
        for e in entries {
            if let Some(n) = self.in_flight.get_mut(e) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    self.in_flight.remove(e);
                }
            }
        }
        result
    }

    /// Entry `entry` is released.
    pub fn released(&mut self, entry: u16) -> Result<(), Violation> {
        match self.in_flight.remove(&entry) {
            Some(n) if n > 0 => Err(Violation::ReleaseBeforeLanding),
            _ => Ok(()),
        }
    }
}

/// Whether every range a list told `card_writes` is covered by one of the
/// ranges its readback entries read back.
pub fn covered(written: &[(u64, u64)], entries: &[(u64, u64)]) -> Result<(), Violation> {
    for &(a, len) in written {
        let end = a + len;
        if !entries.iter().any(|&(e, elen)| e <= a && end <= e + elen) {
            return Err(Violation::WrittenWithoutEntry);
        }
    }
    Ok(())
}

/// [`covered`] where `entries` is sorted by start and joined (no two touch or overlap): the one entry
/// that can hold a range is the last that starts at or before it, found by a binary search (the
/// harvest's check, every harvest: the linear search was ranges x entries).
pub fn covered_joined(written: &[(u64, u64)], entries: &[(u64, u64)]) -> Result<(), Violation> {
    for &(a, len) in written {
        let end = a + len;
        let i = entries.partition_point(|&(e, _)| e <= a);
        if i == 0 || {
            let (e, elen) = entries[i - 1];
            end > e + elen
        } {
            return Err(Violation::WrittenWithoutEntry);
        }
    }
    Ok(())
}

static PROTOCOL: Mutex<Option<Protocol>> = Mutex::new(None);
static COUNTS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];

/// Violations counted so far, by kind (in [`Violation`] order).
pub fn counts() -> [u64; KINDS] {
    COUNTS.each_ref().map(|c| c.load(Ordering::Relaxed))
}

/// Counts and says a violation (once per kind).
pub fn report(r: Result<(), Violation>) {
    let Err(v) = r else { return };
    if COUNTS[v.index()].fetch_add(1, Ordering::Relaxed) == 0 {
        match v {
            Violation::SharedStaging => {
                tracing::warn!(?v, "readback protocol: two batches of one list in flight share staging (said once, counted)")
            }
            _ => tracing::error!(?v, "readback protocol violated (said once, counted)"),
        }
    }
}

fn with<R>(f: impl FnOnce(&mut Protocol) -> R) -> R {
    let mut p = PROTOCOL.lock().unwrap_or_else(|e| e.into_inner());
    f(p.get_or_insert_with(Protocol::default))
}

/// A number for the calling thread.
pub fn thread() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut h);
    h.finish()
}

/// The line took a harvest.
pub fn took() {
    let t = thread();
    report(with(|p| p.took(t)));
}

/// The line sent batch `batch` (its host value) naming `entries`.
pub fn sent(batch: u64, entries: &[u16]) {
    if entries.is_empty() {
        return;
    }
    let t = thread();
    report(with(|p| p.sent(batch, t, entries)));
}

/// Batch `batch` landed its `entries` in that order (checked against the
/// order [`sent`] gave).
pub fn landed(batch: u64, entries: &[u16]) {
    if entries.is_empty() {
        return;
    }
    report(with(|p| p.landed(batch, entries)));
}

/// Entry `entry` is released.
pub fn released(entry: u16) {
    report(with(|p| p.released(entry)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_joined_search_says_what_the_linear_one_says() {
        // Random sorted, joined entries and random written ranges (some empty): both forms agree.
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut r = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for _ in 0..2000 {
            let mut entries = Vec::new();
            let mut at = r(64);
            for _ in 0..r(8) {
                let len = 1 + r(64);
                entries.push((at, len));
                at += len + 1 + r(64);
            }
            let written: Vec<(u64, u64)> = (0..r(6)).map(|_| (r(at + 64), r(80))).collect();
            assert_eq!(covered_joined(&written, &entries), covered(&written, &entries), "{entries:?} {written:?}");
        }
    }

    #[test]
    fn a_clean_protocol_passes() {
        let mut p = Protocol::default();
        assert_eq!(p.took(1), Ok(()));
        assert_eq!(p.sent(5, 1, &[300, 301]), Ok(()));
        assert_eq!(p.sent(6, 1, &[302]), Ok(()));
        assert_eq!(p.landed(5, &[300, 301]), Ok(()));
        assert_eq!(p.landed(6, &[302]), Ok(()));
        assert_eq!(p.released(300), Ok(()));
        assert_eq!(p.released(302), Ok(()));
    }

    #[test]
    fn release_before_landing_fails() {
        let mut p = Protocol::default();
        p.sent(5, 1, &[300]).unwrap();
        assert_eq!(p.released(300), Err(Violation::ReleaseBeforeLanding));
    }

    #[test]
    fn landing_out_of_order_fails() {
        let mut p = Protocol::default();
        p.sent(5, 1, &[300]).unwrap();
        p.sent(6, 1, &[301]).unwrap();
        p.landed(6, &[301]).unwrap();
        assert_eq!(p.landed(5, &[300]), Err(Violation::LandingOutOfOrder));
        // Within a batch: not in recording order.
        let mut p = Protocol::default();
        p.sent(7, 1, &[300, 301]).unwrap();
        assert_eq!(p.landed(7, &[301, 300]), Err(Violation::LandingOutOfOrder));
    }

    #[test]
    fn take_and_send_on_two_threads_fails() {
        let mut p = Protocol::default();
        p.took(1).unwrap();
        assert_eq!(p.sent(5, 2, &[300]), Err(Violation::TakeAndSendThreads));
    }

    #[test]
    fn a_written_range_with_no_entry_fails() {
        assert_eq!(covered(&[(0x1000, 0x100)], &[(0x1000, 0x200)]), Ok(()));
        assert_eq!(covered(&[(0x1000, 0x100), (0x5000, 4)], &[(0x1000, 0x200)]), Err(Violation::WrittenWithoutEntry));
        assert_eq!(covered(&[(0x10f0, 0x20)], &[(0x1000, 0x100)]), Err(Violation::WrittenWithoutEntry));
    }

    #[test]
    fn two_batches_of_one_list_in_flight_are_caught() {
        let mut p = Protocol::default();
        p.sent(5, 1, &[300]).unwrap();
        assert_eq!(p.sent(6, 1, &[300]), Err(Violation::SharedStaging));
        p.landed(5, &[300]).unwrap();
        p.landed(6, &[300]).unwrap();
        assert_eq!(p.sent(7, 1, &[300]), Ok(()), "one in flight again");
    }
}
