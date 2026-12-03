#!/usr/bin/env bash
# heavy: run one heavy job memory-fenced and inside the machine-wide budget (numbers: scripts/heavy.conf.sh).
#
#   heavy [--wait S] [--cap N] <class> -- <command> [args...]   run it (exit 75 if it does not fit and no room in S s)
#   heavy --check <class>                                        exit 0 if a job of that class fits now, else 75
#   heavy --status                                               running heavy jobs and the budget left
#
# class: title | asan | test | tool (caps in heavy.conf.sh). --cap N lowers the cap for this job (never raises it).
# The command runs as  systemd-run --user --scope -q --slice=gta6-heavy.slice -p MemoryMax=<cap>G -p MemorySwapMax=0.
# Past its cap only the job's own scope is OOM-killed; the slice caps all fenced jobs together at HEAVY_TOTAL_GB.
#
# The run lock (2026-12-02): a job also holds gamelab's GPU run lock SHARED for its whole life, as build-victory.sh
# does for a build. So a heavy job waits while a game run (or a selftest, tbench or tplay) is on the card, and a run
# waits until the heavy jobs have ended: nothing of ours takes the cores beside a timing run. heavy stays as the
# job's parent to hold the lock (the job does not inherit it, so a process the job leaves behind cannot keep the
# card), passes TERM, INT and HUP on, and exits with the job's status. The lock is not taken when its holder is one
# of our own ancestors (a script that took the lock and fences its job through heavy), or with HEAVY_NO_RUN_LOCK=1
# (a job that must run beside a run: say why where you set it); then the command is exec'ed as before.
# Known limit: shared holders do not queue behind a waiting run, so a stream of overlapping heavy jobs can keep a
# run waiting. Long jobs (test suites, stress, mutation rounds) go on the queue: gamelab queue add --low <command>.
#
# Why: 2026-11-28 03:08 an unfenced ASan dxil-spirv (43 GB) beside a 23 GB title run ran the machine out of memory;
# the kill took the whole tmux scope running remote-control, and every session in it.
set -uo pipefail
HERE=$(dirname "$(realpath "$0")")
# shellcheck source=heavy.conf.sh
. "$HERE/heavy.conf.sh"
RUN=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/gta6-heavy
SLICE=gta6-heavy.slice
GLOCK=${GAMELAB_LOCK:-/mnt/M.2/gta6/.gpu-run.lock}
GMARK=
trap '[ -z "$GMARK" ] || rm -f "$GMARK"' EXIT
mkdir -p "$RUN"

die() { echo "heavy: $2" >&2; exit "$1"; }
cap_of() { local v="HEAVY_CAP_$1"; [ -n "${!v:-}" ] || die 2 "unknown class '$1' (title|asan|test|tool, see $HERE/heavy.conf.sh)"; C=${!v}; }
starttime() { awk '{sub(/.*\) /, ""); print $20}' "/proc/$1/stat" 2>/dev/null; }

# Live ledger entries: "<pid> <class> <cap> <starttime> <command...>"; entries whose process is gone are removed.
live() {
    local f pid cls cap st cmd
    for f in "$RUN"/[0-9]*; do
        [ -e "$f" ] || continue
        read -r pid cls cap st cmd < "$f" || { rm -f "$f"; continue; }
        if [ "$(starttime "$pid")" = "$st" ]; then echo "$pid $cls $cap $cmd"; else rm -f "$f"; fi
    done
}
used() { live | awk '{s += $3} END {print s + 0}'; }
show() { echo "heavy: budget ${HEAVY_TOTAL_GB}G, in use $(used)G:" >&2; live | awk '{printf "  pid %s  %s %sG  %s\n", $1, $2, $3, substr($0, index($0, $4))}' >&2; }

# Whether pid $1 is this process or one of its ancestors.
ancestor() {
    local p=$$
    while [ -n "$p" ] && [ "$p" -gt 1 ]; do
        [ "$p" = "$1" ] && return 0
        p=$(awk '{sub(/.*\) /, ""); print $2}' "/proc/$p/stat" 2>/dev/null)
    done
    return 1
}

# Takes the run lock shared on fd 8 (waiting for a run to end) and leaves a marker gamelab status shows as a
# holder; $1 is the command. Returns 1 when no lock is taken (see the header).
run_lock() {
    [ "${HEAVY_NO_RUN_LOCK:-}" = 1 ] && return 1
    [ -d "$(dirname "$GLOCK")" ] || return 1
    local holder hp
    holder=$(cat "$GLOCK" 2>/dev/null)
    hp=$(sed -n 's/.* pid \([0-9][0-9]*\).*/\1/p' <<<"$holder" | head -1)
    if [ -n "$hp" ] && ancestor "$hp"; then return 1; fi
    exec 8>>"$GLOCK" || return 1
    if ! flock -s -n 8; then
        echo "heavy: the card is held (${holder:-unnamed holder}); waiting for it before this $CLS job ..." >&2
        flock -s 8
    fi
    if mkdir -p "$GLOCK.d" 2>/dev/null; then
        GMARK="$GLOCK.d/build-$$"
        echo "build heavy:$(basename "$1" | tr -c 'A-Za-z0-9._\n-' _) $CLS from $PWD pid $$ since $(date +%H:%M:%S)" > "$GMARK"
    fi
    return 0
}

# The slice that holds every fenced job, capped at the total (kernel backstop). Kept in step with heavy.conf.sh.
ensure_slice() {
    local d=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user want
    want=$(printf '[Unit]\nDescription=gta6 heavy jobs (budget: %s)\n\n[Slice]\nMemoryMax=%sG\nMemorySwapMax=0\n' "$HERE/heavy.conf.sh" "$HEAVY_TOTAL_GB")
    if [ "$(cat "$d/$SLICE" 2>/dev/null)" != "$want" ]; then
        mkdir -p "$d" && printf '%s\n' "$want" > "$d/$SLICE" && systemctl --user daemon-reload \
            || die 3 "could not install $d/$SLICE"
        systemctl --user -q is-active "$SLICE" && \
            systemctl --user set-property --runtime "$SLICE" "MemoryMax=${HEAVY_TOTAL_GB}G" MemorySwapMax=0
    fi
    return 0
}

WAIT=$HEAVY_WAIT_S; CAPMAX=
case "${1:-}" in
    --status) show; exit 0 ;;
    --check)  [ -n "${2:-}" ] || die 2 "usage: heavy --check <class>"; cap_of "$2"; c=$C
              exec 9>"$RUN/lock"; flock 9
              [ $(( $(used) + c )) -le "$HEAVY_TOTAL_GB" ] && exit 0
              echo "heavy: no room for a $2 job (${c}G)" >&2; show; exit 75 ;;
esac
while [ $# -gt 0 ]; do
    case "$1" in
        --wait) WAIT=$2; shift 2 ;;
        --cap)  CAPMAX=$2; shift 2 ;;
        *) break ;;
    esac
done
[ $# -ge 3 ] && [ "$2" = -- ] || die 2 "usage: heavy [--wait S] [--cap N] <class> -- <command> [args...]"
CLS=$1; shift 2
cap_of "$CLS"; CAP=$C
if [ -n "$CAPMAX" ]; then
    [[ $CAPMAX =~ ^[0-9]+$ ]] && [ "$CAPMAX" -ge 1 ] || die 2 "--cap needs a whole number of GB"
    [ "$CAPMAX" -le "$CAP" ] || die 2 "--cap $CAPMAX is above the $CLS cap (${CAP}G, heavy.conf.sh); raise it there, inside the total"
    CAP=$CAPMAX
fi
ensure_slice
LOCKED=; run_lock "$1" && LOCKED=1

deadline=$(( $(date +%s) + WAIT )); said=
while :; do
    exec 9>"$RUN/lock"; flock 9
    if [ $(( $(used) + CAP )) -le "$HEAVY_TOTAL_GB" ]; then
        echo "$$ $CLS $CAP $(starttime $$) $*" > "$RUN/$$"
        exec 9>&-
        break
    fi
    exec 9>&-
    if [ "$(date +%s)" -ge "$deadline" ]; then
        echo "heavy: no room for this $CLS job (${CAP}G): $*" >&2; show; exit 75
    fi
    [ -n "$said" ] || { echo "heavy: waiting up to ${WAIT}s for ${CAP}G ($CLS)" >&2; show; said=1; }
    sleep 10
done
if [ -z "$LOCKED" ]; then
    exec systemd-run --user --scope -q --slice="$SLICE" -p "MemoryMax=${CAP}G" -p MemorySwapMax=0 -- "$@"
fi
# With the run lock: the job is a child that does not inherit the lock (8>&-) and keeps our standard input.
systemd-run --user --scope -q --slice="$SLICE" -p "MemoryMax=${CAP}G" -p MemorySwapMax=0 -- "$@" 0<&0 8>&- &
child=$!
trap 'kill -TERM "$child" 2>/dev/null' TERM
trap 'kill -INT "$child" 2>/dev/null' INT
trap 'kill -HUP "$child" 2>/dev/null' HUP
rc=0; wait "$child" || rc=$?
while kill -0 "$child" 2>/dev/null; do rc=0; wait "$child" || rc=$?; done
exit "$rc"
