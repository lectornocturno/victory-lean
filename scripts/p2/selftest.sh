#!/bin/bash
# selftest.sh <name> [victory selftest options]: the new core's mechanism proofs (crate victory-proof) on the real
# stack (Wine + vkd3d-proton + the RTX 4070 Ti only), under the GPU run lock and the memory fence (heavy.sh class test).
# Synthetic programs only: no title data is read or written, and the game folder is not used.
# EXE_DIR (required): a build's bin/<kind> folder (victory.exe), e.g. /mnt/M.2/gta6/victory-linux/target-<name>/bin/diag.
# Output: /mnt/M.2/gta6/victory-lean/p2/selftest/<name>.txt (the run) and <name>.kernel.txt (kernel log lines of the run
# window: NVRM / Xid). SELFTEST_TIMEOUT (s, default 1800), SELFTEST_FENCE_WAIT (s, default 600). VKD3D_EXTRA: added to VKD3D_CONFIG.
# Exit: the run's status; 3 when the kernel log has driver lines in the run window (the proofs' bar is zero).
# Prefix: /mnt/M.2/gta6/wine/victory-selftest-4070, made once as a copy of victory-replay-4070 (same d3d12/dxgi DLLs).
# Versioned in the repository (scripts/p2/); paths only, no title data. Modelled on scripts/p1/tplay.sh.
set -u
NAME=$1; shift
: "${EXE_DIR:?EXE_DIR: the build folder holding victory.exe}"
ROOT=/mnt/M.2/gta6/victory-lean/p2/selftest; mkdir -p "$ROOT/state"
OUT=$ROOT/$NAME.txt; KLOG=$ROOT/$NAME.kernel.txt
PROTON='/home/bjorn/.steam/steam/steamapps/common/Proton - Experimental/files/bin'
PREFIX=/mnt/M.2/gta6/wine/victory-selftest-4070
HERE=$(dirname "$(realpath "$0")")
if [ -z "${HEAVY:-}" ]; then HEAVY=$HERE/../heavy.sh; [ -x "$HEAVY" ] || HEAVY=/home/bjorn/Projects/victory-lean/scripts/heavy.sh; fi
if grep -q 'gta6-heavy\.slice' /proc/self/cgroup; then FENCE=(); else FENCE=("$HEAVY" --wait "${SELFTEST_FENCE_WAIT:-600}" test --); fi
if [ ! -d "$PREFIX" ]; then cp -a /mnt/M.2/gta6/wine/victory-replay-4070 "$PREFIX" || exit 2; fi
exec 9>>/mnt/M.2/gta6/.gpu-run.lock
flock -x 9; echo "selftest-$NAME pid $$" > /mnt/M.2/gta6/.gpu-run.lock; trap ': > /mnt/M.2/gta6/.gpu-run.lock' EXIT
export DXVK_FILTER_DEVICE_NAME=4070 VKD3D_FILTER_DEVICE_NAME=4070
export VKD3D_CONFIG=ignore_shared_fence,fault${VKD3D_EXTRA:+,$VKD3D_EXTRA}
export WINEDEBUG=-all
export WINEDLLOVERRIDES='winedbg.exe=d;d3d12,d3d12core,dxgi,d3d11,d3d10core=n,b;d3dcompiler_47=n'
export WINEPREFIX=$PREFIX
export __GL_SHADER_DISK_CACHE_PATH=$ROOT/nv-cache
# vkd3d-proton writes its pipeline cache into the working folder: never a source tree.
cd "$ROOT/state" || exit 2
START=$(date +%s); STARTF=$(date '+%F %T')
echo "selftest $NAME: $EXE_DIR $* (since $STARTF)" | tee "$OUT"
"${FENCE[@]}" timeout -k 10 "${SELFTEST_TIMEOUT:-1800}" xvfb-run -a "$PROTON/wine" "$EXE_DIR/victory.exe" selftest "$@" >> "$OUT" 2>&1 9>&-
RC=$?
"$PROTON/wineserver" -k 2>/dev/null
sleep 25   # driver lines at and after process exit (Gate 1 saw them up to 10 s after)
journalctl -k --since "@$START" --no-pager -o short-precise 2>/dev/null | grep -E 'NVRM|Xid' > "$KLOG"
NK=$(wc -l < "$KLOG")
grep -a -E '^(RESULT|PASS|FAIL|device:)' "$OUT"
echo "driver lines in the run window: $NK ($KLOG)" | tee -a "$OUT"
echo "rc=$RC $(( $(date +%s) - START )) s $OUT"
if [ "$RC" = 0 ] && [ "$NK" -gt 0 ]; then exit 3; fi
exit $RC
