//! Two PCs on a network of their own: finding each other, and the direct
//! cable taking over from the Wi-Fi.
//!
//! Run through `sudo scripts/netns.sh --test`: it needs root to create
//! network namespaces. Without `LAN_MOUSE_NETNS` every test returns at once.
//! The networks are virtual and not connected to the real one.
#![cfg(target_os = "linux")]

mod real_pc;

use std::{
    process::Command,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use real_pc::Pc;

fn ip(args: &str) {
    let output = Command::new("ip")
        .args(args.split_whitespace())
        .output()
        .expect("run ip");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "ip {args}: {error}");
}

/// Network namespaces, one per PC, removed with the test.
struct Network {
    prefix: String,
    names: Vec<&'static str>,
}

impl Network {
    fn new(names: &[&'static str]) -> Option<Self> {
        if std::env::var_os("LAN_MOUSE_NETNS").is_none() {
            eprintln!("skipped: run through sudo scripts/netns.sh --test");
            return None;
        }
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let network = Self {
            prefix: format!("lmt{}-{n}-", std::process::id()),
            names: names.to_vec(),
        };
        for name in names {
            ip(&format!("netns add {}", network.ns(name)));
            network.on(name, "link set lo up");
        }
        Some(network)
    }

    fn ns(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    /// `ip <args>` on that PC.
    fn on(&self, name: &str, args: &str) {
        ip(&format!("-n {} {args}", self.ns(name)));
    }

    /// Connect two PCs through an interface called `interface` on both.
    fn connect(&self, interface: &str, a: &str, b: &str) {
        let (on_a, on_b) = (self.ns(a), self.ns(b));
        ip(&format!(
            "link add {interface} netns {on_a} type veth peer name {interface} netns {on_b}"
        ));
        for name in [a, b] {
            self.on(name, &format!("link set {interface} up"));
        }
    }

    fn address(&self, name: &str, interface: &str, address: &str) {
        // a broadcast address, as a DHCP lease has
        self.on(
            name,
            &format!("addr add {address}/24 broadcast + dev {interface}"),
        );
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        for name in &self.names {
            let _ = Command::new("ip")
                .args(["netns", "del", &self.ns(name)])
                .status();
        }
    }
}

fn line<'a>(text: &'a str, address: &str) -> &'a str {
    text.lines()
        .find(|line| line.split_whitespace().next() == Some(address))
        .unwrap_or_else(|| panic!("{address} is not in:\n{text}"))
}

/// "Find PCs" lists the one with Lan Mouse, another host as a plain one, and never this PC itself.
#[test]
fn scanning_finds_the_other_pc_and_tells_it_from_a_printer() {
    let Some(network) = Network::new(&["a", "b", "printer"]) else {
        return;
    };
    network.connect("eth0", "a", "b");
    network.address("a", "eth0", "10.77.1.1");
    // above the middle of the range, where an old scan did not look
    network.address("b", "eth0", "10.77.1.200");
    network.connect("eth1", "a", "printer");
    network.address("a", "eth1", "10.77.2.1");
    network.address("printer", "eth1", "10.77.2.9");
    let mut a = Pc::in_netns("net-a", &network.ns("a"));
    let mut b = Pc::in_netns("net-b", &network.ns("b"));
    a.start();
    b.start();

    let found = a.ok(&["scan"]);
    let other = line(&found, "10.77.1.200");
    for part in ["lan-mouse", "wired", env!("CARGO_PKG_VERSION")] {
        assert!(other.contains(part), "{part:?} not in {other:?}");
    }
    assert!(!other.contains("configured"), "{other:?}");
    let printer = line(&found, "10.77.2.9");
    assert!(!printer.contains("lan-mouse"), "{printer:?}");
    for own in ["10.77.1.1", "10.77.2.1"] {
        assert!(
            found
                .lines()
                .all(|l| l.split_whitespace().next() != Some(own)),
            "this PC is in its own list:\n{found}"
        );
    }

    // found, added by its address, and shown as configured from then on
    a.ok(&["add-client", "--ips", "10.77.1.200", "--position", "right"]);
    let found = a.ok(&["scan"]);
    let other = line(&found, "10.77.1.200");
    assert!(other.contains("configured"), "{other:?}");
}

/// A PC is a plain host until its program starts; the next scan knows, and
/// that it is on the Wi-Fi.
#[test]
fn a_pc_that_starts_later_is_found_by_a_new_scan() {
    let Some(network) = Network::new(&["a", "b"]) else {
        return;
    };
    network.connect("wlan0", "a", "b");
    network.address("a", "wlan0", "10.77.3.1");
    network.address("b", "wlan0", "10.77.3.2");
    let mut a = Pc::in_netns("later-a", &network.ns("a"));
    a.start();
    assert!(!line(&a.ok(&["scan"]), "10.77.3.2").contains("lan-mouse"));
    let mut b = Pc::in_netns("later-b", &network.ns("b"));
    b.start();
    let found = a.ok(&["scan"]);
    let other = line(&found, "10.77.3.2");
    assert!(other.contains("lan-mouse"), "{other:?}");
    assert!(other.contains("wireless"), "{other:?}");
}

/// Both PCs are linked over the Wi-Fi. A cable between them, with no address
/// configured on it, takes the link over; unplugged, the Wi-Fi has it again;
/// and with the cable back the Wi-Fi may go.
#[test]
fn a_direct_cable_takes_the_link_over_and_gives_it_back() {
    let Some(network) = Network::new(&["a", "b"]) else {
        return;
    };
    network.connect("wlan0", "a", "b");
    network.address("a", "wlan0", "10.77.4.1");
    network.address("b", "wlan0", "10.77.4.2");
    let mut a = Pc::in_netns("cable-a", &network.ns("a"));
    let mut b = Pc::in_netns("cable-b", &network.ns("b"));
    let client = |side: &str, address: &str| {
        format!(
            "[[clients]]\nposition = \"{side}\"\nips = [\"{address}\"]\nport = 4242\n\
             activate_on_startup = true\n"
        )
    };
    a.configure(&client("right", "10.77.4.2"));
    b.configure(&client("left", "10.77.4.1"));
    b.start();
    b.ok(&["trust", "10.77.4.0/24"]);
    a.start();
    a.ok(&["trust", "10.77.4.0/24"]);
    for pc in [&a, &b] {
        pc.ok(&["activate", "0"]);
    }
    let on_wifi = || {
        for pc in [&a, &b] {
            pc.wait("linked over the Wi-Fi", |pc| {
                let list = pc.ok(&["list"]);
                list.contains("status: connected") && !list.contains("fe80")
            });
        }
    };
    let on_cable = || {
        for pc in [&a, &b] {
            pc.wait("linked over the cable", |pc| {
                let list = pc.ok(&["list"]);
                list.contains("out=[fe80::") || list.contains("to [fe80::")
            });
        }
    };
    on_wifi();

    network.connect("eth0", "a", "b");
    on_cable();
    network.on("a", "link set eth0 down");
    on_wifi();
    network.on("a", "link set eth0 up");
    on_cable();
    network.on("a", "link set wlan0 down");
    std::thread::sleep(Duration::from_secs(6));
    on_cable();
    assert!(a.ok(&["list"]).contains("status: connected"));
}
