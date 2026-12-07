//! The GNOME cursor extension: its state machine against a fake Mutter
//! (tests/gnome-extension/cursor_state_test.js, run with gjs) and its files
//! shipped by every installer.

use std::path::Path;
use std::process::Command;

const EXTENSION_DIR: &str = "linux/gnome-extension/lan-mouse-cursor@lan-mouse-custom";

/// The extension must give back exactly the inhibitors it takes, even when
/// Mutter re-enters it from `visibility-changed` in the middle of a change.
/// A leaked inhibitor hid the cursor for the rest of the GNOME session.
#[test]
fn the_cursor_extension_never_leaks_a_mutter_inhibitor() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = match Command::new("gjs")
        .arg("-m")
        .arg("tests/gnome-extension/cursor_state_test.js")
        .current_dir(root)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if std::env::var_os("LAN_MOUSE_REQUIRE_GJS").is_some() {
                panic!("gjs is required (LAN_MOUSE_REQUIRE_GJS) but not installed");
            }
            eprintln!("skipped: gjs is not installed");
            return;
        }
        Err(error) => panic!("could not run gjs: {error}"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("all passed"),
        "cursor extension tests failed:\n{stdout}\n{stderr}"
    );
}

/// Every file of the extension is installed by the app and by the .deb: a
/// missing module makes GNOME refuse to load the extension at all.
#[test]
fn every_extension_file_is_shipped() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let installer = std::fs::read_to_string(root.join("lan-mouse-gpui/src/cursor_extension.rs"))
        .expect("installer source");
    let deb = std::fs::read_to_string(root.join("scripts/package-deb.sh")).expect("deb script");
    for entry in std::fs::read_dir(root.join(EXTENSION_DIR)).expect("extension dir") {
        let name = entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        assert!(
            installer.contains(&format!("(\"{name}\", ")),
            "the app installer does not write {name}"
        );
        assert!(
            deb.contains(&format!("{EXTENSION_DIR}/{name}\"")),
            "the .deb does not ship {name}"
        );
    }
}
