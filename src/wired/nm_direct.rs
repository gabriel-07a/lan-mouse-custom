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
    path::Path,
    time::{Duration, Instant},
};

use tokio::process::Command;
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

/// Physical Ethernet devices (`/sys/class/net`), wireless and virtual
/// interfaces excluded.
fn ethernet_devices() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut devices = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            let base = Path::new("/sys/class/net").join(name);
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

fn has_carrier(device: &str) -> bool {
    std::fs::read_to_string(format!("/sys/class/net/{device}/carrier"))
        .is_ok_and(|carrier| carrier.trim() == "1")
}

fn has_ipv4(device: &str) -> bool {
    if_addrs::get_if_addrs().is_ok_and(|addrs| {
        addrs
            .iter()
            .any(|iface| iface.name == device && matches!(iface.addr, if_addrs::IfAddr::V4(_)))
    })
}

/// Run `nmcli` with stable (untranslated) output.
async fn nmcli(args: &[&str]) -> Option<String> {
    let run = Command::new("nmcli")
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

async fn device_facts(device: &str) -> Option<DeviceFacts> {
    let carrier = has_carrier(device);
    let has_ipv4 = has_ipv4(device);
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
    let output = nmcli(&[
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
const PROFILE_SETTINGS: &[&str] = &[
    "connection.autoconnect",
    "no",
    "ipv4.method",
    "disabled",
    "ipv6.method",
    "link-local",
    "ipv6.never-default",
    "yes",
];

/// Create the profile, or bring an existing one to [`PROFILE_SETTINGS`].
async fn ensure_profile() -> bool {
    let Some(list) = nmcli(&["-t", "-f", "NAME", "connection", "show"]).await else {
        return false;
    };
    if list.lines().any(|name| name == PROFILE_NAME) {
        let mut args = vec!["connection", "modify", "id", PROFILE_NAME];
        args.extend_from_slice(PROFILE_SETTINGS);
        return nmcli(&args).await.is_some();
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
    let created = nmcli(&args).await.is_some();
    if created {
        log::info!("direct cable: created NetworkManager profile \"{PROFILE_NAME}\"");
    } else {
        log::warn!("direct cable: could not create the NetworkManager profile \"{PROFILE_NAME}\"");
    }
    created
}

async fn activate(device: &str) -> bool {
    if !ensure_profile().await {
        return false;
    }
    log::info!("direct cable: no DHCP on {device}, activating \"{PROFILE_NAME}\"");
    let ok = nmcli(&["connection", "up", "id", PROFILE_NAME, "ifname", device])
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
    for device in ethernet_devices() {
        crate::wired::set_settled(&device, false);
    }
}

/// Watch the wired devices and activate the direct-cable profile when a
/// cable would otherwise stay without addresses.
///
/// `peer_seen` receives the interface names on which a Lan Mouse peer was
/// heard. Production only: it changes the machine's network state.
pub(crate) async fn direct_cable_task(
    cancel: CancellationToken,
    mut peer_seen: local_channel::mpsc::Receiver<String>,
) {
    if nmcli(&["-t", "-f", "RUNNING", "general"])
        .await
        .is_none_or(|running| running.trim() != "running")
    {
        log::info!(
            "direct cable: NetworkManager not available, cable addresses are left to the system"
        );
        crate::wired::untrack_all();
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
                let devices = ethernet_devices();
                stuck_since.retain(|device, _| devices.contains(device));
                seen_at.retain(|_, at| now.duration_since(*at) < PEER_SEEN_TTL);
                for device in devices {
                    let Some(facts) = device_facts(&device).await else {
                        crate::wired::set_settled(&device, false);
                        continue;
                    };
                    crate::wired::set_settled(&device, is_settled(&facts));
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
                    activate(&device).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
}
