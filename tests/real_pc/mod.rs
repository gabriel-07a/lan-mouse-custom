//! One PC running the program as installed, for the tests that start the
//! `lan-mouse daemon` process and talk to it with `lan-mouse cli ...`.
//!
//! Every PC is a process with its own home, configuration and runtime
//! directory, dummy input and no clipboard. Nothing of the developer's
//! session is in its environment: no display, no D-Bus session (so no portal
//! dialog) and no `nmcli` on its `PATH` (so it never touches the network
//! configuration).

// every test file uses a part of it
#![allow(dead_code)]

use std::{
    net::{Ipv4Addr, UdpSocket},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU16, Ordering},
    time::{Duration, Instant},
};

use lan_mouse_test_support::env::TestEnv;

const PROGRAM: &str = env!("CARGO_BIN_EXE_lan-mouse");

/// A free port below the range the system hands out for outgoing sockets:
/// those of the other tests would take it before its PC starts.
pub fn free_udp_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let start = (std::process::id() * 61 % 8_000) as u16;
    for _ in 0..8_000 {
        // below the range of the desk simulator as well
        let port = 12_000 + (start + NEXT.fetch_add(1, Ordering::Relaxed)) % 8_000;
        if UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok() {
            return port;
        }
    }
    panic!("no free UDP port");
}

/// One PC: its directories and, once started, its service.
pub struct Pc {
    pub env: TestEnv,
    pub port: u16,
    pub discovery_port: u16,
    system_bus: String,
    /// network namespace it runs in (this machine's own network if none)
    netns: Option<String>,
    pub service: Option<Child>,
}

/// What a command printed and how it ended.
pub struct Output {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

impl Pc {
    pub fn new(name: &str) -> Self {
        Self::on_bus(name, "unix:path=/nonexistent")
    }

    /// A PC whose system D-Bus (logind) is at this address.
    pub fn on_bus(name: &str, system_bus: &str) -> Self {
        let pc = Self {
            env: TestEnv::new(name),
            port: free_udp_port(),
            discovery_port: free_udp_port(),
            system_bus: system_bus.into(),
            netns: None,
            service: None,
        };
        pc.configure("");
        pc
    }

    /// A PC on a network of its own. The ports are the usual ones: nobody
    /// else is there.
    pub fn in_netns(name: &str, netns: &str) -> Self {
        let mut pc = Self::new(name);
        pc.port = 4242;
        pc.discovery_port = 4245;
        pc.netns = Some(netns.into());
        pc.configure("");
        pc
    }

    pub fn configure(&self, clients: &str) {
        self.env.write(
            "config/lan-mouse/config.toml",
            &format!(
                "port = {}\ndiscovery_port = {}\n\
                 capture_backend = \"dummy\"\nemulation_backend = \"dummy\"\n\
                 trusted_ips = [\"127.0.0.1\"]\n\
                 {clients}\n[clipboard]\nenabled = false\n",
                self.port, self.discovery_port
            ),
        );
    }

    pub fn config(&self) -> String {
        std::fs::read_to_string(self.env.root().join("config/lan-mouse/config.toml"))
            .expect("config.toml")
    }

    fn command(&self) -> Command {
        let mut command = match &self.netns {
            None => Command::new(PROGRAM),
            Some(netns) => {
                // looked up here: the PATH below is the child's
                let path = std::env::var_os("PATH").expect("PATH");
                let ip = std::env::split_paths(&path)
                    .map(|dir| dir.join("ip"))
                    .find(|ip| ip.exists())
                    .expect("iproute2");
                let mut command = Command::new(ip);
                command.args(["netns", "exec", netns, PROGRAM]);
                command
            }
        };
        command
            .env_clear()
            .env("PATH", self.env.root())
            .env("HOME", self.env.home())
            .env("XDG_CONFIG_HOME", self.env.config_dir())
            .env("XDG_STATE_HOME", self.env.state_dir())
            .env("XDG_CACHE_HOME", self.env.cache_dir())
            .env("XDG_RUNTIME_DIR", self.env.runtime_dir())
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("DBUS_SYSTEM_BUS_ADDRESS", &self.system_bus)
            .stdin(Stdio::null());
        // keep the coverage of the child process, when it is measured
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }

    /// Start the service and wait until it answers.
    pub fn start(&mut self) {
        let log = std::fs::File::create(self.env.root().join("daemon.log")).expect("log");
        let service = self
            .command()
            .arg("daemon")
            .stdout(log.try_clone().expect("log"))
            .stderr(log)
            .spawn()
            .expect("start the service");
        self.service = Some(service);
        self.wait("the service answers", |pc| pc.cli(&["list"]).ok);
    }

    pub fn run(&self, args: &[&str]) -> Output {
        let output = self.command().args(args).output().expect("run lan-mouse");
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).expect("UTF-8");
        Output {
            ok: output.status.success(),
            out: text(output.stdout),
            err: text(output.stderr),
        }
    }

    /// Open Lan Mouse like its shortcut does (`lan-mouse` without arguments),
    /// with `frontend` standing in for the window.
    pub fn launch(&self, frontend: &std::path::Path) -> Output {
        let output = self
            .command()
            .env("LAN_MOUSE_GPUI", frontend)
            .output()
            .expect("run lan-mouse");
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).expect("UTF-8");
        Output {
            ok: output.status.success(),
            out: text(output.stdout),
            err: text(output.stderr),
        }
    }

    /// A stand-in window that exits at once with `code`.
    pub fn frontend_exiting_with(&self, code: i32) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.env.root().join(format!("frontend-{code}"));
        std::fs::write(&path, format!("#!/bin/sh\nexit {code}\n")).expect("frontend");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("frontend mode");
        path
    }

    pub fn cli(&self, args: &[&str]) -> Output {
        self.run(&[&["cli"], args].concat())
    }

    /// A command that has to work; returns what it printed.
    pub fn ok(&self, args: &[&str]) -> String {
        let output = self.cli(args);
        assert!(output.ok, "{args:?} failed: {}{}", output.out, output.err);
        output.out
    }

    /// A command that has to fail, and say something about `why`.
    pub fn refused(&self, args: &[&str], why: &str) {
        let output = self.cli(args);
        assert!(!output.ok, "{args:?} worked: {}", output.out);
        assert!(output.err.contains(why), "{args:?}: {}", output.err);
    }

    pub fn wait(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !done(self) {
            assert!(
                start.elapsed() < Duration::from_secs(40),
                "{what}: not within 40 s\n{}\n{}",
                self.cli(&["list"]).out,
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.env.root().join("daemon.log")).unwrap_or_default()
    }

    pub fn doctor(&self, args: &[&str]) -> serde_json::Value {
        let output = self.run(&[&["doctor", "--json"], args].concat());
        assert!(output.ok, "doctor failed: {}", output.err);
        serde_json::from_str(&output.out).expect("JSON")
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        if std::env::var_os("LAN_MOUSE_TEST_LOGS").is_some() {
            eprintln!("===== {}\n{}", self.env.label(), self.log());
        }
        if let Some(mut service) = self.service.take() {
            let _ = service.kill();
            let _ = service.wait();
        }
    }
}
