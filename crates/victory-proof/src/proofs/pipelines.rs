//! Pipelines (session 2.7): the new core's test-only constructor
//! (`pipeline::from_native`) makes a host pipeline from a hand-built console
//! program, under the root layout of the constants path in force, and that
//! pipeline runs right on the real stack: it is the constants probe's
//! program (`constants::probe_program`), run with the probe's data (a
//! constant buffer view at +16 bytes in a table, a root constant buffer at
//! +16). A second pipeline with the same layout shares the root signature.
//! The pipeline library: with `PROOF_PIPELINE_CACHE=<folder>` the library
//! lives there; a second run with the same folder loads the pipeline instead
//! of compiling it.

use victory_gpu2::memory::card;
use victory_gpu2::pipeline;

use super::Options;
use crate::Report;
use crate::gpu::Gpu;

/// The library's file in the cache folder (`pipeline::library`).
const LIBRARY: &str = "host-pipelines.bin";

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("pipelines");
    if let Err(e) = card::init(&gpu.dev, &gpu.queue, 1 << 30) {
        r.check("setup", false, e);
        return r;
    }
    let dir = std::env::var_os("PROOF_PIPELINE_CACHE").map(std::path::PathBuf::from);
    // Whether an earlier run left a library in the folder (this run must load from it).
    let earlier = dir.as_ref().is_some_and(|d| std::fs::metadata(d.join(LIBRARY)).is_ok_and(|m| m.len() > 0));
    if let Some(dir) = &dir {
        let _ = std::fs::create_dir_all(dir);
        pipeline::use_pipeline_cache(dir.clone());
    }
    // The probe's program reads a root constant buffer: the off-spec path.
    victory_shader::emit::set_raw_constants(false);
    let program = victory_gpu2::constants::probe_program();
    let first = match pipeline::from_native(&[("compute", program.clone())], None) {
        Ok(p) => p,
        Err(e) => {
            r.check("made", false, e);
            return r;
        }
    };
    let stage = &first.stages[0];
    r.check(
        "made",
        first.compute && stage.user_data.is_some() && stage.root_cbvs.len() == 1,
        format!("compute, user data {:?}, root constant buffers {:?}, root views {:?} / {:?}", stage.user_data, stage.root_cbvs, stage.root_srvs, stage.root_uavs),
    );
    match victory_gpu2::constants::run_probe_as(&gpu.dev, &gpu.queue, &first) {
        Ok(()) => r.check("runs", true, "table and root constant buffers at +16 read right, through the pipeline from_native made"),
        Err(e) => r.check("runs", false, e),
    }
    let second = match pipeline::from_native(&[("compute", program)], None) {
        Ok(p) => p,
        Err(e) => {
            r.check("made again", false, e);
            return r;
        }
    };
    r.check("root shared", first.root == second.root, "the second pipeline's root signature is the first's object");
    let (compiled, loaded) = pipeline::library_counts();
    if let Some(dir) = &dir {
        pipeline::save_pipeline_cache();
        let saved = std::fs::metadata(dir.join(LIBRARY)).map_or(0, |m| m.len());
        if earlier {
            // Reloaded: the pipeline comes from the file an earlier process saved.
            r.check("library reloads", loaded >= 1 && saved > 0, format!("{compiled} compiled, {loaded} loaded; file {saved} bytes"));
        } else {
            // Saved: the file exists, holding what this run compiled (the second, same pipeline loads
            // from the library in memory).
            r.check("library saves", compiled >= 1 && loaded >= 1 && saved > 0, format!("{compiled} compiled, {loaded} loaded; file {saved} bytes"));
        }
    } else {
        r.say(format!("library: none (PROOF_PIPELINE_CACHE not set); {compiled} compiled"));
    }
    r
}
