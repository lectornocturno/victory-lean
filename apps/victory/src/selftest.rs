//! `victory selftest`: the mechanism proofs of the new core (crate `victory-proof`) on the host
//! stack. Synthetic programs only, no title data. Run through `scripts/p2/selftest.sh` (card lock,
//! memory fence, kernel log).

use anyhow::{Result, bail};
use clap::Args;

#[derive(Args)]
pub struct Selftest {
    /// Proofs to run: views, constants, copies, mirror (default: all).
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Mirror soak: rounds, a fresh mirror each.
    #[arg(long, default_value_t = 4)]
    soak_rounds: u32,
    /// Mirror soak: GiB of tiles bound per round.
    #[arg(long, default_value_t = 3)]
    soak_gib: u32,
    /// Mirror soak: tile-mapping calls per burst (16 regions each).
    #[arg(long, default_value_t = 64)]
    burst_calls: u32,
    /// Mirror: virtual size of the reserved buffer, GiB.
    #[arg(long, default_value_t = 64)]
    mirror_gib: u32,
    /// Mirror: skip the committed-regions soak.
    #[arg(long)]
    no_regions: bool,
    /// Read-cost repetitions.
    #[arg(long, default_value_t = 20)]
    reps: u32,
    /// Mirror: reserved-buffer sizes to try, GiB (above ~896 GiB the driver logs its refusal).
    #[arg(long, value_delimiter = ',', default_values_t = [256u32, 64, 16])]
    capacity: Vec<u32>,
}

pub fn run(a: Selftest) -> Result<()> {
    let o = victory_proof::Options {
        only: a.only,
        soak_rounds: a.soak_rounds,
        soak_gib: a.soak_gib,
        burst_calls: a.burst_calls,
        mirror_gib: a.mirror_gib,
        regions: !a.no_regions,
        reps: a.reps,
        capacity_gib: a.capacity,
    };
    let reports = victory_proof::run(&o);
    println!("== summary");
    for r in &reports {
        println!("{} {}", if r.pass { "PASS" } else { "FAIL" }, r.name);
    }
    if reports.iter().all(|r| r.pass) { Ok(()) } else { bail!("a proof failed") }
}
