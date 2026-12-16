#!/usr/bin/env bash
# Run a command inside a throwaway X server (Xvfb) on a free display number,
# without the user's session in its environment.
#
# Usage:
#   scripts/x11-headless.sh <command> [args...]
#   scripts/x11-headless.sh --test    # build and run the clipboard and input tests
#
# XVFB: the Xvfb binary (default: `Xvfb` on PATH). XCLIP_DIR: directory of
# the xclip binary, when it is not installed. Both can come from an unpacked
# package (`apt-get download xvfb xclip` + `dpkg-deb -x`).
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
xvfb="${XVFB:-$(command -v Xvfb || true)}"
[[ -x "$xvfb" ]] || { echo "Xvfb is not installed (set XVFB=/path/to/Xvfb)" >&2; exit 1; }
path="${XCLIP_DIR:+$XCLIP_DIR:}/usr/local/bin:/usr/bin:/bin"

if [[ "${1:-}" == "--test" ]]; then
    PATH="$path" command -v xclip >/dev/null ||
        { echo "xclip is not installed (set XCLIP_DIR)" >&2; exit 1; }
    bin="$("$repo/scripts/test-binary.sh" input-clipboard headless)"
    input="$("$repo/scripts/test-binary.sh" input-emulation x11_headless)"
    set -- sh -c '"$1" --test-threads=1 --nocapture && "$2" --test-threads=1 --nocapture' \
        sh "$bin" "$input"
fi
[[ $# -gt 0 ]] || { echo "usage: $0 <command> [args...] | --test" >&2; exit 2; }

work="$(mktemp -d "${TMPDIR:-/tmp}/lmx11.XXXXXX")"
xvfb_pid=""
cleanup() {
    [[ -z "$xvfb_pid" ]] || { kill "$xvfb_pid" 2>/dev/null; wait "$xvfb_pid" 2>/dev/null; } || true
    rm -rf "$work"
}
trap cleanup EXIT

# Xvfb picks the first free display and reports it once it accepts clients.
mkfifo "$work/display"
"$xvfb" -displayfd 3 -screen 0 1280x800x24 -nolisten tcp \
    3>"$work/display" >"$work/xvfb.log" 2>&1 &
xvfb_pid=$!
read -r -t 20 display <"$work/display" ||
    { echo "Xvfb did not start:" >&2; cat "$work/xvfb.log" >&2; exit 1; }

set +e
env -i PATH="$path" HOME="$work" DISPLAY=":$display" XDG_SESSION_TYPE=x11 \
    RUST_LOG="${RUST_LOG:-}" LAN_MOUSE_X11_HEADLESS=1 "$@"
status=$?
set -e
exit $status
