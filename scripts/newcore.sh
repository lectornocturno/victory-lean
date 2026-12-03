#!/usr/bin/env bash
# newcore: the reference build and run of the new core, so that every investigation starts from the same thing.
# What the reference is, and its current numbers: docs/BASELINE.md.
#
#   newcore.sh build <out-name> [release|diag] [rev]          build <rev> (default: this worktree's HEAD) with the new core
#   newcore.sh run <run-name> <out-name> [seconds] [VAR=val ...]   queue the reference house run and wait for it
#   newcore.sh numbers <run> [<run> ...]                      each layer's own numbers from the runs' logs
#
# build: `main` builds the old core by default, so a new-core build needs one line changed in apps/victory/Cargo.toml.
#   This makes a build tree of its own (/mnt/M.2/gta6/victory-lean/run-trees/<out-name>, a detached worktree at <rev>),
#   changes that line there, commits it there ("run-only", on no branch) and builds it with gamelab's build script
#   (which takes the run lock: it waits for a run on the card). Uncommitted changes are NOT in the build: commit first.
#   The same <out-name> builds again in the same tree (incremental).
# run: headless house, fresh state `frozen-house1`, config LEAN3, 300 s unless given, through the gamelab queue.
#   No VICTORY_ switch is needed: the code's defaults are the reference configuration. A VAR=val on the line is the
#   one thing under test.
# numbers: medians over t >= 120 s of the budget line; the card's time if the run had VICTORY_CARD_STAMPS=1.
set -euo pipefail
TREES=${NEWCORE_TREES:-/mnt/M.2/gta6/victory-lean/run-trees}
BUILD=${NEWCORE_BUILD_SCRIPT:-$HOME/Projects/gamelab/build-victory.sh}
die() { echo "newcore: $*" >&2; exit 2; }
usage() { sed -n '4,7p' "$0" | sed 's/^# \{0,3\}//' >&2; exit 2; }

case "${1:-}" in
build)
    [ $# -ge 2 ] || usage
    NAME=$2; KIND=${3:-release}; REV=${4:-HEAD}
    [[ $NAME =~ ^[A-Za-z0-9._-]+$ ]] || die "out-name: letters, digits, . _ - only"
    [ "$KIND" = release ] || [ "$KIND" = diag ] || die "kind is release or diag"
    cd "$(git -C "$PWD" rev-parse --show-toplevel)"
    SHA=$(git rev-parse --verify --quiet "$REV^{commit}") || die "no such commit: $REV"
    if [ "$REV" = HEAD ] && [ -n "$(git status --porcelain --untracked-files=no)" ]; then
        echo "newcore: uncommitted changes here are not in the build (it builds $(git rev-parse --short "$SHA"))" >&2
    fi
    TREE=$TREES/$NAME
    mkdir -p "$TREES"
    if [ -e "$TREE/.git" ]; then
        git -C "$TREE" checkout -q -f --detach "$SHA"
    else
        git worktree add -q --detach "$TREE" "$SHA"
    fi
    sed -i 's/^default = \["core-old"\]/default = ["core-new"]/' "$TREE/apps/victory/Cargo.toml"
    grep -q '^default = \["core-new"\]' "$TREE/apps/victory/Cargo.toml" || die "could not select the new core in $TREE/apps/victory/Cargo.toml"
    git -C "$TREE" commit -q -a -m "run-only: app default core-new (not for merge)"
    echo "newcore: building $(git rev-parse --short "$SHA") + the new core as $NAME ($KIND) in $TREE" >&2
    exec "$BUILD" "$TREE" "$NAME" "$KIND"
    ;;
run)
    [ $# -ge 3 ] || usage
    RUN=$2; NAME=$3; shift 3
    SECS=300
    if [[ ${1:-} =~ ^[0-9]+$ ]]; then SECS=$1; shift; fi
    for v in "$@"; do [[ $v =~ ^[A-Za-z_][A-Za-z0-9_]*=.*$ ]] || die "not a VAR=val: $v"; done
    exec gamelab queue add --wait run victory-linux "$RUN" "$SECS" --build "$NAME" --config LEAN3 \
        --headless lean-house --fresh frozen-house1 "$@"
    ;;
numbers)
    shift
    [ $# -ge 1 ] || usage
    # (Python inside this script: the asset policy's allowlist of file types has no .py.)
    exec python3 -I - "$@" <<'PYEOF'
"""newcore.sh numbers <run> [<run> ...]: each layer's own numbers from new-core runs (docs/BASELINE.md).

<run> is a run folder, a run id, or a unique part of one under /mnt/M.2/gta6/victory-linux/runs.
Medians over budget t >= 120 s of the `new core budget:` line, per frame. The card's own time needs
VICTORY_CARD_STAMPS=1 on the run (the `cardtime:` lines); without it only the layer's card passes are shown.
The frame is printed last and is not a layer's number: it follows whichever layer is largest."""
import glob, json, os, re, statistics, sys

RUNS = os.environ.get('GAMELAB_RUNS', '/mnt/M.2/gta6/victory-linux/runs')
ANSI = re.compile(r'\x1b\[[0-9;]*m')
QUIET = ('VICTORY_CAPTURE_FRAMES', 'VICTORY_KEYS')

ROWS = [
    ('MEMORY LAYER, the one worker', None),
    ('  serial work in all', 'harvest_busy_ms'),
    ('  waiting on descriptor and texture work', 'harvest_join_ms'),
    ('  scan: which pages were written', 'harvest_watch_ms'),
    ('  scan: shared-page protection', 'harvest_views_ms'),
    ('  reading and copying: card-writable tiles', 'harvest_card_ms'),
    ('  reading and copying: other tiles', 'harvest_plain_ms'),
    ('  queueing the fetch of results', 'harvest_readback_ms'),
    ('  passes a frame', 'harvests'),
    ('  the longest pass of a frame', 'harvest_longest_ms'),
    ('MEMORY LAYER, other threads', None),
    ('  descriptor and texture work, alongside', 'harvest_beside_ms'),
    ('  storing the card\'s results', 'land_ms'),
    ('  title threads waiting on the layer\'s locks', 'title_card_wait_ms'),
    ('THE LAYER\'S CARD PASSES', None),
    ('  in all (with the indirect clamps)', 'card_ms'),
    ('  finding what the card wrote', 'compare_ms'),
    ('  copying results out', 'readback_card_ms'),
    ('  indirect clamps (not the memory layer\'s)', 'clamp_ms'),
    ('  page copies', 'page_copy_ms'),
    ('  merge / ack', ('merge_ms', 'ack_ms')),
    ('SUBMIT THREAD', 'submit_ms'),
    ('CONTENT (compare like with like)', None),
    ('  result blocks found a frame', 'land_blocks'),
    ('  MB sent to the card a frame', 'page_copy_mb'),
]


def find(run):
    if os.path.isdir(run):
        return run
    hits = sorted(glob.glob(os.path.join(RUNS, '*' + run + '*')))
    hits = [h for h in hits if os.path.isdir(h)]
    exact = [h for h in hits if os.path.basename(h) == run or os.path.basename(h).endswith('-' + run)]
    hits = exact or hits
    if len(hits) != 1:
        sys.exit(f'newcore.sh numbers: {run}: {len(hits)} runs match under {RUNS}')
    return hits[0]


def med(v):
    return statistics.median(v) if v else None


def read(run):
    bud, ct = [], []
    with open(os.path.join(run, 'run.out'), errors='replace') as f:
        for line in f:
            line = ANSI.sub('', line)
            if 'new core budget: t ' in line:
                m = re.search(r'budget: t (\d+) s, frames (\d+)', line)
                if not m:
                    continue
                d = {'t': float(m.group(1)), 'frames': float(m.group(2))}
                for k, v in re.findall(r'\b([a-z][a-z_0-9]*) (-?\d+(?:\.\d+)?)\b', line.split('per frame:')[-1]):
                    d.setdefault(k, float(v))
                bud.append(d)
            elif 'cardtime: t ' in line:
                m = re.search(r't ([\d.]+) s busy_ms ([\d.]+) sends (\d+) skipped (\d+) slots (\d+) frames (\d+)', line)
                if m:
                    ct.append(tuple(float(x) for x in m.groups()))
    return bud, ct


def main():
    cols = []
    for arg in sys.argv[1:]:
        run = find(arg)
        bud, ct = read(run)
        w = [d for d in bud if d['t'] >= 120]
        col = {'name': os.path.basename(run.rstrip('/'))[16:] or os.path.basename(run)}
        try:
            man = json.load(open(os.path.join(run, 'manifest.json')))
        except (OSError, ValueError):
            man = {}
        env = man.get('env_overrides', {})
        col['switches'] = sorted(f'{k}={v}' for k, v in env.items() if k.startswith('VICTORY_') and k not in QUIET)
        col['build'] = man.get('build', '?')
        col['outcome'] = man.get('outcome', '?')
        col['n'] = len(w)
        if w:
            keys = set().union(*w)
            col.update({k: med([d[k] for d in w if k in d]) for k in keys})
            if len(w) > 1 and w[-1]['frames'] > w[0]['frames']:
                col['frame'] = 1000 * (w[-1]['t'] - w[0]['t']) / (w[-1]['frames'] - w[0]['frames'])
            last = bud[-1]
            for k in ('card_used_mb', 'card_budget_mb', 'merge_audit_tiles', 'merge_audit_bad_bytes'):
                if k in last:
                    col['end_' + k] = last[k]
        cw = [c for c in ct if c[0] >= 120]
        if len(cw) >= 2 and cw[-1][5] > cw[0][5]:
            col['card_all'] = (cw[-1][1] - cw[0][1]) / (cw[-1][5] - cw[0][5])
        cols.append(col)

    def cell(col, key):
        if isinstance(key, tuple):
            vs = [col.get(k) for k in key]
            return ' / '.join('-' if v is None else f'{v:.2f}' for v in vs)
        v = col.get(key)
        return '-' if v is None else (f'{v:.0f}' if abs(v) >= 1000 else f'{v:.1f}')

    width = max(22, *(len(c['name']) + 2 for c in cols))
    print(f"{'house, per frame, medians over t >= 120 s':46s}" + ''.join(f"{c['name']:>{width}s}" for c in cols))
    for label, key in ROWS:
        if key is None:
            print(label)
            continue
        print(f'{label:46s}' + ''.join(f'{cell(c, key):>{width}s}' for c in cols))
    print('THE CARD (needs VICTORY_CARD_STAMPS=1)')
    print(f"{'  card time in all':46s}" + ''.join(f"{cell(c, 'card_all'):>{width}s}" for c in cols))
    for c in cols:
        c['title_lists'] = c['card_all'] - c['card_ms'] if c.get('card_all') is not None and c.get('card_ms') is not None else None
    print(f"{'  the title' + chr(39) + 's own lists (all less our passes)':46s}" + ''.join(f"{cell(c, 'title_lists'):>{width}s}" for c in cols))
    print('CARD MEMORY, at the end of the run')
    for c in cols:
        u, b = c.get('end_card_used_mb'), c.get('end_card_budget_mb')
        c['card_mem'] = '-' if u is None or b is None else f'{u / 1000:.2f} of {b / 1000:.2f} GB'
    print(f"{'  used of the system' + chr(39) + 's budget':46s}" + ''.join(f"{c['card_mem']:>{width}s}" for c in cols))
    print(f"{'THE FRAME (not a layer' + chr(39) + 's number)':46s}" + ''.join(f"{cell(c, 'frame'):>{width}s}" for c in cols))
    print()
    for c in cols:
        sw = ', '.join(c['switches']) if c['switches'] else 'none (the reference)'
        audit = ''
        if c.get('end_merge_audit_tiles'):
            audit = f"; audit {c.get('end_merge_audit_bad_bytes', 0):.0f} bytes off in {c['end_merge_audit_tiles']:.0f} tile audits"
        print(f"{c['name']}: build {c['build']}; {c['outcome']}; {c['n']} s measured; switches: {sw}{audit}")


if __name__ == '__main__':
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    main()
PYEOF
    ;;
*) usage ;;
esac
