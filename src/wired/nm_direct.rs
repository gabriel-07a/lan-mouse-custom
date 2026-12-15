//! Keep a direct cable usable under NetworkManager.
//!
//! A cable between two PCs has no DHCP server. NetworkManager's default
//! profile waits for DHCP, fails after ~45 s, retries a few times and then
//! leaves the interface disconnected, removing its IPv6 link-local address
//! too. Without that address Lan Mouse cannot use the cable at all.
//!
//! This task owns one NetworkManager profile, [`PROFILE_NAME`]: IPv6
//! link-local only, no gateway, never auto-connected, owned by the current
//! user (so creating and activating it needs no administrator password under
//! NetworkManager's default polkit rules). It is activated on a wired device
//! only when that cable has carrier but no IPv4 address and either
//!
//! - NetworkManager gave up on it (disconnected/failed), or
//! - a Lan Mouse peer was heard on it and DHCP has not answered for a while.
//!
//! A cable into a router gets DHCP quickly and is never touched. Unplugging
//! the cable deactivates the profile; the next plug starts with the user's own
//! profile again. A device the user disconnected by hand (NetworkManager
//! clears its autoconnect flag) is left alone.
//!
//! The package's `prerm` deletes the profile on uninstall.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use async_trait::async_trait;
use tokio::{process::Command, time::Instant};
use tokio_util::sync::CancellationToken;

/// Name of the NetworkManager profile this module manages. Also used by the
/// Debian package scripts; keep them in sync.
pub(crate) const PROFILE_NAME: &str = "Lan Mouse direct cable";

/// How often wired devices are checked.
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How long a disconnected/failed cable is left to NetworkManager first.
const GAVE_UP_GRACE: Duration = Duration::from_secs(3);

/// How long DHCP may take on a cable where a peer was heard. A router's DHCP
/// answers well within this; a direct cable never does.
const DHCP_GRACE: Duration = Duration::from_secs(8);

/// A peer announcement counts as "on this cable now" for this long.
const PEER_SEEN_TTL: Duration = Duration::from_secs(10);

/// After activating the profile on a device, wait this long before trying it
/// again on the same device.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// Upper bound for one `nmcli` call (activation waits for the device).
const NMCLI_TIMEOUT: Duration = Duration::from_secs(20);

/// NetworkManager device states (`NMDeviceState`).
const NM_UNMANAGED: u32 = 10;
const NM_UNAVAILABLE: u32 = 20;
const NM_DISCONNECTED: u32 = 30;
const NM_ACTIVATED: u32 = 100;
const NM_FAILED: u32 = 120;

/// What is known about one wired device at one check.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeviceFacts {
    carrier: bool,
    has_ipv4: bool,
    /// `NMDeviceState` code
    state: u32,
    /// the active profile's name, if any
    connection: Option<String>,
    /// false once the user disconnected the device by hand
    autoconnect: bool,
}

/// Whether NetworkManager is done configuring the device, i.e. its
/// link-local address will not change (see [`crate::wired::is_settled`]).
fn is_settled(facts: &DeviceFacts) -> bool {
    facts.carrier && (facts.has_ipv4 || matches!(facts.state, NM_ACTIVATED | NM_UNMANAGED))
}

/// Whether the direct-cable profile should be activated on a device.
///
/// `stuck_for` is how long the device has had carrier but no IPv4 address;
/// `peer_seen` whether a Lan Mouse peer was heard on it recently.
fn should_activate(facts: &DeviceFacts, stuck_for: Duration, peer_seen: bool) -> bool {
    if !facts.carrier || facts.has_ipv4 || !facts.autoconnect {
        return false;
    }
    if facts.connection.as_deref() == Some(PROFILE_NAME) {
        return false;
    }
    match facts.state {
        NM_UNMANAGED | NM_UNAVAILABLE => false,
        // A connected cable without IPv4 is the user's choice (IPv6-only
        // network, static setup without IPv4): leave it alone.
        NM_ACTIVATED => false,
        NM_DISCONNECTED | NM_FAILED => stuck_for >= GAVE_UP_GRACE,
        // Still activating (waiting for DHCP).
        _ => peer_seen && stuck_for >= DHCP_GRACE,
    }
}

/// The PC whose cables are watched: this one, or a pretend one in tests.
#[async_trait(?Send)]
trait Host {
    /// Physical Ethernet devices, wireless and virtual interfaces excluded.
    fn ethernet_devices(&self) -> Vec<String>;
    fn has_carrier(&self, device: &str) -> bool;
    fn has_ipv4(&self, device: &str) -> bool;
    /// The output of `nmcli <args>`, `None` when it failed.
    async fn nmcli(&self, args: &[&str]) -> Option<String>;
    /// See [`crate::wired::set_settled`].
    fn set_settled(&self, device: &str, settled: bool);
    /// See [`crate::wired::untrack_all`].
    fn untrack_all(&self);
}

struct ThisPc {
    sysfs: PathBuf,
    nmcli: PathBuf,
}

impl Default for ThisPc {
    fn default() -> Self {
        Self {
            sysfs: "/sys/class/net".into(),
            nmcli: "nmcli".into(),
        }
    }
}

#[async_trait(?Send)]
impl Host for ThisPc {
    fn ethernet_devices(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.sysfs) else {
            return Vec::new();
        };
        let mut devices = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                let base = self.sysfs.join(name);
                // ARPHRD_ETHER, backed by hardware, not a radio.
                std::fs::read_to_string(base.join("type")).is_ok_and(|t| t.trim() == "1")
                    && base.join("device").exists()
                    && !base.join("wireless").exists()
                    && !crate::discovery::is_virtual_interface(name)
            })
            .collect::<Vec<_>>();
        devices.sort();
        devices
    }

    fn has_carrier(&self, device: &str) -> bool {
        std::fs::read_to_string(self.sysfs.join(device).join("carrier"))
            .is_ok_and(|carrier| carrier.trim() == "1")
    }

    fn has_ipv4(&self, device: &str) -> bool {
        if_addrs::get_if_addrs().is_ok_and(|addrs| {
            addrs
                .iter()
                .any(|iface| iface.name == device && matches!(iface.addr, if_addrs::IfAddr::V4(_)))
        })
    }

    async fn nmcli(&self, args: &[&str]) -> Option<String> {
        run_nmcli(&self.nmcli, args).await
    }

    fn set_settled(&self, device: &str, settled: bool) {
        crate::wired::set_settled(device, settled);
    }

    fn untrack_all(&self) {
        crate::wired::untrack_all();
    }
}

/// Run `nmcli` with stable (untranslated) output.
async fn run_nmcli(program: &Path, args: &[&str]) -> Option<String> {
    let run = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(NMCLI_TIMEOUT, run).await {
        Ok(Ok(output)) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(Ok(output)) => {
            log::debug!(
                "nmcli {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            None
        }
        Ok(Err(e)) => {
            log::debug!("nmcli {args:?} could not run: {e}");
            None
        }
        Err(_) => {
            log::debug!("nmcli {args:?} timed out");
            None
        }
    }
}

/// Parse `nmcli -t -f GENERAL.STATE,GENERAL.CONNECTION,GENERAL.AUTOCONNECT
/// device show <dev>`.
fn parse_device_show(output: &str) -> Option<(u32, Option<String>, bool)> {
    let mut state = None;
    let mut connection = None;
    let mut autoconnect = true;
    for line in output.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key {
            "GENERAL.STATE" => {
                state = value.split_whitespace().next()?.parse::<u32>().ok();
            }
            // Terse mode escapes ':' in values.
            "GENERAL.CONNECTION" => {
                let value = value.replace("\\:", ":");
                connection = (!value.is_empty() && value != "--").then_some(value);
            }
            "GENERAL.AUTOCONNECT" => autoconnect = value.trim() != "no",
            _ => {}
        }
    }
    Some((state?, connection, autoconnect))
}

async fn device_facts(host: &dyn Host, device: &str) -> Option<DeviceFacts> {
    let carrier = host.has_carrier(device);
    let has_ipv4 = host.has_ipv4(device);
    if !carrier || has_ipv4 {
        // Nothing to decide: skip the nmcli call.
        return Some(DeviceFacts {
            carrier,
            has_ipv4,
            state: 0,
            connection: None,
            autoconnect: true,
        });
    }
    let output = host
        .nmcli(&[
            "-t",
            "-f",
            "GENERAL.STATE,GENERAL.CONNECTION,GENERAL.AUTOCONNECT",
            "device",
            "show",
            device,
        ])
        .await?;
    let (state, connection, autoconnect) = parse_device_show(&output)?;
    Some(DeviceFacts {
        carrier,
        has_ipv4,
        state,
        connection,
        autoconnect,
    })
}

fn current_user() -> Option<String> {
    ["USER", "LOGNAME"]
        .iter()
        .find_map(|key| std::env::var(key).ok())
        .filter(|user| !user.is_empty() && !user.contains([',', ';', ' ']))
}

/// Settings of the profile, applied on creation and re-applied to a profile
/// left by an older build.
///
/// IPv6 link-local only: that is all the cable path uses. IPv4 link-local
/// would also add a `224.0.0.0/4` route through the cable and pull other
/// applications' multicast (SSDP, casting) off the real network.
///
/// A profile is active on one device by default: with two direct cables each
/// would take it from the other, over and over. `multi-connect` allows both.
const PROFILE_SETTINGS: &[&str] = &[
    "connection.autoconnect",
    "no",
    "connection.multi-connect",
    "multiple",
    "ipv4.method",
    "disabled",
    "ipv6.method",
    "link-local",
    "ipv6.never-default",
    "yes",
];

/// Create the profile, or bring an existing one to [`PROFILE_SETTINGS`].
async fn ensure_profile(host: &dyn Host) -> bool {
    let Some(list) = host
        .nmcli(&["-t", "-f", "NAME", "connection", "show"])
        .await
    else {
        return false;
    };
    if list.lines().any(|name| name == PROFILE_NAME) {
        let mut args = vec!["connection", "modify", "id", PROFILE_NAME];
        args.extend_from_slice(PROFILE_SETTINGS);
        return host.nmcli(&args).await.is_some();
    }
    let Some(user) = current_user() else {
        log::warn!("direct cable: unknown user name, not creating the NetworkManager profile");
        return false;
    };
    // Owned by this user: needs no administrator password, and other users
    // never see it.
    let permissions = format!("user:{user}");
    let mut args = vec![
        "connection",
        "add",
        "type",
        "ethernet",
        "con-name",
        PROFILE_NAME,
        "connection.permissions",
        &permissions,
    ];
    args.extend_from_slice(PROFILE_SETTINGS);
    let created = host.nmcli(&args).await.is_some();
    if created {
        log::info!("direct cable: created NetworkManager profile \"{PROFILE_NAME}\"");
    } else {
        log::warn!("direct cable: could not create the NetworkManager profile \"{PROFILE_NAME}\"");
    }
    created
}

async fn activate(host: &dyn Host, device: &str) -> bool {
    if !ensure_profile(host).await {
        return false;
    }
    log::info!("direct cable: no DHCP on {device}, activating \"{PROFILE_NAME}\"");
    let ok = host
        .nmcli(&["connection", "up", "id", PROFILE_NAME, "ifname", device])
        .await
        .is_some();
    if ok {
        log::info!("direct cable: {device} is up with link-local addresses");
    } else {
        log::warn!("direct cable: activating \"{PROFILE_NAME}\" on {device} failed");
    }
    ok
}

/// Mark every Ethernet device as not settled until [`direct_cable_task`]
/// has looked at it. Call before cable discovery starts, so a temporary
/// address is never announced in the first second.
pub(crate) fn prime() {
    let host = ThisPc::default();
    for device in host.ethernet_devices() {
        host.set_settled(&device, false);
    }
}

/// Watch the wired devices and activate the direct-cable profile when a
/// cable would otherwise stay without addresses.
///
/// `peer_seen` receives the interface names on which a Lan Mouse peer was
/// heard. Production only: it changes the machine's network state.
pub(crate) async fn direct_cable_task(
    cancel: CancellationToken,
    peer_seen: local_channel::mpsc::Receiver<String>,
) {
    watch_cables(&ThisPc::default(), cancel, peer_seen).await;
}

async fn watch_cables(
    host: &dyn Host,
    cancel: CancellationToken,
    mut peer_seen: local_channel::mpsc::Receiver<String>,
) {
    if host
        .nmcli(&["-t", "-f", "RUNNING", "general"])
        .await
        .is_none_or(|running| running.trim() != "running")
    {
        log::info!(
            "direct cable: NetworkManager not available, cable addresses are left to the system"
        );
        host.untrack_all();
        return;
    }
    let mut seen_at: HashMap<String, Instant> = HashMap::new();
    let mut stuck_since: HashMap<String, Instant> = HashMap::new();
    let mut tried_at: HashMap<String, Instant> = HashMap::new();
    let mut tick = tokio::time::interval(CHECK_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            device = peer_seen.recv() => match device {
                Some(device) => {
                    seen_at.insert(device, Instant::now());
                }
                None => break,
            },
            _ = tick.tick() => {
                let now = Instant::now();
                let devices = host.ethernet_devices();
                stuck_since.retain(|device, _| devices.contains(device));
                seen_at.retain(|_, at| now.duration_since(*at) < PEER_SEEN_TTL);
                for device in devices {
                    let Some(facts) = device_facts(host, &device).await else {
                        host.set_settled(&device, false);
                        continue;
                    };
                    host.set_settled(&device, is_settled(&facts));
                    if !facts.carrier || facts.has_ipv4 {
                        stuck_since.remove(&device);
                        continue;
                    }
                    let since = *stuck_since.entry(device.clone()).or_insert(now);
                    let recently_tried = tried_at
                        .get(&device)
                        .is_some_and(|at| now.duration_since(*at) < RETRY_AFTER);
                    if recently_tried
                        || !should_activate(&facts, now.duration_since(since), seen_at.contains_key(&device))
                    {
                        continue;
                    }
                    tried_at.insert(device.clone(), now);
                    activate(host, &device).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        future::Future,
    };

    use super::*;

    fn stuck(state: u32) -> DeviceFacts {
        DeviceFacts {
            carrier: true,
            has_ipv4: false,
            state,
            connection: Some("Wired connection 1".into()),
            autoconnect: true,
        }
    }

    const IP_CONFIG: u32 = 70;

    #[test]
    fn a_cable_networkmanager_gave_up_on_gets_link_local_addresses() {
        let mut facts = stuck(NM_DISCONNECTED);
        facts.connection = None;
        assert!(!should_activate(&facts, Duration::from_secs(1), false));
        assert!(should_activate(&facts, GAVE_UP_GRACE, false));
        assert!(should_activate(&stuck(NM_FAILED), GAVE_UP_GRACE, false));
    }

    #[test]
    fn a_cable_waiting_for_dhcp_is_only_taken_when_a_peer_is_on_it() {
        let facts = stuck(IP_CONFIG);
        assert!(!should_activate(&facts, Duration::from_secs(60), false));
        assert!(!should_activate(&facts, Duration::from_secs(2), true));
        assert!(should_activate(&facts, DHCP_GRACE, true));
    }

    #[test]
    fn a_cable_with_ipv4_or_without_carrier_is_left_alone() {
        let mut with_ip = stuck(NM_DISCONNECTED);
        with_ip.has_ipv4 = true;
        assert!(!should_activate(&with_ip, Duration::from_secs(60), true));
        let mut unplugged = stuck(NM_DISCONNECTED);
        unplugged.carrier = false;
        assert!(!should_activate(&unplugged, Duration::from_secs(60), true));
    }

    #[test]
    fn a_device_the_user_disconnected_is_left_alone() {
        let mut facts = stuck(NM_DISCONNECTED);
        facts.autoconnect = false;
        assert!(!should_activate(&facts, Duration::from_secs(60), true));
    }

    #[test]
    fn unmanaged_activated_or_already_ours_is_left_alone() {
        for state in [NM_UNMANAGED, NM_UNAVAILABLE, NM_ACTIVATED] {
            assert!(!should_activate(
                &stuck(state),
                Duration::from_secs(60),
                true
            ));
        }
        let mut ours = stuck(IP_CONFIG);
        ours.connection = Some(PROFILE_NAME.into());
        assert!(!should_activate(&ours, Duration::from_secs(60), true));
    }

    #[test]
    fn device_show_output_is_parsed() {
        let out = "GENERAL.STATE:70 (connecting (getting IP configuration))\n\
                   GENERAL.CONNECTION:Wired connection 1\n\
                   GENERAL.AUTOCONNECT:yes\n";
        assert_eq!(
            parse_device_show(out),
            Some((70, Some("Wired connection 1".into()), true))
        );
        let out = "GENERAL.STATE:30 (disconnected)\nGENERAL.CONNECTION:\nGENERAL.AUTOCONNECT:no\n";
        assert_eq!(parse_device_show(out), Some((30, None, false)));
        let out =
            "GENERAL.STATE:100 (connected)\nGENERAL.CONNECTION:a\\:b\nGENERAL.AUTOCONNECT:yes\n";
        assert_eq!(
            parse_device_show(out),
            Some((100, Some("a:b".into()), true))
        );
        assert_eq!(parse_device_show(""), None);
    }

    #[test]
    fn a_cable_is_settled_only_once_networkmanager_is_done() {
        assert!(
            !is_settled(&stuck(IP_CONFIG)),
            "the address changes if the profile is swapped"
        );
        assert!(!is_settled(&stuck(NM_DISCONNECTED)));
        assert!(is_settled(&stuck(NM_ACTIVATED)));
        let mut dhcp = stuck(IP_CONFIG);
        dhcp.has_ipv4 = true;
        assert!(is_settled(&dhcp));
        let mut unplugged = stuck(NM_ACTIVATED);
        unplugged.carrier = false;
        assert!(!is_settled(&unplugged));
    }

    // ------------------------------------------ the task, on a pretend PC

    const DHCP_PROFILE: &str = "Wired connection 1";

    struct FakeDevice {
        carrier: bool,
        ipv4: bool,
        state: u32,
        connection: Option<String>,
        autoconnect: bool,
        settled: Option<bool>,
    }

    /// NetworkManager as this module sees it: devices, profiles and the
    /// `nmcli` calls that change them.
    struct FakePc {
        running: bool,
        activation_works: Cell<bool>,
        devices: RefCell<HashMap<String, FakeDevice>>,
        profiles: RefCell<HashMap<String, HashMap<String, String>>>,
        /// devices the direct-cable profile was asked for, in order
        activations: RefCell<Vec<String>>,
        untracked: Cell<bool>,
    }

    impl FakePc {
        fn new(devices: &[&str]) -> Self {
            let pc = Self {
                running: true,
                activation_works: Cell::new(true),
                devices: Default::default(),
                profiles: Default::default(),
                activations: Default::default(),
                untracked: Cell::new(false),
            };
            for device in devices {
                pc.devices.borrow_mut().insert(
                    device.to_string(),
                    FakeDevice {
                        carrier: false,
                        ipv4: false,
                        state: NM_UNAVAILABLE,
                        connection: None,
                        autoconnect: true,
                        settled: None,
                    },
                );
            }
            pc
        }

        fn with<T>(&self, device: &str, f: impl FnOnce(&mut FakeDevice) -> T) -> T {
            f(self.devices.borrow_mut().get_mut(device).expect("device"))
        }

        /// The cable is plugged and NetworkManager starts asking for DHCP.
        fn plug(&self, device: &str) {
            self.with(device, |d| {
                d.carrier = true;
                d.state = IP_CONFIG;
                d.connection = Some(DHCP_PROFILE.into());
            });
        }

        fn unplug(&self, device: &str) {
            self.with(device, |d| {
                d.carrier = false;
                d.ipv4 = false;
                d.state = NM_UNAVAILABLE;
                d.connection = None;
            });
        }

        /// DHCP never answered.
        fn give_up(&self, device: &str) {
            self.with(device, |d| {
                d.state = NM_DISCONNECTED;
                d.connection = None;
            });
        }

        fn ours(&self, device: &str) -> bool {
            self.with(device, |d| d.connection.as_deref() == Some(PROFILE_NAME))
        }

        fn settled(&self, device: &str) -> Option<bool> {
            self.with(device, |d| d.settled)
        }

        fn activations(&self) -> usize {
            self.activations.borrow().len()
        }

        fn set_profile(&self, name: &str, settings: &[&str]) {
            let mut profiles = self.profiles.borrow_mut();
            let profile = profiles.entry(name.to_string()).or_default();
            for pair in settings.chunks(2) {
                profile.insert(pair[0].to_string(), pair[1].to_string());
            }
        }

        fn profile(&self, key: &str) -> Option<String> {
            let profiles = self.profiles.borrow();
            profiles.get(PROFILE_NAME)?.get(key).cloned()
        }
    }

    #[async_trait(?Send)]
    impl Host for FakePc {
        fn ethernet_devices(&self) -> Vec<String> {
            let mut names: Vec<_> = self.devices.borrow().keys().cloned().collect();
            names.sort();
            names
        }

        fn has_carrier(&self, device: &str) -> bool {
            self.with(device, |d| d.carrier)
        }

        fn has_ipv4(&self, device: &str) -> bool {
            self.with(device, |d| d.ipv4)
        }

        fn set_settled(&self, device: &str, settled: bool) {
            self.with(device, |d| d.settled = Some(settled));
        }

        fn untrack_all(&self) {
            self.untracked.set(true);
        }

        async fn nmcli(&self, args: &[&str]) -> Option<String> {
            if !self.running {
                return None;
            }
            match args {
                ["-t", "-f", "RUNNING", "general"] => Some("running\n".into()),
                ["-t", "-f", "NAME", "connection", "show"] => {
                    let profiles = self.profiles.borrow();
                    let names = profiles.keys().cloned().collect::<Vec<_>>();
                    Some(format!("{DHCP_PROFILE}\n{}\n", names.join("\n")))
                }
                ["-t", "-f", _, "device", "show", device] => Some(self.with(device, |d| {
                    format!(
                        "GENERAL.STATE:{} (whatever)\nGENERAL.CONNECTION:{}\nGENERAL.AUTOCONNECT:{}\n",
                        d.state,
                        d.connection.as_deref().unwrap_or_default(),
                        if d.autoconnect { "yes" } else { "no" },
                    )
                })),
                ["connection", "add", "type", "ethernet", "con-name", name, settings @ ..]
                | ["connection", "modify", "id", name, settings @ ..] => {
                    self.set_profile(name, settings);
                    Some(String::new())
                }
                ["connection", "up", "id", PROFILE_NAME, "ifname", device] => {
                    self.activations.borrow_mut().push(device.to_string());
                    if !self.activation_works.get() {
                        return None;
                    }
                    // By default a profile is active on one device: going up
                    // on another takes it away from the first.
                    if self.profile("connection.multi-connect").as_deref() != Some("multiple") {
                        for d in self.devices.borrow_mut().values_mut() {
                            if d.connection.as_deref() == Some(PROFILE_NAME) {
                                d.connection = None;
                                d.state = NM_DISCONNECTED;
                            }
                        }
                    }
                    self.with(device, |d| {
                        d.state = NM_ACTIVATED;
                        d.connection = Some(PROFILE_NAME.into());
                    });
                    Some(String::new())
                }
                other => panic!("unexpected nmcli {other:?}"),
            }
        }
    }

    /// Run the task on `pc` next to `story`. The clock is the test's: waiting
    /// in the story takes no real time and is exact.
    fn watched<F: Future<Output = ()>>(
        pc: &FakePc,
        story: impl FnOnce(local_channel::mpsc::Sender<String>) -> F,
    ) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime")
            .block_on(async {
                let cancel = CancellationToken::new();
                let (tx, rx) = local_channel::mpsc::channel();
                // the service keeps its end open, whatever the story does
                let _open = tx.clone();
                tokio::join!(watch_cables(pc, cancel.clone(), rx), async {
                    story(tx).await;
                    cancel.cancel();
                });
            });
    }

    async fn seconds(n: u64) {
        // past the check that runs on the full second
        tokio::time::sleep(Duration::from_millis(n * 1000 + 100)).await;
    }

    /// `n` seconds in which a peer announces itself on `device`.
    async fn seconds_with_a_peer(peer: &local_channel::mpsc::Sender<String>, device: &str, n: u64) {
        for _ in 0..n {
            peer.send(device.to_string()).expect("task runs");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Two PCs on one cable: DHCP never answers, the peer is heard, and the
    /// cable gets its addresses long before NetworkManager gives up.
    #[test]
    fn a_cable_between_two_pcs_comes_up_without_dhcp() {
        let pc = &FakePc::new(&["eth0"]);
        watched(pc, |peer| async move {
            pc.plug("eth0");
            seconds_with_a_peer(&peer, "eth0", 6).await;
            assert_eq!(pc.activations(), 0, "a router may still answer");
            assert_eq!(pc.settled("eth0"), Some(false));
            seconds_with_a_peer(&peer, "eth0", 6).await;
            assert!(pc.ours("eth0"));
            assert_eq!(pc.settled("eth0"), Some(true), "its address is final");

            seconds_with_a_peer(&peer, "eth0", 120).await;
            assert_eq!(pc.activations(), 1, "a cable that works is left alone");
        });
        let expected = [
            ("connection.autoconnect", "no"),
            ("ipv4.method", "disabled"),
            ("ipv6.method", "link-local"),
            ("ipv6.never-default", "yes"),
        ];
        for (key, value) in expected {
            assert_eq!(pc.profile(key).as_deref(), Some(value), "{key}");
        }
        let owner = pc.profile("connection.permissions").expect("owner");
        assert!(
            owner.starts_with("user:"),
            "needs an administrator: {owner}"
        );
    }

    #[test]
    fn a_cable_into_a_router_is_never_touched() {
        let pc = &FakePc::new(&["eth0"]);
        watched(pc, |peer| async move {
            pc.plug("eth0");
            seconds_with_a_peer(&peer, "eth0", 4).await;
            pc.with("eth0", |d| {
                d.ipv4 = true;
                d.state = NM_ACTIVATED;
            });
            seconds_with_a_peer(&peer, "eth0", 60).await;
            assert_eq!(pc.settled("eth0"), Some(true));
        });
        assert_eq!(pc.activations(), 0);
        assert!(pc.profiles.borrow().is_empty(), "no profile left behind");
    }

    /// Nobody heard yet (the other PC is still starting): the cable is taken
    /// once NetworkManager gives up on it.
    #[test]
    fn a_silent_cable_waits_for_networkmanager_to_give_up() {
        let pc = &FakePc::new(&["eth0"]);
        watched(pc, |_peer| async move {
            pc.plug("eth0");
            seconds(45).await;
            assert_eq!(pc.activations(), 0);
            pc.give_up("eth0");
            seconds(4).await;
            assert!(pc.ours("eth0"));
        });
    }

    /// A peer heard long ago, or on another cable, does not count.
    #[test]
    fn only_a_peer_on_this_cable_now_cuts_dhcp_short() {
        let pc = &FakePc::new(&["eth0", "eth1"]);
        watched(pc, |peer| async move {
            peer.send("eth0".into()).expect("task runs");
            seconds(15).await;
            pc.plug("eth0");
            pc.plug("eth1");
            seconds_with_a_peer(&peer, "eth1", 20).await;
            assert!(pc.ours("eth1"));
            assert!(!pc.ours("eth0"));
        });
    }

    #[test]
    fn plugging_again_starts_over() {
        let pc = &FakePc::new(&["eth0"]);
        watched(pc, |peer| async move {
            pc.plug("eth0");
            seconds_with_a_peer(&peer, "eth0", 12).await;
            assert!(pc.ours("eth0"));
            pc.unplug("eth0");
            seconds(40).await;
            assert_eq!(pc.settled("eth0"), Some(false));

            pc.plug("eth0");
            seconds_with_a_peer(&peer, "eth0", 6).await;
            assert_eq!(pc.activations(), 1, "the user's profile goes first");
            seconds_with_a_peer(&peer, "eth0", 6).await;
            assert!(pc.ours("eth0"));
        });
        assert_eq!(pc.profiles.borrow().len(), 1, "the profile is reused");
    }

    /// Two direct cables at once: both stay up, neither takes the profile
    /// away from the other.
    #[test]
    fn two_direct_cables_stay_up_together() {
        let pc = &FakePc::new(&["eth0", "eth1"]);
        watched(pc, |_peer| async move {
            for device in ["eth0", "eth1"] {
                pc.plug(device);
                pc.give_up(device);
            }
            seconds(120).await;
            assert!(pc.ours("eth0") && pc.ours("eth1"));
        });
        assert_eq!(*pc.activations.borrow(), ["eth0", "eth1"]);
    }

    /// A profile made by an older build gets the current settings.
    #[test]
    fn an_old_profile_is_brought_up_to_date() {
        let pc = &FakePc::new(&["eth0"]);
        pc.set_profile(PROFILE_NAME, &["ipv4.method", "link-local"]);
        watched(pc, |_peer| async move {
            pc.plug("eth0");
            pc.give_up("eth0");
            seconds(5).await;
        });
        assert!(pc.ours("eth0"));
        assert_eq!(pc.profile("ipv4.method").as_deref(), Some("disabled"));
    }

    #[test]
    fn a_failing_activation_is_retried_without_hammering() {
        let pc = &FakePc::new(&["eth0"]);
        pc.activation_works.set(false);
        watched(pc, |_peer| async move {
            pc.plug("eth0");
            pc.give_up("eth0");
            seconds(25).await;
            assert_eq!(pc.activations(), 1);
            pc.activation_works.set(true);
            seconds(15).await;
            assert_eq!(pc.activations(), 2);
            assert!(pc.ours("eth0"));
        });
    }

    /// Without NetworkManager the system decides about the cable, and its
    /// addresses must not wait for anybody.
    #[test]
    fn without_networkmanager_the_cable_is_left_to_the_system() {
        let mut pc = FakePc::new(&["eth0"]);
        pc.running = false;
        pc.plug("eth0");
        watched(&pc, |_peer| async { seconds(20).await });
        assert!(pc.untracked.get());
        assert_eq!(pc.activations(), 0);
    }

    // ------------------------------------------------------- the real PC

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lan-mouse-nm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn only_physical_ethernet_devices_are_watched() {
        let sysfs = scratch("sysfs");
        // name, ARPHRD type, backed by hardware, radio
        for (name, kind, hardware, wireless) in [
            ("enp3s0", "1", true, false),
            ("enx00e04c680001", "1", true, false),
            ("wlp2s0", "1", true, true),
            ("veth12ab", "1", false, false),
            ("docker0", "1", true, false),
            ("lo", "772", false, false),
        ] {
            let base = sysfs.join(name);
            std::fs::create_dir_all(&base).expect("device");
            std::fs::write(base.join("type"), format!("{kind}\n")).expect("type");
            std::fs::write(base.join("carrier"), "1\n").expect("carrier");
            for (dir, _) in [("device", hardware), ("wireless", wireless)]
                .iter()
                .filter(|(_, there)| *there)
            {
                std::fs::create_dir(base.join(dir)).expect("dir");
            }
        }
        std::fs::write(sysfs.join("enx00e04c680001/carrier"), "0\n").expect("carrier");
        let pc = ThisPc {
            sysfs: sysfs.clone(),
            ..Default::default()
        };
        assert_eq!(pc.ethernet_devices(), ["enp3s0", "enx00e04c680001"]);
        assert!(pc.has_carrier("enp3s0"));
        assert!(!pc.has_carrier("enx00e04c680001"));
        assert!(!pc.has_carrier("gone"));
        let _ = std::fs::remove_dir_all(sysfs);
    }

    /// The command runs untranslated, and any way it can fail is "no answer".
    #[tokio::test]
    async fn nmcli_is_run_untranslated_and_failures_are_no_answer() {
        let shell = |script: &'static str| async move {
            run_nmcli(Path::new("sh"), &["-c", script, "nmcli", "a b"]).await
        };
        assert_eq!(
            shell(r#"echo "$LC_ALL $1""#).await.as_deref(),
            Some("C a b\n")
        );
        assert_eq!(shell("echo partial; exit 10").await, None);
        assert_eq!(run_nmcli(Path::new("/nonexistent/nmcli"), &[]).await, None);
    }

    /// The installed `nmcli`, if any, accepts the profile. `--offline` only
    /// prints it: the machine's network is not touched.
    #[tokio::test]
    async fn the_real_nmcli_accepts_the_profile() {
        let mut args = vec!["--offline", "connection", "add", "type", "ethernet"];
        args.extend(["con-name", PROFILE_NAME, "connection.permissions", "user:x"]);
        let plain = run_nmcli(Path::new("nmcli"), &args).await;
        if plain.is_none() {
            eprintln!("skipped: no nmcli with --offline");
            return;
        }
        args.extend_from_slice(PROFILE_SETTINGS);
        let profile = run_nmcli(Path::new("nmcli"), &args).await.expect("valid");
        for line in [
            "autoconnect=false",
            "multi-connect=3",
            "method=disabled",
            "method=link-local",
        ] {
            assert!(profile.lines().any(|l| l == line), "{line}:\n{profile}");
        }
    }
}
