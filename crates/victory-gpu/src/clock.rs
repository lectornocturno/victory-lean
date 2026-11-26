//! A cheap clock for timers on hot paths: [`Instant`], a drop-in for
//! `std::time::Instant` (`now`, `elapsed`, `duration_since`, `-`).
//!
//! Under this Wine `std::time::Instant::now()` goes through ntdll's system
//! call entry (`QueryPerformanceCounter`, no TSC page): about 57 ns, against
//! 7 ns for the processor's own cycle counter (`rdtsc`). On our own line the
//! submit thread read it some 220,000 times a frame for its timers (12 ms a
//! frame).
//!
//! [`Instant::now`] reads the cycle counter while [`cheap`] says so, and the
//! performance counter (what std reads) otherwise. Each instant remembers
//! which counter it read and its `elapsed` reads the same one, so a timer
//! that spans a change of [`cheap`] is still right. The cycle counter is
//! used only if the processor says it runs at one rate on every core and in
//! every power state (invariant TSC), and only once it has been calibrated
//! against the performance counter, once, half a second after the clock was
//! first read ([`start`]); until then every read is the performance counter.
//!
//! To adopt it: `crate::clock::Instant` in place of `std::time::Instant`
//! at a timer, nothing else. Whose switch turns it on is decided in
//! [`cheap`] alone.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

/// The high bit of an [`Instant`]: it holds cycle-counter ticks (else
/// performance-counter ticks).
const TSC: u64 = 1 << 63;

/// A moment, as one of two counters' ticks (see the module's text).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Instant(u64);

impl Instant {
    /// Now: the cycle counter if [`cheap`] says so and it is calibrated,
    /// else the performance counter.
    #[inline]
    pub(crate) fn now() -> Instant {
        if cheap()
            && let Some(t) = tsc_now()
        {
            return Instant(t | TSC);
        }
        Instant(qpc())
    }

    /// The time since this instant, read on the counter it was read on.
    #[inline]
    pub(crate) fn elapsed(&self) -> Duration {
        if self.0 & TSC != 0 {
            let ticks = rdtsc().saturating_sub(self.0 & !TSC);
            Duration::from_nanos(tsc_ns(ticks))
        } else {
            Duration::from_nanos(qpc_ns(qpc().saturating_sub(self.0)))
        }
    }

    /// The time from `earlier` to this instant (zero if `earlier` is later).
    pub(crate) fn duration_since(&self, earlier: Instant) -> Duration {
        let (a, b) = (earlier.0, self.0);
        let ns = match (a & TSC != 0, b & TSC != 0) {
            (true, true) => tsc_ns((b & !TSC).saturating_sub(a & !TSC)),
            (false, false) => qpc_ns(b.saturating_sub(a)),
            // One of each (the switch changed in between): both as time
            // since the clock's start.
            _ => since_base_ns(b).saturating_sub(since_base_ns(a)),
        };
        Duration::from_nanos(ns)
    }
}

impl std::ops::Sub for Instant {
    type Output = Duration;
    fn sub(self, earlier: Instant) -> Duration {
        self.duration_since(earlier)
    }
}

/// Whether [`Instant::now`] reads the cycle counter now. The one place
/// that decides: in the ON phases of `VICTORY_SUBMIT_TRIM` (`crate::trim`).
#[inline]
pub(crate) fn cheap() -> bool {
    crate::trim::on()
}

/// The time since the clock's start ([`start`]), on the cycle counter
/// whenever it is calibrated, whatever [`cheap`] says: for callers that
/// count seconds (`crate::alt`) and asked for it themselves.
pub(crate) fn since_start() -> Duration {
    let base = base();
    let ns = match tsc_now() {
        Some(t) => tsc_ns(t.saturating_sub(base.tsc0)),
        None => qpc_ns(qpc().saturating_sub(base.qpc0)),
    };
    Duration::from_nanos(ns)
}

/// Takes the clock's start (both counters, one after the other), if not
/// taken yet: the calibration is made half a second later.
pub(crate) fn start() {
    base();
}

/// Both counters at the clock's start, and the performance counter's rate.
struct Base {
    qpc0: u64,
    tsc0: u64,
    freq: u64,
}

fn base() -> &'static Base {
    static BASE: OnceLock<Base> = OnceLock::new();
    BASE.get_or_init(|| {
        if !invariant_tsc() {
            MULT.store(NEVER, Relaxed);
            tracing::info!("cheap clock: the processor has no invariant cycle counter; timers read the performance counter");
        }
        Base { qpc0: qpc(), tsc0: rdtsc(), freq: qpc_freq() }
    })
}

/// Nanoseconds per cycle-counter tick, 32.32 fixed point; 0 not calibrated
/// yet, [`NEVER`] if the counter is not to be used.
static MULT: AtomicU64 = AtomicU64::new(0);
const NEVER: u64 = u64::MAX;

/// The cycle counter now, if it may be used (calibrating it first, once, if
/// half a second has passed since the start).
#[inline]
fn tsc_now() -> Option<u64> {
    match MULT.load(Relaxed) {
        0 => {
            calibrate();
            match MULT.load(Relaxed) {
                0 | NEVER => None,
                _ => Some(rdtsc()),
            }
        }
        NEVER => None,
        _ => Some(rdtsc()),
    }
}

#[cold]
fn calibrate() {
    let b = base();
    let q = qpc();
    let t = rdtsc();
    let dq = q.saturating_sub(b.qpc0);
    let dt = t.saturating_sub(b.tsc0);
    if dq < b.freq / 2 || dt == 0 {
        return;
    }
    let ns = u128::from(dq) * 1_000_000_000 / u128::from(b.freq.max(1));
    let mult = ((ns << 32) / u128::from(dt)).min(u128::from(NEVER - 1)).max(1) as u64;
    if MULT.compare_exchange(0, mult, Relaxed, Relaxed).is_ok() {
        tracing::info!(
            "cheap clock calibrated: cycle counter at {:.4} GHz over {:.2} s; timers read it while the switch says so",
            dt as f64 / ns as f64,
            ns as f64 / 1e9
        );
    }
}

#[inline]
fn tsc_ns(ticks: u64) -> u64 {
    let m = MULT.load(Relaxed);
    if m == 0 || m == NEVER {
        return 0;
    }
    ((u128::from(ticks) * u128::from(m)) >> 32) as u64
}

#[inline]
fn qpc_ns(ticks: u64) -> u64 {
    (u128::from(ticks) * 1_000_000_000 / u128::from(base().freq.max(1))) as u64
}

/// An instant's raw value as nanoseconds since the clock's start.
fn since_base_ns(v: u64) -> u64 {
    let b = base();
    if v & TSC != 0 {
        tsc_ns((v & !TSC).saturating_sub(b.tsc0))
    } else {
        qpc_ns(v.saturating_sub(b.qpc0))
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn rdtsc() -> u64 {
    // SAFETY: reads the time-stamp counter; no memory is touched.
    unsafe { core::arch::x86_64::_rdtsc() & !TSC }
}

#[cfg(not(target_arch = "x86_64"))]
fn rdtsc() -> u64 {
    0
}

/// Whether the cycle counter runs at one rate in every state (CPUID
/// 0x8000_0007, EDX bit 8).
#[cfg(target_arch = "x86_64")]
fn invariant_tsc() -> bool {
    use core::arch::x86_64::__cpuid;
    // (CPUID is always there on x86-64; the leaf is checked against the maximum.)
    let max = __cpuid(0x8000_0000).eax;
    max >= 0x8000_0007 && __cpuid(0x8000_0007).edx & (1 << 8) != 0
}

#[cfg(not(target_arch = "x86_64"))]
fn invariant_tsc() -> bool {
    false
}

#[cfg(windows)]
#[inline]
fn qpc() -> u64 {
    let mut count = 0i64;
    // SAFETY: a valid out pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count) };
    count as u64
}

#[cfg(windows)]
fn qpc_freq() -> u64 {
    let mut freq = 0i64;
    // SAFETY: a valid out pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut freq) };
    freq.max(1) as u64
}

#[cfg(not(windows))]
fn qpc() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

#[cfg(not(windows))]
fn qpc_freq() -> u64 {
    1_000_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_grows_and_mixed_sources_agree() {
        let a = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        let b = Instant::now();
        assert!(b.duration_since(a) >= Duration::from_millis(4));
        assert!(a.elapsed() >= b.duration_since(a));
        assert_eq!(a.duration_since(b), Duration::ZERO);
    }
}
