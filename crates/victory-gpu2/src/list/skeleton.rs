//! Session 2.3's translation: what the line needs of a recording while
//! lists execute nothing. The recording is cut at its waits for memory
//! values (`WaitOnMemory32X/64X`: the pieces after a wait stand behind it on
//! the line), and its bottom-of-pipe writes and query resolves become
//! landing (CPU stores once the piece has run on the card). Runs on worker threads, never on the
//! title's or the submit thread. shortcut: no host lists; session 2.8
//! replaces the body of [`run`] with translation onto host lists, and the
//! cutting rule stays.
//!
//! The cut follows the old core (`list.rs` `cut`): a wait before any work of
//! its piece (first after a reset, or right after another wait) cuts
//! nothing, it joins the gates of the current piece. A bottom-of-pipe write
//! lands when its piece has run, not at its place in the piece: a queue
//! waiting for it starts later than on the console, never earlier.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use super::record::{calls, op};
use super::{Piece, Recorded, Translated};
use crate::line::{Gate, Landing};

/// Translation workers.
const WORKERS: usize = 2;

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
        for i in 0..WORKERS {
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
                let _ = next.translated.set(run(&next));
                BUSY.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                crate::line::translated();
            });
            if let Err(e) = spawned {
                crate::failed(&format!("no translation worker: {e}"));
            }
        }
    });
}

/// Recordings handed over and not yet translated.
static BUSY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether every recording handed over is translated.
pub(crate) fn idle() -> bool {
    BUSY.load(std::sync::atomic::Ordering::Acquire) == 0
}

/// The pieces of a recording.
pub(crate) fn run(recorded: &Recorded) -> Translated {
    const GPU_TIMESTAMP: u64 = 1;
    const SYSTEM_TIMESTAMP: u64 = 2;
    let mut pieces = vec![Piece::default()];
    // Whether the current piece holds work (anything but waits).
    let mut worked = false;
    for (o, w) in calls(&recorded.words) {
        let arg = |i: usize| w.get(i).copied().unwrap_or(0);
        match o {
            op::RESET => {}
            op::WAIT_VALUE | op::WAIT_VALUE64 => {
                let gate = Gate::Value {
                    address: arg(0),
                    comparison: arg(1) as u32,
                    reference: arg(2),
                    wide: o == op::WAIT_VALUE64,
                };
                if worked {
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
            _ => worked = true,
        }
    }
    Translated { pieces, ..Translated::default() }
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
        Recorded { list: 0, number: 1, kind: 0, words: f.words, calls: f.calls, translated: Default::default() }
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
        let t = run(&recorded(f));
        assert_eq!(t.pieces.len(), 2);
        assert_eq!(t.pieces[0].gates.len(), 1, "the first wait joins the start");
        assert_eq!(t.pieces[0].landing, vec![Landing::Value { address: 0x200, value: 5, wide: false }]);
        assert_eq!(t.pieces[1].gates.len(), 2, "a wait right after a wait joins it");
        assert_eq!(t.pieces[1].landing, vec![Landing::Timestamp { address: 0x400, system: false }]);
    }
}
