//! Copies of title memory that fail instead of faulting (forked from the old
//! core's `safecopy.rs`, its plain copy only). The title frees, decommits and
//! remaps its memory on its own threads; the notification comes before the
//! change, and the change itself is not held off while the harvest reads.
//! So every read and store of title memory is one `rep movsb` whose fault
//! the spine's handler (`win::install`) sends to the failing exit, after
//! giving a guarded page its write access if that is what faulted.

use super::harvest::Run;

std::arch::global_asm!(
    ".globl victory_gpu2_safe_copy",
    ".globl victory_gpu2_safe_copy_at",
    ".globl victory_gpu2_safe_copy_after",
    ".globl victory_gpu2_safe_copy_failed",
    ".globl victory_gpu2_safe_runs",
    ".globl victory_gpu2_safe_runs_at",
    ".globl victory_gpu2_safe_runs_after",
    ".globl victory_gpu2_safe_runs_failed",
    // rcx destination, rdx source, r8 bytes; eax: whether all were copied.
    // A leaf that leaves the stack alone (the two registers it must give
    // back are kept in volatile ones), so a stack walk through it works.
    "victory_gpu2_safe_copy:",
    "mov r10, rsi",
    "mov r11, rdi",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "victory_gpu2_safe_copy_at:",
    "rep movsb",
    "victory_gpu2_safe_copy_after:",
    "mov eax, 1",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    "victory_gpu2_safe_copy_failed:",
    "xor eax, eax",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    // 2.8l: the runs of one block in one call. rcx destination base, rdx source base,
    // r8 runs (8 bytes each: offset u32, length u32, ascending; a run of length 0 is skipped),
    // r9 how many. Run after run, `length` bytes from source base + offset to destination base +
    // offset: by moves of the run's own size up to 16 bytes (the two ends of a run of 2 to 16
    // bytes overlap: the same source bytes land twice), `rep movsb` above. Returns in rax
    // the first run not done (the end when all were): a fault leaves it pointing at the
    // run that met it, whose first bytes may have been stored; the runs before it are done.
    // (rsi and rdi are given back, in r10 and r11; rsi is the small moves' temporary; no
    // other register is kept and the stack is untouched: a leaf a stack walk goes through.)
    "victory_gpu2_safe_runs:",
    "mov r10, rsi",
    "mov r11, rdi",
    "mov rax, rcx",
    "sub rdx, rax",
    "lea r9, [r8 + r9*8]",
    "victory_gpu2_safe_runs_at:",
    "2:",
    "cmp r8, r9",
    "jae 9f",
    "mov edi, dword ptr [r8]",
    "mov ecx, dword ptr [r8 + 4]",
    "add r8, 8",
    "add rdi, rax",
    "test ecx, ecx",
    "jz 2b",
    "cmp ecx, 16",
    "ja 8f",
    "cmp ecx, 8",
    "jae 7f",
    "cmp ecx, 4",
    "jae 6f",
    "cmp ecx, 2",
    "jae 5f",
    "movzx esi, byte ptr [rdi + rdx]",
    "mov byte ptr [rdi], sil",
    "jmp 2b",
    "5:",
    "add rdi, rcx",
    "movzx esi, word ptr [rdi + rdx - 2]",
    "mov word ptr [rdi - 2], si",
    "sub rdi, rcx",
    "movzx esi, word ptr [rdi + rdx]",
    "mov word ptr [rdi], si",
    "jmp 2b",
    "6:",
    "add rdi, rcx",
    "mov esi, dword ptr [rdi + rdx - 4]",
    "mov dword ptr [rdi - 4], esi",
    "sub rdi, rcx",
    "mov esi, dword ptr [rdi + rdx]",
    "mov dword ptr [rdi], esi",
    "jmp 2b",
    "7:",
    "add rdi, rcx",
    "mov rsi, qword ptr [rdi + rdx - 8]",
    "mov qword ptr [rdi - 8], rsi",
    "sub rdi, rcx",
    "mov rsi, qword ptr [rdi + rdx]",
    "mov qword ptr [rdi], rsi",
    "jmp 2b",
    "8:",
    "lea rsi, [rdi + rdx]",
    "rep movsb",
    "jmp 2b",
    "victory_gpu2_safe_runs_after:",
    "9:",
    "mov rax, r8",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    "victory_gpu2_safe_runs_failed:",
    "lea rax, [r8 - 8]",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
);

unsafe extern "win64" {
    fn victory_gpu2_safe_copy(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn victory_gpu2_safe_copy_at();
    fn victory_gpu2_safe_copy_after();
    fn victory_gpu2_safe_copy_failed();
    fn victory_gpu2_safe_runs(dst: usize, src: *const u8, runs: *const Run, n: usize) -> *const Run;
    fn victory_gpu2_safe_runs_at();
    fn victory_gpu2_safe_runs_after();
    fn victory_gpu2_safe_runs_failed();
}

/// Copies `len` bytes; false if a page of either side was not there (then
/// some bytes may have been copied).
///
/// # Safety
/// What of the two ranges is not title memory must be valid, and no Rust
/// reference may cover the destination. The spine's handler is installed.
pub(crate) unsafe fn copy(dst: *mut u8, src: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    // SAFETY: a fault on either side leaves through the failing exit.
    unsafe { victory_gpu2_safe_copy(dst, src, len) != 0 }
}

/// For the handler: where a fault at instruction `at` goes on, if it is
/// [`copy`]'s.
pub(crate) fn failing_exit(at: usize) -> Option<usize> {
    let (from, to) = (victory_gpu2_safe_copy_at as *const () as usize, victory_gpu2_safe_copy_after as *const () as usize);
    if (from..to).contains(&at) {
        return Some(victory_gpu2_safe_copy_failed as *const () as usize);
    }
    // (2.8l: the runs' routine has an exit of its own.)
    let (from, to) = (victory_gpu2_safe_runs_at as *const () as usize, victory_gpu2_safe_runs_after as *const () as usize);
    (from..to).contains(&at).then_some(victory_gpu2_safe_runs_failed as *const () as usize)
}

/// Reads title memory `[at, at + dst.len())`; 4 KiB pages that are not there
/// read as zeros. Whether all could be read.
pub(crate) fn read(at: usize, dst: &mut [u8]) -> bool {
    // SAFETY: our buffer; the title side may fail.
    if unsafe { copy(dst.as_mut_ptr(), at as *const u8, dst.len()) } {
        return true;
    }
    let mut all = true;
    let end = at + dst.len();
    let mut p = at;
    while p < end {
        let to = ((p | 0xfff) + 1).min(end);
        let piece = &mut dst[p - at..to - at];
        // SAFETY: as above.
        if !unsafe { copy(piece.as_mut_ptr(), p as *const u8, piece.len()) } {
            piece.fill(0);
            all = false;
        }
        p = to;
    }
    all
}

/// Stores `bytes` at title address `at`, 4 KiB page by page; pages that
/// cannot be written are skipped. Whether all were stored.
pub(crate) fn store(at: usize, bytes: &[u8]) -> bool {
    let mut all = true;
    let end = at + bytes.len();
    let mut p = at;
    while p < end {
        let to = ((p | 0xfff) + 1).min(end);
        // SAFETY: our bytes; the title side may fail.
        all &= unsafe { copy(p as *mut u8, bytes[p - at..].as_ptr(), to - p) };
        p = to;
    }
    all
}

/// 2.8l: stores the runs of `src` (ascending, inside `src`; a run of length 0 stores nothing) at title
/// address `dst + offset`, in one guarded call (a call a run today). Only the bytes of the runs are written
/// (never the bytes between). A run that meets memory not there is stored page by page as [`store`] does
/// (its first bytes may have been stored by the routine, with the same values), and the runs after it go on.
/// Whether all were stored.
pub(crate) fn store_runs(dst: usize, src: &[u8], runs: &[Run]) -> bool {
    debug_assert!(runs.iter().all(|r| r.off as usize + r.len as usize <= src.len()));
    let mut all = true;
    let mut i = 0;
    while i < runs.len() {
        // SAFETY: our bytes; the title side may fail, which leaves through the routine's failing exit.
        let at = unsafe { victory_gpu2_safe_runs(dst, src.as_ptr(), runs[i..].as_ptr(), runs.len() - i) } as usize;
        let done = (at - runs[i..].as_ptr() as usize) / size_of::<Run>();
        if i + done >= runs.len() {
            break;
        }
        let (o, l) = (runs[i + done].off as usize, runs[i + done].len as usize);
        all &= l == 0 || store(dst + o, &src[o..o + l]);
        i += done + 1;
    }
    all
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn n(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Random ascending runs inside `size` bytes (lengths of every class: 1, 2-3, 4-7, 8-16, long; gaps of 0 now and then).
    fn runs_in(r: &mut Rng, size: usize) -> Vec<Run> {
        let mut out = Vec::new();
        let mut at = r.n(40) as usize;
        for _ in 0..r.n(60) {
            let len = match r.n(7) {
                6 => 0, // a run of length 0 stores nothing
                0 => 1,
                1 => 2 + r.n(2) as usize,
                2 => 4 + r.n(4) as usize,
                3 => 8 + r.n(9) as usize,
                4 => 17 + r.n(60) as usize,
                _ => 1 + r.n(700) as usize,
            };
            if at + len > size || (len == 0 && at >= size) {
                break;
            }
            out.push(Run { off: at as u32, len: len as u32 });
            at += len + if r.n(5) == 0 { 0 } else { r.n(30) as usize };
        }
        out
    }

    #[test]
    fn the_runs_routine_stores_exactly_the_runs() {
        let mut r = Rng(11);
        for case in 0..20_000 {
            let size = 1 + r.n(5000) as usize;
            let src: Vec<u8> = (0..size).map(|_| r.n(256) as u8).collect();
            let mut dst: Vec<u8> = (0..size + 64).map(|_| r.n(256) as u8).collect();
            let at = r.n(64) as usize; // dst + at: any alignment
            let runs = runs_in(&mut r, size);
            let mut want = dst.clone();
            for run in &runs {
                let (o, l) = (run.off as usize, run.len as usize);
                want[at + o..at + o + l].copy_from_slice(&src[o..o + l]);
            }
            let ok = store_runs(dst[at..].as_mut_ptr() as usize, &src, &runs);
            assert!(ok, "case {case}");
            assert_eq!(dst, want, "case {case}: {runs:?}");
        }
    }

    extern "C" fn on_segv(_sig: i32, _info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        // SAFETY: the context the kernel passes to a SA_SIGINFO handler.
        unsafe {
            let uc = ctx as *mut libc::ucontext_t;
            let rip = (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
            match failing_exit(rip) {
                Some(exit) => (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] = exit as i64,
                None => libc::_exit(77),
            }
        }
    }

    /// Runs that meet an unmapped page: the runs before are stored, the faulting run is stored as far as
    /// its page goes (as `store` does), the runs after go on, and the call says it failed.
    #[test]
    fn a_run_into_an_unmapped_page_fails_as_the_plain_store_does() {
        const PAGE: usize = 4096;
        // SAFETY: the handler only moves the instruction pointer when the fault is inside the routine.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_segv as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigemptyset(&mut sa.sa_mask);
            assert_eq!(libc::sigaction(libc::SIGSEGV, &sa, std::ptr::null_mut()), 0);
        }
        let mut r = Rng(5);
        for case in 0..400 {
            // SAFETY: a private anonymous mapping of three pages, the middle one no-access.
            let base = unsafe { libc::mmap(std::ptr::null_mut(), 3 * PAGE, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) } as *mut u8;
            assert!(base as isize != -1);
            // SAFETY: inside the mapping.
            unsafe { assert_eq!(libc::mprotect(base.add(PAGE).cast(), PAGE, libc::PROT_NONE), 0) };
            let src: Vec<u8> = (0..3 * PAGE).map(|_| r.n(256) as u8).collect();
            // Runs: some in page 0 (the last of them crossing into page 1 or ending at its end), some in page 1
            // (all lost), some in page 2.
            let mut runs: Vec<Run> = Vec::new();
            let (mut at, tail) = (r.n(50) as usize, [1usize, 2, 3, 5, 9, 16, 17, 100, 300][r.n(9) as usize]);
            while at + 40 < PAGE - 16 {
                let len = 1 + r.n(30) as u32;
                runs.push(Run { off: at as u32, len });
                at += len as usize + r.n(40) as usize;
            }
            let cross = PAGE - r.n(tail as u64) as usize - 1; // the run starts before the page's end, `tail` bytes
            runs.push(Run { off: cross as u32, len: (tail + 1).max(PAGE - cross + 1) as u32 });
            let mut p1 = PAGE + r.n(100) as usize;
            for _ in 0..r.n(3) {
                runs.push(Run { off: p1 as u32, len: 1 + r.n(20) as u32 });
                p1 += 40;
            }
            let mut p2 = 2 * PAGE + r.n(100) as usize;
            for _ in 0..1 + r.n(4) {
                let len = 1 + r.n(40) as u32;
                runs.push(Run { off: p2 as u32, len });
                p2 += len as usize + 3;
            }
            // The model: each run, page by page; what is in page 1 is not stored.
            let mut want = vec![0u8; 3 * PAGE];
            for run in &runs {
                let (o, l) = (run.off as usize, run.len as usize);
                for k in o..o + l {
                    if k / PAGE != 1 {
                        want[k] = src[k];
                    }
                }
            }
            let ok = store_runs(base as usize, &src, &runs);
            // SAFETY: the pages 0 and 2 are readable.
            let got: Vec<u8> = unsafe { [std::slice::from_raw_parts(base, PAGE), std::slice::from_raw_parts(base.add(2 * PAGE), PAGE)].concat() };
            let want2: Vec<u8> = [&want[..PAGE], &want[2 * PAGE..]].concat();
            assert!(!ok, "case {case}: the stores into the page that is not there fail");
            assert_eq!(got, want2, "case {case}: {runs:?}");
            // SAFETY: the mapping made above.
            unsafe { libc::munmap(base.cast(), 3 * PAGE) };
        }
    }
}
