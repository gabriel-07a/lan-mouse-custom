//! The program itself, as installed: the `lan-mouse daemon` process with the
//! `lan-mouse cli ...` and `lan-mouse doctor` commands talking to it, and
//! the system's suspend and shutdown notices reaching it over D-Bus.
#![cfg(target_os = "linux")]

mod real_pc;

use std::{
    net::{Ipv4Addr, UdpSocket},
    path::Path,
    time::{Duration, Instant},
};

use real_pc::Pc;

fn warnings(report: &serde_json::Value) -> String {
    report["warnings"].to_string()
}

/// A fingerprint nobody has.
fn fingerprint(byte: &str) -> String {
    [byte; 32].join(":")
}

// --------------------------------------------------------------------- cli

/// A card added, edited and removed from the terminal; every edit is in the
/// list and in the file.
#[test]
fn a_card_is_added_edited_and_removed_from_the_terminal() {
    let mut pc = Pc::new("cli-card");
    pc.start();
    assert_eq!(pc.ok(&["list"]).trim(), "no clients configured");

    pc.ok(&[
        "add-client",
        "--hostname",
        "sala",
        "--port",
        "4300",
        "--ips",
        "192.0.2.10",
        "--position",
        "top",
        "--sensitivity",
        "150",
        "--enter-hook",
        "echo entrou",
        "--leave-hook",
        "echo saiu",
        "--fingerprint",
        &fingerprint("ab"),
    ]);
    let list = pc.ok(&["list"]);
    for part in [
        "id 0: sala:4300 (top)",
        "active: false",
        "status: disconnected",
        "192.0.2.10",
    ] {
        assert!(list.contains(part), "{part:?} not in {list}");
    }
    let saved = pc.config();
    for part in [
        "150",
        "echo entrou",
        "echo saiu",
        "192.0.2.10",
        &fingerprint("ab"),
    ] {
        assert!(saved.contains(part), "{part:?} not saved:\n{saved}");
    }

    pc.ok(&["set-host", "0", "quarto"]);
    pc.ok(&["set-port", "0", "4400"]);
    pc.ok(&["set-position", "0", "left"]);
    pc.ok(&["set-ips", "0", "192.0.2.20"]);
    pc.ok(&["set-sensitivity", "0", "80"]);
    pc.ok(&["set-fingerprint", "0", &fingerprint("cd")]);
    let list = pc.ok(&["list"]);
    for part in ["quarto:4400 (left)", "192.0.2.20"] {
        assert!(list.contains(part), "{part:?} not in {list}");
    }
    let saved = pc.config();
    assert!(saved.contains(&fingerprint("cd")), "{saved}");
    assert!(!saved.contains("192.0.2.10"), "{saved}");

    pc.ok(&["activate", "0"]);
    assert!(pc.ok(&["list"]).contains("active: true"));
    pc.ok(&["deactivate", "0"]);
    assert!(pc.ok(&["list"]).contains("active: false"));
    pc.ok(&["remove-client", "0"]);
    assert_eq!(pc.ok(&["list"]).trim(), "no clients configured");
}

/// What cannot be done ends with an error status and a reason, and changes
/// nothing: a script must not go on as if it had worked.
#[test]
fn the_terminal_refuses_nonsense_with_a_reason() {
    let mut pc = Pc::new("cli-nonsense");
    pc.start();
    pc.ok(&["add-client", "--hostname", "sala", "--ips", "192.0.2.10"]);
    let before = pc.ok(&["list"]);

    for command in ["activate", "deactivate", "remove-client"] {
        pc.refused(&[command, "7"], "no client with id 7");
    }
    for args in [
        ["set-port", "7", "4300"],
        ["set-position", "7", "left"],
        ["set-host", "7", "x"],
        ["set-ips", "7", "192.0.2.1"],
        ["set-sensitivity", "7", "100"],
    ] {
        pc.refused(&args, "no client with id 7");
    }
    pc.refused(&["go", "nobody"], "nobody");
    pc.refused(&["set-port", "0", "0"], "port 0");
    pc.refused(&["set-sensitivity", "0", "9999"], "out of range");
    pc.refused(&["set-ips", "0", "fe80::1"], "IPv4");
    pc.refused(&["set-fingerprint", "0", "nonsense"], "fingerprint");
    pc.refused(&["set-position", "0", "middle"], "middle");
    pc.refused(&["trust", "nonsense"], "nonsense");
    pc.refused(
        &["trust", "192.0.2.1", "--incoming", "everything"],
        "everything",
    );
    pc.refused(&["allow", "nonsense"], "nonsense");
    pc.refused(&["deny", &fingerprint("ab"), "--for", "soon"], "soon");
    pc.refused(&["authorize-key", "x", "nonsense"], "nonsense");
    pc.refused(&["import-policy", "/nonexistent"], "No such file");
    pc.refused(&["no-such-command"], "no-such-command");
    assert_eq!(pc.ok(&["list"]), before);
}

/// Who may connect, managed from the terminal.
#[test]
fn devices_rules_and_policies_are_managed_from_the_terminal() {
    let mut pc = Pc::new("cli-access");
    pc.start();
    let (friend, foe) = (fingerprint("ab"), fingerprint("cd"));

    pc.ok(&[
        "allow",
        &friend,
        "--name",
        "sala",
        "--incoming",
        "pointer,keyboard",
        "--outgoing",
        "none",
    ]);
    pc.ok(&["rename", &friend, "PC da sala"]);
    let devices = pc.ok(&["devices"]);
    for part in ["PC da sala", "ab:ab", "pointer", "keyboard"] {
        assert!(devices.contains(part), "{part:?} not in {devices}");
    }
    assert!(!devices.contains("clipboard"), "{devices}");

    pc.ok(&["trust", "192.0.2.0/24", "--incoming", "pointer"]);
    let rules = pc.ok(&["trusted"]);
    assert!(rules.contains("192.0.2.0/24"), "{rules}");

    let file = pc.env.root().join("policy.json");
    let file = file.to_str().expect("path");
    pc.ok(&["export-policy", file]);
    pc.ok(&["untrust", "192.0.2.0/24"]);
    assert!(!pc.ok(&["trusted"]).contains("192.0.2.0/24"));
    pc.ok(&["revoke", &friend]);
    pc.ok(&["import-policy", file]);
    let rules = pc.ok(&["trusted"]);
    assert!(rules.contains("192.0.2.0/24"), "not restored: {rules}");

    let denied = pc.ok(&["deny", &foe, "--for", "30m"]);
    assert!(denied.contains("1800"), "{denied}");
    pc.ok(&["authorize-key", "by hand", &fingerprint("ef")]);
    assert!(pc.config().contains(&fingerprint("ef")));
    pc.ok(&["remove-authorized-key", &fingerprint("ef")]);
    assert!(pc.ok(&["pending"]).contains("no pending"));
    pc.ok(&["pair", "--seconds", "5"]);
    let history = pc.ok(&["history", "--limit", "20"]);
    assert!(history.contains(&friend), "{history}");
}

/// The switches print or store what they were set to.
#[test]
fn settings_are_changed_from_the_terminal() {
    let mut pc = Pc::new("cli-settings");
    pc.start();
    assert!(pc.ok(&["drag-across", "cross"]).contains("Cross"));
    assert!(pc.ok(&["drag-across", "hold"]).contains("Hold"));
    assert!(pc.ok(&["windows-acceleration", "on"]).contains("on"));
    assert!(pc.ok(&["windows-acceleration", "off"]).contains("off"));
    pc.ok(&["set-absolute-sensitivity", "140"]);
    pc.wait("the speed is saved", |pc| pc.config().contains("140"));
    pc.ok(&["enable-capture"]);
    pc.ok(&["enable-emulation"]);
    pc.ok(&["save-config"]);
    pc.ok(&["home"]);

    let status = pc.ok(&["clipboard", "status"]);
    assert!(status.contains("enabled:   false"), "{status}");
    pc.ok(&["clipboard", "enable"]);
    let status = pc.ok(&["clipboard", "status"]);
    assert!(status.contains("enabled:   true"), "{status}");
    pc.ok(&["clipboard", "disable"]);

    let report = pc.ok(&["diagnose"]);
    let path = report.trim().rsplit(": ").next().expect("a path");
    let report = std::fs::read_to_string(path).expect("the report");
    assert!(report.contains("Lan Mouse diagnostic report"));
    assert!(!report.contains("PRIVATE KEY"), "the private key leaked");
}

/// Two PCs: the terminal shows the link and sends the mouse over and back.
#[test]
fn the_terminal_shows_the_link_and_moves_the_mouse_over() {
    let (a, b) = linked_pcs("unix:path=/nonexistent");
    let list = a.ok(&["list"]);
    assert!(list.contains(&format!("to 127.0.0.1:{}", b.port)), "{list}");
    assert!(list.contains("rtt"), "{list}");
    a.ok(&["go", "0"]);
    a.ok(&["home"]);
    assert!(b.ok(&["devices"]).contains("connected"));
}

/// A with B at its right, linked both ways.
fn linked_pcs(system_bus_of_b: &str) -> (Pc, Pc) {
    let mut a = Pc::new("pc-a");
    let mut b = Pc::on_bus("pc-b", system_bus_of_b);
    let client = |side: &str, port: u16| {
        format!(
            "[[clients]]\nposition = \"{side}\"\nips = [\"127.0.0.1\"]\n\
             port = {port}\nactivate_on_startup = true\n"
        )
    };
    a.configure(&client("right", b.port));
    b.configure(&client("left", a.port));
    b.start();
    a.start();
    for pc in [&a, &b] {
        pc.wait("linked", |pc| {
            pc.ok(&["list"]).contains("status: connected")
        });
    }
    (a, b)
}

/// Without a service every command says so at once instead of hanging.
#[test]
fn commands_without_a_service_say_so() {
    let pc = Pc::new("cli-no-service");
    let start = Instant::now();
    pc.refused(&["list"], "is the service running?");
    pc.refused(&["shutdown"], "is the service running?");
    assert!(start.elapsed() < Duration::from_secs(5));
}

/// `cli shutdown` returns once the service is gone, and what it had is there
/// again at the next start.
#[test]
fn shutdown_stops_the_service_and_keeps_the_settings() {
    let mut pc = Pc::new("cli-shutdown");
    pc.start();
    pc.ok(&["add-client", "--hostname", "sala"]);
    pc.ok(&["shutdown"]);
    let mut service = pc.service.take().expect("running");
    let start = Instant::now();
    let status = loop {
        if let Some(status) = service.try_wait().expect("wait") {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "{}", pc.log());
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{}", pc.log());
    pc.refused(&["list"], "is the service running?");
    pc.start();
    assert!(pc.ok(&["list"]).contains("sala"));
}

/// Quit in the window stops the service even when Lan Mouse did not start
/// it (systemd, a logon task, an earlier launch whose window was only
/// closed); closing the window leaves it running.
#[test]
fn quit_stops_a_service_lan_mouse_did_not_start() {
    let mut pc = Pc::new("quit-foreign-service");
    pc.start();
    let closed = pc.launch(&pc.frontend_exiting_with(lan_mouse_ipc::FRONTEND_EXIT_KEEP_SERVICE));
    assert!(closed.ok, "{}", closed.err);
    pc.ok(&["list"]);

    let quit = pc.launch(&pc.frontend_exiting_with(lan_mouse_ipc::FRONTEND_EXIT_QUIT));
    assert!(quit.ok, "{}", quit.err);
    let mut service = pc.service.take().expect("running");
    let start = Instant::now();
    let status = loop {
        if let Some(status) = service.try_wait().expect("wait") {
            break status;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the service survived Quit\n{}",
            pc.log()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{}", pc.log());
    pc.refused(&["list"], "is the service running?");
}

/// A second service finds the first and leaves it alone.
#[test]
fn a_second_service_does_not_disturb_the_first() {
    let mut pc = Pc::new("second-service");
    pc.start();
    let second = pc.run(&["daemon"]);
    assert!(second.ok, "{}", second.err);
    pc.ok(&["list"]);
}

// ------------------------------------------------------------------ doctor

/// On a fresh PC: what is missing, with the service stopped and running.
#[test]
fn the_doctor_describes_a_fresh_pc() {
    let mut pc = Pc::new("doctor-fresh");
    std::fs::write(
        pc.env.root().join("config/lan-mouse/config.toml"),
        format!(
            "port = {}\ndiscovery_port = {}\n\
             capture_backend = \"dummy\"\nemulation_backend = \"dummy\"\n",
            pc.port, pc.discovery_port
        ),
    )
    .expect("config");
    let report = pc.doctor(&["--probe"]);
    assert_eq!(report["service_running"], false);
    assert_eq!(report["port"], pc.port);
    assert_eq!(report["listen_port_available"], true);
    assert_eq!(report["capture_probe"]["backend"], "dummy");
    assert_eq!(report["emulation_probe"]["backend"], "dummy");
    assert_eq!(report["live_diagnostics"], serde_json::Value::Null);
    let said = warnings(&report);
    for part in ["no clients configured", "no authorized fingerprints"] {
        assert!(said.contains(part), "{part:?} not in {said}");
    }

    pc.start();
    let report = pc.doctor(&[]);
    assert_eq!(report["service_running"], true);
    assert!(report["live_diagnostics"].is_object(), "{report}");
    assert!(
        !warnings(&report).contains("already in use"),
        "its own service is no problem: {report}"
    );
}

/// The real reasons a PC does not connect are named.
#[test]
fn the_doctor_names_a_busy_port_and_a_broken_config() {
    let other = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("another program");
    let mut pc = Pc::new("doctor-trouble");
    pc.port = other.local_addr().expect("address").port();
    pc.configure("");
    let said = warnings(&pc.doctor(&[]));
    let busy = format!("UDP port {} is already in use", pc.port);
    assert!(said.contains(&busy), "{said}");

    let path = pc.env.root().join("config/lan-mouse/config.toml");
    std::fs::write(&path, "port = \"not a number").expect("config");
    let report = pc.doctor(&[]);
    assert!(report["config_error"].is_string(), "{report}");
    assert!(warnings(&report).contains("could not be parsed"));
    assert!(backup_exists(path.parent().expect("dir")), "no backup");
}

fn backup_exists(dir: &Path) -> bool {
    std::fs::read_dir(dir).expect("dir").any(|entry| {
        let path = entry.expect("entry").path();
        path.file_name().is_some_and(|name| name != "config.toml")
            && std::fs::read_to_string(&path).is_ok_and(|text| text.contains("not a number"))
    })
}

/// The text version has the same facts, for a person.
#[test]
fn the_doctor_prints_the_cards_devices_and_rules() {
    let pc = Pc::new("doctor-text");
    pc.configure(
        "[[clients]]\nposition = \"right\"\nhostname = \"sala\"\nport = 4300\n\
         activate_on_startup = true\n\
         [[clients]]\nposition = \"right\"\nips = [\"192.0.2.1\"]\nport = 4301\n\
         activate_on_startup = true\n",
    );
    let output = pc.run(&["doctor"]);
    assert!(output.ok, "{}", output.err);
    for part in [
        "service running: no",
        "fingerprint:",
        "127.0.0.1",
        "sala",
        "share the position",
    ] {
        assert!(
            output.out.contains(part),
            "{part:?} not in:\n{}",
            output.out
        );
    }
    assert!(!output.out.contains("PRIVATE KEY"));
}

// ------------------------------------------------------- suspend, shutdown

mod logind {
    //! A system D-Bus with a `systemd-logind` of its own.

    use std::{
        io::{BufRead, BufReader, PipeReader, Read},
        os::fd::OwnedFd,
        process::{Child, Command, Stdio},
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use zbus::zvariant;

    /// What the program holds back: (what, the pipe that closes when it
    /// lets go).
    type Inhibitors = Arc<Mutex<Vec<(String, PipeReader)>>>;

    struct Manager(Inhibitors);

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Manager {
        fn inhibit(
            &self,
            what: String,
            _who: String,
            _why: String,
            mode: String,
        ) -> zbus::fdo::Result<zvariant::OwnedFd> {
            assert_eq!(mode, "delay", "a block would keep the PC awake");
            let (ours, theirs) = std::io::pipe().expect("pipe");
            self.0.lock().expect("lock").push((what, ours));
            Ok(OwnedFd::from(theirs).into())
        }
    }

    pub struct Logind {
        pub address: String,
        inhibitors: Inhibitors,
        bus: zbus::Connection,
        runtime: tokio::runtime::Runtime,
        daemon: Child,
    }

    impl Logind {
        pub fn start() -> Self {
            let mut daemon = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon");
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().expect("piped"))
                .read_line(&mut address)
                .expect("the bus address");
            let address = address.trim().to_string();
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            let inhibitors = Inhibitors::default();
            let manager = Manager(inhibitors.clone());
            let bus = runtime
                .block_on(async {
                    zbus::connection::Builder::address(address.as_str())?
                        .serve_at("/org/freedesktop/login1", manager)?
                        .name("org.freedesktop.login1")?
                        .build()
                        .await
                })
                .expect("logind");
            Self {
                address,
                inhibitors,
                bus,
                runtime,
                daemon,
            }
        }

        /// `PrepareForSleep` / `PrepareForShutdown`.
        pub fn announce(&self, signal: &str, starting: bool) {
            self.runtime
                .block_on(self.bus.emit_signal(
                    None::<&str>,
                    "/org/freedesktop/login1",
                    "org.freedesktop.login1.Manager",
                    signal,
                    &(starting,),
                ))
                .expect("signal");
        }

        /// Wait for the program to hold back `what`.
        pub fn wait_inhibitor(&self, what: &str) {
            let start = Instant::now();
            while !self.held().iter().any(|held| held == what) {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "{what} is not held back: {:?}",
                    self.held()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn held(&self) -> Vec<String> {
            let inhibitors = self.inhibitors.lock().expect("lock");
            inhibitors.iter().map(|(what, _)| what.clone()).collect()
        }

        /// Wait until the program lets `what` happen; how long it took.
        pub fn wait_release(&self, what: &str) -> Duration {
            let mut pipe = {
                let mut inhibitors = self.inhibitors.lock().expect("lock");
                let index = inhibitors
                    .iter()
                    .position(|(held, _)| held == what)
                    .expect("held back");
                inhibitors.remove(index).1
            };
            let start = Instant::now();
            // ends when the other end is closed
            let _ = pipe.read(&mut [0]);
            start.elapsed()
        }
    }

    impl Drop for Logind {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }
}

/// logind says the PC suspends: the sleep waits until the other PC shows
/// this one disconnected, then goes ahead quickly. After waking the program
/// is ready to hold back the next one, and Connect brings the link back.
#[test]
fn a_suspend_disconnects_the_other_pc_before_the_network_goes() {
    let logind = logind::Logind::start();
    let (a, b) = linked_pcs(&logind.address);
    for round in 1..=2 {
        logind.wait_inhibitor("sleep");
        logind.announce("PrepareForSleep", true);
        let held = logind.wait_release("sleep");
        assert!(held < Duration::from_secs(4), "round {round}: {held:?}");
        let list = a.ok(&["list"]);
        assert!(
            !list.contains("status: connected"),
            "round {round}: A still shows B when the network goes down: {list}"
        );
        logind.announce("PrepareForSleep", false);
        logind.wait_inhibitor("sleep");
        std::thread::sleep(Duration::from_secs(1));
        let list = b.ok(&["list"]);
        assert!(
            !list.contains("status: connected"),
            "round {round}: B reconnected by itself: {list}"
        );
        a.ok(&["activate", "0"]);
        b.ok(&["activate", "0"]);
        for pc in [&a, &b] {
            pc.wait("linked again", |pc| {
                pc.ok(&["list"]).contains("status: connected")
            });
        }
    }
}

/// The same for a shutdown, and one that is cancelled can come again.
#[test]
fn a_shutdown_disconnects_the_other_pc_first() {
    let logind = logind::Logind::start();
    let (a, _b) = linked_pcs(&logind.address);
    logind.wait_inhibitor("shutdown");
    logind.announce("PrepareForShutdown", true);
    let held = logind.wait_release("shutdown");
    assert!(held < Duration::from_secs(4), "{held:?}");
    let list = a.ok(&["list"]);
    assert!(!list.contains("status: connected"), "{list}");
    logind.announce("PrepareForShutdown", false);
    logind.wait_inhibitor("shutdown");
}

/// Without logind the service works; it only cannot be told.
#[test]
fn a_pc_without_logind_still_connects() {
    let (_a, b) = linked_pcs("unix:path=/nonexistent");
    assert!(b.log().contains("not watching logind"), "{}", b.log());
}
