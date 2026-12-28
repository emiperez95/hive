#!/usr/bin/env bash
# Pack assets/alfred/ as a .alfredworkflow file and open it: Alfred shows its import dialog.
# Run it again after a change; Alfred then offers to update, and keeps the configuration.
#
#   scripts/alfred-workflow.sh [--no-open]     --no-open only makes the file, and prints it

set -euo pipefail
cd "$(dirname "$0")/.."

case "${1:-}" in
"" | --no-open) ;;
*)
    echo "usage: scripts/alfred-workflow.sh [--no-open]" >&2
    exit 2
    ;;
esac

out="$PWD/target/alfred"
rm -rf "$out"
mkdir -p "$out/hive"
cp assets/alfred/info.plist assets/alfred/new-conversation "$out/hive/"
cp assets/icons/icon-512.png "$out/hive/icon.png"
(cd "$out/hive" && zip -qX ../hive.alfredworkflow info.plist new-conversation icon.png)
echo "$out/hive.alfredworkflow"

[ -n "${1:-}" ] || open "$out/hive.alfredworkflow"
