//! Diagnostics: the frame budget's card side (`VICTORY_BUDGET`, recorded with
//! the timeline, `crate::timeline`). While a capture runs, every host list
//! begun gets a timestamp at its start and one at its close, and counts what
//! it holds: draws, dispatches, indirect executions, copies, resolves,
//! clears, and the render and depth targets its draws went to (size, count,
//! format). Each submission notes its lists in order; the sends and fetches
//! of ours on the drawing queue are noted beside them. The capture writes it
//! all as a table (`<capture>.card.tsv`) for `scripts/gamelab/budget.py`.
//!
//! Without `VICTORY_BUDGET` every hook is one load of a flag; with it and no
//! capture running, one more.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

use super::{Host, HostList, host};

/// What a list does, counted.
#[derive(Clone, Copy)]
pub(crate) enum Op {
    Draw = 0,
    Dispatch = 1,
    IndirectDraw = 2,
    IndirectDispatch = 3,
    Copy = 4,
    Resolve = 5,
    Clear = 6,
}

const OPS: usize = 7;
/// Target sets kept per list (by draws, the first ones seen).
const TARGETS: usize = 6;
/// Lists stamped in one capture.
const SLOTS: usize = 32768;

/// Whether frame budget captures were asked for.
pub(crate) fn armed() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BUDGET").is_some_and(|v| !v.is_empty()))
}

static COUNTING: AtomicBool = AtomicBool::new(false);

/// Whether a capture is under way (lists count and are stamped).
#[inline(always)]
pub(crate) fn counting() -> bool {
    COUNTING.load(Ordering::Relaxed)
}

/// What one host list held, since it was begun.
#[derive(Default)]
pub(crate) struct Contents {
    counts: [AtomicU32; OPS],
    /// Its place among the capture's stamps, plus one (0: not stamped).
    slot: AtomicU32,
    /// Target sets ([`signature`]) and the draws that went to each.
    targets: Mutex<Vec<(u64, u32)>>,
}

/// A target set in one word: width, height, colour targets, a depth target,
/// the format (DXGI number) of the first colour target or else of the depth.
pub(crate) fn signature(width: u64, height: u32, colours: usize, depth: bool, format: u32) -> u64 {
    (width.min(0xffff)) | u64::from(height.min(0xffff)) << 16 | (colours.min(15) as u64) << 32 | u64::from(depth) << 36
        | u64::from(format.min(0xff)) << 40
}

/// The size of mip `mip` of `resource`, and its format.
pub(crate) fn size_of(resource: &ID3D12Resource, mip: u32) -> (u64, u32, u32) {
    // SAFETY: a plain query.
    let desc = unsafe { resource.GetDesc() };
    ((desc.Width >> mip).max(1), (desc.Height >> mip).max(1), desc.Format.0 as u32)
}

/// `list` did `op`.
#[inline(always)]
pub(crate) fn note(list: &HostList, op: Op) {
    if counting() {
        list.contents.counts[op as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// `list` drew to the targets `targets` ([`signature`]; 0: none known).
#[inline(always)]
pub(crate) fn draw(list: &HostList, op: Op, targets: u64) {
    if !counting() {
        return;
    }
    list.contents.counts[op as usize].fetch_add(1, Ordering::Relaxed);
    let mut sets = list.contents.targets.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(set) = sets.iter_mut().find(|s| s.0 == targets) {
        set.1 += 1;
    } else if sets.len() < TARGETS {
        sets.push((targets, 1));
    }
}

/// The stamps of the lists: a query heap and where its times are read.
struct Heap {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    data: usize,
    /// The card's ticks and the PC's counter at one moment.
    calibrated: (u64, u64),
}

// SAFETY: free-threaded objects, and a mapping read once the card is done.
unsafe impl Send for Heap {}
// SAFETY: as above.
unsafe impl Sync for Heap {}

static HEAP: OnceLock<Option<Heap>> = OnceLock::new();
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A list as a submission had it.
struct Listed {
    slot: u32,
    counts: [u32; OPS],
    targets: Vec<(u64, u32)>,
}

/// What went to the drawing queue while the capture ran.
enum Sent {
    /// A submission: the host fence's value behind it, the place of its
    /// timeline stamps, its lists in order, and the lists of ours in it
    /// (preludes, the compare after them).
    Submission { fence: u64, stamp: Option<usize>, lists: Vec<Listed>, preludes: u32, compare: bool },
    /// A list of ours sent alone: what, and the place of its stamps.
    Own { what: &'static str, stamp: Option<usize> },
}

static SENT: Mutex<Vec<Sent>> = Mutex::new(Vec::new());

/// A capture is about to begin: the stamps are made (once) and counting
/// starts, so that lists begun in the two frames before are counted whole.
pub(crate) fn ready() {
    if !armed() {
        return;
    }
    let Some(host) = host() else {
        return;
    };
    HEAP.get_or_init(|| match host.make_budget_heap() {
        Ok(heap) => Some(heap),
        Err(e) => {
            tracing::warn!(error = %e, "the frame budget is without the lists' card times");
            None
        }
    });
    restart();
    COUNTING.store(true, Ordering::SeqCst);
}

/// The capture ended: nothing more counts.
pub(crate) fn stop() {
    COUNTING.store(false, Ordering::SeqCst);
}

fn restart() {
    if let Some(Some(heap)) = HEAP.get() {
        // SAFETY: the mapping holds two tick counts per slot; the last
        // capture's lists ran long ago.
        unsafe { std::ptr::write_bytes(heap.data as *mut u8, 0, 16 * SLOTS) };
    }
    SENT.lock().unwrap_or_else(|e| e.into_inner()).clear();
    NEXT.store(0, Ordering::SeqCst);
}

/// `list` is begun (made, or reset), open.
pub(crate) fn begin(list: &HostList) {
    if !armed() {
        return;
    }
    let c = &list.contents;
    c.counts.iter().for_each(|n| n.store(0, Ordering::Relaxed));
    c.slot.store(0, Ordering::Relaxed);
    c.targets.lock().unwrap_or_else(|e| e.into_inner()).clear();
    if !counting() {
        return;
    }
    let Some(Some(heap)) = HEAP.get() else {
        return;
    };
    let at = NEXT.fetch_add(1, Ordering::Relaxed);
    if at >= SLOTS {
        return;
    }
    // SAFETY: an open list, our heap.
    unsafe { list.list.EndQuery(&heap.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * at as u32) };
    c.slot.store(at as u32 + 1, Ordering::Relaxed);
}

/// `list` is about to be closed.
pub(crate) fn close(list: &HostList) {
    if !armed() {
        return;
    }
    let slot = list.contents.slot.load(Ordering::Relaxed);
    let (Some(at), Some(Some(heap))) = (slot.checked_sub(1), HEAP.get()) else {
        return;
    };
    // SAFETY: an open list, our heap and read-back buffer.
    unsafe {
        list.list.EndQuery(&heap.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * at + 1);
        list.list.ResolveQueryData(&heap.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * at, 2, &heap.back, 16 * u64::from(at));
    }
}

/// A submission went to the card (see [`Sent::Submission`]).
pub(crate) fn submitted(fence: u64, stamp: Option<usize>, runs: &[&HostList], preludes: usize, compare: bool) {
    if !crate::timeline::on() || !armed() {
        return;
    }
    let lists = runs
        .iter()
        .map(|l| Listed {
            slot: l.contents.slot.load(Ordering::Relaxed),
            counts: std::array::from_fn(|i| l.contents.counts[i].load(Ordering::Relaxed)),
            targets: l.contents.targets.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        })
        .collect();
    SENT.lock().unwrap_or_else(|e| e.into_inner()).push(Sent::Submission {
        fence,
        stamp,
        lists,
        preludes: preludes as u32,
        compare,
    });
}

/// The timeline's stamps for a list of ours sent alone, if a capture runs.
pub(super) fn own_stamp() -> Option<usize> {
    if !armed() || !crate::timeline::on() {
        return None;
    }
    super::stamps::take()
}

/// A list of ours, `what`, went to the card alone with the stamps at `stamp`.
pub(super) fn own(what: &'static str, stamp: Option<usize>) {
    if armed() && crate::timeline::on() {
        SENT.lock().unwrap_or_else(|e| e.into_inner()).push(Sent::Own { what, stamp });
    }
}

/// The lists' times by slot, in ticks of the PC's counter (0: not run).
fn list_times(taken: usize) -> Vec<(u64, u64)> {
    let (Some(Some(heap)), Some(host)) = (HEAP.get(), host()) else {
        return Vec::new();
    };
    let (mut card, mut pc) = (0, 0);
    // SAFETY: plain queries; the mapping holds two tick counts per slot.
    let (frequency, back) = unsafe {
        if host.queue.GetClockCalibration(&mut card, &mut pc).is_err() {
            return Vec::new();
        }
        let frequency = host.queue.GetTimestampFrequency().unwrap_or(0);
        (frequency, std::slice::from_raw_parts(heap.data as *const u64, 2 * SLOTS))
    };
    if frequency == 0 {
        return Vec::new();
    }
    let (card0, pc0) = heap.calibrated;
    let rate = match card.saturating_sub(card0) {
        0 => crate::timeline::frequency() as f64 / frequency as f64,
        passed => pc.saturating_sub(pc0) as f64 / passed as f64,
    };
    let place = |ticks: u64| (pc0 as f64 + (ticks as f64 - card0 as f64) * rate) as u64;
    (0..taken.min(SLOTS))
        .map(|at| match (back[2 * at], back[2 * at + 1]) {
            (0, _) | (_, 0) => (0, 0),
            (from, to) => (place(from), place(to)),
        })
        .collect()
}

/// Writes the capture's card table to `file`: times in microseconds from
/// `origin` (ticks of the PC's counter, the timeline's first event), `stamps`
/// the timeline's submission times by place.
pub(crate) fn write(file: &std::path::Path, origin: u64, stamps: &[(u64, u64)]) {
    use std::fmt::Write as _;
    let frequency = crate::timeline::frequency() as f64;
    let us = |t: u64| if t == 0 { "-".to_string() } else { format!("{:.1}", (t as f64 - origin as f64) * 1e6 / frequency) };
    let times = list_times(NEXT.load(Ordering::SeqCst));
    let at = |stamp: Option<usize>| stamp.and_then(|s| stamps.get(s)).copied().unwrap_or((0, 0));
    let sent = std::mem::take(&mut *SENT.lock().unwrap_or_else(|e| e.into_inner()));
    let mut text = String::new();
    let _ = writeln!(
        text,
        "# victory frame budget, card side, v1. Times: microseconds on the timeline's clock.\n\
         # sub  fence start end lists preludes compare\n\
         # list fence order start end draws dispatches indirect_draws indirect_dispatches copies resolves clears targets\n\
         #      targets: <width>x<height>:c<colour targets>:d<depth 0/1>:f<format>=<draws>, comma separated\n\
         # own  what start end"
    );
    let (mut lists, mut stamped) = (0, 0);
    for s in &sent {
        match s {
            Sent::Submission { fence, stamp, lists: listed, preludes, compare } => {
                let (a, b) = at(*stamp);
                let _ = writeln!(text, "sub\t{fence}\t{}\t{}\t{}\t{preludes}\t{}", us(a), us(b), listed.len(), u8::from(*compare));
                for (order, l) in listed.iter().enumerate() {
                    lists += 1;
                    let (a, b) = (l.slot as usize).checked_sub(1).and_then(|s| times.get(s)).copied().unwrap_or((0, 0));
                    stamped += usize::from(a != 0);
                    let targets: Vec<String> = l
                        .targets
                        .iter()
                        .map(|&(t, n)| {
                            format!("{}x{}:c{}:d{}:f{}={n}", t & 0xffff, (t >> 16) & 0xffff, (t >> 32) & 0xf, (t >> 36) & 1, (t >> 40) & 0xff)
                        })
                        .collect();
                    let c = l.counts;
                    let _ = writeln!(
                        text,
                        "list\t{fence}\t{order}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        us(a),
                        us(b),
                        c[0],
                        c[1],
                        c[2],
                        c[3],
                        c[4],
                        c[5],
                        c[6],
                        if targets.is_empty() { "-".into() } else { targets.join(",") }
                    );
                }
            }
            Sent::Own { what, stamp } => {
                let (a, b) = at(*stamp);
                let _ = writeln!(text, "own\t{what}\t{}\t{}", us(a), us(b));
            }
        }
    }
    let _ = writeln!(text, "# lists {lists}, with card times {stamped}");
    match std::fs::write(file, text) {
        Ok(()) => tracing::info!(file = %file.display(), lists, stamped, "the frame budget's card table is written"),
        Err(e) => tracing::warn!(error = %e, file = %file.display(), "the frame budget's card table could not be written"),
    }
}

impl Host {
    fn make_budget_heap(&self) -> windows::core::Result<Heap> {
        let back = self.read_back_buffer(16 * SLOTS as u64).ok_or_else(windows::core::Error::empty)?;
        // SAFETY: plain object creation; a fresh mapping of that size.
        unsafe {
            let mut heap: Option<ID3D12QueryHeap> = None;
            self.device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: 2 * SLOTS as u32,
                    NodeMask: 0,
                },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data))?;
            std::ptr::write_bytes(data.cast::<u8>(), 0, 16 * SLOTS);
            let (mut card, mut pc) = (0, 0);
            self.queue.GetClockCalibration(&mut card, &mut pc)?;
            Ok(Heap {
                heap,
                back,
                data: data as usize,
                calibrated: (card, pc),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::signature;

    #[test]
    fn a_target_set_fits_one_word() {
        let s = signature(3840, 2160, 3, true, 10);
        assert_eq!((s & 0xffff, (s >> 16) & 0xffff, (s >> 32) & 0xf, (s >> 36) & 1, (s >> 40) & 0xff), (3840, 2160, 3, 1, 10));
    }
}
