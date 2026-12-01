//! Direct cable between two machines.
//!
//! A plain Ethernet cable between two PCs has no DHCP server, so neither side
//! gets a routable IPv4 address. Both still have an IPv6 link-local address
//! (`fe80::/10`) on the cable, which needs no configuration at all. Lan Mouse
//! uses those addresses for the cable path only:
//!
//! - discovery announces over a link-local multicast group on every wired
//!   interface ([`crate::discovery::wired_beacon_task`]),
//! - the listener accepts on each wired link-local address,
//! - the connection layer dials a peer's cable address first and moves a live
//!   link onto the cable when it appears (and back when it goes away).
//!
//! Everything else stays IPv4-only. Link-local addresses on wireless
//! interfaces are ignored on purpose: Wi-Fi already has IPv4, and a second
//! wireless path would only reintroduce address flapping.
//!
//! On Linux, NetworkManager tears a cable down when DHCP fails and removes its
//! link-local address too; [`nm_direct`] keeps such a cable usable.

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use lan_mouse_ipc::LinkKind;

#[cfg(target_os = "linux")]
pub(crate) mod nm_direct;

/// Link-local multicast group of the cable announcements ("LM" "DC").
///
/// `ff02::/16` never leaves the link, so announcements stay on the cable.
pub(crate) const WIRED_GROUP: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0x4c4d, 0x4443);

/// How often a cable announcement is repeated.
pub(crate) const WIRED_ANNOUNCE_INTERVAL: Duration = Duration::from_secs(3);

/// A cable candidate that was not announced again within this time is
/// dropped (peer gone, cable unplugged on the far side).
pub(crate) const WIRED_CANDIDATE_TTL: Duration = Duration::from_secs(10);

/// One wired interface that has an IPv6 link-local address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WiredLink {
    pub name: String,
    /// Interface index, the scope id of link-local addresses on this link.
    pub index: u32,
    /// This machine's link-local address on the interface.
    pub addr: Ipv6Addr,
    /// The address will not change under us (see [`is_settled`]). An
    /// unsettled link is only listened on for discovery: nothing is
    /// announced, accepted or moved onto it.
    pub settled: bool,
}

/// Network-manager view of the wired devices, see [`is_settled`].
#[derive(Default)]
struct Settling {
    /// devices a network manager decides about
    tracked: HashSet<String>,
    /// tracked devices whose configuration is final
    settled: HashSet<String>,
}

static SETTLING: LazyLock<Mutex<Settling>> = LazyLock::new(Default::default);

/// Whether the addresses of `interface` are final.
///
/// On Linux, NetworkManager gives a cable a different link-local address per
/// profile: one while its own profile waits for DHCP, another once the
/// direct-cable profile takes over. A link moved onto the first address
/// would break seconds later. [`nm_direct`] therefore tracks every Ethernet
/// device and marks it settled only once NetworkManager is done with it.
/// Devices nobody tracks (other systems, no NetworkManager) are settled.
pub(crate) fn is_settled(interface: &str) -> bool {
    let settling = SETTLING.lock().unwrap_or_else(|e| e.into_inner());
    !settling.tracked.contains(interface) || settling.settled.contains(interface)
}

/// Stop tracking every device: no network manager decides about them.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn untrack_all() {
    let mut settling = SETTLING.lock().unwrap_or_else(|e| e.into_inner());
    settling.tracked.clear();
    settling.settled.clear();
}

/// Record the network manager's view of one device.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn set_settled(interface: &str, settled: bool) {
    let mut settling = SETTLING.lock().unwrap_or_else(|e| e.into_inner());
    settling.tracked.insert(interface.to_owned());
    if settled {
        settling.settled.insert(interface.to_owned());
    } else {
        settling.settled.remove(interface);
    }
}

/// Whether `ip` is an IPv6 link-local unicast address (`fe80::/10`).
pub(crate) fn is_link_local_v6(ip: &Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

/// Whether `addr` is a scoped IPv6 link-local address, i.e. a cable path.
pub(crate) fn is_wired_path(addr: &SocketAddr) -> bool {
    match addr {
        SocketAddr::V6(v6) => is_link_local_v6(v6.ip()) && v6.scope_id() != 0,
        SocketAddr::V4(_) => false,
    }
}

/// Wired interfaces that are up and have a link-local address.
pub(crate) fn wired_links() -> Vec<WiredLink> {
    let Ok(addrs) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut links = addrs
        .into_iter()
        .filter_map(|iface| {
            let if_addrs::IfAddr::V6(v6) = &iface.addr else {
                return None;
            };
            if !is_link_local_v6(&v6.ip) || !iface.is_oper_up() {
                return None;
            }
            if crate::discovery::is_virtual_interface(&iface.name)
                || crate::discovery::link_kind_of(&iface.name) != LinkKind::Wired
            {
                return None;
            }
            Some(WiredLink {
                index: iface.index?,
                addr: v6.ip,
                settled: is_settled(&iface.name),
                name: iface.name,
            })
        })
        .collect::<Vec<_>>();
    links.sort_by_key(|link| (link.index, link.addr));
    links.dedup();
    links
}

/// Scope ids (interface indices) of the current wired links.
pub(crate) fn wired_scopes(links: &[WiredLink]) -> HashSet<u32> {
    links.iter().map(|link| link.index).collect()
}

/// The listener address for one wired link.
pub(crate) fn listen_addr(link: &WiredLink, port: u16) -> SocketAddr {
    SocketAddr::V6(SocketAddrV6::new(link.addr, port, 0, link.index))
}

/// Whether `ip` is one of this machine's own cable addresses.
pub(crate) fn is_own_wired_ip(links: &[WiredLink], ip: IpAddr) -> bool {
    match ip {
        IpAddr::V6(ip) => links.iter().any(|link| link.addr == ip),
        IpAddr::V4(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_local_detection_covers_the_whole_prefix() {
        assert!(is_link_local_v6(&"fe80::1".parse().unwrap()));
        assert!(is_link_local_v6(&"febf::1".parse().unwrap()));
        assert!(!is_link_local_v6(&"fec0::1".parse().unwrap()));
        assert!(!is_link_local_v6(&"2001:db8::1".parse().unwrap()));
        assert!(!is_link_local_v6(&WIRED_GROUP));
    }

    #[test]
    fn only_scoped_link_local_addresses_are_cable_paths() {
        let scoped = SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 4242, 0, 3));
        let unscoped = SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 4242, 0, 0));
        let global = SocketAddr::V6(SocketAddrV6::new(
            "2001:db8::2".parse().unwrap(),
            4242,
            0,
            3,
        ));
        let v4: SocketAddr = "192.168.1.2:4242".parse().unwrap();
        assert!(is_wired_path(&scoped));
        assert!(!is_wired_path(&unscoped));
        assert!(!is_wired_path(&global));
        assert!(!is_wired_path(&v4));
    }

    #[test]
    fn group_is_link_scoped_multicast() {
        assert!(WIRED_GROUP.is_multicast());
        // ff02::/16: scope 2 = link-local, never routed off the cable.
        assert_eq!(WIRED_GROUP.segments()[0], 0xff02);
    }

    #[test]
    fn untracked_devices_are_settled_and_tracked_ones_follow_the_manager() {
        assert!(is_settled("test-untracked0"));
        set_settled("test-tracked0", false);
        assert!(!is_settled("test-tracked0"));
        set_settled("test-tracked0", true);
        assert!(is_settled("test-tracked0"));
        set_settled("test-tracked0", false);
        assert!(!is_settled("test-tracked0"));
    }

    #[test]
    fn untracking_settles_every_device() {
        set_settled("test-tracked1", false);
        untrack_all();
        assert!(is_settled("test-tracked1"));
    }
}
