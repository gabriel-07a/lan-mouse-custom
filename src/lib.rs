mod audit;
mod capture;
pub mod capture_test;
pub mod client;
mod clipboard;
mod coalesce;
pub mod config;
mod conn_log;
mod connect;
mod crypto;
mod cursor_hide;
#[cfg(all(test, unix))]
mod desk_sim;
mod devices;
mod diagnostic_report;
mod discovery;
mod dns;
pub mod doctor;
mod edge_map;
mod emergency_release;
mod emulation;
pub mod emulation_test;
mod handoff;
mod handoff_stats;
mod handoff_trace;
mod latency;
mod listen;
mod lock_sync;
mod log_share;
#[cfg(test)]
mod net_tests;
mod net_tuning;
#[cfg(test)]
mod qa;
mod recovery;
mod release_repeat;
mod reset;
mod rotating_log;
pub mod service;
mod service_core;
pub mod service_log;
mod sleep_watch;
pub mod supervisor;
mod switch_hotkey;

/// This app's semantic version, exchanged in the peer Hello handshake.
pub(crate) fn local_app_version() -> lan_mouse_proto::AppVersion {
    lan_mouse_proto::AppVersion::parse(env!("CARGO_PKG_VERSION")).unwrap_or_default()
}

pub mod trusted;
mod wired;
