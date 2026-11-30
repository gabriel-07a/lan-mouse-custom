//! Embeds the Lan Mouse icon (and version metadata) into the Windows
//! frontend executable.
//!
//! The frontend owns the visible window: GPUI loads the window/taskbar icon
//! from resource id 1 of *this* executable. Without it, a shortcut pinned to
//! the frontend shows the generic Windows icon even though the launcher
//! (lan-mouse.exe) has one.

fn main() {
    embed_windows_icon();
    embed_build_commit();
}

/// The commit (and its time) this frontend is built from, so the update check
/// can tell whether a test release is newer. Left unset outside a git checkout.
fn embed_build_commit() {
    println!("cargo::rerun-if-changed=../.git/HEAD");
    println!("cargo::rerun-if-changed=../.git/refs/heads");
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    };
    if let Some(commit) = git(&["rev-parse", "--short=7", "HEAD"]) {
        println!("cargo::rustc-env=LAN_MOUSE_BUILD_COMMIT={commit}");
    }
    if let Some(time) = git(&["log", "-1", "--format=%ct"]) {
        println!("cargo::rustc-env=LAN_MOUSE_BUILD_COMMIT_TIME={time}");
    }
}

fn embed_windows_icon() {
    // Build scripts run on the host, so check the *target* instead of cfg!.
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo::rerun-if-changed=../assets/icon.ico");
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("../assets/icon.ico");
        resource.set("ProductName", "Lan Mouse");
        resource.set("FileDescription", "Lan Mouse - mouse and keyboard sharing");
        if let Err(e) = resource.compile() {
            println!("cargo::warning=could not embed the Windows icon: {e}");
        }
    }
}
