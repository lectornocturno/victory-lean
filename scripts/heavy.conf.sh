# Memory budget for heavy jobs on this machine: the ONE place these numbers live in this repo (read by scripts/heavy.sh,
# which every heavy launch goes through). Bash syntax, sourced. The slice (gta6-heavy.slice) and the ledger
# ($XDG_RUNTIME_DIR/gta6-heavy) are machine-wide: jobs fenced from the gta6 folder's copy share this same budget.
# gamelab runs are NOT in the ledger (gamelab fences itself, MemoryMax 40G by default): see CLAUDE.md.
#
# Machine: 60 GB RAM + 8 GB zram. 2026-11-28 03:08: an unfenced ASan dxil-spirv (43 GB) next to a title run (23 GB)
# exhausted it; the OOM kill took the whole tmux scope that ran remote-control, and all 12 sessions with it.
# The 20 GB left over is for the desktop, the remote-control server, sessions, builds and page cache.

# All heavy jobs together. Also the MemoryMax of gta6-heavy.slice, which every fenced job runs in: the kernel
# enforces this total even if the accounting below were wrong.
HEAVY_TOTAL_GB=40

# Per-job caps (MemoryMax of the job's scope, MemorySwapMax=0). A job is admitted only while the caps of the
# running jobs plus its own fit in HEAVY_TOTAL_GB. Allowed side by side: title+tool, asan+asan+tool, asan+test+test,
# test x3.
HEAVY_CAP_title=32   # a game run (gamelab run, xcl precompile pass). Seen: 19.5-31.5 G scope peak incl. page cache, 23 G at the 03:08 kill
HEAVY_CAP_asan=16    # any ASan/sanitizer binary (dxil-spirv ASan, rt_translate ASan, ...)
HEAVY_CAP_test=12    # Wine/Xvfb test runs (ctest under Wine, cargo test via the wine runner, xcl one-shader runs, GPU suites)
HEAVY_CAP_tool=8     # a plain (non-ASan) offline tool run: dxil-spirv corpus, rt_translate, a single small Wine test

# Default seconds to wait for room when a job does not fit (0 = refuse at once, exit 75). `heavy --wait S` overrides.
HEAVY_WAIT_S=0
