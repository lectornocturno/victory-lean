//! Dispatch marks (2.8e, diagnostics builds only, `VICTORY_MARKS=1`): names
//! the dispatch the card is stuck in. Around every translated dispatch the
//! host list writes two words into a CPU-readable buffer: "started" (the id
//! of the dispatch, written after every shader before it finished) and
//! "finished" (written after the dispatch finished). Each write sits between
//! two transitions of the mark buffer (UAV -> COPY_DEST -> UAV), which
//! vkd3d-proton turns into global barriers from shader stages to transfer and
//! back: a mark waits for every dispatch before it, and the dispatch after
//! it waits for the mark. This serializes the marked lists (diagnosis only).
//!
//! The card-stuck report ([`crate::line::landing`]) reads the two words: if
//! "started" is ahead of "finished", the dispatch with that id is the one
//! running. Each id is kept with its recording, place and program.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

struct Marks {
    buffer: ID3D12Resource,
    gpu: u64,
    cpu: *const u32,
}

// SAFETY: D3D12 objects are free-threaded; `cpu` is a persistent mapping
// read with volatile loads only.
unsafe impl Send for Marks {}
unsafe impl Sync for Marks {}

static MARKS: OnceLock<Option<Marks>> = OnceLock::new();
static NEXT: AtomicU32 = AtomicU32::new(1);
/// What each id names: (id, recording, dispatch number in it, program, groups).
const KEPT: usize = 1 << 16;
static NAMES: Mutex<Vec<(u32, u64, u32, String, [u32; 3])>> = Mutex::new(Vec::new());

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_MARKS").is_ok_and(|v| v == "1"))
}

fn marks(device: &ID3D12Device) -> Option<&'static Marks> {
    MARKS
        .get_or_init(|| {
            let props = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 65_536,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: valid descriptions; the out pointer is ours.
            if let Err(e) = unsafe {
                device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, None, &mut made)
            } {
                tracing::error!(%e, "marks: no mark buffer");
                return None;
            }
            let buffer = made?;
            let mut cpu = std::ptr::null_mut();
            // SAFETY: a buffer on a CPU-readable heap, mapped once for good.
            if unsafe { buffer.Map(0, None, Some(&mut cpu)) }.is_err() || cpu.is_null() {
                tracing::error!("marks: the mark buffer does not map");
                return None;
            }
            // SAFETY: as above.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            tracing::warn!("marks: on (VICTORY_MARKS=1): every translated dispatch is marked and serialized (diagnosis)");
            Some(Marks { buffer, gpu, cpu: cpu as *const u32 })
        })
        .as_ref()
}

fn barrier(res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed interface pointer, alive (static) while the barrier is recorded.
                pResource: unsafe { std::mem::transmute_copy(res) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn write(l: &ID3D12GraphicsCommandList, m: &Marks, word: u64, value: u32) {
    let Ok(l2) = l.cast::<ID3D12GraphicsCommandList2>() else { return };
    let to = [barrier(&m.buffer, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST)];
    let back = [barrier(&m.buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)];
    let p = [D3D12_WRITEBUFFERIMMEDIATE_PARAMETER { Dest: m.gpu + word * 4, Value: value }];
    // SAFETY: an open list; the mark buffer lives for good.
    unsafe {
        l.ResourceBarrier(&to);
        l2.WriteBufferImmediate(1, p.as_ptr(), None);
        l.ResourceBarrier(&back);
    }
}

/// Before a dispatch: its id (0 when marks are off), "started" written.
pub(crate) fn before(device: &ID3D12Device, l: &ID3D12GraphicsCommandList, recording: u64, index: u32, program: &str, groups: [u32; 3]) -> u32 {
    if !on() {
        return 0;
    }
    let Some(m) = marks(device) else { return 0 };
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    {
        let mut n = NAMES.lock().unwrap_or_else(|e| e.into_inner());
        let entry = (id, recording, index, program.to_owned(), groups);
        let at = id as usize % KEPT;
        if n.len() <= at {
            n.resize(at + 1, (0, 0, 0, String::new(), [0; 3]));
        }
        n[at] = entry;
    }
    write(l, m, 0, id);
    id
}

/// After that dispatch: "finished" written.
pub(crate) fn after(l: &ID3D12GraphicsCommandList, id: u32) {
    if id == 0 {
        return;
    }
    let Some(Some(m)) = MARKS.get() else { return };
    write(l, m, 1, id);
}

/// For the card-stuck report: the two words and what they name (None when
/// marks are off). Takes the names' lock only if it is free.
pub(crate) fn report() -> Option<String> {
    let Some(Some(m)) = MARKS.get() else { return None };
    // SAFETY: the persistent mapping, two words.
    let (started, finished) = unsafe { (std::ptr::read_volatile(m.cpu), std::ptr::read_volatile(m.cpu.add(1))) };
    let name = |id: u32| -> String {
        let Ok(n) = NAMES.try_lock() else { return "(names busy)".into() };
        match n.get(id as usize % KEPT) {
            Some((at, rec, i, p, g)) if *at == id => format!("recording {rec} dispatch #{i} program {p} groups {},{},{}", g[0], g[1], g[2]),
            _ => "? (no longer kept)".into(),
        }
    };
    Some(format!(
        "started={started} [{}] finished={finished} [{}] marks_made={} {}",
        name(started),
        name(finished),
        NEXT.load(Ordering::Relaxed) - 1,
        if started != finished { "=> the started dispatch has not finished" } else { "=> no marked dispatch is running" }
    ))
}
