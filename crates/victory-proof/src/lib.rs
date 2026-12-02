//! Mechanism proofs for the new graphics core (Phase 2, session 2.1), and the test bed the core keeps.
//!
//! Everything here is synthetic: hand-built GFX10 programs ([`isa`], [`program`]) translated by the
//! shader crate and run on the host D3D12 device (on this machine: Wine + vkd3d-proton on the
//! RTX 4070 Ti). No title data is read or written.
//!
//! Each proof returns a [`Report`]: pass/fail, the measurements behind it, and notes. The kernel
//! log (NVRM / Xid lines) is read by the wrapper (`scripts/p2/selftest.sh`), which brackets each
//! proof's process, because a Windows process under Wine cannot read it.
//!
//! Proofs:
//! - `mirror`: a reserved (tiled) buffer with 64 KiB tiles bound once from card heaps, against
//!   committed regions; a bind-churn soak (bursts like a world load, never rebound) and shader read
//!   cost on each.
//! - `constants`: a raw buffer view at a 16-byte offset read by a translated shader's scalar buffer
//!   loads; a constant-buffer view at +16 for the record.
//! - `views`: buffer views off their element (raw not on 16, structured not on its stride).
//! - `copies`: card-side buffer copies recorded at list position, in order with the dispatches that
//!   read them.
//! - `pcmem` (M2a, only when named): mirror tiles backed by heaps in PC memory beside card tiles.

#[cfg(windows)]
pub mod gpu;
pub mod isa;
pub mod program;
#[cfg(windows)]
mod proofs;

#[cfg(windows)]
pub use proofs::{Exit, Options, run};

/// What one proof found.
#[derive(Debug, Default)]
pub struct Report {
    pub name: &'static str,
    pub pass: bool,
    /// Measurements and checks, one per line (`key: value`).
    pub lines: Vec<String>,
}

impl Report {
    pub fn new(name: &'static str) -> Self {
        Report { name, pass: true, lines: Vec::new() }
    }

    /// Records a line.
    pub fn say(&mut self, line: impl Into<String>) {
        let line = line.into();
        println!("  [{}] {line}", self.name);
        self.lines.push(line);
    }

    /// Records a check; a failed one fails the proof.
    pub fn check(&mut self, what: &str, ok: bool, detail: impl std::fmt::Display) {
        self.say(format!("{} {what}: {detail}", if ok { "ok  " } else { "FAIL" }));
        self.pass &= ok;
    }
}
