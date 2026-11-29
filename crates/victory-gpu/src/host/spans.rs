//! What is left of the card's own stamps around submissions: off, every call
//! does nothing. LEAN-SWEEP: the caller in another module is inlined by a
//! later pass.

/// LEAN-SWEEP
pub(crate) fn viewport(_width: u32, _height: u32) {}
