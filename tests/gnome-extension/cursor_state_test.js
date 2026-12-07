// Tests of the cursor extension's state machine against a fake Mutter that
// follows Mutter 50.1 (src/backends/meta-cursor-tracker.c, clutter-seat.c):
//
// - inhibit/uninhibit count; the 0 <-> 1 transitions call set_pointer_visible,
//   which takes (visible) or drops (hidden) one seat "unfocus" hold and emits
//   `visibility-changed` *synchronously*, from inside the call;
// - uninhibit on a zero count is the "assertion 'priv->cursor_visibility_
//   inhibitors > 0' failed" critical, a no-op;
// - the cursor is drawn only while nothing inhibits it *and* some unfocus
//   hold exists (get_sprite returns NULL otherwise).
//
// Run: gjs -m tests/gnome-extension/cursor_state_test.js (cargo test runs it
// through tests/gnome_extension.rs).

import { CursorState, HEARTBEAT_MS } from
    '../../linux/gnome-extension/lan-mouse-cursor@lan-mouse-custom/cursorState.js';

class FakeSeat {
    constructor(log) {
        this.holds = 0;
        this.log = log;
    }
    inhibit_unfocus() {
        this.holds++;
    }
    uninhibit_unfocus() {
        if (this.holds === 0) {
            this.log.push('Called clutter_seat_uninhibit_unfocus without inhibiting before');
            return;
        }
        this.holds--;
    }
}

class FakeTracker {
    constructor(seat, log) {
        this.seat = seat;
        this.log = log;
        this.inhibitors = 0;
        this.handlers = [];
        this.onEmit = null;
        // meta_cursor_tracker constructed: set_pointer_visible (TRUE)
        this.seat.inhibit_unfocus();
    }
    connect(_signal, handler) {
        this.handlers.push(handler);
        return this.handlers.length;
    }
    get_pointer_visible() {
        return this.inhibitors <= 0;
    }
    _setPointerVisible(visible) {
        if (visible)
            this.seat.inhibit_unfocus();
        else
            this.seat.uninhibit_unfocus();
        if (this.onEmit)
            this.onEmit();
        for (const handler of this.handlers)
            handler();
    }
    inhibit_cursor_visibility() {
        this.inhibitors++;
        if (this.inhibitors === 1)
            this._setPointerVisible(false);
    }
    uninhibit_cursor_visibility() {
        if (this.inhibitors <= 0) {
            this.log.push("assertion 'priv->cursor_visibility_inhibitors > 0' failed");
            return;
        }
        this.inhibitors--;
        if (this.inhibitors === 0)
            this._setPointerVisible(true);
    }
    drawn() {
        return this.inhibitors <= 0 && this.seat.holds > 0;
    }
}

// The extension wired to fake files, pointer and clock.
function desk() {
    const log = [];
    const seat = new FakeSeat(log);
    const tracker = new FakeTracker(seat, log);
    const d = {
        log, seat, tracker,
        heartbeat: null, // written at (ms), or null
        park: null, // { kind, stamp }
        now: 1_000_000,
        pointer: [500, 300],
        stamps: 0,
    };
    d.state = new CursorState({
        heartbeatAgeUs: () => (d.heartbeat === null ? null : (d.now - d.heartbeat) * 1000),
        park: () => d.park,
        deletePark: () => {
            d.park = null;
        },
        pointer: () => d.pointer,
        nowMs: () => d.now,
        tracker: () => tracker,
        seat: () => seat,
        status: () => {},
    });
    // the extension's own `visibility-changed` handler
    tracker.connect('visibility-changed', () => {
        if (d.state.hidden)
            d.state.sync();
    });
    d.writePark = kind => {
        d.park = { kind, stamp: ++d.stamps };
    };
    return d;
}

let failures = 0;
function check(name, condition, detail = '') {
    if (!condition) {
        failures++;
        print(`FAIL ${name} ${detail}`);
    }
}

// Mutter state must match exactly what the extension says it holds.
function consistent(d, where) {
    const held = d.state.hidden;
    check(`${where}: inhibitors`, d.tracker.inhibitors === (held ? 1 : 0),
        `inhibitors=${d.tracker.inhibitors} held=${held}`);
    check(`${where}: drawn`, d.tracker.drawn() === !held,
        `drawn=${d.tracker.drawn()} held=${held} seat=${d.seat.holds}`);
    check(`${where}: no Mutter warnings`, d.log.length === 0, d.log.join('; '));
}

function test(name, body) {
    const before = failures;
    body();
    print(`${failures === before ? 'ok' : 'FAILED'} ${name}`);
}

test('hides while controlling the peer and shows after', () => {
    const d = desk();
    d.heartbeat = d.now;
    d.state.sync();
    check('hidden', d.state.hidden && !d.tracker.drawn());
    consistent(d, 'hidden');
    d.heartbeat = null;
    d.state.sync();
    check('shown', d.tracker.drawn());
    consistent(d, 'shown');
});

// The reported bug: the cursor shows (a marker went away) and, from inside
// Mutter's `visibility-changed`, the extension runs again and the service
// has just parked the cursor (a quick hand-off back). v11 hid on top of the
// unfinished show: an inhibitor nobody owned, the cursor gone for the rest
// of the session.
test('a marker written while the cursor is being shown leaks nothing', () => {
    for (const kind of ['1', 'return']) {
        const d = desk();
        d.heartbeat = d.now;
        d.state.sync();
        d.tracker.onEmit = () => {
            d.tracker.onEmit = null;
            d.writePark(kind);
        };
        d.heartbeat = null;
        d.state.sync();
        consistent(d, `${kind}: right after the race`);
        // the marker's own file event (or the 50 ms poll) syncs again
        d.state.sync();
        check(`${kind}: parked again`, d.state.hidden, 'the new park marker must hide');
        consistent(d, `${kind}: after the race`);
        // the local user moves the mouse: shown, nothing left behind
        d.now += 1000;
        for (let i = 0; i < 3; i++) {
            d.pointer = [d.pointer[0] + 40, d.pointer[1]];
            d.now += 50;
            d.state.sync();
        }
        check(`${kind}: shown after moving`, d.tracker.drawn());
        consistent(d, `${kind}: shown`);
    }
});

test('disabling gives back every hold', () => {
    const d = desk();
    d.writePark('1');
    d.state.sync();
    check('parked', d.state.hidden);
    d.state.release();
    check('released', d.tracker.drawn() && d.tracker.inhibitors === 0 && d.seat.holds === 1);
    check('no warnings', d.log.length === 0, d.log.join('; '));
});

// Random desks: the service writes and removes markers, the pointer moves,
// time passes, and the service touches the files at the worst moment (from
// inside Mutter's signal). Mutter must always hold exactly what the extension
// says it holds, and end up showing the cursor once every marker is gone.
test('random hand-offs never leave Mutter out of step', () => {
    let seed = 12345;
    const random = () => {
        seed = (seed * 1103515245 + 12345) % 2147483648;
        return seed / 2147483648;
    };
    const d = desk();
    const ops = [
        () => (d.heartbeat = d.now),
        () => (d.heartbeat = d.now - HEARTBEAT_MS - 10),
        () => (d.heartbeat = null),
        () => d.writePark('1'),
        () => d.writePark('return'),
        () => (d.park = null),
        () => (d.pointer = [d.pointer[0] + Math.floor(random() * 60) - 30, d.pointer[1] + 7]),
        () => (d.now += Math.floor(random() * 400)),
    ];
    const pick = () => ops[Math.floor(random() * ops.length)];
    for (let step = 0; step < 20000 && failures === 0; step++) {
        pick()();
        if (random() < 0.3) {
            const race = pick();
            d.tracker.onEmit = () => {
                d.tracker.onEmit = null;
                race();
            };
        }
        d.state.sync();
        d.tracker.onEmit = null;
        // a sync after the race settles on the files as they are now
        d.state.sync();
        consistent(d, `step ${step}`);
    }
    d.heartbeat = null;
    d.park = null;
    d.state.sync();
    check('all markers gone: drawn', d.tracker.drawn());
    consistent(d, 'end');
});

if (failures > 0) {
    print(`${failures} failure(s)`);
    imports.system.exit(1);
}
print('all passed');
