#!/usr/bin/env bash
# Build one integration test and print the path of its binary, for the
# scripts that run it inside a throwaway session.
#
# Usage: scripts/test-binary.sh <package> <test>
set -euo pipefail

package="$1" name="$2"
cd "$(dirname "${BASH_SOURCE[0]}")/.."
bin="$(cargo test -p "$package" --test "$name" --no-run --message-format=json |
    python3 -c 'import json,sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m["target"]["name"] == sys.argv[1]:
        print(m["executable"])' "$name" | tail -n1)"
[[ -n "$bin" ]] || { echo "build of the $name test failed" >&2; exit 1; }
echo "$bin"
