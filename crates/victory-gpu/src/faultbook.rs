//! What is left of the book of the title's write faults on guarded view
//! memory: never kept, every note does nothing. LEAN-SWEEP: the callers in
//! other modules are inlined by a later pass.
#![cfg(feature = "diagnostics")]

/// What a record is of.
#[derive(Clone, Copy)]
#[repr(u32)]
pub(crate) enum What {
    Fault = 1,
    Taken = 2,
    Known = 3,
    Asked = 4,
    Ours = 5,
    Alias = 6,
    Open = 7,
    Site = 9,
    Stored = 10,
}

/// LEAN-SWEEP
pub(crate) fn note(_what: What, _a: usize, _b: usize, _c: u64) {}
