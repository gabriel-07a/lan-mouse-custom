// Hides the GNOME cursor while Lan Mouse's capture is active.
//
// The service keeps a heartbeat file in the user's runtime directory while a
// peer is being controlled. Freshness is checked here as well, so a crashed
// service cannot leave the cursor hidden forever.
//
// Reacting is event driven: a directory monitor sees the service's marker
// files change and the cursor tracker reports pointer movement, so hiding on
// a hand-off and showing on the return happen at once. The poll below only
// expires a stale heartbeat and backs the events up.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';

import { CursorState } from './cursorState.js';

const EXTENSION_VERSION = '12';
const POLL_MS = 50;
const MARKERS = ['cursor-hide', 'cursor-park'];

// Which mouse buttons are down right now: the capture portal cannot tell, and
// Lan Mouse asks when a capture begins so a drag can stay on this screen.
// Called on the Shell's own bus name (org.gnome.Shell).
const DBUS_PATH = '/dev/lanmouse/Cursor';
const DBUS_INTERFACE = `
<node>
  <interface name="dev.lanmouse.Cursor">
    <method name="ButtonsHeld">
      <arg type="u" direction="out" name="modifier_mask"/>
    </method>
  </interface>
</node>`;

export default class LanMouseCursorExtension extends Extension {
    enable() {
        // Resolve the tracker lazily: extensions are enabled early during
        // Shell startup, and `global.backend` may not be ready at this exact
        // moment. A one-shot lookup here could silently leave cursor hiding
        // disabled for the whole session.
        this._cursorTracker = null;
        this._trackerError = '';
        this._seat = null;
        this._seatError = '';
        this._lastStatus = '';
        this._positionId = 0;
        this._visibilityId = 0;

        const runtime = `${GLib.get_user_runtime_dir()}/lan-mouse`;
        this._runtimeDir = runtime;
        this._stateFile = Gio.File.new_for_path(`${runtime}/cursor-hide`);
        // Written by the service when control comes back from a peer: the
        // cursor parked at the edge stays hidden until the local pointer
        // moves.
        this._parkFile = Gio.File.new_for_path(`${runtime}/cursor-park`);
        this._state = new CursorState({
            heartbeatAgeUs: () => {
                try {
                    return GLib.get_real_time() - this._modifiedUs(this._stateFile);
                } catch (_error) {
                    return null;
                }
            },
            park: () => {
                try {
                    if (!this._parkFile.query_exists(null))
                        return null;
                    return {
                        kind: this._readParkKind(),
                        stamp: this._modifiedUs(this._parkFile),
                    };
                } catch (_error) {
                    return null;
                }
            },
            deletePark: () => {
                try {
                    this._parkFile.delete(null);
                } catch (_error) {}
            },
            pointer: () => {
                const [x, y] = global.get_pointer();
                return [x, y];
            },
            nowMs: () => Date.now(),
            tracker: () => (this._resolveTracker() ? this._cursorTracker : null),
            seat: () => this._getSeat(),
            status: (state, error) => this._writeStatus(state, error),
        });
        this._loadedFile = Gio.File.new_for_path(
            `${runtime}/cursor-extension-loaded`
        );
        // Lets the app distinguish "enabled in GSettings" from "loaded by the
        // running Shell"; without a logout/login the file does not exist yet.
        try {
            GLib.mkdir_with_parents(runtime, 0o700);
            GLib.file_set_contents(this._loadedFile.get_path(), EXTENSION_VERSION);
        } catch (_error) {}
        this._writeStatus('loaded');

        // Marker changes arrive at once instead of on the next poll tick.
        try {
            this._monitor = Gio.File.new_for_path(runtime).monitor_directory(
                Gio.FileMonitorFlags.NONE,
                null
            );
            this._monitor.set_rate_limit(0);
            this._monitor.connect('changed', (_monitor, file) => {
                if (MARKERS.includes(file.get_basename()))
                    this._state.sync();
            });
        } catch (_error) {
            this._monitor = null;
        }

        try {
            this._dbus = Gio.DBusExportedObject.wrapJSObject(DBUS_INTERFACE, {
                // Clutter modifier mask: BUTTON1..5 are bits 8..12
                ButtonsHeld: () => global.get_pointer()[2] ?? 0,
            });
            this._dbus.export(Gio.DBus.session, DBUS_PATH);
        } catch (_error) {
            this._dbus = null;
        }

        this._pollId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT,
            POLL_MS,
            () => {
                this._state.sync();
                return GLib.SOURCE_CONTINUE;
            }
        );
        this._state.sync();
    }

    disable() {
        if (this._pollId) {
            GLib.source_remove(this._pollId);
            this._pollId = 0;
        }
        if (this._monitor) {
            this._monitor.cancel();
            this._monitor = null;
        }
        if (this._dbus) {
            this._dbus.unexport();
            this._dbus = null;
        }
        if (this._positionId && this._cursorTracker) {
            this._cursorTracker.disconnect(this._positionId);
        }
        this._positionId = 0;
        if (this._visibilityId && this._cursorTracker) {
            this._cursorTracker.disconnect(this._visibilityId);
        }
        this._visibilityId = 0;
        this._stateFile = null;
        this._state.release();
        this._state = null;
        this._cursorTracker = null;
        this._seat = null;
        this._runtimeDir = null;
        if (this._loadedFile) {
            try {
                this._loadedFile.delete(null);
            } catch (_error) {}
            this._loadedFile = null;
        }
    }

    _resolveTracker() {
        if (this._cursorTracker) {
            return true;
        }
        try {
            if (global.backend?.get_cursor_tracker) {
                this._cursorTracker = global.backend.get_cursor_tracker();
            } else if (global.display?.get_cursor_tracker) {
                this._cursorTracker = global.display.get_cursor_tracker();
            }
        } catch (error) {
            this._trackerError = String(error);
        }
        if (!this._cursorTracker && !this._trackerError) {
            this._trackerError = 'Mutter CursorTracker unavailable';
        }
        if (this._cursorTracker && !this._positionId) {
            // Pointer movement while parked shows the cursor at once.
            try {
                this._positionId = this._cursorTracker.connect(
                    'position-invalidated',
                    () => {
                        if (this._state?.parked)
                            this._state.sync();
                    }
                );
            } catch (_error) {
                this._positionId = 0;
            }
        }
        if (this._cursorTracker && !this._visibilityId) {
            // Mutter showing the pointer while it should be hidden is
            // corrected at once instead of on the next poll.
            try {
                this._visibilityId = this._cursorTracker.connect(
                    'visibility-changed',
                    () => {
                        if (this._state?.hidden)
                            this._state.sync();
                    }
                );
            } catch (_error) {
                this._visibilityId = 0;
            }
        }
        return this._cursorTracker !== null;
    }

    _writeStatus(state, error = '') {
        if (!this._runtimeDir) {
            return;
        }
        const held = this._state?.hidden ?? false;
        // What Mutter does, next to what this extension holds: hidden while
        // this extension holds nothing is someone else's inhibitor.
        let mutterVisible = -1;
        try {
            if (this._cursorTracker)
                mutterVisible = this._cursorTracker.get_pointer_visible() ? 1 : 0;
        } catch (_error) {}
        const status = `tracker=${this._cursorTracker ? 1 : 0} inhibited=${
            held ? 1 : 0
        } mutter_visible=${mutterVisible} state=${state} error=${
            error || this._trackerError || this._seatError
        }`;
        if (status === this._lastStatus) {
            return;
        }
        this._lastStatus = status;
        try {
            GLib.file_set_contents(
                `${this._runtimeDir}/cursor-extension-status`,
                status
            );
        } catch (_error) {}
        if (!this._cursorTracker) {
            console.warn(`Lan Mouse cursor extension: ${status}`);
        }
    }

    _getSeat() {
        if (this._seat)
            return this._seat;
        try {
            this._seat = global.stage.context.get_backend().get_default_seat();
        } catch (error) {
            this._seatError = String(error);
        }
        return this._seat;
    }

    _readParkKind() {
        try {
            const [ok, bytes] = GLib.file_get_contents(this._parkFile.get_path());
            if (ok)
                return new TextDecoder().decode(bytes).trim();
        } catch (_error) {}
        return '';
    }

    // Modification time in microseconds. Whole seconds aged a fresh heartbeat
    // by up to a second, enough to show the cursor mid-capture.
    _modifiedUs(file) {
        const info = file.query_info(
            'time::modified,time::modified-usec',
            Gio.FileQueryInfoFlags.NONE,
            null
        );
        return info.get_attribute_uint64('time::modified') * 1_000_000 +
            info.get_attribute_uint32('time::modified-usec');
    }
}
