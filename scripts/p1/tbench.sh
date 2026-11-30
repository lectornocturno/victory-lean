#!/bin/bash
# tbench.sh <tbench args...>: `victory tbench` under the GPU run lock (4070 Ti only), its player = the same exe's tplay
# (a Windows child, so exit codes and card losses reach tbench). Same environment as tplay.sh; give Unix paths.
# EXE_DIR as for tplay.sh (a high-base player build). TBENCH_TIMEOUT (s, default 900) caps the whole bench:
# all captures and attempts together, so raise it for --frames all over several captures.
# Log: stdout. Environment (e.g. test-only core switches such as VICTORY_BENCH_EARLY_FENCES or VICTORY_BENCH_BREAK)
# passes through to the play. Arguments go to tbench unchanged (--frames, --min-presents, --last, ...).
# Memory fence: class title (TPLAY_MEM lowers the cap, TPLAY_FENCE_WAIT s waits for room, default 600).
# Versioned in the repository (scripts/p1/); paths only, no title data.
set -u
EXE_DIR=${EXE_DIR:-/mnt/M.2/gta6/victory-linux/target-lean-p1finish/bin/diag}
PROTON='/home/bjorn/.steam/steam/steamapps/common/Proton - Experimental/files/bin'
# heavy.sh: the one of the tree this script is in, else the main checkout's (HEAVY overrides).
HERE=$(dirname "$(realpath "$0")")
if [ -z "${HEAVY:-}" ]; then HEAVY=$HERE/../heavy.sh; [ -x "$HEAVY" ] || HEAVY=/home/bjorn/Projects/victory-lean/scripts/heavy.sh; fi
# Memory fence (CLAUDE.md): class title through heavy.sh, unless the caller already fenced us.
if grep -q 'gta6-heavy\.slice' /proc/self/cgroup; then FENCE=(); else FENCE=("$HEAVY" --wait "${TPLAY_FENCE_WAIT:-600}" ${TPLAY_MEM:+--cap "$TPLAY_MEM"} title --); fi
exec 9>>/mnt/M.2/gta6/.gpu-run.lock
flock -x 9; echo "tbench pid $$" > /mnt/M.2/gta6/.gpu-run.lock; trap ': > /mnt/M.2/gta6/.gpu-run.lock' EXIT
export DXVK_FILTER_DEVICE_NAME=4070 VKD3D_FILTER_DEVICE_NAME=4070
# TPLAY_STATE: another state folder (cache/, data/), as for tplay.sh (a new-core play keeps its own library there).
STATE=$(realpath "${TPLAY_STATE:-/mnt/M.2/gta6/victory-lean/p1/play/state}") || { echo "tbench.sh: no state folder ${TPLAY_STATE:-}" >&2; exit 2; }
export VICTORY_CACHE_DIR="Z:$(echo "$STATE/cache" | tr / '\\')"
export VICTORY_DATA_DIR="Z:$(echo "$STATE/data" | tr / '\\')"
export VICTORY_GAME_DIR='Z:\mnt\M.2\gta6\game'
export VKD3D_CONFIG=ignore_shared_fence,fault${VKD3D_EXTRA:+,$VKD3D_EXTRA}
export WINEDEBUG=-all
export WINEDLLOVERRIDES='winedbg.exe=d;d3d12,d3d12core,dxgi,d3d11,d3d10core=n,b;d3dcompiler_47=n'
export WINEDLLPATH=$EXE_DIR/helper VICTORY_LINUX_HELPER=1
export WINEPREFIX=/mnt/M.2/gta6/wine/victory-replay-4070
export __GL_SHADER_DISK_CACHE_PATH=/mnt/M.2/gta6/victory-linux/nv-cache __GL_SHADER_DISK_CACHE_SIZE=10737418240 __GL_SHADER_DISK_CACHE_SKIP_CLEANUP=1
cd "$STATE" || exit 2
"${FENCE[@]}" timeout -k 10 ${TBENCH_TIMEOUT:-900} xvfb-run -a "$PROTON/wine" "$EXE_DIR/victory.exe" tbench "$@" 9>&-
RC=$?
"$PROTON/wineserver" -k 2>/dev/null
echo "tbench rc=$RC"
exit $RC
