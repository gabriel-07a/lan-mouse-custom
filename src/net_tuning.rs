//! OS-level tuning that keeps input latency low and steady on Wi-Fi.
//!
//! Everything here is best effort: a failure is logged and the service keeps
//! running with the OS defaults. On Linux the DSCP mark set in
//! `connect::configure_low_latency_udp` selects the WMM voice queue and
//! timers are precise by default; Windows needs explicit tuning.
//!
//! What was applied is recorded so diagnostics can show it (`doctor`, the
//! Settings page): "the Wi-Fi tuning did not help" and "the Wi-Fi tuning was
//! never applied" look the same from the network side.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
pub(crate) use windows_impl::{init_process, prioritize_socket, set_link_active, wifi_snapshot};

/// The Wi-Fi links of this PC right now, for the connection log: one entry
/// per wireless interface with its signal (quality, dBm) where the OS tells.
/// Empty on a PC without Wi-Fi.
#[cfg(not(windows))]
pub(crate) fn wifi_snapshot() -> Vec<serde_json::Value> {
    std::fs::read_to_string("/proc/net/wireless")
        .map(|text| parse_proc_net_wireless(&text))
        .unwrap_or_default()
}

/// `/proc/net/wireless`: two header lines, then
/// `iface: status link level noise ...` (link quality, signal dBm).
#[cfg_attr(windows, allow(dead_code))]
fn parse_proc_net_wireless(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .skip(2)
        .filter_map(|line| {
            let (name, rest) = line.split_once(':')?;
            let mut fields = rest.split_whitespace();
            let _status = fields.next()?;
            let quality: f64 = fields.next()?.trim_end_matches('.').parse().ok()?;
            let signal: f64 = fields.next()?.trim_end_matches('.').parse().ok()?;
            Some(serde_json::json!({
                "interface": name.trim(),
                "link_quality": quality,
                "signal_dbm": signal,
            }))
        })
        .collect()
}

/// Process-wide setup, called once when the service starts.
#[cfg(not(windows))]
pub(crate) fn init_process() {}

/// Tell the OS whether a peer link is up, so radio tuning is only applied
/// while Lan Mouse is actually in use. On Linux: with "keep Wi-Fi awake" on,
/// make sure the Wi-Fi power save is off (see [`linux_wifi`]).
#[cfg(not(windows))]
pub(crate) fn set_link_active(active: bool) {
    if active && crate::latency::keep_awake() {
        linux_wifi::ensure_power_save_off();
    }
}

/// Wi-Fi power save on Linux.
///
/// A dozing radio holds the first packets after a quiet moment for up to a
/// beacon interval. Turning it off needs privileges at the driver level, but
/// NetworkManager lets the desktop user change a connection profile. It
/// cannot apply the setting live ("can't reapply"), so the profile is changed
/// and takes effect at the next connection: never a reconnect behind the
/// user's back.
#[cfg(not(windows))]
pub(crate) mod linux_wifi {
    use std::process::Command;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Not checked more often than this (links report state every second).
    const CHECK_EVERY: Duration = Duration::from_secs(120);

    static STATE: Mutex<(Option<Instant>, Option<String>)> = Mutex::new((None, None));

    /// What was found or done, for the diagnostics summary.
    pub(crate) fn status() -> Option<String> {
        STATE.lock().unwrap_or_else(|e| e.into_inner()).1.clone()
    }

    pub(crate) fn ensure_power_save_off() {
        {
            let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if state.0.is_some_and(|at| at.elapsed() < CHECK_EVERY) {
                return;
            }
            state.0 = Some(Instant::now());
        }
        // external commands: off the service thread
        std::thread::spawn(|| {
            let status = check_and_fix();
            if let Some(status) = &status {
                let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
                if state.1.as_ref() != Some(status) {
                    log::info!("Wi-Fi power save: {status}");
                    crate::conn_log::record(
                        "net.tuning",
                        serde_json::json!({ "wifi_power_save": status }),
                    );
                }
                state.1 = Some(status.clone());
            }
        });
    }

    fn output(program: &str, args: &[&str]) -> Option<String> {
        Command::new(program)
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn check_and_fix() -> Option<String> {
        let devices = output(
            "nmcli",
            &["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "device"],
        )?;
        let mut notes = Vec::new();
        for (device, connection) in connected_wifi(&devices) {
            let on = output("iw", &["dev", &device, "get", "power_save"])
                .map(|text| text.contains(": on"));
            if on == Some(false) {
                notes.push(format!("off on {device}"));
                continue;
            }
            let profile = output(
                "nmcli",
                &[
                    "-g",
                    "802-11-wireless.powersave",
                    "connection",
                    "show",
                    &connection,
                ],
            )
            .unwrap_or_default();
            if profile.trim() == "disable" {
                notes.push(format!("off in \"{connection}\" from its next connection"));
                continue;
            }
            let changed = output(
                "nmcli",
                &[
                    "connection",
                    "modify",
                    &connection,
                    "802-11-wireless.powersave",
                    "2",
                ],
            )
            .is_some();
            notes.push(if changed {
                format!("turned off in \"{connection}\" (from its next connection)")
            } else {
                format!("on in \"{connection}\" (could not change it)")
            });
        }
        (!notes.is_empty()).then(|| notes.join("; "))
    }

    /// `nmcli -t` lines `device:type:state:connection`, `:` in values
    /// escaped as `\:`: the connected Wi-Fi devices and their connection.
    pub(crate) fn connected_wifi(text: &str) -> Vec<(String, String)> {
        text.lines()
            .filter_map(|line| {
                let fields = split_terse(line);
                match fields.as_slice() {
                    [device, kind, state, connection]
                        if kind == "wifi" && state == "connected" && !connection.is_empty() =>
                    {
                        Some((device.clone(), connection.clone()))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    fn split_terse(line: &str) -> Vec<String> {
        let mut fields = vec![String::new()];
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(next) = chars.next() {
                        fields.last_mut().expect("one field").push(next);
                    }
                }
                ':' => fields.push(String::new()),
                c => fields.last_mut().expect("one field").push(c),
            }
        }
        fields
    }
}

/// Ask the OS to prioritise the datagrams of a connected UDP socket.
#[cfg(not(windows))]
pub(crate) fn prioritize_socket(_socket: std::sync::Arc<tokio::net::UdpSocket>) {}

/// State of the Wi-Fi low-latency mode.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum WifiState {
    /// No peer link yet, so nothing was attempted.
    #[default]
    Idle,
    /// Applied on this many adapters.
    Active(usize),
    /// Reverted because no peer link is up any more.
    Reverted,
    /// The machine has no usable WLAN service or adapter.
    Unavailable(String),
    /// Every adapter refused the settings.
    Refused(String),
}

/// What the tuning did so far.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TuningStatus {
    /// Result of the 1 ms timer request; `None` before it ran.
    timer: Option<Result<(), String>>,
    /// Result of the last QoS flow attach; `None` before the first socket.
    qos: Option<Result<(), String>>,
    wifi: WifiState,
}

static STATUS: Mutex<TuningStatus> = Mutex::new(TuningStatus {
    timer: None,
    qos: None,
    wifi: WifiState::Idle,
});

/// Set when [`STATUS`] changed since the last [`take_changed`].
static CHANGED: AtomicBool = AtomicBool::new(false);

#[cfg_attr(not(windows), allow(dead_code))]
fn update(apply: impl FnOnce(&mut TuningStatus)) {
    let mut status = STATUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let before = status.clone();
    apply(&mut status);
    if *status != before {
        CHANGED.store(true, Ordering::SeqCst);
    }
}

/// Whether the tuning status changed since the last call (the service then
/// re-sends the diagnostics to the frontends).
pub(crate) fn take_changed() -> bool {
    CHANGED.swap(false, Ordering::SeqCst)
}

/// One-line description of the tuning in effect.
pub(crate) fn summary() -> String {
    // `#[cfg]`, not `cfg!`: `linux_wifi` does not exist on Windows.
    #[cfg(windows)]
    {
        let status = STATUS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        describe(&status)
    }
    #[cfg(not(windows))]
    {
        match linux_wifi::status() {
            Some(wifi) => format!("voice priority (DSCP CS6) · Wi-Fi power save {wifi}"),
            None => "voice priority (DSCP CS6)".to_string(),
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn describe(status: &TuningStatus) -> String {
    let timer = match &status.timer {
        None => "timers: not set".to_string(),
        Some(Ok(())) => "1 ms timers".to_string(),
        Some(Err(e)) => format!("default timers ({e})"),
    };
    let qos = match &status.qos {
        None => "QoS: no outgoing link yet".to_string(),
        Some(Ok(())) => "QoS voice priority".to_string(),
        Some(Err(e)) => format!("QoS unavailable ({e})"),
    };
    let wifi = match &status.wifi {
        WifiState::Idle => "Wi-Fi low-latency: waiting for a link".to_string(),
        WifiState::Active(adapters) => format!("Wi-Fi low-latency on {adapters} adapter(s)"),
        WifiState::Reverted => "Wi-Fi low-latency: off (no link)".to_string(),
        WifiState::Unavailable(reason) => format!("no Wi-Fi tuning ({reason})"),
        WifiState::Refused(reason) => format!("Wi-Fi low-latency refused ({reason})"),
    };
    format!("{timer} · {qos} · {wifi}")
}

#[cfg(windows)]
mod windows_impl {
    use super::{WifiState, update};
    use std::os::windows::io::AsRawSocket;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use tokio::net::UdpSocket;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Media::timeBeginPeriod;
    use windows::Win32::NetworkManagement::QoS::{
        QOS_NON_ADAPTIVE_FLOW, QOS_VERSION, QOSAddSocketToFlow, QOSCreateHandle,
        QOSTrafficTypeVoice,
    };
    use windows::Win32::NetworkManagement::WiFi::{
        WLAN_CONNECTION_ATTRIBUTES, WLAN_INTERFACE_INFO_LIST, WlanCloseHandle, WlanEnumInterfaces,
        WlanFreeMemory, WlanOpenHandle, WlanQueryInterface, WlanSetInterface,
        wlan_interface_state_connected, wlan_intf_opcode_background_scan_enabled,
        wlan_intf_opcode_current_connection, wlan_intf_opcode_media_streaming_mode,
        wlan_intf_opcode_rssi,
    };
    use windows::Win32::Networking::WinSock::SOCKET;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        ProcessPowerThrottling, SetProcessInformation,
    };

    /// A failed Wi-Fi tuning attempt is not retried sooner than this. The
    /// service reports link state changes about once per second; retrying the
    /// WLAN service that often would only repeat the same failure.
    const WIFI_RETRY_INTERVAL: Duration = Duration::from_secs(60);

    /// Raw handle value; `HANDLE` is not `Send`, the value is.
    struct RawHandle(isize);

    /// Work for the tuning thread.
    type Job = Box<dyn FnOnce() + Send>;

    /// Run `job` on the tuning thread, in submission order.
    ///
    /// The WLAN and qWAVE calls are synchronous RPCs to Windows services. The
    /// first one after boot can start the service and hold the caller for
    /// seconds (seen live: a 3.2 s freeze on a fresh Windows install right
    /// when the first link came up, and the other PC's handshake timed out
    /// meanwhile). They never run on the service thread, which also serves
    /// the listener and the input.
    fn off_thread(job: impl FnOnce() + Send + 'static) {
        static WORKER: Mutex<Option<std::sync::mpsc::Sender<Job>>> = Mutex::new(None);
        let mut worker = WORKER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let job: Job = Box::new(job);
        let job = match worker.as_ref() {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                // the thread is gone (it panicked): start a new one
                Err(std::sync::mpsc::SendError(job)) => job,
            },
            None => job,
        };
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new()
            .name("lan-mouse-net-tuning".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            });
        match spawned {
            Ok(_) => {
                let _ = tx.send(job);
                *worker = Some(tx);
            }
            Err(e) => log::warn!("could not start the network tuning thread: {e}"),
        }
    }

    /// Process-wide setup, called once when the service starts.
    ///
    /// Windows wakes sleeping threads on a ~15.6 ms tick by default, so the
    /// 2 ms motion flush timer (and every other short timer of the runtime)
    /// would fire up to a whole tick late. Request 1 ms timers and, on
    /// Windows 11, opt out of the rule that ignores that request for
    /// processes without a visible window (the service has none).
    pub(crate) fn init_process() {
        static DONE: AtomicBool = AtomicBool::new(false);
        if DONE.swap(true, Ordering::SeqCst) {
            return;
        }
        // Start the qWAVE service now, not at the first connection.
        off_thread(|| {
            let mut qos = QOS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = qos_handle(&mut qos);
        });
        // TIMERR_NOERROR is 0.
        let result = unsafe { timeBeginPeriod(1) };
        if result != 0 {
            log::warn!("could not request 1 ms timer resolution (error {result})");
            update(|status| status.timer = Some(Err(format!("error {result}"))));
            return;
        }
        update(|status| status.timer = Some(Ok(())));
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            // Control bit set, state bit clear: always honour the request.
            StateMask: 0,
        };
        let applied = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        match applied {
            Ok(()) => log::debug!("1 ms timer resolution requested"),
            // Older Windows 10 builds do not know this control bit; there the
            // timeBeginPeriod request above is honoured unconditionally.
            Err(e) => log::debug!("timer resolution throttling opt-out not available: {e}"),
        }
    }

    /// Open WLAN client handle while low-latency mode is applied, and the
    /// time of the last failed attempt.
    struct Wlan {
        handle: Option<RawHandle>,
        failed_at: Option<Instant>,
    }

    static WLAN: Mutex<Wlan> = Mutex::new(Wlan {
        handle: None,
        failed_at: None,
    });

    /// Apply or revert the Wi-Fi low-latency mode.
    ///
    /// While connected, Windows periodically leaves the channel to scan for
    /// other networks, which stalls traffic for 100 ms or more. Media
    /// streaming mode and disabling the background scan avoid those stalls.
    /// Both settings belong to the WLAN client handle: closing it (or the
    /// process exiting, even by a crash) restores the adapter defaults.
    pub(crate) fn set_link_active(active: bool) {
        off_thread(move || apply_link_active(active));
    }

    fn apply_link_active(active: bool) {
        let mut wlan = WLAN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !active {
            wlan.failed_at = None;
            if let Some(handle) = wlan.handle.take() {
                unsafe {
                    WlanCloseHandle(HANDLE(handle.0 as *mut core::ffi::c_void), None);
                }
                log::debug!("Wi-Fi low-latency mode reverted");
                update(|status| status.wifi = WifiState::Reverted);
            }
            return;
        }
        if wlan.handle.is_some()
            || wlan
                .failed_at
                .is_some_and(|at| at.elapsed() < WIFI_RETRY_INTERVAL)
        {
            return;
        }
        match open_low_latency_wlan() {
            Ok((handle, tuned)) => {
                wlan.handle = Some(handle);
                wlan.failed_at = None;
                update(|status| status.wifi = WifiState::Active(tuned));
            }
            Err(state) => {
                wlan.failed_at = Some(Instant::now());
                update(|status| status.wifi = state);
            }
        }
    }

    fn open_low_latency_wlan() -> Result<(RawHandle, usize), WifiState> {
        let mut negotiated = 0u32;
        let mut handle = HANDLE::default();
        // Client version 2: Windows Vista and later.
        let opened = unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut handle) };
        if opened != 0 {
            // No WLAN service (desktop without Wi-Fi, server edition).
            log::debug!("WLAN service not available (error {opened}); no Wi-Fi tuning");
            return Err(WifiState::Unavailable(format!(
                "WLAN service error {opened}"
            )));
        }
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        let enumerated = unsafe { WlanEnumInterfaces(handle, None, &mut list) };
        if enumerated != 0 || list.is_null() {
            log::debug!("could not enumerate WLAN interfaces (error {enumerated})");
            unsafe {
                WlanCloseHandle(handle, None);
            }
            return Err(WifiState::Unavailable(format!(
                "adapter list error {enumerated}"
            )));
        }
        let count = unsafe { (*list).dwNumberOfItems } as usize;
        let first = unsafe {
            (&raw const (*list).InterfaceInfo)
                .cast::<windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO>()
        };
        let mut tuned = 0usize;
        let mut refusal = None;
        for index in 0..count {
            let guid = unsafe { (*first.add(index)).InterfaceGuid };
            // BOOL values, 4 bytes each.
            let enabled: i32 = 1;
            let disabled: i32 = 0;
            let streaming = unsafe {
                WlanSetInterface(
                    handle,
                    &guid,
                    wlan_intf_opcode_media_streaming_mode,
                    size_of::<i32>() as u32,
                    (&raw const enabled).cast(),
                    None,
                )
            };
            let scan = unsafe {
                WlanSetInterface(
                    handle,
                    &guid,
                    wlan_intf_opcode_background_scan_enabled,
                    size_of::<i32>() as u32,
                    (&raw const disabled).cast(),
                    None,
                )
            };
            if streaming == 0 || scan == 0 {
                tuned += 1;
                if streaming != 0 || scan != 0 {
                    log::info!(
                        "Wi-Fi low-latency mode partially applied on interface {index} \
                         (streaming error {streaming}, scan error {scan})"
                    );
                }
            } else {
                log::warn!(
                    "Wi-Fi low-latency mode refused by interface {index} \
                     (streaming error {streaming}, scan error {scan})"
                );
                refusal = Some(format!("streaming error {streaming}, scan error {scan}"));
            }
        }
        unsafe {
            WlanFreeMemory(list.cast());
        }
        if tuned == 0 {
            unsafe {
                WlanCloseHandle(handle, None);
            }
            return Err(match refusal {
                Some(reason) => WifiState::Refused(reason),
                None => WifiState::Unavailable("no Wi-Fi adapter".to_string()),
            });
        }
        log::info!("Wi-Fi low-latency mode active on {tuned} interface(s)");
        Ok((RawHandle(handle.0 as isize), tuned))
    }

    /// The connected Wi-Fi interfaces: signal quality (0-100), RSSI (dBm),
    /// link rates (kbit/s) and PHY type, for the connection log.
    ///
    /// Returns the last reading and asks the tuning thread for a fresh one,
    /// so the service thread never waits for the WLAN service. The log line
    /// is written every few seconds, so the reading is at most one line old.
    pub(crate) fn wifi_snapshot() -> Vec<serde_json::Value> {
        static LAST: Mutex<Vec<serde_json::Value>> = Mutex::new(Vec::new());
        static REFRESHING: AtomicBool = AtomicBool::new(false);
        if !REFRESHING.swap(true, Ordering::SeqCst) {
            off_thread(|| {
                let fresh = read_wifi_snapshot();
                *LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = fresh;
                REFRESHING.store(false, Ordering::SeqCst);
            });
        }
        LAST.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Uses its own WLAN handle, so the low-latency settings are untouched.
    fn read_wifi_snapshot() -> Vec<serde_json::Value> {
        let mut negotiated = 0u32;
        let mut handle = HANDLE::default();
        if unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut handle) } != 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        if unsafe { WlanEnumInterfaces(handle, None, &mut list) } == 0 && !list.is_null() {
            let count = unsafe { (*list).dwNumberOfItems } as usize;
            let first = unsafe {
                (&raw const (*list).InterfaceInfo)
                    .cast::<windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO>()
            };
            for index in 0..count {
                let info = unsafe { &*first.add(index) };
                if info.isState != wlan_interface_state_connected {
                    continue;
                }
                let guid = info.InterfaceGuid;
                let mut entry = serde_json::json!({ "interface": index });
                let mut size = 0u32;
                let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
                let queried = unsafe {
                    WlanQueryInterface(
                        handle,
                        &guid,
                        wlan_intf_opcode_current_connection,
                        None,
                        &mut size,
                        &mut data,
                        None,
                    )
                };
                if queried == 0
                    && !data.is_null()
                    && size as usize >= size_of::<WLAN_CONNECTION_ATTRIBUTES>()
                {
                    let attributes = unsafe { &*data.cast::<WLAN_CONNECTION_ATTRIBUTES>() };
                    let association = &attributes.wlanAssociationAttributes;
                    entry["signal_quality"] = serde_json::json!(association.wlanSignalQuality);
                    entry["rx_rate_kbps"] = serde_json::json!(association.ulRxRate);
                    entry["tx_rate_kbps"] = serde_json::json!(association.ulTxRate);
                    entry["phy_type"] = serde_json::json!(association.dot11PhyType.0);
                }
                if !data.is_null() {
                    unsafe { WlanFreeMemory(data) };
                }
                let mut size = 0u32;
                let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
                let queried = unsafe {
                    WlanQueryInterface(
                        handle,
                        &guid,
                        wlan_intf_opcode_rssi,
                        None,
                        &mut size,
                        &mut data,
                        None,
                    )
                };
                if queried == 0 && !data.is_null() && size as usize >= size_of::<i32>() {
                    entry["signal_dbm"] = serde_json::json!(unsafe { *data.cast::<i32>() });
                }
                if !data.is_null() {
                    unsafe { WlanFreeMemory(data) };
                }
                out.push(entry);
            }
        }
        if !list.is_null() {
            unsafe { WlanFreeMemory(list.cast()) };
        }
        unsafe {
            WlanCloseHandle(handle, None);
        }
        out
    }

    /// QoS handle shared by every flow; it lives as long as the process
    /// because closing it would remove the flows of the live sockets.
    static QOS: Mutex<Option<RawHandle>> = Mutex::new(None);

    /// Ask Windows to mark the datagrams of a connected UDP socket as voice
    /// traffic (DSCP 56, WMM voice queue on Wi-Fi).
    ///
    /// `setsockopt(IP_TOS)` is ignored by Windows; the QoS2 (qWAVE) flow is
    /// the supported way for an unprivileged process. The flow is removed by
    /// the system when the socket is closed.
    pub(crate) fn prioritize_socket(socket: std::sync::Arc<UdpSocket>) {
        off_thread(move || attach_qos_flow(&socket));
    }

    fn create_qos_handle() -> Option<RawHandle> {
        let version = QOS_VERSION {
            MajorVersion: 1,
            MinorVersion: 0,
        };
        let mut handle = HANDLE::default();
        if !unsafe { QOSCreateHandle(&version, &mut handle) }.as_bool() {
            let error = std::io::Error::last_os_error();
            log::debug!("QoS subsystem not available: {error}");
            update(|status| status.qos = Some(Err(error.to_string())));
            return None;
        }
        Some(RawHandle(handle.0 as isize))
    }

    /// The shared QoS handle, created on first use.
    fn qos_handle(qos: &mut Option<RawHandle>) -> Option<&RawHandle> {
        if qos.is_none() {
            *qos = create_qos_handle();
        }
        qos.as_ref()
    }

    fn attach_qos_flow(socket: &UdpSocket) {
        let mut qos = QOS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(handle) = qos_handle(&mut qos) else {
            return;
        };
        let mut flow_id = 0u32;
        let added = unsafe {
            QOSAddSocketToFlow(
                HANDLE(handle.0 as *mut core::ffi::c_void),
                SOCKET(socket.as_raw_socket() as usize),
                // connected socket: the destination is already known
                None,
                QOSTrafficTypeVoice,
                Some(QOS_NON_ADAPTIVE_FLOW),
                &mut flow_id,
            )
        };
        if added.as_bool() {
            log::debug!("QoS voice flow {flow_id} attached to the outgoing socket");
            update(|status| status.qos = Some(Ok(())));
        } else {
            let error = std::io::Error::last_os_error();
            log::debug!("could not attach a QoS flow: {error}");
            update(|status| status.qos = Some(Err(error.to_string())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn connected_wifi_devices_are_read_from_nmcli() {
        let text = "wlp128s20f3:wifi:connected:GABRIEL 5G\n\
                    enp130s0:ethernet:unavailable:\n\
                    wlan1:wifi:disconnected:\n\
                    wlan2:wifi:connected:Casa\\:5G\n";
        assert_eq!(
            linux_wifi::connected_wifi(text),
            vec![
                ("wlp128s20f3".to_string(), "GABRIEL 5G".to_string()),
                ("wlan2".to_string(), "Casa:5G".to_string()),
            ]
        );
    }

    #[test]
    fn proc_net_wireless_gives_the_signal_of_each_interface() {
        let text = "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE\n \
                    face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22\n\
                    wlp128s20f3: 0000   70.  -39.  -256        0      0      0      0      0        0\n";
        let wifi = parse_proc_net_wireless(text);
        assert_eq!(wifi.len(), 1);
        assert_eq!(wifi[0]["interface"], "wlp128s20f3");
        assert_eq!(wifi[0]["signal_dbm"], -39.0);
        assert_eq!(wifi[0]["link_quality"], 70.0);
        assert!(parse_proc_net_wireless("").is_empty());
    }

    #[test]
    fn the_summary_names_what_was_applied_and_what_failed() {
        assert_eq!(
            describe(&TuningStatus::default()),
            "timers: not set · QoS: no outgoing link yet · Wi-Fi low-latency: waiting for a link"
        );
        let applied = TuningStatus {
            timer: Some(Ok(())),
            qos: Some(Ok(())),
            wifi: WifiState::Active(1),
        };
        assert_eq!(
            describe(&applied),
            "1 ms timers · QoS voice priority · Wi-Fi low-latency on 1 adapter(s)"
        );
        let failed = TuningStatus {
            timer: Some(Err("error 97".to_string())),
            qos: Some(Err("access denied".to_string())),
            wifi: WifiState::Refused("streaming error 5, scan error 5".to_string()),
        };
        assert_eq!(
            describe(&failed),
            "default timers (error 97) · QoS unavailable (access denied) · \
             Wi-Fi low-latency refused (streaming error 5, scan error 5)"
        );
        let desktop = TuningStatus {
            wifi: WifiState::Unavailable("no Wi-Fi adapter".to_string()),
            ..applied
        };
        assert!(describe(&desktop).ends_with("no Wi-Fi tuning (no Wi-Fi adapter)"));
    }

    #[test]
    fn only_real_changes_are_reported() {
        // Serialised with the other users of the global status by the lock;
        // start from a known state.
        update(|status| *status = TuningStatus::default());
        let _ = take_changed();
        update(|status| status.wifi = WifiState::Idle);
        assert!(
            !take_changed(),
            "an unchanged status must not re-send diagnostics"
        );
        update(|status| status.wifi = WifiState::Active(2));
        assert!(take_changed());
        assert!(!take_changed(), "the change is consumed");
        update(|status| *status = TuningStatus::default());
        let _ = take_changed();
    }
}
