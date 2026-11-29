//! What is left of levels on demand (host copies of title textures that
//! took the card's memory level by level: a switch, off in every play
//! build): the counters and names other modules still use. LEAN-SWEEP: a
//! later pass removes them with their callers.

use std::sync::atomic::AtomicU64;

/// Since the start, or now: such textures alive; the bytes all their
/// levels would take; the bytes of the tiles given to them; the bytes of
/// the pool's heaps; such textures made in all; levels given; calls of
/// `UpdateTileMappings`; their microseconds; heaps given back to the card;
/// uploads that left a held level without tiles; uploads recorded again
/// for such a level (still counted by the texture pass's room path).
pub(crate) static STATS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

/// A host copy made without memory of its own: never made now. LEAN-SWEEP
pub(crate) enum Tiled {}

/// The log line of levels on demand: nothing was ever made. LEAN-SWEEP
pub(crate) fn status() {}
