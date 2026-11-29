//! `victory tcompare`: two player outputs (or a capture's `reference/`)
//! compared present by present and checksum by checksum; the logic is in
//! `victory-bench`.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Args;
use victory_bench::compare;

#[derive(Args)]
pub(crate) struct Tcompare {
    /// A play's output folder (or a capture's `reference/`).
    a: Option<PathBuf>,
    /// The folder to compare it with.
    b: Option<PathBuf>,
    /// PSNR floor in dB: a present passes when equal or at least this
    /// close (default: exact).
    #[arg(long, conflicts_with = "floor_from")]
    floor: Option<f64>,
    /// Two plays of one capture: the floor is their lowest PSNR minus a
    /// 1 dB margin (the comparison's own floor).
    #[arg(long, num_args = 2, value_names = ["C", "D"])]
    floor_from: Option<Vec<PathBuf>>,
    /// Write the `--floor-from` floor to `<CAPTURE>/floor.txt` (tbench
    /// reads it).
    #[arg(long, requires = "floor_from", value_name = "CAPTURE")]
    set_floor: Option<PathBuf>,
}

pub(crate) fn run(options: Tcompare) -> Result<()> {
    let mut floor = options.floor.unwrap_or(f64::INFINITY);
    if let Some(from) = &options.floor_from {
        let (min, own) = compare::own_floor(&from[0], &from[1])?;
        println!(
            "own floor: lowest PSNR {} dB - {} dB margin = {} dB",
            compare::db(min),
            compare::FLOOR_MARGIN_DB,
            compare::db(own)
        );
        floor = own;
        if let Some(capture) = &options.set_floor {
            let note = format!("from two plays: {} and {}", from[0].display(), from[1].display());
            compare::write_floor(capture, own, &note)?;
            println!("written: {}", compare::floor_file(capture).display());
        }
    }
    let (a, b) = match (&options.a, &options.b) {
        (Some(a), Some(b)) => (a, b),
        (None, None) if options.floor_from.is_some() => return Ok(()),
        _ => bail!("give two folders to compare (or only --floor-from)"),
    };
    let cmp = compare::compare_dirs(a, b)?;
    print!("{}", cmp.report(floor));
    if !cmp.pass(floor) {
        std::process::exit(1);
    }
    Ok(())
}
