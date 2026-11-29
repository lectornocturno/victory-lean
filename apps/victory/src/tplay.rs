//! `victory tplay`: a title-side capture played through the core. So far
//! only `--dry`: every record read, every call that cannot be read named,
//! per-frame call counts.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Args;

#[derive(Args)]
pub(crate) struct Tplay {
    /// The folder given as VICTORY_TCAPTURE, or its `calls.bin`.
    capture: PathBuf,
    /// Only read the capture; nothing is played.
    #[arg(long)]
    dry: bool,
}

pub(crate) fn run(options: Tplay) -> Result<()> {
    if !options.dry {
        bail!("only `--dry` is written so far (milestone 1)");
    }
    let dry = victory_hle::tcapture::read::dry(&options.capture).map_err(anyhow::Error::msg)?;
    print!("{}", dry.text);
    if dry.unread > 0 {
        bail!("{} calls could not be read", dry.unread);
    }
    Ok(())
}
