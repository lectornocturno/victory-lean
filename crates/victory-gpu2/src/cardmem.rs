//! Card memory against the system's budget for it (Wave C, C2 part a).
//!
//! The system gives this process a budget of the card's own memory
//! (`IDXGIAdapter3::QueryVideoMemoryInfo`, the local segment: on this machine
//! ~10.3-10.5 of the card's 12.28 GB, the desktop holding the rest). Past it
//! the system moves our memory into the PC's, which costs every frame. The
//! new core asked nothing of it before C2: textures had a fixed room (7 GiB)
//! and budget (5,000 MB) whatever the card had left, and at the house with
//! texture views on the card filled (digest 35).
//!
//! What this gives:
//! - [`sample`]: the budget and our use as the system counts them, at most
//!   250 ms old (the budget line refreshes it each second, and the texture
//!   policy when it looks).
//! - [`texture_lines`] (pure): the texture budget and room that follow it.
//!   Textures share the card with everything else of ours (the mirror, the
//!   compare, the ring, heaps, lists): whatever those take now is left out,
//!   and textures get the rest up to [`LINE_PERCENT`] of the budget (the
//!   policy's line: idle filled textures go least recently used first near
//!   it) and [`ROOM_PERCENT`] (the room: past it a filled texture is
//!   refused). The old core held its textures to nine tenths of the same
//!   budget (`victory-gpu` `resource::room`).
//!
//! The budget line carries `card_budget_mb`, `card_used_mb` (both gauges, as
//! the system counts them), and with `texture_card_mb` the texture side
//! (`texture_remakes` a frame, `texture_refused`).

/// The texture policy's line, in percent of the system's budget for the
/// process: what the whole process may use before idle filled textures are
/// let go (the policy's tiers start at 88 % of the texture budget this
/// gives, so the process sits at about 90 % of the system's budget or
/// under). The old core's `ROOM_PERCENT` (90).
pub const LINE_PERCENT: u64 = 90;
/// The room, in percent of the system's budget: past it a filled texture is
/// refused (its views stay empty until room comes free). A written texture
/// is made all the same (said).
pub const ROOM_PERCENT: u64 = 95;
/// The least texture budget and room [`texture_lines`] gives, however full
/// the card is with other memory of ours (a budget of 0 would read as "no
/// budget" to the policy).
pub const FLOOR: u64 = 512 << 20;

/// (texture budget, texture room) in bytes, for the system's `budget` for
/// the process, our card memory `used` as the system counts it, and the
/// card bytes our host textures take (`textures`, inside `used`): what is
/// not textures stays where it is, textures get the rest up to
/// [`LINE_PERCENT`] and [`ROOM_PERCENT`] of the budget.
pub fn texture_lines(budget: u64, used: u64, textures: u64) -> (u64, u64) {
    let others = used.saturating_sub(textures);
    let line = (budget / 100 * LINE_PERCENT).saturating_sub(others).max(FLOOR);
    let room = (budget / 100 * ROOM_PERCENT).saturating_sub(others).max(FLOOR);
    (line, room.max(line))
}

/// The system's view of our card memory, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// The budget the system gives the process in the card's own memory.
    pub budget: u64,
    /// What the process uses of it.
    pub used: u64,
    /// Our host textures' card bytes when the system answered (C8: what is
    /// not textures is `used` less this).
    pub textures: u64,
}

#[cfg(windows)]
pub use host::{refresh, sample};

#[cfg(not(windows))]
pub fn sample() -> Option<Sample> {
    None
}

#[cfg(not(windows))]
pub fn refresh() -> Option<Sample> {
    None
}

#[cfg(windows)]
mod host {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Graphics::Dxgi::*;

    use super::Sample;
    use crate::budget::{self, Counter};

    struct Adapter(IDXGIAdapter3);
    // SAFETY: DXGI adapters are free-threaded; queried under a lock.
    unsafe impl Send for Adapter {}

    /// The adapter of the card side's device (once the card side is made:
    /// asking earlier would make the host device here).
    static ADAPTER: Mutex<Option<Option<Adapter>>> = Mutex::new(None);
    /// The last sample (0: none yet) and when it was taken.
    static BUDGET: AtomicU64 = AtomicU64::new(0);
    static USED: AtomicU64 = AtomicU64::new(0);
    /// The last sample whole (C8 review: its parts read together).
    static LAST: Mutex<Option<Sample>> = Mutex::new(None);
    static AT_MS: AtomicU64 = AtomicU64::new(0);

    fn now_ms() -> u64 {
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1
    }

    /// Asks the system now (and keeps the answer for [`sample`]). None: no
    /// card side yet, or the system does not answer (said once).
    pub fn refresh() -> Option<Sample> {
        let card = crate::memory::card::card()?;
        let mut a = ADAPTER.lock().unwrap_or_else(|e| e.into_inner());
        let adapter = a.get_or_insert_with(|| {
            // SAFETY: plain DXGI queries.
            let found = unsafe {
                CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                    .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter3>(card.device().GetAdapterLuid()))
            };
            match found {
                Ok(adapter) => Some(Adapter(adapter)),
                Err(e) => {
                    tracing::error!(error = %e, "card memory: no adapter to ask for the card's budget: textures keep the fixed room and budget");
                    None
                }
            }
        });
        // Asked or not, not again for 250 ms (a system that does not answer
        // is not asked at every texture made).
        AT_MS.store(now_ms(), Relaxed);
        let adapter = adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: a plain query into our structure.
        if let Err(e) = unsafe { adapter.0.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own) } {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::error!(error = %e, "card memory: the system does not answer for the card's budget"));
            return None;
        }
        if own.Budget == 0 {
            return None;
        }
        let textures = budget::total(Counter::TextureCardBytes);
        let before = BUDGET.swap(own.Budget, Relaxed);
        USED.store(own.CurrentUsage, Relaxed);
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Sample { budget: own.Budget, used: own.CurrentUsage, textures });
        budget::set(Counter::CardBudgetBytes, own.Budget);
        budget::set(Counter::CardUsedBytes, own.CurrentUsage);
        if before == 0 {
            tracing::info!(target: "memory", budget_mb = own.Budget >> 20, used_mb = own.CurrentUsage >> 20, "card memory: the system's budget for this process (textures follow it)");
        } else if before.abs_diff(own.Budget) >= 256 << 20 {
            tracing::info!(target: "memory", from_mb = before >> 20, to_mb = own.Budget >> 20, used_mb = own.CurrentUsage >> 20, "card memory: the system changed its budget for this process");
        }
        Some(Sample { budget: own.Budget, used: own.CurrentUsage, textures })
    }

    /// The last answer, asked again when it is 250 ms old or more (by one
    /// caller at a time; the others take the last one).
    pub fn sample() -> Option<Sample> {
        static ASKING: Mutex<()> = Mutex::new(());
        let at = AT_MS.load(Relaxed);
        if (at == 0 || now_ms().saturating_sub(at) >= 250)
            && let Ok(_g) = ASKING.try_lock()
        {
            return refresh().or_else(last);
        }
        last()
    }

    fn last() -> Option<Sample> {
        *LAST.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    #[test]
    fn textures_get_what_the_rest_leaves_up_to_the_line() {
        // Budget 10,400 MB; 6,000 MB in use of which 2,000 are textures:
        // others 4,000. Line 90 % = 9,360 -> textures 5,360; room 95 % =
        // 9,880 -> 5,880.
        let (line, room) = texture_lines(10_400 * MB, 6_000 * MB, 2_000 * MB);
        assert_eq!(line, 10_400 * MB / 100 * 90 - 4_000 * MB);
        assert_eq!(room, 10_400 * MB / 100 * 95 - 4_000 * MB);
        // The texture bytes do not move the lines: only the rest does.
        assert_eq!(texture_lines(10_400 * MB, 9_000 * MB, 5_000 * MB), (line, room));
    }

    #[test]
    fn a_full_card_leaves_the_floor_never_zero() {
        // Others past the budget: the floor, not 0 (0 is "no budget").
        assert_eq!(texture_lines(10_000 * MB, 12_000 * MB, 100 * MB), (FLOOR, FLOOR));
        // Use below the texture count (accounting skew): no underflow.
        let (line, room) = texture_lines(10_000 * MB, 1_000 * MB, 3_000 * MB);
        assert_eq!((line, room), (9_000 * MB, 9_500 * MB));
    }

    #[test]
    fn the_room_is_never_below_the_line() {
        for others in [0u64, 4_000, 8_800, 9_400, 9_600, 20_000] {
            let (line, room) = texture_lines(10_000 * MB, others * MB, 0);
            assert!(room >= line, "others {others}: line {line} room {room}");
        }
    }
}
