//! Ring copies (2.8g): how fast the CPU writes into the harvest's upload
//! ring. Step 4 of a harvest copies dirty title pages into the ring (~60 MB a
//! frame at the house) and did not scale over three threads (g1). This times
//! copies of 64 KiB pieces from PC memory into a mapped buffer, by kind of
//! memory (a `GPU_UPLOAD` heap: card memory over the bus, as the game's ring;
//! an `UPLOAD` heap made after it: PC memory, as `no_upload_hvv` makes it in
//! game runs), by copy (`rep movsb` as `safe::copy` does, the library's
//! memcpy, 32-byte non-temporal stores) and by threads (1, 2, 4). Synthetic
//! bytes only; nothing is checked but that the copies land (a sum).

use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;

use crate::Report;
use crate::gpu::{Gpu, err};

use super::Options;

const PIECE: usize = 64 << 10;
const BYTES: usize = 64 << 20;

#[derive(Clone, Copy, Debug)]
enum Copy {
    RepMovsb,
    Memcpy,
    Stream32,
}

unsafe fn rep_movsb(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: the caller's ranges.
    unsafe {
        std::arch::asm!("rep movsb", inout("rcx") n => _, inout("rdi") dst => _, inout("rsi") src => _, options(nostack, preserves_flags));
    }
}

#[target_feature(enable = "avx2")]
unsafe fn stream32(dst: *mut u8, src: *const u8, n: usize) {
    use std::arch::x86_64::*;
    let mut i = 0;
    // SAFETY: the caller's ranges; `dst` is 32-aligned (pieces are 64 KiB aligned).
    unsafe {
        while i + 128 <= n {
            let a = _mm256_loadu_si256(src.add(i) as *const __m256i);
            let b = _mm256_loadu_si256(src.add(i + 32) as *const __m256i);
            let c = _mm256_loadu_si256(src.add(i + 64) as *const __m256i);
            let d = _mm256_loadu_si256(src.add(i + 96) as *const __m256i);
            _mm256_stream_si256(dst.add(i) as *mut __m256i, a);
            _mm256_stream_si256(dst.add(i + 32) as *mut __m256i, b);
            _mm256_stream_si256(dst.add(i + 64) as *mut __m256i, c);
            _mm256_stream_si256(dst.add(i + 96) as *mut __m256i, d);
            i += 128;
        }
        _mm_sfence();
    }
}

fn copy(how: Copy, dst: usize, src: usize, n: usize) {
    // SAFETY: inside the mapped buffer and the source vector (callers).
    unsafe {
        match how {
            Copy::RepMovsb => rep_movsb(dst as *mut u8, src as *const u8, n),
            Copy::Memcpy => std::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, n),
            Copy::Stream32 => stream32(dst as *mut u8, src as *const u8, n),
        }
    }
}

/// GB/s of copying `BYTES` from `src` into `dst` in 64 KiB pieces on
/// `threads` threads (pieces dealt out in turn), best of three.
fn time(how: Copy, dst: usize, src: &[u8], threads: usize) -> f64 {
    let src_at = src.as_ptr() as usize;
    let mut best = f64::MAX;
    for _ in 0..3 {
        let t = Instant::now();
        std::thread::scope(|s| {
            for k in 0..threads {
                s.spawn(move || {
                    let mut p = k;
                    while p * PIECE < BYTES {
                        copy(how, dst + p * PIECE, src_at + p * PIECE, PIECE);
                        p += threads;
                    }
                });
            }
        });
        best = best.min(t.elapsed().as_secs_f64());
    }
    BYTES as f64 / best / 1e9
}

pub fn run(gpu: &Gpu, _o: &Options) -> Report {
    let mut r = Report::new("ringcopy");
    let src: Vec<u8> = (0..BYTES).map(|i| (i as u32).wrapping_mul(2_654_435_761) as u8).collect();
    let avx2 = std::arch::is_x86_feature_detected!("avx2");
    // GPU_UPLOAD first (as the game's ring), then UPLOAD (PC memory after it).
    let heaps = [("card memory (GPU_UPLOAD)", D3D12_HEAP_TYPE_GPU_UPLOAD), ("PC memory (UPLOAD)", D3D12_HEAP_TYPE_UPLOAD)];
    let mut keep = Vec::new();
    for (name, heap) in heaps {
        let state = if heap == D3D12_HEAP_TYPE_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
        let b = match gpu.committed(heap, BYTES as u64, D3D12_RESOURCE_FLAG_NONE, state) {
            Ok(b) => b,
            Err(e) => {
                r.check(&format!("{name}: made"), false, e);
                continue;
            }
        };
        let mut p = std::ptr::null_mut();
        // SAFETY: an upload-kind buffer, mapped whole.
        if let Err(e) = unsafe { b.Map(0, None, Some(&mut p)) }.map_err(err) {
            r.check(&format!("{name}: mapped"), false, e);
            continue;
        }
        let dst = p as usize;
        for how in [Copy::RepMovsb, Copy::Memcpy, Copy::Stream32] {
            if matches!(how, Copy::Stream32) && !avx2 {
                continue;
            }
            let rates: Vec<String> = [1usize, 2, 4].iter().map(|&t| format!("{t} thread(s) {:.2} GB/s", time(how, dst, &src, t))).collect();
            r.say(format!("{name}, {how:?}: {}", rates.join(", ")));
        }
        // The bytes landed (a look at the last piece written, through the mapping).
        // SAFETY: inside the mapping.
        let back = unsafe { std::slice::from_raw_parts((dst + BYTES - PIECE) as *const u8, PIECE) };
        r.check(&format!("{name}: the copies landed"), back == &src[BYTES - PIECE..], "last piece compared");
        keep.push(b);
    }
    for b in &keep {
        // SAFETY: mapped above.
        unsafe { b.Unmap(0, None) };
    }
    r
}
