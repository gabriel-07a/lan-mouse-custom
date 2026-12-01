# Lan Mouse Agent Instructions

## Overview

Lan Mouse is an open-source Software KVM sharing mouse/keyboard input across local networks. The Rust workspace combines a GPUI frontend, CLI/daemon mode, and multi-OS capture/emulation backends for Linux and Windows (macOS code is dormant).

## Core principles

- **Scope discipline.** Only implement what was requested; describe follow-up work instead of absorbing it.
- **Clarify OS behavior.** Ask when requirements touch OS-specific capture/emulation (they differ significantly).
- **Docs stay current.** Update [README.md](README.md) or [DOC.md](DOC.md) when touching public APIs or platform support.
- **Rust idioms.** Use `Result`/`Option`, `thiserror` for errors, descriptive logs, and concise comments for non-obvious invariants.

## Terminology

- **Client:** A remote machine that can receive or send input events. Each client is either _active_ (receiving events) or _inactive_ (can send events back). This mutual exclusion prevents feedback loops.
- **Backend:** OS-specific implementation for capture or emulation (e.g., libei, layer-shell, wlroots, X11, Windows, macOS).
- **Handle:** A per-client identifier used to route events and track state (pressed keys, position).

## Architecture

**Pipeline:** `input-capture` → `lan-mouse-ipc` → `input-emulation`

- **input-capture:** Reads OS events into a `Stream<CaptureEvent>`. Backends are tried in priority order: libei → layer-shell → X11 → Windows → macOS (each only when its `cfg`/feature is enabled; there is no dummy fallback, so `CaptureCreationError::NoAvailableBackend` is returned when none is available). Tracks `pressed_keys` to avoid stuck modifiers. `position_map` queues events when multiple clients share a screen edge.
- **input-emulation:** Replays events via the `Emulation` trait (`consume`, `create`, `destroy`, `terminate`). Maintains `pressed_keys` and releases them on disconnect.
- **lan-mouse-ipc / lan-mouse-proto:** Protocol glue and serialization. Transport is **DTLS over UDP on port 4242** (handshake and events); discovery announcements/probes are **UDP 4245**; IPv4-only, except the direct-cable path (IPv6 link-local on wired interfaces only, see `src/wired.rs`). Optional extensions are capability-negotiated (legacy peers ignore them), so wire changes must be additive or gated by a capability bit; changing an existing layout requires a protocol version bump. Local IPC is line-delimited JSON (Unix socket / Windows loopback TCP) - additive variants and `#[serde(default)]` fields are safe.
- **input-event:** Shared scancode enums and abstract event types—extend here, don't duplicate translations.

## Feature & cfg discipline

- Feature flags live in root `Cargo.toml`. Gate OS-specific modules with the configs exported in build.rs (e.g., `cfg(layer_shell_capture)`; add new names to the `rustc-check-cfg` list there).
- Prefer module-level gating over per-function cfgs to avoid empty stubs.
- New backends: add feature in `Cargo.toml`, create gated module, log backend selection.

## Async patterns

- Tokio runtime with `futures` streams and `async_trait`. Model new flows as streams or async methods.
- Avoid blocking; use `spawn_blocking` if needed. Prefer existing single-threaded stream handling.
- `InputCapture` implements `Stream` and manually pumps backends—don't short-circuit this logic.

## Commands

```sh
cargo build --workspace                                    # full build
cargo build -p <crate>                                     # single crate
cargo test --workspace                                     # all tests
cargo fmt && cargo clippy --workspace --all-targets --all-features  # lint
LAN_MOUSE_LOG_LEVEL=debug cargo run                        # debug logging
```

Run from repo root—no `cd` in scripts.

## Disk hygiene

Rust builds must never be left consuming disk space. The two workspaces
(`target/` here and `lan-mouse-gpui/target/`) accumulate tens of GB, so:

- after finishing a build or test session, delete the generated target
  directories (`cargo clean` or `rm -rf target lan-mouse-gpui/target`);
- keep only installed binaries or explicitly requested release artifacts;
- prune installed build copies in `~/.local/bin` (`.bak-*`) after installing a
  new build: keep at most the two most recent per binary;
- `dist/` holds explicitly requested release packages; leave it alone unless
  asked to clean it;
- before starting a new build, check `df -h` and remove stale target dirs
  first when space is short.

## Testing

- Unit tests for utilities; integration tests for protocol behavior.
- OS-specific backends: test via the GPUI/CLI frontends on target OS or document manual verification.
- Dummy backend exercises pipeline without real dependencies.
- Verify `terminate()` releases keys on unexpected disconnect.

## Workflow

1. Clarify ambiguous requirements, especially OS-specific behavior.
2. Implement minimal change; flag follow-up work.
3. Add proportional tests; run `cargo test` on affected crates.
4. Run `cargo fmt` and `cargo clippy --workspace --all-targets --all-features`.
