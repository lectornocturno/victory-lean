//! Translation (2.8): a closed recording ([`Recorded`], the words of
//! [`super::record`]) becomes a [`Translated`] whose pieces carry closed
//! host command lists. Runs on translation workers, never on the title's or
//! the submit thread; the count is a setting (`VICTORY_TRANSLATE_THREADS`,
//! default 2; the bench plays use 1).
//!
//! **Cutting (kept from 2.3's skeleton).** The recording is cut at its waits
//! for memory values (`WaitOnMemory32X/64X`: the pieces after a wait stand
//! behind it on the line), and its bottom-of-pipe writes and query resolves
//! become landing (CPU stores once the piece has run on the card). The cut
//! follows the old core (`list.rs` `cut`): a wait before any work of its
//! piece (first after a reset, or right after another wait) cuts nothing, it
//! joins the gates of the current piece. A bottom-of-pipe write lands when
//! its piece has run, not at its place in the piece: a queue waiting for it
//! starts later than on the console, never earlier.
//!
//! **Host lists** ([`host`], Windows): every piece is one host list, made on
//! the worker from the host device and closed there. Draw state, pipeline
//! (held since the call: [`super::record::Held`]), root signature, heaps,
//! root constants and tables, root views at their mirror addresses, vertex
//! and index views into the mirror, targets and clears on host textures,
//! copies, barriers. No host object or descriptor is made per draw
//! (`budget::Counter::PerDrawObjects`); nothing is left for submission
//! (`budget::Counter::DeferredSteps`). Texture states follow the resting
//! convention ([`rest`]). Ranges the card writes are told to the spine
//! (`memory::card_writes`) and read back at the end of their piece
//! ([`ranges`], `readback::written`); the readback landings come first in
//! the piece's landing, before its value writes (a title that sees the value
//! may read the results).
//!
//! A recording submitted again runs the same translation, host lists and
//! landing (the line clones the landing per submission).

pub(crate) mod checks;
#[cfg(windows)]
mod host;
pub(crate) mod footprint;
pub(crate) mod ranges;
pub(crate) mod rest;

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use super::record::{calls, op};
use super::{Piece, Recorded, Translated};
use crate::line::{Gate, Landing};

/// Translation workers: `VICTORY_TRANSLATE_THREADS` (1 to 16), default 2.
fn workers() -> usize {
    std::env::var("VICTORY_TRANSLATE_THREADS").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(2).clamp(1, 16)
}

struct Work {
    queue: Mutex<VecDeque<Arc<Recorded>>>,
    ready: Condvar,
}

static WORK: Work = Work { queue: Mutex::new(VecDeque::new()), ready: Condvar::new() };

/// Hands a closed recording to the workers (returns at once).
pub(crate) fn translate(recorded: Arc<Recorded>) {
    start();
    BUSY.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    WORK.queue.lock().unwrap_or_else(|e| e.into_inner()).push_back(recorded);
    WORK.ready.notify_one();
}

fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let n = workers();
        tracing::info!(threads = n, "translation workers");
        for i in 0..n {
            let spawned = std::thread::Builder::new().name(format!("victory-translate-{i}")).spawn(|| loop {
                let next = {
                    let mut q = WORK.queue.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(r) = q.pop_front() {
                            break r;
                        }
                        q = WORK.ready.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                };
                settle();
                let mut t = guarded(&next);
                again::note(&next, std::mem::take(&mut t.waits));
                let _ = next.translated.set(t);
                BUSY.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                crate::line::translated();
                again::run();
            });
            if let Err(e) = spawned {
                crate::failed(&format!("no translation worker: {e}"));
            }
        }
    });
}

/// [`run`], with a panic caught: the recording then runs nothing on the
/// card, but its pieces keep their gates and landing (value writes, query
/// results), so queues waiting on them are not stuck; the recorder's drop
/// released its readback entries and forced what it told the spine.
fn guarded(recorded: &Recorded) -> Translated {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(recorded))) {
        Ok(t) => t,
        Err(e) => {
            let what = e.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| e.downcast_ref::<String>().cloned()).unwrap_or_default();
            tracing::error!(list = recorded.list, number = recorded.number, %what, "translate: a translation panicked: the list runs nothing on the card (its landing stays)");
            #[cfg(windows)]
            host::note_panic();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cut(recorded, Box::new(NoHost)))).unwrap_or_default()
        }
    }
}

/// Recordings translated a second time (C6). A translation leaves out the
/// draws whose pipeline is not made within the frame's budget. Most
/// recordings are submitted once and re-recorded the next frame, so that
/// costs one frame; but a recording the title keeps and submits again
/// without re-recording it (the house's resubmitted list, recorded while
/// pipelines were still being made) would lose those draws for good. So a
/// translation that missed pipelines still being made is noted with them
/// (weakly: a recording the title has re-recorded and the line has let go is
/// forgotten), and once they have all settled (made, refused or given up)
/// and the recording is still alive [`KEPT_FOR`] after its first
/// translation and the line has unfolded it at least twice, a translation
/// worker translates it again, once; the line
/// unfolds its later submissions from that one (`Recorded::translated`).
/// Nothing of it runs on the submit thread or per draw.
mod again {
    use std::sync::{Arc, Mutex, Weak};
    use std::time::{Duration, Instant};

    use super::super::Recorded;

    /// How long a recording must have lived after its first translation to
    /// be taken as one the title keeps (several of the title's frames: a
    /// recording of the frame is re-recorded within one or two).
    const KEPT_FOR: Duration = Duration::from_secs(2);

    #[cfg(windows)]
    type Waits = Vec<crate::pipeline::Held>;
    #[cfg(not(windows))]
    type Waits = ();

    struct Noted {
        recorded: Weak<Recorded>,
        waits: Waits,
        at: Instant,
    }

    static NOTED: Mutex<Vec<Noted>> = Mutex::new(Vec::new());

    /// Second translations made, since the start (the translate line).
    pub(crate) static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// `recorded`'s first translation left out draws of `waits` (pipelines
    /// still being made).
    pub(super) fn note(recorded: &Arc<Recorded>, waits: super::super::Waits) {
        #[cfg(windows)]
        {
            if waits.0.is_empty() || recorded.again.get().is_some() {
                return;
            }
            NOTED.lock().unwrap_or_else(|e| e.into_inner()).push(Noted {
                recorded: Arc::downgrade(recorded),
                waits: waits.0,
                at: Instant::now(),
            });
        }
        #[cfg(not(windows))]
        let _ = (recorded, waits);
    }

    /// Translates again every noted recording that is due (on a translation
    /// worker, between recordings). Recordings let go are forgotten.
    pub(super) fn run() {
        let due: Vec<Arc<Recorded>> = {
            let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
            if noted.is_empty() {
                return;
            }
            let mut due = Vec::new();
            noted.retain(|n| {
                let Some(r) = n.recorded.upgrade() else {
                    return false;
                };
                if r.translated.get().is_none() {
                    return true;
                }
                #[cfg(windows)]
                let settled = n.waits.iter().all(|h| h.settled());
                #[cfg(not(windows))]
                let settled = true;
                // (Only one the line has unfolded again: a recording kept
                // but not submitted again names title objects that may be
                // gone by now.)
                let again = r.unfolded.load(std::sync::atomic::Ordering::Relaxed) >= 2;
                if settled && again && n.at.elapsed() >= KEPT_FOR {
                    due.push(r);
                    return false;
                }
                true
            });
            due
        };
        for r in due {
            // (A second translation that panicked is not taken: the first
            // stays.)
            let Ok(mut t) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| super::run(&r))) else {
                tracing::error!(list = r.list, number = r.number, "translate: a second translation panicked: the first stays");
                continue;
            };
            // (Once: what it missed this time stays missed.)
            t.waits = Default::default();
            if r.again.set(t).is_ok() {
                MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| {
                    tracing::info!(list = r.list, number = r.number, "translate: a recording kept and submitted again is translated again (its pipelines are made now)")
                });
            }
        }
    }
}

/// Second translations made since the start (the translate line).
pub(crate) fn again_made() -> u64 {
    again::MADE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Before the first translation: what the translator is told of the host is
/// settled (`pipeline::settle_translator`), once, on a worker.
fn settle() {
    static SETTLED: std::sync::Once = std::sync::Once::new();
    #[cfg(windows)]
    SETTLED.call_once(crate::pipeline::settle_translator);
    #[cfg(not(windows))]
    SETTLED.call_once(|| {});
}

/// Recordings handed over and not yet translated.
static BUSY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether every recording handed over is translated.
pub(crate) fn idle() -> bool {
    BUSY.load(std::sync::atomic::Ordering::Acquire) == 0
}

/// What records a recording's calls onto host lists, piece by piece.
pub(crate) trait Sink {
    /// A call that is work (anything but resets, value waits and the
    /// stores that become landing).
    fn call(&mut self, op: u64, words: &[u64]);
    /// The current piece ends: its closed host list (None if nothing was
    /// recorded into it) and the readback landings that go first in its
    /// landing.
    fn end_piece(&mut self) -> PieceEnd;
    /// The recording ends: what the translation keeps.
    fn finish(self: Box<Self>, t: &mut Translated);
}

/// The end of a piece: its closed host list (None if nothing was recorded),
/// the readback landings that go first in its landing, and the ranges it
/// writes (merged; read back by the harvest after it is sent).
#[derive(Default)]
pub(crate) struct PieceEnd {
    pub host: Option<Arc<crate::line::HostList>>,
    pub landing: Vec<Landing>,
    pub written: Arc<Vec<(u64, u64)>>,
    /// What the piece names (`memory::scope`).
    pub reads: Arc<crate::memory::scope::Reads>,
}

/// No host lists (native builds and tests).
pub(crate) struct NoHost;

impl Sink for NoHost {
    fn call(&mut self, _: u64, _: &[u64]) {}
    fn end_piece(&mut self) -> PieceEnd {
        PieceEnd::default()
    }
    fn finish(self: Box<Self>, _: &mut Translated) {}
}

/// Whether lists are translated onto host lists: on by default (the reference configuration,
/// `docs/BASELINE.md`, 2026-12-03); `VICTORY_TRANSLATE=0` turns it off.
/// Off by default (taken overnight in 2.8, for the PM to confirm): with
/// translation on, the house load sends 500k-1M sync copies a frame and
/// hundreds of MB of readback (digest section 21) and the line stalls within
/// 50-150 s; off, a recording is cut at its value waits and lands its values
/// as in 2.3 (lists execute nothing on the card).
pub(crate) fn translating() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("VICTORY_TRANSLATE").is_ok_and(|v| v.trim() == "0");
        tracing::info!(on, "list translation onto host lists (VICTORY_TRANSLATE)");
        on
    })
}

/// The translation of a recording.
pub(crate) fn run(recorded: &Recorded) -> Translated {
    #[cfg(windows)]
    let sink: Box<dyn Sink> = if translating() { host::Recorder::new(recorded) } else { Box::new(NoHost) };
    #[cfg(not(windows))]
    let sink: Box<dyn Sink> = Box::new(NoHost);
    cut(recorded, sink)
}

/// The pieces of a recording, each piece's calls handed to `sink`.
pub(crate) fn cut(recorded: &Recorded, mut sink: Box<dyn Sink>) -> Translated {
    const GPU_TIMESTAMP: u64 = 1;
    const SYSTEM_TIMESTAMP: u64 = 2;
    let mut pieces = vec![Piece::default()];
    // A piece's end: its host list, its readbacks first in its landing.
    let end = |sink: &mut Box<dyn Sink>, p: &mut Piece| {
        let PieceEnd { host, landing: readbacks, written, reads } = sink.end_piece();
        p.host = host;
        p.written = written;
        p.reads = reads;
        if !readbacks.is_empty() {
            p.landing.splice(0..0, readbacks);
        }
    };
    // Whether the current piece holds work (anything but waits).
    let mut worked = false;
    for (o, w) in calls(&recorded.words) {
        let arg = |i: usize| w.get(i).copied().unwrap_or(0);
        match o {
            // (Not work: a reset does not end a wait's joining.)
            op::RESET => sink.call(o, w),
            op::WAIT_VALUE | op::WAIT_VALUE64 => {
                let gate = Gate::Value {
                    address: arg(0),
                    comparison: arg(1) as u32,
                    reference: arg(2),
                    wide: o == op::WAIT_VALUE64,
                };
                if worked {
                    if let Some(p) = pieces.last_mut() {
                        end(&mut sink, p);
                    }
                    pieces.push(Piece { gates: vec![gate], ..Piece::default() });
                    worked = false;
                } else if let Some(p) = pieces.last_mut() {
                    p.gates.push(gate);
                }
            }
            op::WRITE32 | op::WRITE64 => {
                worked = true;
                let wide = o == op::WRITE64;
                let landing = match (wide, arg(3)) {
                    (true, GPU_TIMESTAMP) => Landing::Timestamp { address: arg(0), system: false },
                    (true, SYSTEM_TIMESTAMP) => Landing::Timestamp { address: arg(0), system: true },
                    _ => Landing::Value { address: arg(0), value: if wide { arg(1) } else { arg(1) & 0xffff_ffff }, wide },
                };
                if let Some(p) = pieces.last_mut() {
                    p.landing.push(landing);
                }
            }
            op::RESOLVE_QUERIES => {
                worked = true;
                let landing = resolved(arg(1) as u32, arg(3) as u32, arg(4) as crate::object::This, arg(5));
                if let Some(p) = pieces.last_mut() {
                    p.landing.extend(landing);
                }
            }
            _ => {
                worked = true;
                sink.call(o, w);
            }
        }
    }
    if let Some(p) = pieces.last_mut() {
        end(&mut sink, p);
    }
    let mut t = Translated { pieces, ..Translated::default() };
    sink.finish(&mut t);
    t
}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: each
/// query's result stored into the buffer when its piece lands, as the old
/// core does. Timestamps (type 2) are the card's clock then; occlusion counts
/// (0) say a million samples passed and binary occlusion (1) visible, so
/// nothing is culled by a query; pipeline statistics (3, 88 bytes) and
/// anything else (16 bytes) are zeros.
/// shortcut: no query runs on the card; results are plausible values, not
/// measured ones (the old core's).
fn resolved(kind: u32, count: u32, buffer: crate::object::This, offset: u64) -> Vec<Landing> {
    const OCCLUSION: u32 = 0;
    const BINARY: u32 = 1;
    const TIMESTAMP: u32 = 2;
    const PIPELINE_STATISTICS: u32 = 3;
    if buffer.is_null() {
        return Vec::new();
    }
    // The buffer's address through its own table (`GetGPUVirtualAddress`,
    // slot 11), whoever made it.
    let base = crate::object::slot::<extern "system" fn(crate::object::This) -> u64>(buffer, 0x58)(buffer) + offset;
    let (first, bytes) = match kind {
        OCCLUSION => (Some(1u64 << 20), 8),
        BINARY => (Some(1), 8),
        TIMESTAMP => (None, 8),
        PIPELINE_STATISTICS => (Some(0), 88),
        _ => (Some(0), 16),
    };
    let mut out = Vec::new();
    for i in 0..u64::from(count) {
        let at = base + i * bytes;
        out.push(match first {
            None => Landing::Timestamp { address: at, system: false },
            Some(value) => Landing::Value { address: at, value, wide: true },
        });
        for piece in 1..bytes / 8 {
            out.push(Landing::Value { address: at + piece * 8, value: 0, wide: true });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::record::Front;
    use super::*;

    fn recorded(f: Front) -> Recorded {
        Recorded { list: 0, number: 1, kind: 0, words: f.words, calls: f.calls, held: Default::default(), translated: Default::default(), again: Default::default(), unfolded: Default::default(), uploads: Default::default() }
    }

    /// A sink that names one readback entry per piece and counts calls.
    struct Fake {
        calls: Vec<u64>,
        pieces: u16,
    }
    impl Sink for Fake {
        fn call(&mut self, op: u64, _: &[u64]) {
            self.calls.push(op);
        }
        fn end_piece(&mut self) -> PieceEnd {
            self.pieces += 1;
            PieceEnd {
                host: None,
                landing: vec![Landing::Readback(crate::memory::ReadbackIndex(300 + self.pieces), crate::memory::HarvestEpoch(0))],
                written: Arc::new(vec![(0x1000 * u64::from(self.pieces), 4)]),
                reads: Arc::default(),
            }
        }
        fn finish(self: Box<Self>, t: &mut Translated) {
            assert_eq!(self.calls, vec![op::RESET, op::DRAW, op::DISPATCH], "work calls and the reset reach the sink");
            assert_eq!(t.pieces.len(), usize::from(self.pieces), "one end per piece");
        }
    }

    #[test]
    fn readbacks_land_before_the_values_of_their_piece() {
        let mut f = Front::default();
        f.begin(std::ptr::null());
        f.put(op::DRAW, &[3, 1, 0, 0]);
        f.put(op::WRITE32, &[0x200, 5, 0, 0]);
        f.put(op::WAIT_VALUE, &[0x100, 7, 1]);
        f.put(op::DISPATCH, &[1, 1, 1]);
        let t = cut(&recorded(f), Box::new(Fake { calls: Vec::new(), pieces: 0 }));
        assert_eq!(t.pieces.len(), 2);
        assert_eq!(
            t.pieces[0].landing,
            vec![
                Landing::Readback(crate::memory::ReadbackIndex(301), crate::memory::HarvestEpoch(0)),
                Landing::Value { address: 0x200, value: 5, wide: false }
            ]
        );
        assert_eq!(t.pieces[1].landing, vec![Landing::Readback(crate::memory::ReadbackIndex(302), crate::memory::HarvestEpoch(0))]);
        assert_eq!(*t.pieces[1].written, vec![(0x2000, 4)], "each piece keeps its own written ranges");
    }

    #[test]
    fn waits_cut_after_work_and_join_before_it() {
        let mut f = Front::default();
        f.begin(std::ptr::null());
        f.put(op::WAIT_VALUE, &[0x100, 7, 1]);
        f.put(op::DRAW, &[3, 1, 0, 0]);
        f.put(op::WRITE32, &[0x200, 0x1_0000_0005, 0, 0]);
        f.put(op::WAIT_VALUE64, &[0x300, 7, 2]);
        f.put(op::WAIT_VALUE, &[0x308, 3, 4]);
        f.put(op::WRITE64, &[0x400, 0, 0, 1]);
        let t = cut(&recorded(f), Box::new(NoHost));
        assert_eq!(t.pieces.len(), 2);
        assert_eq!(t.pieces[0].gates.len(), 1, "the first wait joins the start");
        assert_eq!(t.pieces[0].landing, vec![Landing::Value { address: 0x200, value: 5, wide: false }]);
        assert_eq!(t.pieces[1].gates.len(), 2, "a wait right after a wait joins it");
        assert_eq!(t.pieces[1].landing, vec![Landing::Timestamp { address: 0x400, system: false }]);
    }
}
