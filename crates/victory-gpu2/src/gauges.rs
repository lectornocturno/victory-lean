//! Gauges of what fills, wraps or runs out over a long run (session 2.8c,
//! the card hang): one `gauges:` line a second beside the budget line.
//! Each source adds `name value` pairs through [`Gauge`] atomics or a
//! callback registered at start; nothing here takes a lock the hot paths
//! take.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// One gauge: a value, its total or its peak.
pub struct Gauge(pub &'static str, pub AtomicU64);

impl Gauge {
    pub const fn new(name: &'static str) -> Self {
        Self(name, AtomicU64::new(0))
    }
    #[inline]
    pub fn add(&self, n: u64) {
        self.1.fetch_add(n, Relaxed);
    }
    #[inline]
    pub fn set(&self, n: u64) {
        self.1.store(n, Relaxed);
    }
    #[inline]
    pub fn max(&self, n: u64) {
        self.1.fetch_max(n, Relaxed);
    }
    pub fn get(&self) -> u64 {
        self.1.load(Relaxed)
    }
}

/// `AllocateUploadX` (memory/upload.rs and the stand-in).
pub static UPLOAD_CALLS: Gauge = Gauge::new("upload_calls");
pub static UPLOAD_BYTES: Gauge = Gauge::new("upload_bytes");
pub static UPLOAD_PAD: Gauge = Gauge::new("upload_pad");
pub static UPLOAD_WRAPS: Gauge = Gauge::new("upload_wraps");
pub static UPLOAD_NEXT: Gauge = Gauge::new("upload_next");
pub static UPLOAD_MAX_ALIGN: Gauge = Gauge::new("upload_max_align");
pub static UPLOAD_MAX_BYTES: Gauge = Gauge::new("upload_max_bytes");
pub static UPLOAD_STANDIN: Gauge = Gauge::new("upload_standin");

static ALL: &[&Gauge] = &[
    &UPLOAD_CALLS,
    &UPLOAD_BYTES,
    &UPLOAD_PAD,
    &UPLOAD_WRAPS,
    &UPLOAD_NEXT,
    &UPLOAD_MAX_ALIGN,
    &UPLOAD_MAX_BYTES,
    &UPLOAD_STANDIN,
];

/// The line: every gauge's value (totals since the start, positions now).
pub fn line(frames: u64) -> String {
    use std::fmt::Write as _;
    let mut s = format!("gauges: frames {frames} |");
    for g in ALL {
        let _ = write!(s, " {} {}", g.0, g.get());
    }
    s
}
