//! Fences: a 64-bit value the title reads at the fence's address, and the
//! events waiting for it. A fence moves when the title signals it from the
//! CPU, or when landing sets it after the card ran what came before a
//! queue's signal (`landing`), never at submission (telling a fence at
//! submission while the card still runs faults the card, digest section 1).
//!
//! Title waits: an event handed to `SetEventOnCompletion` is set by
//! whoever moves the fence; a null event blocks the caller until the value
//! is reached. Blocking waits count into `budget::Counter::TitleWaitNs` the
//! time they waited **beyond card completion**: from the later of the
//! wait's start and the moment landing saw the card finish the work that
//! set the fence, to the wake. (Waits on events happen in the title's own
//! code and are not seen here; landing sets an event within microseconds of
//! seeing the card finish.)
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::budget::{self, Counter};
use crate::families::{FencePrefix, child};
use crate::object::{self, FENCE as K_FENCE, HRESULT, Iid, OLD, Object, PAGEABLE_IIDS, S_OK, Table, This, guid};

const FENCE_IIDS: [Iid; 5] = [
    guid(0x0a753dcf, 0xc4d8, 0x4b91, [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76]),
    // ID3D12Fence1.
    guid(0x433685fe, 0xe22b, 0x4ca0, [0xa8, 0xdb, 0xb5, 0xb4, 0xf4, 0xdd, 0x0e, 0x4a]),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The fence table: IUnknown 3, object 4, device child 1, fence 3, fence1 1,
/// and the console's `GetGPUAddressX` (12). Slots 8 and 12 return values.
pub(crate) static FENCE: Table<24> = {
    let mut f = child::<K_FENCE, OLD, 24>();
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[8] = completed_value as *const (); // 0x40
    f[9] = set_event_on_completion as *const (); // 0x48
    f[10] = signal as *const (); // 0x50
    f[11] = creation_flags as *const (); // 0x58
    f[12] = gpu_address as *const (); // 0x60
    Table(f)
};

#[derive(Clone, Copy)]
struct Waiter {
    wanted: u64,
    event: usize,
    asked: u64,
    told: bool,
}

#[repr(C)]
struct Fence {
    prefix: FencePrefix,
    /// Events to set once the value reaches theirs (handles as integers),
    /// when they were asked for ([`super::now_ns`]) and whether [`watch`]
    /// reported them.
    waiters: Mutex<Vec<Waiter>>,
    /// When landing last saw the card finish the work that set this fence
    /// ([`super::now_ns`]; 0: set by the CPU, not by the card).
    card_done: AtomicU64,
    /// `GetCompletedValue` calls since [`watch`] last looked, and the value
    /// then.
    polls: AtomicU64,
    polled_value: AtomicU64,
}

fn fence<'a>(this: This) -> &'a Fence {
    // SAFETY: called with our fences only.
    unsafe { &*this.cast::<Fence>() }
}

/// Fences by the address of their value, for bottom-of-pipe stores into a
/// fence (which must set its events as a signal does).
static BY_ADDRESS: Mutex<Option<HashMap<u64, usize>>> = Mutex::new(None);

fn by_address() -> std::sync::MutexGuard<'static, Option<HashMap<u64, usize>>> {
    BY_ADDRESS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device method `CreateFence(initial, flags, iid, out)`.
pub(crate) extern "system" fn create(_: This, initial: u64, flags: u32, iid: *const Iid, out: *mut This) -> HRESULT {
    let f = Box::new(Fence {
        prefix: FencePrefix { object: Object::new(&FENCE), value: AtomicU64::new(initial), flags },
        waiters: Mutex::new(Vec::new()),
        card_done: AtomicU64::new(0),
        polls: AtomicU64::new(0),
        polled_value: AtomicU64::new(initial),
    });
    let address = (&raw const f.prefix.value) as u64;
    let at = &raw const *f as usize;
    let hr = object::hand_out(K_FENCE, f, iid, &FENCE_IIDS, out);
    if hr == S_OK && !out.is_null() {
        by_address().get_or_insert_with(HashMap::new).insert(address, at);
    }
    hr
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(K_FENCE, iid, object::is(iid, &FENCE_IIDS).then_some(this), out)
}
extern "system" fn release(this: This) -> u32 {
    let address = (&raw const fence(this).prefix.value) as u64;
    let mut map = by_address();
    let left = object::release_boxed::<Fence>(this);
    if left == 0
        && let Some(m) = map.as_mut()
    {
        m.remove(&address);
    }
    left
}

/// Whether the fence was last moved by our landing (the card's work behind
/// a signal, or a bottom-of-pipe store), not by the CPU's `Signal` (the 2.8j
/// census: what released a submission behind a wait).
pub(crate) fn set_by_card(this: This) -> bool {
    fence(this).card_done.load(Ordering::Relaxed) != 0
}

/// The fence's value now.
pub(crate) fn completed(this: This) -> u64 {
    fence(this).prefix.value.load(Ordering::Acquire)
}
extern "system" fn completed_value(this: This) -> u64 {
    fence(this).polls.fetch_add(1, Ordering::Relaxed);
    completed(this)
}
extern "system" fn creation_flags(this: This) -> u32 {
    fence(this).prefix.flags
}
/// Where the value lives (GPU addresses are CPU addresses).
extern "system" fn gpu_address(this: This) -> u64 {
    (&raw const fence(this).prefix.value) as u64
}

/// The CPU's `Signal`: the fence moves now, and the line may move with it.
extern "system" fn signal(this: This, value: u64) -> HRESULT {
    set(this, value, 0);
    super::order::wake();
    S_OK
}

fn set_event(event: usize) {
    #[cfg(windows)]
    // SAFETY: the title passed an event handle.
    unsafe {
        windows_sys::Win32::System::Threading::SetEvent(event as *mut c_void)
    };
    #[cfg(not(windows))]
    let _ = event;
}

/// Moves the fence to `value` and sets the events that waited for it;
/// `card_done` is when the card finished the work behind it (0: the CPU).
pub(crate) fn set(this: This, value: u64, card_done: u64) {
    let f = fence(this);
    let mut waiters = f.waiters.lock().unwrap_or_else(|e| e.into_inner());
    f.card_done.store(card_done, Ordering::Relaxed);
    f.prefix.value.store(value, Ordering::Release);
    let mut lag = 0u64;
    let mut now = None;
    waiters.retain(|w| {
        let reached = w.wanted <= value;
        if reached {
            set_event(w.event);
            // From the asking to the set: the most the title can have
            // waited on this event (its wait is in its own code, 2.8f).
            lag += now.get_or_insert_with(super::now_ns).saturating_sub(w.asked);
        }
        !reached
    });
    if lag != 0 {
        budget::add(Counter::EventLagNs, lag);
    }
    drop(waiters);
    wake_address((&raw const f.prefix.value).cast());
}

/// Wakes threads of the title's waiting on the memory at `at`.
pub(crate) fn wake_address(at: *const c_void) {
    #[cfg(windows)]
    // SAFETY: an address only.
    unsafe {
        windows_sys::Win32::System::Threading::WakeByAddressAll(at)
    };
    #[cfg(not(windows))]
    let _ = at;
}

/// A bottom-of-pipe store landed at `address`: if it is a fence's value,
/// the fence's events are set as by a signal.
pub(crate) fn stored(address: u64, card_done: u64) {
    let found = by_address().as_ref().and_then(|m| m.get(&address).copied());
    if let Some(at) = found {
        let this = at as This;
        set(this, completed(this), card_done);
    }
}

/// Reports events that have waited on a fence for over 2 s (once each);
/// called every second (`line::watch`).
pub(crate) fn watch() {
    let now = super::now_ns();
    let fences: Vec<usize> = by_address().as_ref().map(|m| m.values().copied().collect()).unwrap_or_default();
    for at in fences {
        let f = fence(at as This);
        // Polled hard while its value stands still: a title thread may be
        // spinning on it.
        let polls = f.polls.swap(0, Ordering::Relaxed);
        let value = f.prefix.value.load(Ordering::Acquire);
        if polls > 10_000 && f.polled_value.swap(value, Ordering::Relaxed) == value {
            tracing::warn!(fence = format_args!("{at:#x}"), polls, value, "a fence was polled over 10,000 times in a second without moving");
        } else {
            f.polled_value.store(value, Ordering::Relaxed);
        }
        let mut waiters = f.waiters.lock().unwrap_or_else(|e| e.into_inner());
        for w in waiters.iter_mut().filter(|w| !w.told && now - w.asked > STUCK.as_nanos() as u64) {
            w.told = true;
            budget::add(Counter::StuckWaits, 1);
            tracing::warn!(
                fence = format_args!("{at:#x}"),
                wanted = w.wanted,
                now = f.prefix.value.load(Ordering::Acquire),
                "a title event has waited on a fence for over 2 s"
            );
        }
    }
}

/// How long a blocking wait goes before it is reported as stuck.
const STUCK: Duration = Duration::from_secs(2);

extern "system" fn set_event_on_completion(this: This, value: u64, event: *mut c_void) -> HRESULT {
    let f = fence(this);
    {
        let mut waiters = f.waiters.lock().unwrap_or_else(|e| e.into_inner());
        if f.prefix.value.load(Ordering::Acquire) >= value {
            if !event.is_null() {
                set_event(event as usize);
            }
            return S_OK;
        }
        if !event.is_null() {
            waiters.push(Waiter { wanted: value, event: event as usize, asked: super::now_ns(), told: false });
            return S_OK;
        }
    }
    // A null event: block until the value is reached.
    let start = super::now_ns();
    let mut told = false;
    loop {
        let now = f.prefix.value.load(Ordering::Acquire);
        if now >= value {
            break;
        }
        wait_on(&f.prefix.value, now, 50);
        if !told && super::now_ns() - start > STUCK.as_nanos() as u64 {
            told = true;
            budget::add(Counter::StuckWaits, 1);
            tracing::warn!(fence = format_args!("{:#x}", this as usize), value, now, "a title thread waits on a fence for over 2 s");
        }
    }
    let end = super::now_ns();
    let from = start.max(f.card_done.load(Ordering::Relaxed));
    budget::add(Counter::TitleWaitNs, end.saturating_sub(from));
    S_OK
}

/// Waits until the value at `value` is no longer `seen`, or `ms` pass.
fn wait_on(value: &AtomicU64, seen: u64, ms: u32) {
    #[cfg(windows)]
    // SAFETY: waits on our own atomic until woken or timed out.
    unsafe {
        windows_sys::Win32::System::Threading::WaitOnAddress(
            (value as *const AtomicU64).cast(),
            (&raw const seen).cast(),
            size_of::<u64>(),
            ms,
        );
    }
    #[cfg(not(windows))]
    {
        let _ = (value, seen);
        std::thread::sleep(Duration::from_millis(u64::from(ms.min(1))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    #[test]
    fn signals_move_fences_and_wake_blocking_waits() {
        let mut f = std::ptr::null();
        assert_eq!(create(std::ptr::null(), 1, 0, &FENCE_IIDS[0], &mut f), S_OK);
        assert_eq!(slot::<extern "system" fn(This) -> u64>(f, 0x40)(f), 1);
        let at = slot::<extern "system" fn(This) -> u64>(f, 0x60)(f);
        // SAFETY: the fence's value.
        assert_eq!(unsafe { *(at as *const u64) }, 1);
        let fence_at = f as usize;
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            set(fence_at as This, 5, 0);
        });
        let wait = slot::<extern "system" fn(This, u64, *mut c_void) -> HRESULT>(f, 0x48);
        assert_eq!(wait(f, 5, std::ptr::null_mut()), S_OK);
        t.join().unwrap();
        assert_eq!(completed(f), 5);
        // A store into the fence's value is seen as a signal.
        // SAFETY: the fence's value.
        unsafe { (*(at as *const AtomicU64)).store(9, Ordering::Release) };
        stored(at, 0);
        assert_eq!(completed(f), 9);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(f, 0x10)(f), 0);
    }
}
