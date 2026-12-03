//! The four mechanism proofs and what they share.

mod address;
mod compare;
mod constants;
mod copies;
mod footprints;
mod heaplimit;
mod heaps;
mod house;
mod indirect;
mod mirror;
mod overhead;
mod pcmem;
mod pipelines;
mod ringcopy;
mod scatter;
mod session;
mod spine;
mod textures;
mod views;

use std::time::Duration;

use windows::Win32::Graphics::Direct3D12::*;

use crate::Report;
pub use session::Exit;

use crate::gpu::{Gpu, Program, R, transition};

/// What to run.
#[derive(Debug, Clone)]
pub struct Options {
    /// Proof names (`mirror`, `constants`, `views`, `copies`, `spine`, `textures`, `heaps`, `pipelines`, `scatter`,
    /// `compare`, `house`, `ringcopy`, `indirect`, `heaplimit`, `address`, `footprints`, `pcmem`); empty: all but those that run
    /// only when named.
    pub only: Vec<String>,
    /// Mirror soak: rounds (a fresh mirror each round, like a process lifetime).
    pub soak_rounds: u32,
    /// Mirror soak: GiB of tiles bound per round.
    pub soak_gib: u32,
    /// Mirror soak: tile-mapping calls per burst.
    pub burst_calls: u32,
    /// Mirror: virtual size of the reserved buffer, GiB.
    pub mirror_gib: u32,
    /// Mirror: also soak committed regions.
    pub regions: bool,
    /// Read-cost repetitions per buffer.
    pub reps: u32,
    /// Mirror: reserved-buffer sizes to try, GiB. Above the card's address range (about 896 GiB here)
    /// the driver logs its refusal and a failed free at exit, so the default stays below it.
    pub capacity_gib: Vec<u32>,
    /// Session soak (`--only session`): minutes, GiB bound over them, GiB of other card buffers, and
    /// how the process ends.
    pub session_minutes: u32,
    pub session_gib: u32,
    pub ballast_gib: u32,
    pub exit: Exit,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            only: Vec::new(),
            soak_rounds: 4,
            soak_gib: 3,
            burst_calls: 64,
            mirror_gib: 64,
            regions: true,
            reps: 20,
            capacity_gib: vec![256, 64, 16],
            session_minutes: 12,
            session_gib: 6,
            ballast_gib: 4,
            exit: Exit::Live,
        }
    }
}

pub const LIMIT: Duration = Duration::from_secs(30);

/// Runs the chosen proofs; one report each. A proof that loses the device ends the run.
pub fn run(o: &Options) -> Vec<Report> {
    let gpu = match Gpu::new() {
        Ok(g) => g,
        Err(e) => {
            let mut r = Report::new("device");
            r.check("device", false, e);
            return vec![r];
        }
    };
    println!("device: {}", gpu.describe());
    let all: [(&str, fn(&Gpu, &Options) -> Report); 19] = [
        ("views", views::run),
        ("constants", constants::run),
        ("copies", copies::run),
        ("mirror", mirror::run),
        ("session", session::run),
        ("spine", spine::run),
        ("textures", textures::run),
        ("heaps", heaps::run),
        ("pipelines", pipelines::run),
        ("scatter", scatter::run),
        ("compare", compare::run),
        ("house", house::run),
        ("ringcopy", ringcopy::run),
        ("indirect", indirect::run),
        ("heaplimit", heaplimit::run),
        ("address", address::run),
        ("footprints", footprints::run),
        ("pcmem", pcmem::run),
        ("overhead", overhead::run),
    ];
    let mut out = Vec::new();
    for (name, f) in all {
        let chosen = o.only.iter().any(|n| n == name);
        // The session soak, the spine, the textures and the heaps (which make the process-wide card
        // side) run only when named, each alone in its process.
        if (!o.only.is_empty() || matches!(name, "session" | "spine" | "textures" | "heaps" | "pipelines" | "scatter" | "compare" | "house" | "ringcopy" | "heaplimit" | "pcmem" | "overhead")) && !chosen {
            continue;
        }
        println!("== {name}");
        let start = std::time::Instant::now();
        let r = f(&gpu, o);
        println!(
            "RESULT {name} {} ({:.1} s)",
            if r.pass { "PASS" } else { "FAIL" },
            start.elapsed().as_secs_f64()
        );
        let lost = gpu.removed();
        out.push(r);
        if let Some(e) = lost {
            println!("RESULT device LOST after {name}: {e}");
            break;
        }
    }
    out
}

/// A pattern word for dword `i` of buffer `tag`.
pub fn pattern(tag: u32, i: u32) -> u32 {
    (tag << 24) ^ i.wrapping_mul(0x9E37_79B1).rotate_left(7) ^ i
}

/// Writes `data` at byte `offset` of `dst` (a card buffer in the common state) through an upload
/// copy.
pub fn fill(gpu: &Gpu, dst: &ID3D12Resource, offset: u64, data: &[u32]) -> R<()> {
    let up = gpu.upload(data)?;
    gpu.run(LIMIT, |l| {
        // SAFETY: live resources, in range.
        unsafe { l.CopyBufferRegion(dst, offset, &up, 0, (data.len() * 4) as u64) };
        Ok(())
    })
}

/// `n` dwords of `src` from byte `offset`, read back by a copy.
pub fn copy_out(gpu: &Gpu, src: &ID3D12Resource, offset: u64, n: usize) -> R<Vec<u32>> {
    let rb = gpu.readback((n * 4) as u64)?;
    gpu.run(LIMIT, |l| {
        // SAFETY: as above.
        unsafe { l.CopyBufferRegion(&rb, 0, src, offset, (n * 4) as u64) };
        Ok(())
    })?;
    gpu.read(&rb, 0, n)
}

/// Runs `prog` (a [`crate::program::copy`]-shaped program) on the view already at slot `table`,
/// `n` threads, and returns the `n` dwords it stored (the UAV at `table + 1` is made here).
pub fn probe(gpu: &Gpu, prog: &Program, table: u32, n: u32) -> R<Vec<u32>> {
    let bytes = u64::from(n) * 4;
    let out = gpu.card_buffer(bytes.next_multiple_of(256))?;
    gpu.raw_uav(table + 1, &out, 0, bytes);
    let rb = gpu.readback(bytes)?;
    gpu.run(LIMIT, |l| {
        gpu.dispatch(l, prog, table, n.div_ceil(crate::program::GROUP));
        // SAFETY: live resources.
        unsafe {
            l.ResourceBarrier(&[transition(
                &out,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            l.CopyBufferRegion(&rb, 0, &out, 0, bytes);
        }
        Ok(())
    })?;
    gpu.read(&rb, 0, n as usize)
}

/// Mismatches of `got` against `want`: count and the first one.
pub fn compare(got: &[u32], want: &[u32]) -> (usize, String) {
    let bad: Vec<usize> = (0..want.len()).filter(|&i| got.get(i) != Some(&want[i])).collect();
    match bad.first() {
        None => (0, format!("{} dwords match", want.len())),
        Some(&i) => (
            bad.len(),
            format!(
                "{} of {} differ, first at {i}: got {:#010x} want {:#010x}",
                bad.len(),
                want.len(),
                got.get(i).copied().unwrap_or(0),
                want[i]
            ),
        ),
    }
}

/// A small deterministic generator.
pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Median of a list of milliseconds.
pub fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}
