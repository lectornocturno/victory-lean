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

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("pipelines");
    if let Err(e) = card::init(&gpu.dev, &gpu.queue, 1 << 30) {
        r.check("setup", false, e);
        return r;
    }
    let dir = std::env::var_os("PROOF_PIPELINE_CACHE").map(std::path::PathBuf::from);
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
    if dir.is_some() {
        pipeline::save_pipeline_cache();
        r.say(format!("library: {compiled} compiled, {loaded} loaded (a second run with the same folder should load all)"));
        r.check("library", compiled + loaded >= 2, format!("{compiled} compiled, {loaded} loaded"));
    } else {
        r.say(format!("library: none (PROOF_PIPELINE_CACHE not set); {compiled} compiled"));
    }
    r
}
