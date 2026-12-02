//! `victory selftest`: the mechanism proofs of the new core (crate `victory-proof`) on the host
//! stack. Synthetic programs only, no title data. Run through `scripts/p2/selftest.sh` (card lock,
//! memory fence, kernel log).

use anyhow::{Result, bail};
use clap::Args;

#[derive(Args)]
pub struct Selftest {
    /// Proofs to run: views, constants, copies, mirror (default: all); session, spine, textures, heaps,
    /// pipelines, scatter, house, pcmem (PC-memory tiles under the mirror) run only when named.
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
    /// Session soak (`--only session`): minutes.
    #[arg(long, default_value_t = 12)]
    session_minutes: u32,
    /// Session soak: GiB of mirror tiles bound over the session.
    #[arg(long, default_value_t = 6)]
    session_gib: u32,
    /// Session soak: GiB of other committed card buffers.
    #[arg(long, default_value_t = 4)]
    ballast_gib: u32,
    /// Session soak: how the process ends (clean, live, kill).
    #[arg(long, default_value = "live")]
    exit: String,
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
        session_minutes: a.session_minutes,
        session_gib: a.session_gib,
        ballast_gib: a.ballast_gib,
        exit: match a.exit.as_str() {
            "clean" => victory_proof::Exit::Clean,
            "kill" => victory_proof::Exit::Kill,
            _ => victory_proof::Exit::Live,
        },
    };
    let reports = victory_proof::run(&o);
    println!("== summary");
    for r in &reports {
        println!("{} {}", if r.pass { "PASS" } else { "FAIL" }, r.name);
    }
    if reports.iter().all(|r| r.pass) { Ok(()) } else { bail!("a proof failed") }
}
