#!/usr/bin/env bash
# Put THIS machine's installed hive on another Mac of the same architecture where hive is a
# binary copied into ~/.local/bin, and `hive web` may be kept up by a LaunchAgent.
#
#   cargo install --path . --root ~/.local     # first, here (the release build: no --profile)
#   scripts/deploy-homeserver.sh [options]
#
#   --host <ssh target>   the machine (default: homeserver)
#   --label <agent>       the LaunchAgent that runs `hive web` there; found by itself (the
#                         plist that runs ~/.local/bin/hive web) unless there are several
#   --port <port>         its dashboard port, for the check (default: 8375)
#   --dry-run             check and say what would happen; change nothing
#   --allow-downgrade     install a version older than the one there
#   --force               run again with the same version there: finishes a deploy that
#                         stopped after the swap (setup, restart, check)
#
# It refuses while Claude runs there (a swap under a working conversation is not worth the
# risk), backs up what it replaces, copies the binary under a new name and swaps it in by
# rename (a new inode: macOS kills a process whose binary was overwritten in place), runs
# `hive setup --yes`, restarts the dashboard, verifies, and prints how to roll back.
#
# It never runs `hive update`: that installs the latest GitHub release, which is older than
# what runs here (v0.1.0), i.e. it downgrades.
#
# Test hooks (tests/deploy_script.rs): HIVE_DEPLOY_SSH, HIVE_DEPLOY_SCP, HIVE_DEPLOY_BINARY,
# HIVE_DEPLOY_REMOTE_PATH, HIVE_DEPLOY_VERIFY_SECS.
#
# (end of help)

set -euo pipefail

HOST=homeserver
LABEL=
PORT=8375
DRY=0
ALLOW_DOWNGRADE=0
FORCE=0
SSH=${HIVE_DEPLOY_SSH:-ssh}
SCP=${HIVE_DEPLOY_SCP:-scp}
SRC=${HIVE_DEPLOY_BINARY:-$HOME/.local/bin/hive}
# ~/.local/bin first: the hive that answers must be the one this script installs.
REMOTE_PATH=${HIVE_DEPLOY_REMOTE_PATH:-'PATH=$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:$PATH'}
VERIFY_SECS=${HIVE_DEPLOY_VERIFY_SECS:-90}

usage() {
    awk 'NR > 1 && /^# \(end of help\)/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --host) HOST=${2:?--host needs a value}; shift ;;
        --label) LABEL=${2:?--label needs a value}; shift ;;
        --port) PORT=${2:?--port needs a value}; shift ;;
        --dry-run) DRY=1 ;;
        --allow-downgrade) ALLOW_DOWNGRADE=1 ;;
        --force) FORCE=1 ;;
        -h|--help) usage 0 ;;
        *) echo "unknown option: $1" >&2; usage 2 ;;
    esac
    shift
done

# These end up inside the remote shell line: plain words only.
[[ -z $LABEL || $LABEL =~ ^[A-Za-z0-9._-]+$ ]] || { echo "bad --label '$LABEL'" >&2; exit 2; }
[[ $PORT =~ ^[0-9]+$ ]] || { echo "bad --port '$PORT'" >&2; exit 2; }
[[ $HOST != -* ]] || { echo "bad --host '$HOST'" >&2; exit 2; }

say() { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
die() { printf 'deploy: %s\n' "$*" >&2; exit "${2:-1}"; }

# Run a fixed command line on the server. Only this script's own text and checked words
# go in; nothing a user typed.
r() {
    "$SSH" -T -o BatchMode=yes -o ConnectTimeout=8 -- "$HOST" "$REMOTE_PATH; $1"
}

# 1 when $1 > $2, as dotted numbers (0.1.9 < 0.1.20).
ver_gt() {
    awk -v a="$1" -v b="$2" 'BEGIN {
        na = split(a, x, "."); nb = split(b, y, ".");
        n = na > nb ? na : nb;
        for (i = 1; i <= n; i++) { if (x[i] + 0 > y[i] + 0) exit 0; if (x[i] + 0 < y[i] + 0) exit 1 }
        exit 1 }'
}

step "What goes where"
[ -x "$SRC" ] || die "no hive at $SRC — run: cargo install --path . --root ~/.local"
# `--profile local` is for trying a change here (Cargo.toml), and --version doesn't tell it apart.
# cargo records the profile of what it installed; no record (a hive put there by hand) passes.
if grep -Eq '"hive [^"]*":\{[^}]*"profile":"local"' "$HOME/.local/.crates2.json" 2>/dev/null; then
    die "the hive installed here is a --profile local build — run: cargo install --path . --root ~/.local"
fi
NEW=$("$SRC" --version | awk '{print $2}')
[[ $NEW =~ ^[0-9]+(\.[0-9]+)+$ ]] || die "$SRC --version said '$NEW'"
HERE_ARCH="$(uname -s) $(uname -m)"
say "this machine: hive $NEW ($SRC), $HERE_ARCH"

THERE=$(r 'echo "arch=$(uname -s) $(uname -m)"; echo "uid=$(id -u)"; v=$(~/.local/bin/hive --version 2>/dev/null | awk "{print \$2}"); echo "version=${v:-none}"') \
    || die "can't reach $HOST over ssh (does \`ssh $HOST\` work without a password?)"
THERE_ARCH=$(sed -n 's/^arch=//p' <<<"$THERE")
RUID=$(sed -n 's/^uid=//p' <<<"$THERE")
OLD=$(sed -n 's/^version=//p' <<<"$THERE")
say "$HOST: hive $OLD (~/.local/bin/hive), $THERE_ARCH"
[ "$THERE_ARCH" = "$HERE_ARCH" ] \
    || die "$HOST is $THERE_ARCH and this binary is built for $HERE_ARCH: build it there instead"
[[ $RUID =~ ^[0-9]+$ ]] || die "couldn't read the user id on $HOST"
if [ "$OLD" = "$NEW" ] && [ $FORCE = 0 ]; then
    say "already at $NEW — nothing to do (--force copies it again and repeats setup, the restart and the check)"
    exit 0
fi
if [ "$OLD" != none ] && ver_gt "$OLD" "$NEW" && [ $ALLOW_DOWNGRADE = 0 ]; then
    die "$HOST runs $OLD, newer than this machine's $NEW — that would be a downgrade (--allow-downgrade)"
fi

if [ -z "$LABEL" ]; then
    # find, not a glob: in zsh (the usual login shell) a glob that matches nothing aborts.
    FOUND=$(r 'find ~/Library/LaunchAgents -maxdepth 1 -type f -name "*.plist" 2>/dev/null | while read -r f; do grep -aq "/.local/bin/hive" "$f" && grep -aqw web "$f" && basename "$f" .plist; done; true') \
        || die "couldn't list the LaunchAgents on $HOST (ssh failed)"
    case $(printf '%s' "$FOUND" | grep -c .) in
        0) say "no LaunchAgent runs hive web there: the dashboard is not restarted" ;;
        1) LABEL=$FOUND ;;
        *) die "several LaunchAgents run hive web on $HOST ($(echo $FOUND)): pick one with --label" ;;
    esac
    [[ -z $LABEL || $LABEL =~ ^[A-Za-z0-9._-]+$ ]] || die "odd LaunchAgent name '$LABEL' — pass --label"
fi
[ -n "$LABEL" ] && say "dashboard: LaunchAgent $LABEL"

step "Is Claude working there?"
# The remote line always exits 0, so a failure here is ssh's: never read as "idle".
BUSY=$(r 'for p in $(pgrep -x claude 2>/dev/null; pgrep -f "@anthropic-ai/claude-code" 2>/dev/null); do ps -o pid=,args= -p "$p" 2>/dev/null; done; true') \
    || die "couldn't check $HOST for running Claude processes (ssh failed). Nothing was changed."
if [ -n "$BUSY" ]; then
    say "$BUSY" | cut -c1-140
    die "Claude is running on $HOST (above). Nothing was changed. Run this again when it has finished." 3
fi
say "no Claude process"

TS=$(date +%Y%m%d-%H%M%S)
B="hive-backup-$TS"   # in the home folder there
if [ $DRY = 1 ]; then
    step "Dry run — this is what would happen"
    say "back up to ~/$B: the hive binary, ~/.claude/settings.json, ~/.tmux.conf,"
    say "  ~/.claude/commands/hive, ~/.hive/modes, ~/.hive/config.toml, projects.toml${LABEL:+, the $LABEL plist}"
    say "copy $SRC → $HOST:~/.local/bin/hive.new-$TS, check it runs, rename it over ~/.local/bin/hive"
    say "hive setup --yes;${LABEL:+ launchctl kickstart -k gui/$RUID/$LABEL;} verify $NEW answers"
    exit 0
fi

step "Back up to ~/$B on $HOST"
r "set -e; b=\$HOME/$B; mkdir -p \"\$b\"; echo '$OLD' > \"\$b/VERSION\"
   [ -f ~/.local/bin/hive ] && cp -p ~/.local/bin/hive \"\$b/hive\"
   for f in .claude/settings.json .tmux.conf .hive/config.toml .hive/projects.toml ${LABEL:+Library/LaunchAgents/$LABEL.plist}; do
     [ -e \"\$HOME/\$f\" ] && cp -p \"\$HOME/\$f\" \"\$b/\$(echo \$f | tr / _)\"; done
   [ -d ~/.claude/commands/hive ] && cp -Rp ~/.claude/commands/hive \"\$b/commands-hive\"
   [ -d ~/.hive/modes ] && cp -Rp ~/.hive/modes \"\$b/modes\"
   if [ -f ~/.claude/settings.json ] && command -v python3 >/dev/null; then
     python3 -c 'import json,sys; print(json.dumps(json.load(open(sys.argv[1])), sort_keys=True, indent=1))' \
       ~/.claude/settings.json > \"\$b/settings.canonical.json\"; fi
   ls -A \"\$b\"" | sed 's/^/  /'

# From here on, any exit says where things stand and how to go back. The rollback names
# only what the backup holds.
ROLLBACK="ssh $HOST 'cp -p ~/$B/hive ~/.local/bin/hive.rollback && mv -f ~/.local/bin/hive.rollback ~/.local/bin/hive"
r "[ -f ~/$B/.claude_settings.json ]" && ROLLBACK+=" && cp -p ~/$B/.claude_settings.json ~/.claude/settings.json"
ROLLBACK+="${LABEL:+ && launchctl kickstart -k gui/\$(id -u)/$LABEL}'"
SWAPPED=no
finish() {
    r "rm -f ~/.local/bin/hive.new-$TS" >/dev/null 2>&1 || true
    if [ "$OLD" = none ]; then
        printf '\nThere was no hive there before: remove ~/.local/bin/hive there to undo.\n'
    elif [ "$SWAPPED" = no ]; then
        printf '\nThe binary there was not replaced (still %s).\n' "$OLD"
    else
        [ "$SWAPPED" = maybe ] \
            && printf '\nThe swap may or may not have happened: `ssh %s ~/.local/bin/hive --version` says which.\n' "$HOST"
        printf '\nTo roll back to %s:\n  %s\n' "$OLD" "$ROLLBACK"
        printf '(commands and modes: copy ~/%s/commands-hive and ~/%s/modes back the same way)\n' "$B" "$B"
    fi
}
trap finish EXIT

step "Copy and swap the binary"
"$SCP" -q -o BatchMode=yes -o ConnectTimeout=8 -- "$SRC" "$HOST:.local/bin/hive.new-$TS" \
    || die "copying the binary to $HOST failed"
GOT=$(r "chmod 755 ~/.local/bin/hive.new-$TS && ~/.local/bin/hive.new-$TS --version | awk '{print \$2}'") \
    || die "the copy on $HOST does not run"
[ "$GOT" = "$NEW" ] || die "the copy there answered '$GOT', not $NEW"
# A rename, never a copy over the old file: a new inode, so the kernel's signature cache
# never sees a changed file under a known one.
SWAPPED=maybe
r "mv -f ~/.local/bin/hive.new-$TS ~/.local/bin/hive" || die "the rename on $HOST failed"
SWAPPED=yes
say "swapped: ~/.local/bin/hive is $NEW (was $OLD)"

step "hive setup --yes"
r "hive setup --yes > ~/$B/setup.log 2>&1" || die "hive setup failed — its output is in ~/$B/setup.log on $HOST"
r "tail -n 20 ~/$B/setup.log" | sed 's/^/  /'
# setup rewrites settings.json (keys reordered): compared as JSON, not as text.
# shellcheck disable=SC2088  # the ~ is in a message, for the reader
r "if command -v python3 >/dev/null && [ -f ~/$B/settings.canonical.json ]; then
     python3 -c 'import json,sys; print(json.dumps(json.load(open(sys.argv[1])), sort_keys=True, indent=1))' \
       ~/.claude/settings.json > ~/$B/settings.after.json || { echo 'settings.json no longer parses!'; exit 1; }
     if cmp -s ~/$B/settings.canonical.json ~/$B/settings.after.json; then
       echo 'settings.json: the same content (order aside)'
     else echo 'settings.json changed:'; diff ~/$B/settings.canonical.json ~/$B/settings.after.json | head -40; fi
   fi" | sed 's/^/  /' || die "~/.claude/settings.json on $HOST does not parse after setup — restore it from ~/$B"

step "Restart the dashboard"
RESTARTED=0
if [ -n "$LABEL" ] && r "launchctl print gui/$RUID/$LABEL >/dev/null 2>&1"; then
    r "launchctl kickstart -k gui/$RUID/$LABEL" || die "launchctl kickstart $LABEL failed on $HOST"
    RESTARTED=1
    say "kickstarted $LABEL"
else
    say "no LaunchAgent for hive web loaded there — skipped (start \`hive web\` there by hand if it should run)"
fi

step "Verify"
# A first start after a swap can be killed by macOS (OS_REASON_CODESIGNING) and
# relaunched by launchd seconds later: retry before calling it a failure.
deadline=$((SECONDS + VERIFY_SECS))
while :; do
    STATE=$(r "v=\$(hive --version | awk '{print \$2}'); h=\$(hive relay hello 2>/dev/null | head -c 200)
      s=\$(launchctl print gui/$RUID/$LABEL 2>/dev/null | awk '/^[[:space:]]*state = /{print \$3; exit}')
      p=\$(launchctl print gui/$RUID/$LABEL 2>/dev/null | awk '/^[[:space:]]*pid = /{print \$3; exit}')
      c=\$(curl -s -o /dev/null -m 3 -w '%{http_code}' http://127.0.0.1:$PORT/api/registry 2>/dev/null)
      rl=no; case \$h in *protocol*) rl=ok;; esac
      echo \"version=\$v state=\${s:-none} pid=\${p:-none} http=\${c:-none} relay=\$rl\"" || echo "ssh failed")
    say "  $STATE"
    ok=1
    [[ $STATE == *"version=$NEW "* ]] || ok=0
    [[ $STATE == *"relay=ok"* ]] || ok=0
    if [ $RESTARTED = 1 ]; then
        # It was restarted, so it must be back: up, with a pid, and answering (503 = before
        # its first gather). A probe that fails reads as not back, never as "no agent".
        [[ $STATE == *"state=running"* && $STATE != *"pid=none"* ]] || ok=0
        [[ $STATE == *"http=200"* || $STATE == *"http=503"* ]] || ok=0
    fi
    [ $ok = 1 ] && break
    [ $SECONDS -ge $deadline ] && die "not verified after ${VERIFY_SECS}s (last: $STATE)"
    sleep 5
done
say "verified: $HOST runs hive $NEW"
say "note: hive sidebars or TUIs already open there still run $OLD until restarted"
