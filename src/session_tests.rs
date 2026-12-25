//! Linux PTYs and GPUI test windows. The child only reads and prints data.

use super::{Pty, run};
use crate::TerminalApp;
use filedescriptor::FileDescriptor;
use gpui::{AppContext, TestAppContext};
use gpui_terminal::TerminalEvent;
use portable_pty::CommandBuilder;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(3);

fn recorder() -> CommandBuilder {
    let mut command = CommandBuilder::new("/bin/sh");
    command.env_clear();
    command.cwd(std::env::current_dir().unwrap());
    command.args(["-c", r#"
        printf '%s\n' "$$"
        IFS= read -r first || exit 1
        printf 'first=<%s>\007' "$first"
        IFS= read -r second || exit 1
        printf 'second=<%s>\n' "$second"
    "#]);
    command
}

fn read_until(reader: &mut dyn Read, end: &str) -> String {
    let mut text = String::new();
    let deadline = Instant::now() + TIMEOUT;
    while !text.ends_with(end) {
        assert!(Instant::now() < deadline, "timed out reading PTY after {text:?}");
        let mut bytes = [0; 128];
        match reader.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => text.push_str(std::str::from_utf8(&bytes[..n]).unwrap()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("read failed: {error}"),
        }
    }
    text
}

fn child_process(pty: &mut Pty) -> PathBuf {
    let pid: u32 = read_until(&mut pty.reader, "\n").trim().parse().unwrap();
    let process = PathBuf::from(format!("/proc/{pid}"));
    assert!(process.try_exists().unwrap());
    process
}

// Field order makes disconnection observable only after both streams close.
struct Tracked<T> {
    stream: T,
    _active: flume::Sender<()>,
}

impl<T: Read> Read for Tracked<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl<T: Write> Write for Tracked<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn track_workers(pty: Pty) -> (Pty, flume::Receiver<()>) {
    let (active, closed) = flume::bounded(0);
    let reader = Box::new(Tracked { stream: pty.reader, _active: active.clone() });
    let writer = Box::new(Tracked { stream: pty.writer, _active: active });
    (Pty { master: pty.master, reader, writer }, closed)
}

#[gpui::test]
fn closing_the_view_leaves_the_draft_pending(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    run(recorder(), |mut pty| {
        let _child = child_process(&mut pty);
        let mut probe = FileDescriptor::dup(&pty.master.as_raw_fd().unwrap())?;
        let mut reader = pty.master.try_clone_reader()?;
        let (pty, closed) = track_workers(pty);
        let window = cx.add_window(|window, cx| TerminalApp::new(pty, window, cx));
        let view = window.read_with(cx, |root, _| root.terminal.clone())?;
        let mut events = cx.events::<TerminalEvent, _>(&view);
        assert!(view.update(cx, |view, cx| view.write_bytes("ready\ndraft", cx)));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            cx.run_until_parked();
            if matches!(events.try_recv(), Ok(TerminalEvent::Bell)) {
                break;
            }
            assert!(Instant::now() < deadline, "missing recorder acknowledgement");
            std::thread::sleep(Duration::from_millis(2));
        }
        let text = view.update(cx, |view, cx| {
            view.select_all(cx);
            view.selected_text().unwrap()
        });
        assert_eq!(text.matches("first=<ready>").count(), 1);
        drop(view);
        cx.update_window(window.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        assert_eq!(closed.recv_timeout(TIMEOUT), Err(flume::RecvTimeoutError::Disconnected));

        // Only now complete the draft. A stray newline would have made the
        // recorder print "second=<draft>" before seeing the suffix.
        probe.write_all(b"-end\n")?;
        let output = read_until(&mut reader, ">\r\n");
        assert!(output.contains("second=<draft-end>"), "recorder got {output:?}");
        Ok(())
    }).unwrap();
}

#[test]
fn closing_the_demo_or_failing_to_open_reaps_the_child() {
    for failed in [false, true] {
        let mut child = None;
        let mut keep_open = None;
        let before = Instant::now();
        let result = run(recorder(), |mut pty| {
            child = Some(child_process(&mut pty));
            // Keep the slave read blocked. Dropping the window alone cannot
            // hang up the PTY and mask a missing stop.
            keep_open = Some(pty);
            if failed {
                anyhow::bail!("window creation failed");
            }
            Ok(())
        });
        assert_eq!(
            result.err().map(|e| e.to_string()),
            failed.then(|| "window creation failed".into()),
        );
        assert!(before.elapsed() < TIMEOUT);
        assert!(!child.unwrap().try_exists().unwrap(), "the demo left a child behind");
        drop(keep_open);
    }
}

#[gpui::test]
fn a_natural_exit_is_reaped_while_the_app_is_still_open(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    run(recorder(), |mut pty| {
        let child = child_process(&mut pty);
        let (pty, closed) = track_workers(pty);
        let window = cx.add_window(|window, cx| TerminalApp::new(pty, window, cx));
        let view = window.read_with(cx, |root, _| root.terminal.clone())?;
        let mut events = cx.events::<TerminalEvent, _>(&view);
        assert!(view.update(cx, |view, cx| view.write_bytes("one\ntwo\n", cx)));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            cx.run_until_parked();
            if matches!(events.try_recv(), Ok(TerminalEvent::Exit)) {
                break;
            }
            assert!(Instant::now() < deadline, "missing exit event");
            std::thread::sleep(Duration::from_millis(2));
        }
        let text = view.update(cx, |view, cx| {
            view.select_all(cx);
            view.selected_text().unwrap()
        });
        assert!(text.contains("second=<two>"), "missing final output: {text:?}");
        assert_eq!(closed.recv_timeout(TIMEOUT), Err(flume::RecvTimeoutError::Disconnected));
        while child.try_exists()? {
            assert!(Instant::now() < deadline, "exited child was not reaped");
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }).unwrap();
}
