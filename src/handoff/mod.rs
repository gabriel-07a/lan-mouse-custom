//! The edge hand-off as explicit state, free of I/O, clocks and channels
//! (see `docs/design/handoff-state-machine.md`). The tasks that own the
//! sockets and backends feed events in, with the time, and carry out what
//! comes back; everything here can be tested deterministically.

pub(crate) mod outgoing;
