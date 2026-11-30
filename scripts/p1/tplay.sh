#!/bin/bash
# tplay.sh <name> <capture-dir> [victory tplay options]: one title-capture play under the GPU run lock (4070 Ti only).
# Build: lean-p1finish by default (EXE_DIR overrides). Pictures/summary: --out defaults to /mnt/M.2/gta6/victory-lean/p1/play/out/<name>/.
# Log: /mnt/M.2/gta6/victory-lean/p1/play/out/<name>.txt. TPLAY_TIMEOUT (s, default 240), TPLAY_MEM (GB, lowers the title cap of 32; never above it), TPLAY_FENCE_WAIT (s, default 600).
# The build must be linked at a high image base (EXTRA_RUSTFLAGS="-C link-arg=/BASE:0x7ff700000000" build-victory.sh ...):
# a game run puts victory.exe at 0x140000000 and title memory right after it; the player needs that range free.
# TPLAY_LOST_GRACE (s): wait before killing a play whose card was lost (vkd3d's fault/breadcrumb dump). VKD3D_EXTRA: added to VKD3D_CONFIG.
# Exit: the play's status, 1 on a card loss ("card lost (DEVICE_LOST)" on stdout). Environment (e.g. test-only core switches) passes through to the play.
# Frames: tplay's own default unless --frames all (or a..b) is given; raise TPLAY_TIMEOUT for plays of more frames.
# Versioned in the repository (scripts/p1/); paths only, no title data.
# Shader cache: a copy of cache-frozen-house1 in p1/play/state (never the masters). TPLAY_STATE: another state folder
# (holding cache/ and data/; the new core's plays use their own so its pipeline library stays apart).
set -u
NAME=$1; CAP=$(realpath "$2"); shift 2
OUTROOT=/mnt/M.2/gta6/victory-lean/p1/play/out; mkdir -p "$OUTROOT"
OUT=$OUTROOT/$NAME.txt
EXE_DIR=${EXE_DIR:-/mnt/M.2/gta6/victory-linux/target-lean-p1finish/bin/diag}
PROTON='/home/bjorn/.steam/steam/steamapps/common/Proton - Experimental/files/bin'
# heavy.sh: the one of the tree this script is in, else the main checkout's (HEAVY overrides).
HERE=$(dirname "$(realpath "$0")")
if [ -z "${HEAVY:-}" ]; then HEAVY=$HERE/../heavy.sh; [ -x "$HEAVY" ] || HEAVY=/home/bjorn/Projects/victory-lean/scripts/heavy.sh; fi
# Memory fence (CLAUDE.md): class title through heavy.sh, unless the caller already fenced us.
if grep -q 'gta6-heavy\.slice' /proc/self/cgroup; then FENCE=(); else FENCE=("$HEAVY" --wait "${TPLAY_FENCE_WAIT:-600}" ${TPLAY_MEM:+--cap "$TPLAY_MEM"} title --); fi
BASE=$(python3 -I -c "import struct,sys; b=open(sys.argv[1],'rb').read(4096); o=struct.unpack_from('<I',b,0x3c)[0]; print(hex(struct.unpack_from('<Q',b,o+48)[0]))" "$EXE_DIR/victory.exe")
if [ "$BASE" = 0x140000000 ]; then echo "tplay.sh: $EXE_DIR/victory.exe is linked at the default base $BASE, where a game run has title memory; rebuild with EXTRA_RUSTFLAGS=\"-C link-arg=/BASE:0x7ff700000000\"" >&2; exit 2; fi
exec 9>>/mnt/M.2/gta6/.gpu-run.lock
flock -x 9; echo "tplay-$NAME pid $$" > /mnt/M.2/gta6/.gpu-run.lock; trap ': > /mnt/M.2/gta6/.gpu-run.lock' EXIT
export DXVK_FILTER_DEVICE_NAME=4070 VKD3D_FILTER_DEVICE_NAME=4070
STATE=$(realpath "${TPLAY_STATE:-/mnt/M.2/gta6/victory-lean/p1/play/state}") || { echo "tplay.sh: no state folder ${TPLAY_STATE:-}" >&2; exit 2; }
export VICTORY_CACHE_DIR="Z:$(echo "$STATE/cache" | tr / '\\')"
export VICTORY_DATA_DIR="Z:$(echo "$STATE/data" | tr / '\\')"
export VICTORY_GAME_DIR='Z:\mnt\M.2\gta6\game'
export VKD3D_CONFIG=ignore_shared_fence,fault${VKD3D_EXTRA:+,$VKD3D_EXTRA}
export WINEDEBUG=-all
export WINEDLLOVERRIDES='winedbg.exe=d;d3d12,d3d12core,dxgi,d3d11,d3d10core=n,b;d3dcompiler_47=n'
export WINEDLLPATH=$EXE_DIR/helper VICTORY_LINUX_HELPER=1
export WINEPREFIX=/mnt/M.2/gta6/wine/victory-replay-4070
export __GL_SHADER_DISK_CACHE_PATH=/mnt/M.2/gta6/victory-linux/nv-cache __GL_SHADER_DISK_CACHE_SIZE=10737418240 __GL_SHADER_DISK_CACHE_SKIP_CLEANUP=1
WCAP="Z:$(echo "$CAP" | tr / '\\')"
ARGS=("$@")
# The line's waits and signals, written through (a card loss leaves the last wait that never passed).
export VICTORY_WAITLOG="Z:$(echo "$OUTROOT/$NAME-waits.log" | tr / '\\')"
if [[ " $* " != *" --out "* && " $* " != *" --dry "* ]]; then
  mkdir -p "$OUTROOT/$NAME"; ARGS+=(--out "Z:$(echo "$OUTROOT/$NAME" | tr / '\\')")
fi
# vkd3d-proton writes its pipeline cache into the working folder: never a source tree.
cd "$STATE" || exit 2
START=$(date +%s)
"${FENCE[@]}" timeout -k 10 ${TPLAY_TIMEOUT:-240} xvfb-run -a "$PROTON/wine" "$EXE_DIR/victory.exe" tplay "$WCAP" "${ARGS[@]}" > "$OUT" 2>&1 9>&- &
W=$!
LOST=0
while kill -0 $W 2>/dev/null; do sleep 2; if grep -a -q "0x887A0005\|Failed to wait for\|device lost\|DEVICE_REMOVED\|host GPU failure" "$OUT" 2>/dev/null; then echo "card lost (DEVICE_LOST): stopping"; LOST=1; sleep ${TPLAY_LOST_GRACE:-0}; kill $W 2>/dev/null; sleep 3; break; fi; done
wait $W 2>/dev/null; RC=$?
"$PROTON/wineserver" -k 2>/dev/null
# tplay's no-progress watchdog (DXGI_ERROR_DEVICE_HUNG) is a loss too: said on stdout for tbench.
if [ $LOST = 0 ] && grep -a -qi "DEVICE_HUNG\|0x887A0006" "$OUT" 2>/dev/null; then echo "card lost (DEVICE_LOST): no progress"; LOST=1; fi
echo "rc=$RC lost=$LOST $(( $(date +%s) - START )) s, $(wc -l < "$OUT") lines $OUT"
# The player-side fault tally: one line per play.
PT=/mnt/M.2/gta6/victory-lean/p1/play/plays.tsv
[ -f "$PT" ] || printf 'name\tended\tcapture\toptions\toutcome\tpresents\tlast call\n' > "$PT"
PX="$OUTROOT/$NAME/play.txt"
PRES=$(grep -a '^presents' "$PX" 2>/dev/null | cut -f2 | cut -d' ' -f1); LASTC=$(grep -a '^last call' "$PX" 2>/dev/null | cut -f2 | sed 's/^seq [0-9]* //')
if [ $LOST = 1 ]; then OC=lost; elif [ $RC = 0 ]; then OC=completed; else OC="failed rc=$RC"; fi
printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$NAME" "$(date +%FT%T)" "$(basename "$CAP")" "$* ${VICTORY_THIN_THREADS:+THIN=$VICTORY_THIN_THREADS}${VICTORY_BENCH_EARLY_FENCES:+ EARLY_FENCES=$VICTORY_BENCH_EARLY_FENCES}" "$OC" "${PRES:-?}" "${LASTC:-?}" >> "$PT"
# Exit status for callers (tbench): the play's own, 1 on a card loss.
if [ $LOST = 1 ]; then exit 1; fi
exit $RC
