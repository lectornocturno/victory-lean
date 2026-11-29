#!/usr/bin/env bash
# Mechanical parts of closing a Claude Code session's worktree (see .claude/skills/close-session/SKILL.md).
#
#   close-session.sh status            where am I, what would be merged
#   close-session.sh merge             fast-forward main to this worktree's branch (one session at a time)
#   close-session.sh backup            write a dated bundle of every ref to the data disk
#   close-session.sh push              push main to the private remote (opti)
#   close-session.sh cleanup [--yes]   remove worktrees of ended sessions whose branches are merged (dry run without --yes)
#
# Copies of main: the main checkout, the bundles on the data disk, and the remote `opti` (the user's private
# Forgejo on the tailnet; never a public forge). merge pushes main there after the backup.
set -euo pipefail

BACKUP_DIR="${VICTORY_LEAN_BACKUP_DIR:-/mnt/M.2/gta6/victory-lean/backup}"
REMOTE="${VICTORY_LEAN_REMOTE:-opti}"

common_dir() { git rev-parse --path-format=absolute --git-common-dir; }
main_checkout() { git worktree list --porcelain | awk '/^worktree /{print $2; exit}'; }
here() { git rev-parse --show-toplevel; }
branch() { git rev-parse --abbrev-ref HEAD; }

in_linked_worktree() {
    [[ "$(here)" != "$(main_checkout)" ]]
}

cmd_status() {
    echo "worktree: $(here)"
    echo "branch:   $(branch)"
    echo "main checkout: $(main_checkout)"
    echo "uncommitted files: $(git status --porcelain | wc -l)"
    echo "commits not in main: $(git rev-list --count main..HEAD)"
    echo "commits in main not here (rebase needed if > 0): $(git rev-list --count HEAD..main)"
    git log --format='  %h %s' main..HEAD
}

cmd_merge() {
    in_linked_worktree || { echo "refusing: run this from a session worktree, not the main checkout" >&2; exit 1; }
    [[ -z "$(git status --porcelain)" ]] || { echo "refusing: uncommitted files; commit or discard them first" >&2; exit 1; }
    local br; br="$(branch)"
    [[ "$br" != "HEAD" && "$br" != "main" ]] || { echo "refusing: not on a session branch ($br)" >&2; exit 1; }
    local main_dir; main_dir="$(main_checkout)"

    exec 9>"$(common_dir)/close-session.lock"
    echo "waiting for the merge lock..."
    flock 9

    if ! git merge-base --is-ancestor main HEAD; then
        echo "main moved since your rebase: rebase on main, build again, then rerun merge" >&2
        exit 3
    fi
    [[ "$(git -C "$main_dir" rev-parse --abbrev-ref HEAD)" == "main" ]] \
        || { echo "refusing: the main checkout is not on main" >&2; exit 1; }
    [[ -z "$(git -C "$main_dir" status --porcelain --untracked-files=no)" ]] \
        || { echo "refusing: the main checkout has uncommitted changes to tracked files" >&2; exit 1; }

    local before; before="$(git rev-parse main)"
    if [[ "$before" == "$(git rev-parse HEAD)" ]]; then
        echo "nothing to merge: main already holds this branch"
        return 0
    fi
    git -C "$main_dir" merge --ff-only --quiet "$br"
    echo "merged into main: ${before:0:8}..$(git rev-parse --short=8 main)"
    git log --format='  %h %s' "$before..main"
    flock -u 9
    cmd_backup
    cmd_push
}

# A failed push never undoes a merge: main and the bundle already hold the work. It says so and the next merge
# (or `close-session.sh push`) catches the remote up.
cmd_push() {
    if ! git remote get-url "$REMOTE" >/dev/null 2>&1; then
        echo "push: no remote '$REMOTE', skipped" >&2
        return 0
    fi
    if git push --quiet "$REMOTE" main:main; then
        echo "pushed main to $REMOTE ($(git rev-parse --short=8 main))"
    else
        echo "push to $REMOTE failed (main is merged and backed up locally); retry: scripts/close-session.sh push" >&2
    fi
}

cmd_backup() {
    mkdir -p "$BACKUP_DIR"
    local f; f="$BACKUP_DIR/victory-lean-$(date +%Y%m%d).bundle"
    git bundle create --quiet "$f.tmp" --all
    git bundle verify --quiet "$f.tmp" >/dev/null 2>&1 || { echo "backup verify failed: $f.tmp" >&2; exit 1; }
    mv -f "$f.tmp" "$f"
    echo "backup: $f ($(du -h "$f" | cut -f1))"
}

cmd_cleanup() {
    local act=0
    [[ "${1:-}" == "--yes" ]] && act=1
    local main_dir; main_dir="$(main_checkout)"
    local path="" br="" locked=0
    while IFS= read -r line; do
        case "$line" in
            "worktree "*) path="${line#worktree }"; br=""; locked=0 ;;
            "branch refs/heads/"*) br="${line#branch refs/heads/}" ;;
            locked*) locked=1 ;;
            "")
                if [[ -n "$path" && "$path" != "$main_dir" ]]; then
                    local why=""
                    if [[ $locked == 1 ]]; then why="session still open (locked)"
                    elif [[ -z "$br" ]]; then why="detached HEAD"
                    elif [[ -n "$(git -C "$path" status --porcelain 2>/dev/null)" ]]; then why="uncommitted files"
                    elif ! git merge-base --is-ancestor "$br" main; then why="$(git rev-list --count "main..$br") commits not in main"
                    fi
                    if [[ -n "$why" ]]; then
                        echo "keep    $br  ($why)"
                    elif [[ $act == 1 ]]; then
                        git worktree remove "$path" && git branch -d --quiet "$br" && echo "removed $br"
                    else
                        echo "remove  $br  (merged, clean, session ended)"
                    fi
                fi
                path="" ;;
        esac
    done < <(git -C "$main_dir" worktree list --porcelain; echo)
    if [[ $act == 1 ]]; then git worktree prune; else echo "(dry run: add --yes to remove)"; fi
}

case "${1:-status}" in
    status) cmd_status ;;
    merge) cmd_merge ;;
    backup) cmd_backup ;;
    push) cmd_push ;;
    cleanup) shift; cmd_cleanup "$@" ;;
    *) echo "usage: $0 status|merge|backup|push|cleanup [--yes]" >&2; exit 2 ;;
esac
