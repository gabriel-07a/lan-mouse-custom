use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    rc::Rc,
    time::Instant,
};

use slab::Slab;

use lan_mouse_ipc::{ClientConfig, ClientHandle, ClientState, Position};

use crate::{config::ConfigClient, connect::unix_ms_now};

/// A cable address and when it was last announced.
type WiredAddr = (SocketAddr, Instant);

#[derive(Clone, Default)]
pub struct ClientManager {
    clients: Rc<RefCell<Slab<(ClientConfig, ClientState)>>>,
    /// Last address that actually established a session with this client.
    ///
    /// Kept only in memory (deliberately not part of [`ClientState`], which is
    /// the frontend IPC type): it is a hint for the connection layer so a
    /// reconnect tries the address/family that worked last before falling back
    /// to the other DNS answer, instead of racing A and AAAA on every attempt.
    preferred: Rc<RefCell<HashMap<ClientHandle, SocketAddr>>>,
    /// Cable addresses (scoped IPv6 link-local) heard from each client on a
    /// direct cable, with when they were last announced.
    ///
    /// In memory only: a link-local address is meaningless after the cable
    /// or the interface index changes, so it is never written to the config
    /// and never part of [`ClientState::ips`].
    wired: Rc<RefCell<HashMap<ClientHandle, Vec<WiredAddr>>>>,
    /// When the user last asked to connect to each client (Connect, adding
    /// or approving the device). Only dials within
    /// [`USER_CONNECT_WINDOW`] of it may ask the other PC for approval.
    user_connect: Rc<RefCell<HashMap<ClientHandle, Instant>>>,
}

/// How long after a user's Connect the dials count as asked for by a person
/// (so the other PC may show a connection request).
pub(crate) const USER_CONNECT_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);

impl ClientManager {
    /// get all clients
    pub fn clients(&self) -> Vec<(ClientConfig, ClientState)> {
        self.clients
            .borrow()
            .iter()
            .map(|(_, c)| c.clone())
            .collect::<Vec<_>>()
    }

    pub fn add_with_config(&self, config_client: ConfigClient) -> ClientHandle {
        let config = ClientConfig {
            hostname: config_client.hostname,
            fix_ips: config_client.ips.into_iter().collect(),
            port: config_client.port,
            pos: config_client.pos,
            cmd: config_client.enter_hook,
            leave_cmd: config_client.leave_hook,
            sensitivity: config_client.sensitivity,
            fingerprint: config_client.fingerprint,
            edge_mapping: config_client.edge_mapping,
            placement_changed_at: config_client.placement_changed_at,
        };
        // Lan Mouse is IPv4-only: an AAAA address in the config must not show up
        // in the UI (see update_ips).
        let state = ClientState {
            active: config_client.active,
            ips: HashSet::from_iter(config.fix_ips.iter().filter(|ip| ip.is_ipv4()).cloned()),
            ..Default::default()
        };
        let handle = self.add_client();
        self.set_config(handle, config);
        self.set_state(handle, state);
        handle
    }

    /// add a new client to this manager
    pub fn add_client(&self) -> ClientHandle {
        self.clients.borrow_mut().insert(Default::default()) as ClientHandle
    }

    /// set the config of the given client
    ///
    /// The dialable address set (`state.ips`) is derived from the configured
    /// addresses, so it is recomputed here: a client added in one step from
    /// the Network page (`AddClient` with `fix_ips`) otherwise had no address
    /// to dial until the service restarted, and Connect never connected.
    pub fn set_config(&self, handle: ClientHandle, config: ClientConfig) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(handle as usize) {
            *c = config;
        }
        self.update_ips(handle);
    }

    /// set the state of the given client
    pub fn set_state(&self, handle: ClientHandle, state: ClientState) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            *s = state;
        }
    }

    /// activate the given client
    /// returns, whether the client was activated
    pub fn activate_client(&self, handle: ClientHandle) -> bool {
        let mut clients = self.clients.borrow_mut();
        match clients.get_mut(handle as usize) {
            Some((_, s)) if !s.active => {
                s.active = true;
                // A fresh Connect gives the peer a new chance to answer.
                s.unreachable_since = None;
                true
            }
            _ => false,
        }
    }

    /// deactivate the given client
    /// returns, whether the client was deactivated
    pub fn deactivate_client(&self, handle: ClientHandle) -> bool {
        let mut clients = self.clients.borrow_mut();
        match clients.get_mut(handle as usize) {
            Some((_, s)) if s.active => {
                s.active = false;
                s.active_addr = None;
                s.alive = false;
                s.rtt_ms = None;
                s.jitter_ms = None;
                s.loss_percent = None;
                s.latency = Default::default();
                s.last_error = None;
                // No live link, therefore no round-trip proof either.
                s.last_pong_at = None;
                s.unreachable_since = None;
                true
            }
            _ => false,
        }
    }

    /// find a client by its address
    pub fn get_client(&self, addr: SocketAddr) -> Option<ClientHandle> {
        // since there shouldn't be more than a handful of clients at any given
        // time this is likely faster than using a HashMap
        self.clients
            .borrow()
            .iter()
            .find_map(|(k, (_, s))| {
                if s.active
                    && (s.ips.contains(&addr.ip())
                        || self.has_wired_ip(k as ClientHandle, addr.ip()))
                {
                    Some(k)
                } else {
                    None
                }
            })
            .map(|p| p as ClientHandle)
    }

    /// get the client at the given position
    pub fn client_at(&self, pos: Position) -> Option<ClientHandle> {
        self.clients
            .borrow()
            .iter()
            .find_map(|(k, (c, s))| {
                if s.active && c.pos == pos {
                    Some(k)
                } else {
                    None
                }
            })
            .map(|p| p as ClientHandle)
    }

    pub(crate) fn get_hostname(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow_mut()
            .get_mut(handle as usize)
            .and_then(|(c, _)| c.hostname.clone())
    }

    /// get the position of the corresponding client
    pub(crate) fn get_pos(&self, handle: ClientHandle) -> Option<Position> {
        self.clients
            .borrow()
            .get(handle as usize)
            .map(|(c, _)| c.pos)
    }

    /// remove a client from the list
    pub fn remove_client(&self, client: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        // The slab reuses vacant handles, so never let a new client inherit
        // the previous session's address preference.
        self.preferred.borrow_mut().remove(&client);
        self.wired.borrow_mut().remove(&client);
        self.user_connect.borrow_mut().remove(&client);
        // remove id from occupied ids
        self.clients.borrow_mut().try_remove(client as usize)
    }

    /// get the config & state of the given client
    pub fn get_state(&self, handle: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        self.clients.borrow().get(handle as usize).cloned()
    }

    /// get the current config & state of all clients
    pub fn get_client_states(&self) -> Vec<(ClientHandle, ClientConfig, ClientState)> {
        self.clients
            .borrow()
            .iter()
            .map(|(k, v)| (k as ClientHandle, v.0.clone(), v.1.clone()))
            .collect()
    }

    /// update the fix ips of the client
    pub fn set_fix_ips(&self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(handle as usize) {
            c.fix_ips = fix_ips
        }
        self.update_ips(handle);
    }

    /// update the dns-ips of the client
    pub fn set_dns_ips(&self, handle: ClientHandle, dns_ips: Vec<IpAddr>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            // IPv4-only product decision: never surface AAAA answers.
            s.dns_ips = dns_ips.into_iter().filter(IpAddr::is_ipv4).collect();
        }
        self.update_ips(handle);
    }

    /// Learn a peer address from an accepted incoming session.
    ///
    /// The peer just proved it can reach us, so the same address is the best
    /// candidate for the outgoing half of a bidirectional link — especially
    /// when the configured hostname does not resolve (mDNS failure, offline
    /// DNS). Kept in the in-memory DNS set (not the persisted config) and
    /// IPv4-only, matching the rest of the address bookkeeping.
    ///
    /// Returns whether a new address was added.
    pub(crate) fn add_peer_ip(&self, handle: ClientHandle, ip: IpAddr) -> bool {
        if !ip.is_ipv4() {
            return false;
        }
        let mut added = false;
        if let Some((c, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            if !c.fix_ips.contains(&ip) && !s.dns_ips.contains(&ip) {
                s.dns_ips.push(ip);
                added = true;
            }
        }
        if added {
            self.update_ips(handle);
        }
        added
    }

    /// Persist an address discovered for a client that has no configured
    /// address yet.
    ///
    /// A saved client created by pairing often has only a hostname; if
    /// hostname resolution is unavailable after a restart, Connect has no
    /// candidate address and fails until the user deletes and re-adds the
    /// device. Discovery just proved the address, so keep it as a fallback.
    /// Only fills an empty address list: a user-configured address is never
    /// overwritten.
    pub(crate) fn learn_address_from_discovery(&self, handle: ClientHandle, ip: IpAddr) -> bool {
        if !ip.is_ipv4() {
            return false;
        }
        let mut added = false;
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(handle as usize) {
            if c.fix_ips.is_empty() && !c.hostname.as_deref().is_some_and(|h| h.trim().is_empty()) {
                c.fix_ips.push(ip);
                added = true;
            }
        }
        if added {
            self.update_ips(handle);
        }
        added
    }

    fn update_ips(&self, handle: ClientHandle) {
        if let Some((c, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            // Lan Mouse is IPv4-only: an AAAA record must not create a
            // second transport or show up in the UI.
            s.ips = c
                .fix_ips
                .iter()
                .cloned()
                .chain(s.dns_ips.iter().cloned())
                .filter(IpAddr::is_ipv4)
                .collect::<HashSet<_>>();
        }
    }

    /// update the hostname of the given client
    /// this automatically clears the active ip address and ips from dns
    pub fn set_hostname(&self, handle: ClientHandle, hostname: Option<String>) -> bool {
        let mut clients = self.clients.borrow_mut();
        let Some((c, s)) = clients.get_mut(handle as usize) else {
            return false;
        };

        // hostname changed
        if c.hostname != hostname {
            c.hostname = hostname;
            s.active_addr = None;
            s.dns_ips.clear();
            drop(clients);
            self.update_ips(handle);
            true
        } else {
            false
        }
    }

    /// Update the display hostname without resetting `active_addr` or `dns_ips`
    /// when a client was initially registered with no hostname or with a raw IP
    /// string and network discovery subsequently learns the peer's real hostname.
    pub(crate) fn upgrade_hostname_from_discovery(
        &self,
        handle: ClientHandle,
        discovered_hostname: &str,
    ) -> bool {
        let trimmed = discovered_hostname.trim();
        if trimmed.is_empty() {
            return false;
        }
        let mut clients = self.clients.borrow_mut();
        let Some((c, s)) = clients.get_mut(handle as usize) else {
            return false;
        };
        let needs_upgrade = match c.hostname.as_deref() {
            None => true,
            Some(current) => {
                current.trim().is_empty()
                    || current.parse::<IpAddr>().is_ok()
                    || s.ips.iter().any(|ip| ip.to_string() == current)
            }
        };
        if needs_upgrade && c.hostname.as_deref() != Some(trimmed) {
            c.hostname = Some(trimmed.to_string());
            true
        } else {
            false
        }
    }

    /// Record the capabilities the peer grants us / expects from us.
    pub(crate) fn set_peer_permissions(
        &self,
        handle: ClientHandle,
        incoming_caps: Option<u8>,
        outgoing_caps: Option<u8>,
    ) {
        if let Some((_, state)) = self.clients.borrow_mut().get_mut(handle as usize) {
            state.peer_incoming_caps = incoming_caps;
            state.peer_outgoing_caps = outgoing_caps;
        }
    }

    /// update the port of the client
    pub(crate) fn set_port(&self, handle: ClientHandle, port: u16) {
        match self.clients.borrow_mut().get_mut(handle as usize) {
            Some((c, s)) if c.port != port => {
                c.port = port;
                s.active_addr = s.active_addr.map(|a| SocketAddr::new(a.ip(), port));
            }
            _ => {}
        };
    }

    /// Pin the peer certificate fingerprint of a client.
    ///
    /// Returns `true` when the stored fingerprint changed, so the caller can
    /// persist the config.
    pub(crate) fn set_fingerprint(
        &self,
        handle: ClientHandle,
        fingerprint: Option<String>,
    ) -> bool {
        match self.clients.borrow_mut().get_mut(handle as usize) {
            Some((c, _)) if c.fingerprint != fingerprint => {
                c.fingerprint = fingerprint;
                true
            }
            _ => false,
        }
    }

    /// Pinned certificate fingerprint of a client, if any.
    pub(crate) fn fingerprint(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(handle as usize)
            .and_then(|(c, _)| c.fingerprint.clone())
    }

    /// Find the client that is pinned to `fingerprint`.
    pub(crate) fn all_handles_for_fingerprint(&self, fingerprint: &str) -> Vec<ClientHandle> {
        self.clients
            .borrow()
            .iter()
            .filter_map(|(handle, (config, _))| {
                (config.fingerprint.as_deref() == Some(fingerprint))
                    .then_some(handle as ClientHandle)
            })
            .collect()
    }

    pub(crate) fn find_by_fingerprint(&self, fingerprint: &str) -> Option<ClientHandle> {
        self.clients.borrow().iter().find_map(|(k, (c, _))| {
            (c.fingerprint.as_deref() == Some(fingerprint)).then_some(k as ClientHandle)
        })
    }

    /// update the position of the client
    /// returns true, if a change in capture position is required (pos changed & client is active)
    pub(crate) fn set_pos(&self, handle: ClientHandle, pos: Position) -> bool {
        match self.clients.borrow_mut().get_mut(handle as usize) {
            Some((c, s)) if c.pos != pos => {
                log::info!("update pos {handle} {} -> {}", c.pos, pos);
                c.pos = pos;
                s.active
            }
            _ => false,
        }
    }

    /// update the motion scale of the client (percent)
    pub(crate) fn set_sensitivity(&self, handle: ClientHandle, sensitivity: u16) -> bool {
        match self.clients.borrow_mut().get_mut(handle as usize) {
            Some((c, _)) if c.sensitivity != sensitivity => {
                c.sensitivity = sensitivity;
                true
            }
            _ => false,
        }
    }

    /// update how a crossing point maps onto the client's edge
    pub(crate) fn set_edge_mapping(
        &self,
        handle: ClientHandle,
        mapping: lan_mouse_ipc::EdgeMapping,
    ) -> bool {
        match self.clients.borrow_mut().get_mut(handle as usize) {
            Some((c, _)) if c.edge_mapping != mapping => {
                c.edge_mapping = mapping;
                true
            }
            _ => false,
        }
    }

    /// record when the user last placed the client (Unix ms)
    pub(crate) fn set_placement_changed_at(&self, handle: ClientHandle, at: Option<u64>) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(handle as usize) {
            c.placement_changed_at = at;
        }
    }

    /// record the monitors the peer shared; `true` when they changed
    pub(crate) fn set_peer_displays(
        &self,
        handle: ClientHandle,
        displays: Vec<lan_mouse_ipc::DisplayRect>,
    ) -> bool {
        match self.clients.borrow_mut().get_mut(handle as usize) {
            Some((_, s)) if s.peer_displays != displays => {
                s.peer_displays = displays;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn get_sensitivity(&self, handle: ClientHandle) -> u16 {
        self.clients
            .borrow()
            .get(handle as usize)
            .map(|(c, _)| c.sensitivity)
            .unwrap_or(100)
    }

    /// update the enter hook command of the client
    pub(crate) fn set_enter_hook(&self, handle: ClientHandle, enter_hook: Option<String>) {
        if let Some((c, _s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            c.cmd = enter_hook;
        }
    }

    /// update the leave hook command of the client
    pub(crate) fn set_leave_hook(&self, handle: ClientHandle, leave_hook: Option<String>) {
        if let Some((c, _s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            c.leave_cmd = leave_hook;
        }
    }

    /// set resolving status of the client
    pub(crate) fn set_resolving(&self, handle: ClientHandle, status: bool) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            s.resolving = status;
        }
    }

    /// get the enter hook command
    pub(crate) fn get_enter_cmd(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(handle as usize)
            .and_then(|(c, _)| c.cmd.clone())
    }

    /// get the leave hook command
    pub(crate) fn get_leave_cmd(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(handle as usize)
            .and_then(|(c, _)| c.leave_cmd.clone())
    }

    /// returns all clients that are currently registered
    pub(crate) fn registered_clients(&self) -> Vec<ClientHandle> {
        self.clients
            .borrow()
            .iter()
            .map(|(h, _)| h as ClientHandle)
            .collect()
    }

    /// returns all clients that are currently active
    pub(crate) fn active_clients(&self) -> Vec<ClientHandle> {
        self.clients
            .borrow()
            .iter()
            .filter(|(_, (_, s))| s.active)
            .map(|(h, _)| h as ClientHandle)
            .collect()
    }

    pub(crate) fn set_active_addr(&self, handle: ClientHandle, addr: Option<SocketAddr>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            if addr.is_some() {
                s.unreachable_since = None;
                s.peer_port_closed = false;
            } else if s.active_addr.is_some() && s.active && s.unreachable_since.is_none() {
                // The link dropped: the peer has been silent since now.
                s.unreachable_since = Some(unix_ms_now());
            }
            s.active_addr = addr;
        }
    }

    /// A dial to `handle` got no answer at all (no certificate seen).
    /// `port_closed`: the other PC answered "port unreachable" (it is up,
    /// Lan Mouse is not running there); the latest dial decides.
    pub(crate) fn note_peer_unanswered(&self, handle: ClientHandle, port_closed: bool) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            if s.active && s.active_addr.is_none() {
                if s.unreachable_since.is_none() {
                    s.unreachable_since = Some(unix_ms_now());
                }
                s.peer_port_closed = port_closed;
            }
        }
    }

    /// The peer of `handle` answered a dial (even if it refused this PC), or
    /// the user pressed Connect and it gets a new chance to answer.
    pub(crate) fn clear_unreachable(&self, handle: ClientHandle) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            s.unreachable_since = None;
            s.peer_port_closed = false;
        }
    }

    pub(crate) fn set_incoming_addr(&self, handle: ClientHandle, addr: Option<SocketAddr>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            s.incoming_addr = addr;
        }
    }

    pub(crate) fn incoming_addr(&self, handle: ClientHandle) -> Option<SocketAddr> {
        self.clients
            .borrow()
            .get(handle as usize)
            .and_then(|(_, s)| s.incoming_addr)
    }

    /// Find any client (active or inactive) that has `ip` in its IP set.
    pub(crate) fn find_by_ip(&self, ip: IpAddr) -> Option<ClientHandle> {
        self.clients.borrow().iter().find_map(|(k, (_, s))| {
            (s.ips.contains(&ip) || self.has_wired_ip(k as ClientHandle, ip))
                .then_some(k as ClientHandle)
        })
    }

    pub(crate) fn set_alive(&self, handle: ClientHandle, alive: bool) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            s.alive = alive;
        }
    }

    /// smoothed round-trip time measured by the connection layer
    pub(crate) fn set_rtt_ms(&self, handle: ClientHandle, rtt_ms: Option<u32>) {
        let mut clients = self.clients.borrow_mut();
        let Some((_, state)) = clients.get_mut(handle as usize) else {
            return;
        };
        let previous = state.rtt_ms;
        let smoothed = match (state.rtt_ms, rtt_ms) {
            // Exponential moving average: 3/4 old, 1/4 new. Keeps the UI
            // from flickering on a single outlier while still tracking
            // real changes within a few ping rounds.
            (Some(old), Some(new)) => Some(((old as u64 * 3 + new as u64) / 4) as u32),
            (None, new) => new,
            (old, None) => old,
        };
        state.rtt_ms = smoothed;
        if let (Some(old), Some(new)) = (previous, smoothed) {
            let sample = old.abs_diff(new);
            state.jitter_ms = Some(match state.jitter_ms {
                Some(previous) => ((u64::from(previous) * 3 + u64::from(sample)) / 4) as u32,
                None => sample,
            });
        }
    }

    pub(crate) fn rtt_ms(&self, handle: ClientHandle) -> Option<u32> {
        self.clients
            .borrow()
            .get(handle as usize)
            .and_then(|(_, s)| s.rtt_ms)
    }

    pub(crate) fn set_last_error(&self, handle: ClientHandle, error: Option<String>) {
        if let Some((_, state)) = self.clients.borrow_mut().get_mut(handle as usize) {
            state.last_error = error;
        }
    }

    /// See [`lan_mouse_ipc::ClientState::pairing_code`].
    pub(crate) fn set_pairing_code(&self, handle: ClientHandle, code: Option<String>) {
        if let Some((_, state)) = self.clients.borrow_mut().get_mut(handle as usize) {
            state.pairing_code = code;
        }
    }

    pub(crate) fn pairing_code(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(handle as usize)
            .and_then(|(_, state)| state.pairing_code.clone())
    }

    /// Update the latency percentiles of a link. `update` only touches the
    /// fields its measurement owns (probes, send cadence or receive cadence).
    pub(crate) fn update_latency(
        &self,
        handle: ClientHandle,
        update: impl FnOnce(&mut lan_mouse_ipc::LinkLatency),
    ) -> bool {
        let mut clients = self.clients.borrow_mut();
        let Some((_, state)) = clients.get_mut(handle as usize) else {
            return false;
        };
        let previous = state.latency;
        update(&mut state.latency);
        previous != state.latency
    }

    pub(crate) fn set_loss_percent(&self, handle: ClientHandle, loss_percent: Option<u8>) {
        if let Some((_, state)) = self.clients.borrow_mut().get_mut(handle as usize) {
            state.loss_percent = loss_percent;
        }
    }

    /// Timestamp (Unix ms) of the last `Pong` received on the outgoing link.
    ///
    /// This is the frontend's proof of a live round-trip: `alive` only reports
    /// whether emulation is enabled on the peer and was set optimistically
    /// right after the handshake, so it must not be used to claim "Connected".
    /// `None` means "no round-trip observed on the current transport".
    pub(crate) fn set_last_pong_at(&self, handle: ClientHandle, timestamp_ms: Option<u64>) {
        if let Some((_, state)) = self.clients.borrow_mut().get_mut(handle as usize) {
            state.last_pong_at = timestamp_ms;
        }
    }

    /// whether the client is currently marked active (receiving our input)
    pub(crate) fn is_active(&self, handle: ClientHandle) -> bool {
        self.clients
            .borrow()
            .get(handle as usize)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
    }

    pub(crate) fn set_peer_hello(
        &self,
        handle: ClientHandle,
        commit: Option<[u8; 8]>,
        proto_version: u8,
        capabilities: u32,
        app_version: Option<lan_mouse_proto::AppVersion>,
    ) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            s.peer_commit = commit;
            s.peer_proto_version = proto_version;
            s.peer_capabilities = capabilities;
            s.peer_caps_known = true;
            s.peer_app_version = app_version;
            if commit.is_none() && proto_version == 0 && app_version.is_none() {
                s.compatibility = lan_mouse_ipc::PeerCompatibility::Unknown;
                return;
            }
            let local = env!("CARGO_PKG_VERSION");
            let local_version = lan_mouse_proto::AppVersion::parse(local).unwrap_or_default();
            let local_commit = crate::config::local_commit();
            let local_commit_text = String::from_utf8_lossy(&local_commit).to_string();
            let peer_commit_text =
                commit.map(|commit| String::from_utf8_lossy(&commit).to_string());
            s.compatibility = lan_mouse_ipc::evaluate_compatibility(
                lan_mouse_proto::PROTO_VERSION,
                proto_version,
                local_version,
                app_version,
                &local_commit_text,
                peer_commit_text.as_deref(),
                false,
            );
        }
    }

    pub(crate) fn peer_compatibility(
        &self,
        handle: ClientHandle,
    ) -> lan_mouse_ipc::PeerCompatibility {
        self.clients
            .borrow()
            .get(handle as usize)
            .map(|(_, state)| state.compatibility.clone())
            .unwrap_or_default()
    }

    /// Record capabilities learned from a `Pong`, before any `Hello` arrives.
    pub(crate) fn set_peer_capabilities(&self, handle: ClientHandle, capabilities: u32) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(handle as usize) {
            s.peer_capabilities = capabilities;
            s.peer_caps_known = true;
        }
    }

    /// Capabilities advertised by the peer, if it reported any.
    pub(crate) fn peer_capabilities(&self, handle: ClientHandle) -> Option<u32> {
        self.clients
            .borrow()
            .get(handle as usize)
            .and_then(|(_, s)| s.peer_caps_known.then_some(s.peer_capabilities))
    }

    /// Whether the peer advertised `cap` in its `Hello`. Peers that have not
    /// completed the handshake yet never match.
    pub(crate) fn peer_supports(&self, handle: ClientHandle, cap: u32) -> bool {
        self.peer_capabilities(handle)
            .is_some_and(|caps| caps & cap != 0)
    }

    pub(crate) fn active_addr(&self, handle: ClientHandle) -> Option<SocketAddr> {
        self.clients
            .borrow()
            .get(handle as usize)
            .and_then(|(_, s)| s.active_addr)
    }

    /// Remember the address whose handshake last succeeded for this client.
    ///
    /// Used by the connection layer to keep reconnects on the address family
    /// that actually works (stable IPv4 or IPv6) and to use the other DNS
    /// answer only as failover.
    pub(crate) fn record_working_addr(&self, handle: ClientHandle, addr: SocketAddr) {
        if self.clients.borrow().contains(handle as usize) {
            self.preferred.borrow_mut().insert(handle, addr);
        }
    }

    /// Address that last established a session for this client, if any.
    pub(crate) fn preferred_addr(&self, handle: ClientHandle) -> Option<SocketAddr> {
        self.preferred.borrow().get(&handle).copied()
    }

    /// Forget the pinned working address (e.g. after a config/hostname change).
    pub(crate) fn clear_preferred_addr(&self, handle: ClientHandle) {
        self.preferred.borrow_mut().remove(&handle);
    }

    pub(crate) fn alive(&self, handle: ClientHandle) -> bool {
        self.clients
            .borrow()
            .get(handle as usize)
            .map(|(_, s)| s.alive)
            .unwrap_or(false)
    }

    pub(crate) fn get_port(&self, handle: ClientHandle) -> Option<u16> {
        self.clients
            .borrow()
            .get(handle as usize)
            .map(|(c, _)| c.port)
    }

    pub(crate) fn get_ips(&self, handle: ClientHandle) -> Option<HashSet<IpAddr>> {
        self.clients
            .borrow()
            .get(handle as usize)
            .map(|(_, s)| s.ips.clone())
    }

    /// The user just asked to connect to `handle`.
    pub(crate) fn note_user_connect(&self, handle: ClientHandle) {
        if self.clients.borrow().contains(handle as usize) {
            self.user_connect
                .borrow_mut()
                .insert(handle, Instant::now());
        }
    }

    /// Whether the user asked to connect to `handle` within
    /// [`USER_CONNECT_WINDOW`].
    pub(crate) fn user_connect_recent(&self, handle: ClientHandle) -> bool {
        self.user_connect
            .borrow()
            .get(&handle)
            .is_some_and(|at| at.elapsed() < USER_CONNECT_WINDOW)
    }

    fn has_wired_ip(&self, handle: ClientHandle, ip: IpAddr) -> bool {
        self.wired
            .borrow()
            .get(&handle)
            .is_some_and(|addrs| addrs.iter().any(|(addr, _)| addr.ip() == ip))
    }

    /// Record a cable address announced by `handle`.
    ///
    /// Returns whether it is new (not just a refresh of a known address).
    /// Non-cable addresses are ignored.
    pub(crate) fn note_wired_addr(&self, handle: ClientHandle, addr: SocketAddr) -> bool {
        self.note_wired_addr_at(handle, addr, Instant::now())
    }

    fn note_wired_addr_at(&self, handle: ClientHandle, addr: SocketAddr, now: Instant) -> bool {
        if !crate::wired::is_wired_path(&addr) || !self.clients.borrow().contains(handle as usize) {
            return false;
        }
        let mut wired = self.wired.borrow_mut();
        let addrs = wired.entry(handle).or_default();
        if let Some(entry) = addrs.iter_mut().find(|(known, _)| *known == addr) {
            entry.1 = now;
            return false;
        }
        addrs.push((addr, now));
        addrs.sort_by_key(|(addr, _)| *addr);
        true
    }

    /// The live cable addresses of `handle`, in a stable order.
    pub(crate) fn wired_addrs(&self, handle: ClientHandle) -> Vec<SocketAddr> {
        self.wired
            .borrow()
            .get(&handle)
            .map(|addrs| addrs.iter().map(|(addr, _)| *addr).collect())
            .unwrap_or_default()
    }

    /// Drop cable addresses whose interface is gone or that were not
    /// announced within [`crate::wired::WIRED_CANDIDATE_TTL`].
    ///
    /// Returns the clients that lost an address.
    pub(crate) fn prune_wired(&self, live_scopes: &HashSet<u32>) -> Vec<ClientHandle> {
        self.prune_wired_at(live_scopes, Instant::now())
    }

    fn prune_wired_at(&self, live_scopes: &HashSet<u32>, now: Instant) -> Vec<ClientHandle> {
        let mut changed = Vec::new();
        self.wired.borrow_mut().retain(|handle, addrs| {
            let before = addrs.len();
            addrs.retain(|(addr, seen)| {
                let SocketAddr::V6(v6) = addr else {
                    return false;
                };
                live_scopes.contains(&v6.scope_id())
                    && now.duration_since(*seen) < crate::wired::WIRED_CANDIDATE_TTL
            });
            if addrs.len() != before {
                changed.push(*handle);
            }
            !addrs.is_empty()
        });
        changed.sort_unstable();
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_ipc::Position;
    use std::net::{IpAddr, Ipv4Addr};

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, last))
    }

    fn config_client(pos: Position, active: bool) -> ConfigClient {
        ConfigClient {
            ips: HashSet::from([ip(10)]),
            hostname: Some("peer".to_string()),
            port: 4242,
            pos,
            active,
            enter_hook: None,
            leave_hook: None,
            sensitivity: 100,
            fingerprint: None,
            edge_mapping: Default::default(),
            placement_changed_at: None,
        }
    }

    #[test]
    fn add_with_config_initializes_state() {
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config_client(Position::Right, true));
        let (config, state) = manager.get_state(handle).expect("client");
        assert_eq!(config.hostname.as_deref(), Some("peer"));
        assert_eq!(config.pos, Position::Right);
        assert!(state.active);
        assert_eq!(state.ips, HashSet::from([ip(10)]));
    }

    #[test]
    fn discovery_fills_only_an_empty_saved_address_list() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        manager.set_hostname(handle, Some("peer".to_string()));
        assert!(manager.learn_address_from_discovery(handle, ip(10)));
        assert_eq!(
            manager.get_ips(handle),
            Some(std::collections::HashSet::from([ip(10)]))
        );
        let (config, _) = manager.get_state(handle).expect("client");
        assert_eq!(
            config.fix_ips,
            vec![ip(10)],
            "the learned address must persist"
        );

        // A user-configured address is never overwritten.
        let configured = manager.add_client();
        manager.set_fix_ips(configured, vec![ip(11)]);
        assert!(!manager.learn_address_from_discovery(configured, ip(12)));
        let (config, _) = manager.get_state(configured).expect("client");
        assert_eq!(config.fix_ips, vec![ip(11)]);

        // IPv6 is ignored, matching the rest of the address bookkeeping.
        let v6 = manager.add_client();
        assert!(!manager.learn_address_from_discovery(v6, "fd00::1".parse().expect("ipv6")));
    }

    #[test]
    fn peer_ip_from_an_incoming_session_is_learned_for_outgoing_dials() {
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config_client(Position::Right, true));
        assert!(
            manager.add_peer_ip(handle, ip(42)),
            "a new peer address must be learned"
        );
        let (_, state) = manager.get_state(handle).expect("client");
        assert!(state.ips.contains(&ip(42)), "learned ip must be dialable");
        assert!(state.dns_ips.contains(&ip(42)));

        assert!(
            !manager.add_peer_ip(handle, ip(42)),
            "the same address must not be added twice"
        );
        assert!(
            !manager.add_peer_ip(handle, ip(10)),
            "an address already configured as a fixed ip is not duplicated"
        );
        assert!(
            !manager.add_peer_ip(handle, "fd00::42".parse().expect("v6")),
            "Lan Mouse is IPv4-only"
        );
        assert_eq!(
            state.ips,
            manager.get_state(handle).expect("client").1.ips,
            "the state exposed to the frontend is updated"
        );
    }

    #[test]
    fn activate_and_deactivate_report_state_changes() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        assert!(manager.activate_client(handle));
        assert!(!manager.activate_client(handle), "already active");
        assert!(manager.is_active(handle));
        assert!(manager.deactivate_client(handle));
        assert!(!manager.deactivate_client(handle), "already inactive");
        assert!(!manager.is_active(handle));
    }

    #[test]
    fn client_at_only_matches_active_clients() {
        let manager = ClientManager::default();
        let inactive = manager.add_with_config(config_client(Position::Left, false));
        let active = manager.add_with_config(config_client(Position::Right, true));
        assert_eq!(manager.client_at(Position::Left), None);
        assert_eq!(manager.client_at(Position::Right), Some(active));
        assert_ne!(inactive, active);
    }

    #[test]
    fn get_client_matches_active_ip_addresses() {
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config_client(Position::Left, true));
        let addr = SocketAddr::new(ip(10), 4242);
        assert_eq!(manager.get_client(addr), Some(handle));
        assert_eq!(manager.get_client(SocketAddr::new(ip(11), 4242)), None);

        manager.deactivate_client(handle);
        assert_eq!(
            manager.get_client(addr),
            None,
            "inactive clients never match"
        );
    }

    #[test]
    fn set_port_keeps_active_addr_in_sync() {
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config_client(Position::Left, true));
        manager.set_active_addr(handle, Some(SocketAddr::new(ip(10), 4242)));
        manager.set_port(handle, 5000);
        assert_eq!(
            manager.active_addr(handle),
            Some(SocketAddr::new(ip(10), 5000))
        );
        assert_eq!(manager.get_port(handle), Some(5000));
    }

    #[test]
    fn ipv6_addresses_never_reach_the_client_state() {
        // Lan Mouse is IPv4-only (product decision): a legacy config with an
        // AAAA address must not make the UI/CLI show an IPv6 endpoint.
        let mut config = config_client(Position::Left, true);
        config.ips = HashSet::from([ip(10), "fd00::10".parse().expect("v6")]);
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config);
        let (_, state) = manager.get_state(handle).expect("client");
        assert_eq!(state.ips, HashSet::from([ip(10)]));

        manager.set_dns_ips(handle, vec!["fd00::11".parse().expect("v6"), ip(11)]);
        let (_, state) = manager.get_state(handle).expect("client");
        assert_eq!(state.ips, HashSet::from([ip(10), ip(11)]));
        assert!(
            state.dns_ips.iter().all(IpAddr::is_ipv4),
            "AAAA answers must be filtered before they reach the state"
        );
    }

    #[test]
    fn set_hostname_clears_resolution_state() {
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config_client(Position::Left, true));
        manager.set_dns_ips(handle, vec![ip(11)]);
        manager.set_active_addr(handle, Some(SocketAddr::new(ip(11), 4242)));
        assert!(manager.get_ips(handle).expect("ips").contains(&ip(11)));

        assert!(manager.set_hostname(handle, Some("renamed".to_string())));
        let (config, state) = manager.get_state(handle).expect("client");
        assert_eq!(config.hostname.as_deref(), Some("renamed"));
        assert!(state.dns_ips.is_empty());
        assert_eq!(state.active_addr, None);
        assert_eq!(state.ips, HashSet::from([ip(10)]), "only fixed ips remain");
    }

    #[test]
    fn setting_the_same_hostname_is_a_no_op() {
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config_client(Position::Left, true));
        assert!(!manager.set_hostname(handle, Some("peer".to_string())));
    }

    #[test]
    fn set_pos_reports_capture_change_only_for_active_clients() {
        let manager = ClientManager::default();
        let active = manager.add_with_config(config_client(Position::Left, true));
        let inactive = manager.add_with_config(config_client(Position::Top, false));
        assert!(manager.set_pos(active, Position::Bottom));
        assert!(!manager.set_pos(active, Position::Bottom), "unchanged");
        assert!(!manager.set_pos(inactive, Position::Right));
        assert_eq!(manager.get_pos(active), Some(Position::Bottom));
    }

    #[test]
    fn a_config_with_addresses_is_dialable_immediately() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        manager.set_config(
            handle,
            ClientConfig {
                fix_ips: vec![ip(10)],
                port: 4242,
                ..Default::default()
            },
        );
        assert_eq!(
            manager.get_ips(handle),
            Some(HashSet::from([ip(10)])),
            "the Network page adds a client in one step; it must be dialable"
        );
        // replacing the config replaces the address set
        manager.set_config(handle, ClientConfig::default());
        assert_eq!(manager.get_ips(handle), Some(HashSet::new()));
    }

    #[test]
    fn rtt_uses_an_exponential_moving_average() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        manager.set_rtt_ms(handle, Some(100));
        assert_eq!(manager.get_state(handle).unwrap().1.rtt_ms, Some(100));
        manager.set_rtt_ms(handle, Some(200));
        assert_eq!(manager.get_state(handle).unwrap().1.rtt_ms, Some(125));
        manager.set_rtt_ms(handle, Some(200));
        assert_eq!(manager.get_state(handle).unwrap().1.rtt_ms, Some(143));
        manager.set_rtt_ms(handle, None);
        assert_eq!(
            manager.get_state(handle).unwrap().1.rtt_ms,
            Some(143),
            "no sample keeps the previous value"
        );
    }

    #[test]
    fn capability_queries_require_a_hello() {
        use lan_mouse_proto::capabilities::{CLIPBOARD, ENTER_ACK};

        let manager = ClientManager::default();
        let handle = manager.add_client();

        // No handshake yet: never assume a peer supports an extension.
        assert_eq!(manager.peer_capabilities(handle), None);
        assert!(!manager.peer_supports(handle, ENTER_ACK));
        assert!(!manager.peer_supports(handle, CLIPBOARD));

        // A legacy peer decodes with version 0 and no capabilities.
        manager.set_peer_hello(handle, Some(*b"legacy00"), 0, 0, None);
        assert_eq!(manager.peer_capabilities(handle), Some(0));
        assert!(!manager.peer_supports(handle, ENTER_ACK));
        assert!(!manager.peer_supports(handle, CLIPBOARD));

        // A peer from this fork advertises both extensions.
        manager.set_peer_hello(handle, Some(*b"fork0000"), 1, ENTER_ACK | CLIPBOARD, None);
        assert!(manager.peer_supports(handle, ENTER_ACK));
        assert!(manager.peer_supports(handle, CLIPBOARD));
        assert!(!manager.peer_supports(handle, lan_mouse_proto::capabilities::TIME_SYNC));
    }

    #[test]
    fn peer_hello_and_reset_are_stored() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        manager.set_peer_hello(handle, Some(*b"abcd1234"), 1, 0b101, None);
        let (_, state) = manager.get_state(handle).expect("client");
        assert_eq!(state.peer_commit, Some(*b"abcd1234"));
        assert_eq!(state.peer_proto_version, 1);
        assert_eq!(state.peer_capabilities, 0b101);

        manager.set_peer_hello(handle, None, 0, 0, None);
        let (_, state) = manager.get_state(handle).expect("client");
        assert_eq!(state.peer_commit, None);
        assert_eq!(state.peer_proto_version, 0);
    }

    #[test]
    fn peer_hello_derives_version_compatibility() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let local = lan_mouse_proto::AppVersion::parse(env!("CARGO_PKG_VERSION")).expect("version");

        manager.set_peer_hello(
            handle,
            Some(*b"incompat"),
            lan_mouse_proto::PROTO_VERSION,
            0,
            Some(lan_mouse_proto::AppVersion::new(local.major + 1, 0, 0)),
        );
        assert!(manager.peer_compatibility(handle).incompatible());

        manager.set_peer_hello(
            handle,
            Some(*b"diffbuil"),
            lan_mouse_proto::PROTO_VERSION,
            0,
            Some(local),
        );
        assert!(manager.peer_compatibility(handle).warning().is_some());

        manager.set_peer_hello(handle, None, 0, 0, None);
        assert_eq!(
            manager.peer_compatibility(handle),
            lan_mouse_ipc::PeerCompatibility::Unknown
        );
    }

    #[test]
    fn registered_and_active_lists_track_state() {
        let manager = ClientManager::default();
        let a = manager.add_with_config(config_client(Position::Left, true));
        let b = manager.add_with_config(config_client(Position::Right, false));
        assert_eq!(manager.registered_clients().len(), 2);
        assert_eq!(manager.active_clients(), vec![a]);
        manager.activate_client(b);
        let mut active = manager.active_clients();
        active.sort();
        assert_eq!(active, vec![a, b]);
    }

    #[test]
    fn remove_client_returns_its_state() {
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config_client(Position::Left, true));
        let (config, state) = manager.remove_client(handle).expect("removed");
        assert_eq!(config.pos, Position::Left);
        assert!(state.active);
        assert!(manager.get_state(handle).is_none());
        assert!(manager.remove_client(handle).is_none());
    }

    #[test]
    fn deactivate_clears_live_connection_state() {
        let manager = ClientManager::default();
        let handle = manager.add_with_config(config_client(Position::Left, true));
        manager.set_active_addr(handle, Some(SocketAddr::new(ip(10), 4242)));
        manager.set_alive(handle, true);
        manager.set_rtt_ms(handle, Some(15));
        manager.set_last_pong_at(handle, Some(1_700_000_000_123));
        assert!(manager.deactivate_client(handle));
        let (_, state) = manager.get_state(handle).expect("client");
        assert!(!state.active);
        assert_eq!(state.active_addr, None);
        assert!(!state.alive);
        assert_eq!(state.rtt_ms, None);
        assert_eq!(
            state.last_pong_at, None,
            "a deactivated link carries no round-trip proof"
        );
    }

    #[test]
    fn last_pong_at_starts_empty_and_tracks_the_link() {
        let manager = ClientManager::default();
        let handle = manager.add_client();

        // Default/legacy state: no Pong observed yet.
        let (_, state) = manager.get_state(handle).expect("client");
        assert_eq!(state.last_pong_at, None);

        // A Pong on the current transport records its wall-clock timestamp.
        manager.set_last_pong_at(handle, Some(1_700_000_000_123));
        let (_, state) = manager.get_state(handle).expect("client");
        assert_eq!(state.last_pong_at, Some(1_700_000_000_123));

        // Losing the transport clears it: the frontend must fall back to
        // "no proof" instead of showing a stale "Connected".
        manager.set_last_pong_at(handle, None);
        let (_, state) = manager.get_state(handle).expect("client");
        assert_eq!(state.last_pong_at, None);
    }

    #[test]
    fn last_pong_at_ignores_unknown_handles() {
        let manager = ClientManager::default();
        // Must be a no-op, not a panic (same as the other setters).
        manager.set_last_pong_at(9, Some(42));
        assert!(manager.get_state(9).is_none());
    }

    #[test]
    fn upgrade_hostname_from_discovery_replaces_ip_or_blank_only() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        manager.set_fix_ips(handle, vec![ip(10)]);
        manager.set_hostname(handle, Some("192.168.1.10".to_string()));
        manager.set_active_addr(handle, Some(SocketAddr::new(ip(10), 4242)));

        // Replacing an IP-only hostname preserves active_addr and upgrades the name.
        assert!(manager.upgrade_hostname_from_discovery(handle, "workstation"));
        let (config, state) = manager.get_state(handle).expect("client");
        assert_eq!(config.hostname.as_deref(), Some("workstation"));
        assert_eq!(state.active_addr, Some(SocketAddr::new(ip(10), 4242)));

        // Once the client has a real hostname, discovery does not overwrite it.
        assert!(!manager.upgrade_hostname_from_discovery(handle, "other-name"));
        let (config, _) = manager.get_state(handle).expect("client");
        assert_eq!(config.hostname.as_deref(), Some("workstation"));
    }

    #[test]
    fn find_by_ip_matches_inactive_and_active_clients() {
        let manager = ClientManager::default();
        let inactive = manager.add_with_config(config_client(Position::Left, false));
        assert_eq!(manager.find_by_ip(ip(10)), Some(inactive));
        assert_eq!(manager.find_by_ip(ip(99)), None);
    }

    #[test]
    fn working_address_is_remembered_per_client() {
        let manager = ClientManager::default();
        let a = manager.add_client();
        let b = manager.add_client();
        let v4 = SocketAddr::new(ip(10), 4242);
        let v6 = SocketAddr::new("fd00::10".parse().unwrap(), 4242);

        assert_eq!(manager.preferred_addr(a), None);
        manager.record_working_addr(a, v4);
        manager.record_working_addr(b, v6);
        assert_eq!(manager.preferred_addr(a), Some(v4));
        assert_eq!(manager.preferred_addr(b), Some(v6));

        // A later fallback success replaces the remembered address.
        manager.record_working_addr(a, v6);
        assert_eq!(manager.preferred_addr(a), Some(v6));

        manager.clear_preferred_addr(a);
        assert_eq!(manager.preferred_addr(a), None);
    }

    #[test]
    fn working_address_does_not_leak_into_a_reused_handle() {
        let manager = ClientManager::default();
        let removed = manager.add_with_config(config_client(Position::Left, true));
        manager.record_working_addr(removed, SocketAddr::new(ip(10), 4242));
        manager.remove_client(removed);

        // Slab may hand out the same handle again; the old session's address
        // must not become the new client's preferred one.
        let recreated = manager.add_with_config(config_client(Position::Right, true));
        assert_eq!(manager.preferred_addr(recreated), None);
    }

    #[test]
    fn record_working_addr_ignores_unknown_handles() {
        let manager = ClientManager::default();
        manager.record_working_addr(7, SocketAddr::new(ip(10), 4242));
        assert_eq!(manager.preferred_addr(7), None);
        assert!(manager.get_state(7).is_none());
    }

    fn scoped(ip: &str, scope: u32) -> SocketAddr {
        SocketAddr::V6(std::net::SocketAddrV6::new(
            ip.parse().expect("v6"),
            4242,
            0,
            scope,
        ))
    }

    #[test]
    fn cable_addresses_are_kept_apart_from_the_configured_ips() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let cable = scoped("fe80::2", 7);
        assert!(manager.note_wired_addr(handle, cable));
        assert!(
            !manager.note_wired_addr(handle, cable),
            "a refresh is not new"
        );
        assert_eq!(manager.wired_addrs(handle), vec![cable]);
        assert!(manager.get_ips(handle).expect("client").is_empty());
        assert_eq!(manager.find_by_ip(cable.ip()), Some(handle));
    }

    #[test]
    fn only_scoped_link_local_addresses_are_cable_candidates() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        assert!(!manager.note_wired_addr(handle, "192.168.1.2:4242".parse().expect("v4")));
        assert!(!manager.note_wired_addr(handle, scoped("fe80::2", 0)));
        assert!(!manager.note_wired_addr(handle, scoped("2001:db8::2", 7)));
        assert!(manager.wired_addrs(handle).is_empty());
    }

    #[test]
    fn cable_addresses_expire_and_follow_the_interface() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let start = Instant::now();
        manager.note_wired_addr_at(handle, scoped("fe80::2", 7), start);
        manager.note_wired_addr_at(handle, scoped("fe80::3", 8), start);
        let live = HashSet::from([7, 8]);
        assert!(manager.prune_wired_at(&live, start).is_empty());
        // Interface 8 went away (cable unplugged).
        assert_eq!(
            manager.prune_wired_at(&HashSet::from([7]), start),
            vec![handle]
        );
        assert_eq!(manager.wired_addrs(handle), vec![scoped("fe80::2", 7)]);
        // The peer stopped announcing.
        let later = start + crate::wired::WIRED_CANDIDATE_TTL;
        assert_eq!(manager.prune_wired_at(&live, later), vec![handle]);
        assert!(manager.wired_addrs(handle).is_empty());
    }

    #[test]
    fn removing_a_client_forgets_its_cable_addresses() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        manager.note_wired_addr(handle, scoped("fe80::2", 7));
        manager.remove_client(handle);
        let reused = manager.add_client();
        assert_eq!(reused, handle);
        assert!(manager.wired_addrs(reused).is_empty());
    }

    #[test]
    fn a_user_connect_is_remembered_per_client_and_forgotten_on_removal() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        assert!(!manager.user_connect_recent(handle), "nobody asked yet");
        manager.note_user_connect(handle);
        assert!(manager.user_connect_recent(handle));
        manager.remove_client(handle);
        let reused = manager.add_client();
        assert!(!manager.user_connect_recent(reused));
        // an unknown handle is ignored
        manager.note_user_connect(99);
        assert!(!manager.user_connect_recent(99));
    }

    #[test]
    fn the_offline_clock_runs_only_while_the_peer_never_answers() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let since = |m: &ClientManager| m.get_state(handle).expect("client").1.unreachable_since;
        // Off: nothing to report.
        manager.note_peer_unanswered(handle, false);
        assert_eq!(since(&manager), None);

        manager.activate_client(handle);
        manager.note_peer_unanswered(handle, false);
        let first = since(&manager).expect("an unanswered dial starts the clock");
        manager.note_peer_unanswered(handle, false);
        assert_eq!(since(&manager), Some(first), "later dials keep the start");

        // An answer, even a refusal, means the PC is up.
        manager.clear_unreachable(handle);
        assert_eq!(since(&manager), None);

        // A link that drops starts it again; a new link stops it.
        let addr = SocketAddr::new(ip(10), 4242);
        manager.set_active_addr(handle, Some(addr));
        assert_eq!(since(&manager), None);
        manager.set_active_addr(handle, None);
        assert!(since(&manager).is_some(), "the link dropped");
        manager.set_active_addr(handle, Some(addr));
        assert_eq!(since(&manager), None);

        // Turning the client off forgets it.
        manager.set_active_addr(handle, None);
        manager.deactivate_client(handle);
        assert_eq!(since(&manager), None);
    }

    #[test]
    fn a_closed_port_is_reported_until_the_peer_answers() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let closed = |m: &ClientManager| m.get_state(handle).expect("client").1.peer_port_closed;
        manager.activate_client(handle);
        manager.note_peer_unanswered(handle, true);
        assert!(closed(&manager), "up, but Lan Mouse is not running there");
        // The latest dial decides: silence now means it may be off.
        manager.note_peer_unanswered(handle, false);
        assert!(!closed(&manager));
        manager.note_peer_unanswered(handle, true);
        manager.clear_unreachable(handle);
        assert!(!closed(&manager), "it answered");
        manager.note_peer_unanswered(handle, true);
        manager.set_active_addr(handle, Some(SocketAddr::new(ip(10), 4242)));
        assert!(!closed(&manager), "linked");
    }
}
