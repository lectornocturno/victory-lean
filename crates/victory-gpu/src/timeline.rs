//! What is left of the diagnostics timeline: nothing is recorded. The span
//! calls stay where they are for now. LEAN-SWEEP: a later pass inlines them.

/// A span of ours: from where it is made until it is dropped.
pub struct Span;

impl Span {
    /// The span ends here and another begins.
    #[inline(always)]
    pub fn next(&mut self, _name: &'static str) {}

    /// The span ends here.
    #[inline(always)]
    pub fn end(self) {}
}

/// A span named `name`. LEAN-SWEEP
#[inline(always)]
pub fn span(_name: &'static str) -> Span {
    Span
}

/// The title's import `name` is bound to `address`, as it is. LEAN-SWEEP
#[cfg(all(windows, feature = "diagnostics"))]
pub fn import(_name: &str, address: usize) -> usize {
    address
}

/// A list call of the title's has returned. LEAN-SWEEP
#[cfg(all(windows, feature = "diagnostics"))]
#[inline(always)]
pub(crate) fn called(_took: std::time::Duration) {}
