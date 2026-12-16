#!/usr/bin/env bash
# Run the tests that need a network of their own (tests/real_network.rs):
# each PC is a process in its own network namespace, joined by virtual
# cables that are not connected to the real network.
#
# Usage:
#   scripts/netns.sh --build          # build the test and print its path
#   sudo scripts/netns.sh --test      # build (if needed) and run
#   sudo scripts/netns.sh --run BIN   # run an already built test
#
# Root is only needed to create the namespaces. Requires iproute2.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
case "${1:-}" in
--build) exec "$repo/scripts/test-binary.sh" lan-mouse real_network ;;
--test) bin="$("$repo/scripts/test-binary.sh" lan-mouse real_network)" ;;
--run) bin="${2:?usage: $0 --run <test binary>}" ;;
*) echo "usage: $0 --build | --test | --run <test binary>" >&2; exit 2 ;;
esac
[[ $EUID -eq 0 ]] || { echo "needs root to create network namespaces" >&2; exit 1; }
LAN_MOUSE_NETNS=1 exec "$bin" --test-threads=1 --nocapture
