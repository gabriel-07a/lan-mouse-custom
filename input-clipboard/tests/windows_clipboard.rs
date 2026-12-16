//! The clipboard backend against the real Windows clipboard, with PowerShell
//! (.NET's `System.Windows.Forms.Clipboard`) as the other application.
//!
//! Every test returns at once without `LAN_MOUSE_TEST_CLIPBOARD`, which CI
//! sets: they replace whatever was copied on the machine.
#![cfg(windows)]

use std::{
    future::Future,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

use input_clipboard::{
    Clipboard, ClipboardSnapshot, Format, dib, files, windows::WindowsClipboard,
};

const ACCENTS: &str = "ação, 日本語, 😀";

/// Another application.
struct App {
    dir: PathBuf,
}

impl App {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn spawn(&self, script: &str) -> Child {
        let script = format!(
            "$ErrorActionPreference = 'Stop'\n\
             [Console]::OutputEncoding = [Text.Encoding]::UTF8\n\
             Add-Type -AssemblyName System.Windows.Forms, System.Drawing\n\
             $clip = [Windows.Forms.Clipboard]\n\
             $data = New-Object Windows.Forms.DataObject\n\
             {script}\n"
        );
        // with a byte order mark: Windows PowerShell reads it as UTF-8
        let file = self.path("app.ps1");
        std::fs::write(&file, format!("\u{feff}{script}")).expect("script");
        Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-STA", "-File"])
            .arg(file)
            .current_dir(&self.dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("powershell")
    }

    fn run(&self, script: &str) -> String {
        let output = self.spawn(script).wait_with_output().expect("powershell");
        assert!(
            output.status.success(),
            "{script}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("UTF-8")
    }

    fn copy_text(&self, text: &str) {
        std::fs::write(self.path("in.txt"), text).expect("write");
        self.run("$clip::SetText([IO.File]::ReadAllText(\"$PWD\\in.txt\"))");
    }

    fn paste_text(&self) -> String {
        self.run("[IO.File]::WriteAllText(\"$PWD\\out.txt\", $clip::GetText())");
        std::fs::read_to_string(self.path("out.txt")).expect("read")
    }
}

/// Only one listener fits in a process, and there is one clipboard.
static CLIPBOARD: Mutex<Option<WindowsClipboard>> = Mutex::new(None);

fn with_windows<F: Future<Output = WindowsClipboard>>(
    name: &str,
    test: impl FnOnce(WindowsClipboard, App) -> F,
) {
    if std::env::var_os("LAN_MOUSE_TEST_CLIPBOARD").is_none() {
        eprintln!("skipped: set LAN_MOUSE_TEST_CLIPBOARD=1 (replaces what is copied)");
        return;
    }
    let mut shared = CLIPBOARD.lock().expect("an earlier test failed");
    let dir = std::env::temp_dir().join(format!("lan-mouse-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut clipboard = shared
        .take()
        .unwrap_or_else(|| WindowsClipboard::new().expect("clipboard"));
    let app = App { dir: dir.clone() };
    *shared = Some(runtime.block_on(async {
        silence(&mut clipboard).await;
        test(clipboard, app).await
    }));
    let _ = std::fs::remove_dir_all(dir);
}

/// Take every change that was already announced; fails if they never end.
async fn silence(clipboard: &mut WindowsClipboard) -> Vec<ClipboardSnapshot> {
    let start = Instant::now();
    let mut seen = Vec::new();
    while let Ok(change) =
        tokio::time::timeout(Duration::from_millis(700), clipboard.changed()).await
    {
        assert!(start.elapsed() < Duration::from_secs(20), "endless changes");
        seen.extend(change.ok().flatten());
    }
    seen
}

/// The next copy that has something in it.
async fn next(clipboard: &mut WindowsClipboard) -> ClipboardSnapshot {
    let start = Instant::now();
    loop {
        assert!(start.elapsed() < Duration::from_secs(20), "no copy arrived");
        let change = tokio::time::timeout(Duration::from_secs(20), clipboard.changed())
            .await
            .expect("no copy arrived");
        match change {
            Ok(Some(snapshot)) if !snapshot.is_empty() => return snapshot,
            Ok(Some(_)) => {}
            Ok(None) => panic!("the listener stopped"),
            Err(e) => panic!("{e}"),
        }
    }
}

fn text(snapshot: &ClipboardSnapshot) -> Option<&str> {
    snapshot
        .get(Format::Text)
        .map(|text| std::str::from_utf8(text).expect("UTF-8"))
}

fn copied(text: &str) -> ClipboardSnapshot {
    ClipboardSnapshot::from_items([(Format::Text, text.as_bytes().to_vec())])
}

#[test]
fn text_crosses_both_ways_with_its_accents_and_lines() {
    with_windows("text", |mut clipboard, app| async move {
        app.copy_text(&format!("{ACCENTS}\r\nline 2\r\n\r\n"));
        let lines = format!("{ACCENTS}\nline 2\n\n");
        assert_eq!(text(&next(&mut clipboard).await), Some(lines.as_str()));

        let from_peer = format!("de volta: {ACCENTS}\nfim");
        clipboard.write(&copied(&from_peer)).await.expect("write");
        assert_eq!(app.paste_text(), from_peer.replace('\n', "\r\n"));
        clipboard
    });
}

/// What the peer sent must not go back to it as a new copy; the next real
/// one does.
#[test]
fn what_the_peer_sent_is_not_a_copy_of_this_pc() {
    with_windows("echo", |mut clipboard, app| async move {
        for round in 0..5 {
            let snapshot = ClipboardSnapshot::from_items([
                (Format::Text, format!("peer {round}").into_bytes()),
                (Format::Html, format!("<b>peer {round}</b>").into_bytes()),
            ]);
            clipboard.write(&snapshot).await.expect("write");
            let echo = silence(&mut clipboard).await;
            assert!(echo.is_empty(), "round {round}: {echo:?}");
        }
        app.copy_text("mine");
        assert_eq!(text(&next(&mut clipboard).await), Some("mine"));
        clipboard
    });
}

#[test]
fn formatted_text_crosses_both_ways() {
    with_windows("html", |mut clipboard, app| async move {
        // As a browser does: byte offsets into the UTF-8 text.
        let fragment = format!("<b>{ACCENTS}</b>");
        let before = "<html><body><!--StartFragment-->";
        let after = "<!--EndFragment--></body></html>";
        let head = "Version:0.9\r\nStartHTML:0000000105\r\nEndHTML:%%%%%%%%%%\r\n\
                    StartFragment:##########\r\nEndFragment:@@@@@@@@@@\r\n";
        assert_eq!(head.len(), 105);
        let start = head.len() + before.len();
        let end = start + fragment.len();
        let blob = format!("{head}{before}{fragment}{after}")
            .replace("##########", &format!("{start:010}"))
            .replace("@@@@@@@@@@", &format!("{end:010}"))
            .replace("%%%%%%%%%%", &format!("{:010}", end + after.len()));
        std::fs::write(app.path("in.html"), blob).expect("write");
        app.run(
            "$data.SetText('plain')\n\
             $html = New-Object IO.MemoryStream(,[IO.File]::ReadAllBytes(\"$PWD\\in.html\"))\n\
             $data.SetData('HTML Format', $html)\n\
             $clip::SetDataObject($data, $true)",
        );
        let snapshot = next(&mut clipboard).await;
        assert_eq!(text(&snapshot), Some("plain"));
        let html = snapshot.get(Format::Html).expect("HTML");
        assert_eq!(String::from_utf8_lossy(html), fragment);

        let snapshot = ClipboardSnapshot::from_items([
            (Format::Text, b"from the peer".to_vec()),
            (Format::Html, fragment.clone().into_bytes()),
        ]);
        clipboard.write(&snapshot).await.expect("write");
        let pasted = app.run("$clip::GetText('Html')");
        assert!(pasted.contains(&fragment), "{pasted}");
        assert_eq!(app.paste_text(), "from the peer");
        clipboard
    });
}

#[test]
fn an_image_crosses_both_ways_with_its_colors() {
    with_windows("image", |mut clipboard, app| async move {
        app.run(
            "$image = New-Object Drawing.Bitmap 3, 2\n\
             foreach ($x in 0..2) { foreach ($y in 0..1) {\n\
               $image.SetPixel($x, $y, [Drawing.Color]::FromArgb(255, 80 * $x, 200 * $y, 9)) } }\n\
             $clip::SetImage($image)",
        );
        let snapshot = next(&mut clipboard).await;
        let png = snapshot.get(Format::Png).expect("an image");
        let (width, height, rgba) = dib::png_to_rgba(png).expect("PNG");
        assert_eq!((width, height), (3, 2));
        let expected: Vec<u8> = (0..2u8)
            .flat_map(|y| (0..3u8).flat_map(move |x| [80 * x, 200 * y, 9, 255]))
            .collect();
        assert_eq!(rgba, expected);

        let mirrored: Vec<u8> = expected.chunks(4).rev().flatten().copied().collect();
        let png = dib::rgba_to_png(3, 2, &mirrored).expect("PNG");
        let snapshot = ClipboardSnapshot::from_items([(Format::Png, png)]);
        clipboard.write(&snapshot).await.expect("write");
        let pixels = app.run(
            "$image = [Drawing.Bitmap]$clip::GetImage()\n\
             $out = foreach ($y in 0..1) { foreach ($x in 0..2) {\n\
               $p = $image.GetPixel($x, $y); \"$($p.R) $($p.G) $($p.B)\" } }\n\
             $out -join ','",
        );
        let expected: Vec<String> = mirrored
            .chunks(4)
            .map(|p| format!("{} {} {}", p[0], p[1], p[2]))
            .collect();
        assert_eq!(pixels.trim(), expected.join(","));
        clipboard
    });
}

#[test]
fn copied_files_cross_both_ways() {
    with_windows("files", |mut clipboard, app| async move {
        let names = ["um arquivo.txt", "ação.txt"];
        let paths: Vec<PathBuf> = names.iter().map(|name| app.path(name)).collect();
        for path in &paths {
            std::fs::write(path, "x").expect("write");
        }
        app.run(
            "$list = New-Object Collections.Specialized.StringCollection\n\
             foreach ($n in 'um arquivo.txt', 'ação.txt') { [void]$list.Add(\"$PWD\\$n\") }\n\
             $clip::SetFileDropList($list)",
        );
        let snapshot = next(&mut clipboard).await;
        let item = snapshot.get(Format::Files).expect("files");
        let got = files::local_paths(item);
        assert_eq!(got.len(), 2, "{got:?}");
        for (got, wanted) in got.iter().zip(&paths) {
            assert_eq!(got.file_name(), wanted.file_name());
            assert!(got.exists(), "{got:?}");
        }

        let one = ClipboardSnapshot::from_items([(Format::Files, files::local_item(&paths[1..]))]);
        clipboard.write(&one).await.expect("write");
        let pasted = app.run("$clip::GetFileDropList()");
        assert_eq!(pasted.trim(), paths[1].to_str().expect("UTF-8"));
        clipboard
    });
}

#[test]
fn a_large_text_crosses_whole() {
    with_windows("large", |mut clipboard, app| async move {
        let long: String = (0..60_000)
            .map(|n| format!("linha {n} é longa\n"))
            .collect();
        app.copy_text(&long.replace('\n', "\r\n"));
        assert!(text(&next(&mut clipboard).await) == Some(long.as_str()));

        let back = format!("{long}fim");
        clipboard.write(&copied(&back)).await.expect("write");
        assert!(app.paste_text() == back.replace('\n', "\r\n"));
        clipboard
    });
}

/// The marks password managers set: nothing of it leaves the PC, neither as
/// a change nor when a PC connects later and gets what is copied.
#[test]
fn a_password_is_never_shared() {
    with_windows("password", |mut clipboard, app| async move {
        for mark in [
            "'ExcludeClipboardContentFromMonitorProcessing', (New-Object IO.MemoryStream(,[byte[]](1)))",
            "'CanIncludeInClipboardHistory', (New-Object IO.MemoryStream(,[byte[]](0,0,0,0)))",
            "'CanUploadToClipboardHistory', (New-Object IO.MemoryStream(,[byte[]](0,0,0,0)))",
        ] {
            app.run(&format!(
                "$data.SetText('hunter2')\n$data.SetData({mark})\n$clip::SetDataObject($data, $true)"
            ));
            for change in silence(&mut clipboard).await {
                assert!(change.is_empty(), "{mark}: {change:?}");
            }
            let now = clipboard.read().await.expect("read");
            assert!(now.is_empty(), "{mark}: {now:?}");
            app.copy_text("no secret");
            assert_eq!(text(&next(&mut clipboard).await), Some("no secret"));
        }
        clipboard
    });
}

/// A clipboard manager has the clipboard open right after the copy: a moment
/// only delays it, and one that keeps it longer does not break later copies.
#[test]
fn another_program_holding_the_clipboard_only_delays_the_copy() {
    with_windows("held", |mut clipboard, app| async move {
        for (hold_ms, arrives) in [(500, true), (3000, false)] {
            let open = app.path("open");
            let _ = std::fs::remove_file(&open);
            let mut holder = app.spawn(&format!(
                "$user = Add-Type -PassThru -Name User -Namespace Held -MemberDefinition '\
                 [DllImport(\"user32.dll\")] public static extern bool OpenClipboard(IntPtr w);\
                 [DllImport(\"user32.dll\")] public static extern bool CloseClipboard();'\n\
                 $clip::SetText('held {hold_ms}')\n\
                 while (-not $user::OpenClipboard([IntPtr]::Zero)) {{ Start-Sleep -Milliseconds 5 }}\n\
                 [IO.File]::WriteAllText(\"$PWD\\open\", '')\n\
                 Start-Sleep -Milliseconds {hold_ms}\n\
                 [void]$user::CloseClipboard()"
            ));
            let start = Instant::now();
            while !open.exists() {
                assert!(start.elapsed() < Duration::from_secs(30), "never held");
                std::thread::sleep(Duration::from_millis(5));
            }
            if arrives {
                let expected = format!("held {hold_ms}");
                assert_eq!(text(&next(&mut clipboard).await), Some(expected.as_str()));
            } else {
                let start = Instant::now();
                assert!(clipboard.write(&copied("peer")).await.is_err());
                assert!(start.elapsed() < Duration::from_secs(1), "blocks the mouse");
            }
            assert!(holder.wait().expect("wait").success());
        }
        silence(&mut clipboard).await;
        app.copy_text("after");
        assert_eq!(text(&next(&mut clipboard).await), Some("after"));
        clipboard.write(&copied("peer")).await.expect("write");
        assert_eq!(app.paste_text(), "peer");
        clipboard
    });
}
