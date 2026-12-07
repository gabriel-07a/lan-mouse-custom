// Decides whether the local cursor is hidden and holds Mutter's inhibitors.
//
// Kept free of Shell imports so it can be tested with a fake Mutter (see
// tests/gnome-extension/). extension.js feeds it the marker files, the
// pointer position and the cursor tracker.
//
// Mutter emits `visibility-changed` from inside inhibit/uninhibit (the
// transition is synchronous). Extension v11 re-ran its sync from that signal
// while still half way through a change: it called uninhibit on a zero count
// ("assertion 'priv->cursor_visibility_inhibitors > 0' failed") and, when the
// nested run decided to hide, inhibited on top of the outer show. Mutter was
// left with an inhibitor nobody owned: the cursor stayed hidden for the rest
// of the session, through pointer movement and even with the extension
// disabled. A sync never runs nested now: a request arriving during a change
// is replayed once the change is complete, and every inhibitor taken is
// recorded before Mutter is called, so exactly the inhibitors taken are given
// back.

export const HEARTBEAT_MS = 3_000;
// Ignore pointer movement right after a hand-off: the peer may still deliver
// injected motion for a round trip while it releases its capture. The park
// origin follows the pointer during this window and the window restarts
// whenever the service rewrites the marker (it does when the peer confirms
// the return), so only movement after the peer's last motion counts. Requiring
// two consecutive polls beyond this distance also filters remote jitter.
export const PARK_SETTLE_MS = 250;
export const PARK_MOVE_PX = 12;
export const PARK_CONFIRM_POLLS = 2;
// Content of the park marker when this machine's own capture just ended
// (its user moved back from the peer). No peer injects motion here, so the
// cursor is shown on the first poll that sees real movement.
export const PARK_KIND_RETURN = 'return';
export const PARK_MOVE_PX_RETURN = 0;
// Bound on replays of requests that arrived during a change.
const MAX_REPLAYS = 4;

export class CursorState {
    // io: {
    //   heartbeatAgeUs(): age of the heartbeat in microseconds, null if absent
    //   park(): { kind, stamp } of the park marker, null if absent
    //   deletePark(): remove the park marker
    //   pointer(): [x, y]
    //   nowMs(): monotonic-enough milliseconds
    //   tracker(): Mutter's cursor tracker, null while unavailable
    //   seat(): the default Clutter seat, null while unavailable
    //   status(state, error): report the current state
    // }
    constructor(io) {
        this._io = io;
        this._syncing = false;
        this._again = false;
        // Inhibitors this extension holds, recorded before Mutter is called.
        this._cursorHeld = false;
        this._seatHeld = false;
        this._error = '';
        this._parkOrigin = null;
        this._parkStamp = '';
        this._parkSeenAt = 0;
        this._parkAwayPolls = 0;
        this._parkSettleMs = PARK_SETTLE_MS;
        this._parkConfirmPolls = PARK_CONFIRM_POLLS;
        this._parkMovePx = PARK_MOVE_PX;
    }

    get hidden() {
        return this._cursorHeld;
    }

    get parked() {
        return this._parkOrigin !== null;
    }

    // Re-evaluate the markers and apply the result. Safe to call from any
    // signal, including one Mutter emits in the middle of our own change.
    sync() {
        if (this._syncing) {
            this._again = true;
            return;
        }
        this._syncing = true;
        try {
            let replays = 0;
            do {
                this._again = false;
                this._apply(this._decide());
            } while (this._again && ++replays <= MAX_REPLAYS);
        } finally {
            this._syncing = false;
        }
    }

    // Give back every inhibitor held (extension disabled).
    release() {
        this._syncing = true;
        try {
            this._apply(false);
        } finally {
            this._syncing = false;
        }
    }

    _decide() {
        let hide = false;
        const age = this._io.heartbeatAgeUs();
        if (age !== null)
            hide = age < HEARTBEAT_MS * 1000;

        // A cursor left parked at the edge after returning control is hidden
        // until the local pointer actually moves.
        const park = this._io.park();
        if (!park) {
            this._parkOrigin = null;
            this._parkStamp = '';
            this._parkAwayPolls = 0;
            return hide;
        }
        const [x, y] = this._io.pointer();
        const stamp = `${park.stamp}:${park.kind}`;
        const now = this._io.nowMs();
        if (!this._parkOrigin || stamp !== this._parkStamp) {
            // A new marker, or one rewritten since the origin was taken: the
            // cursor moved since, so the old origin would read as local
            // movement and show it.
            this._parkStamp = stamp;
            this._parkOrigin = [x, y];
            this._parkSeenAt = now;
            this._parkAwayPolls = 0;
            const ownReturn = park.kind === PARK_KIND_RETURN;
            this._parkSettleMs = ownReturn ? 0 : PARK_SETTLE_MS;
            this._parkConfirmPolls = ownReturn ? 1 : PARK_CONFIRM_POLLS;
            this._parkMovePx = ownReturn ? PARK_MOVE_PX_RETURN : PARK_MOVE_PX;
            return true;
        }
        if (now - this._parkSeenAt < this._parkSettleMs) {
            // The peer's last motion still lands: follow it.
            this._parkOrigin = [x, y];
            return true;
        }
        const moved = Math.hypot(x - this._parkOrigin[0], y - this._parkOrigin[1]);
        if (moved <= this._parkMovePx) {
            this._parkAwayPolls = 0;
            return true;
        }
        this._parkAwayPolls += 1;
        if (this._parkAwayPolls < this._parkConfirmPolls)
            return true;
        this._io.deletePark();
        this._parkOrigin = null;
        this._parkStamp = '';
        this._parkAwayPolls = 0;
        return hide;
    }

    _apply(hide) {
        const tracker = this._io.tracker();
        if (hide && !tracker) {
            this._report('no-tracker');
            return;
        }
        try {
            if (hide && !this._cursorHeld) {
                // Keep the pointer focus-surface attached while hidden: Mutter
                // drops its own hold on it when the cursor hides, and without
                // one the next pointer event re-attaches and shows it (the
                // Shell's screen shield and magnifier do the same).
                const seat = this._io.seat();
                if (seat && !this._seatHeld) {
                    this._seatHeld = true;
                    seat.inhibit_unfocus();
                }
                this._cursorHeld = true;
                tracker.inhibit_cursor_visibility();
                this._report('inhibited');
            } else if (!hide && this._cursorHeld) {
                this._cursorHeld = false;
                if (tracker)
                    tracker.uninhibit_cursor_visibility();
                this._releaseSeat();
                this._report('visible');
            } else if (!hide) {
                this._releaseSeat();
                this._report('visible');
            }
        } catch (error) {
            // The recorded holds stay as they are: they say what Mutter got.
            this._error = String(error);
            this._report('error');
        }
    }

    _releaseSeat() {
        if (!this._seatHeld)
            return;
        this._seatHeld = false;
        const seat = this._io.seat();
        if (seat)
            seat.uninhibit_unfocus();
    }

    _report(state) {
        this._io.status(state, this._error);
    }
}
