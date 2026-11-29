#!/bin/bash
# vtool.sh <victory command> [args]: a no-GPU victory command (tcompare, tbench) under Proton wine, no lock.
# Own prefix (victory-tools): tplay.sh ends with `wineserver -k` on the replay prefix, which must not kill a tbench.
# tbench's player may be tplay.sh (a Unix script: Wine starts it as a Unix process; env passes through).
# Paths: give Unix paths (/mnt/...); they resolve on drive Z:. EXE_DIR as for tplay.sh.
# Memory fence: class tool, or title for tbench, whose player plays inside this fence (tplay.sh sees it and adds
# none). VTOOL_CLASS overrides the class, VTOOL_MEM lowers the cap, VTOOL_FENCE_WAIT s waits for room (default 600).
# Versioned in the repository (scripts/p1/); paths only, no title data.
set -u
EXE_DIR=${EXE_DIR:-/mnt/M.2/gta6/victory-linux/target-lean-p1finish/bin/diag}
PROTON='/home/bjorn/.steam/steam/steamapps/common/Proton - Experimental/files/bin'
# heavy.sh: the one of the tree this script is in, else the main checkout's (HEAVY overrides).
HERE=$(dirname "$(realpath "$0")")
if [ -z "${HEAVY:-}" ]; then HEAVY=$HERE/../heavy.sh; [ -x "$HEAVY" ] || HEAVY=/home/bjorn/Projects/victory-lean/scripts/heavy.sh; fi
# Memory fence (CLAUDE.md): class tool (title for tbench: it holds the play) through heavy.sh, unless the caller
# already fenced us.
CLASS=tool; [ "${1:-}" = tbench ] && CLASS=title
if grep -q 'gta6-heavy\.slice' /proc/self/cgroup; then FENCE=(); else FENCE=("$HEAVY" --wait "${VTOOL_FENCE_WAIT:-600}" ${VTOOL_MEM:+--cap "$VTOOL_MEM"} "${VTOOL_CLASS:-$CLASS}" --); fi
export WINEPREFIX=/mnt/M.2/gta6/wine/victory-tools WINEDEBUG=${WINEDEBUG:--all}
export WINEDLLOVERRIDES='winedbg.exe=d;d3d12,d3d12core,dxgi,d3d11,d3d10core=n,b;d3dcompiler_47=n'
export WINEDLLPATH=$EXE_DIR/helper
# The prefix holds copies of the replay prefix's vkd3d-proton/dxvk dlls (the exe imports them; no GPU use).
cd /mnt/M.2/gta6/victory-lean/p1 || exit 2
"${FENCE[@]}" "$PROTON/wine" "$EXE_DIR/victory.exe" "$@"
RC=$?
"$PROTON/wineserver" -w 2>/dev/null
exit $RC
