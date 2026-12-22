//! Run on Linux with cargo test --locked --test clipboard_x11 -- --ignored.

#![cfg(target_os = "linux")]

use gpui_terminal::Clipboard;
use std::env;
use std::process::Command;

#[test]
#[ignore = "requires xvfb-run -d, Xvfb, xauth, timeout and xclip"]
fn clipboard_on_private_x11() {
    const PARENT_DISPLAY: &str = "GPUI_TERMINAL_XVFB_PARENT_DISPLAY";
    const COMPLETE: &str = "private clipboard verified";

    // Re-exec so no test thread changes the process environment. In particular,
    // arboard prefers Wayland when WAYLAND_DISPLAY is set, even under Xvfb.
    let Some(parent) = env::var_os(PARENT_DISPLAY) else {
        let output = Command::new("xvfb-run")
            .env_clear()
            .env("PATH", "/usr/bin:/usr/sbin:/bin:/sbin")
            .env(PARENT_DISPLAY, env::var_os("DISPLAY").unwrap_or_default())
            .args(["-d", "timeout", "15s"])
            .arg(env::current_exe().unwrap())
            .args(["--ignored", "--exact", "clipboard_on_private_x11"])
            .args(["--nocapture", "--test-threads=1"])
            .output()
            .expect("clipboard untested: cannot start xvfb-run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(COMPLETE),
            "private clipboard check failed or untested ({})\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    };

    let display = env::var("DISPLAY").expect("clipboard untested: Xvfb did not start");
    assert_ne!(display.as_str(), parent, "refusing to use the parent display");
    assert!(display.strip_prefix(':').is_some_and(|n| n.parse::<u16>().is_ok()));
    assert!(env::var_os("WAYLAND_DISPLAY").is_none());
    assert!(env::var_os("WAYLAND_SOCKET").is_none());

    // Two arboard handles can share a process-local copy. Read through a
    // separate X client while the owner is still alive.
    let read_selection = || {
        Command::new("xclip")
            .args(["-selection", "clipboard", "-out", "-target", "UTF8_STRING"])
            .output()
            .expect("clipboard untested: cannot start xclip")
    };
    let empty = read_selection();
    assert_eq!(empty.status.code(), Some(1), "expected a fresh X11 clipboard");
    let read_text = || {
        let result = read_selection();
        assert!(
            result.status.success(),
            "xclip: {}",
            String::from_utf8_lossy(&result.stderr),
        );
        result.stdout
    };
    let mut seed = arboard::Clipboard::new().unwrap();
    seed.set_text("previous contents").unwrap();
    assert_eq!(read_text(), b"previous contents");

    let mut clipboard = Clipboard::new().unwrap();
    assert_eq!(clipboard.paste().unwrap(), "previous contents");
    let text = "Terminal 水\nsecond line\n";
    clipboard.copy(text).unwrap();
    assert_eq!(read_text(), text.as_bytes(), "copy did not publish the exact text");
    assert_eq!(clipboard.paste().unwrap(), text);

    clipboard.clear().unwrap();
    let error = clipboard.paste().expect_err("clear left text on the clipboard");
    assert!(matches!(error.downcast_ref(), Some(arboard::Error::ContentNotAvailable)));
    assert_eq!(read_selection(), empty, "clear did not restore the empty selection");
    println!("{COMPLETE}");
}
