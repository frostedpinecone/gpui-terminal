//! Headless checks of the public view API. Run from the project root with
//! cargo test --locked --test view_recovery -- --ignored

use gpui::{AppContext, Entity, TestAppContext};
use gpui_terminal::{TerminalConfig, TerminalEvent, TerminalScroll, TerminalView};
use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

// Each short message fits in one read. Dropping the sender signals EOF.
struct Output(mpsc::Receiver<&'static str>);

impl Read for Output {
    fn read(&mut self, mut buf: &mut [u8]) -> io::Result<usize> {
        let Ok(text) = self.0.recv() else { return Ok(0) };
        buf.write_all(text.as_bytes())?;
        Ok(text.len())
    }
}

fn open(
    cx: &mut TestAppContext,
    writer: impl Write + Send + 'static,
) -> (Entity<TerminalView>, mpsc::Sender<&'static str>) {
    cx.executor().allow_parking();
    let (tx, rx) = mpsc::channel();
    let config = TerminalConfig { cols: 16, rows: 4, ..Default::default() };
    let view = cx.new(|cx| TerminalView::new(writer, Output(rx), config, cx));
    (view, tx)
}

fn wait(cx: &mut TestAppContext, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for the terminal");
        cx.executor().advance_clock(Duration::from_millis(2));
        std::thread::sleep(Duration::from_millis(2));
    }
}

// A bell confirms the whole packet was parsed before reading the grid.
fn screen(
    cx: &mut TestAppContext,
    view: &Entity<TerminalView>,
    output: &mpsc::Sender<&'static str>,
    packet: &'static str,
) -> Option<String> {
    let mut events = cx.events::<TerminalEvent, _>(view);
    output.send(packet).unwrap();
    wait(cx, || matches!(events.try_recv(), Ok(TerminalEvent::Bell)));
    view.update(cx, |view, cx| {
        view.select_all(cx);
        view.selected_text()
    })
}

#[gpui::test]
#[ignore = "reset currently retains an unfinished title sequence"]
fn reset_restores_plain_text_parsing(cx: &mut TestAppContext) {
    let (view, output) = open(cx, io::sink());
    let before = screen(cx, &view, &output, "old\x07\x1b]2;partial");
    assert_eq!(before.as_deref(), Some("old"));
    view.update(cx, |view, cx| view.reset(cx));
    // The title terminator lets even an unreset parser display the final word.
    let after = screen(cx, &view, &output, "fresh\x07\x1b[0m end\x07");
    assert_eq!(after.as_deref(), Some("fresh end"));
}

#[gpui::test]
#[ignore = "clear currently scrolls only within the program's margins"]
fn clear_keeps_the_prompt_with_scroll_margins(cx: &mut TestAppContext) {
    let (view, output) = open(cx, io::sink());
    for setup in ["old\r\nrow\r\nprompt>\x07", "old\r\nrow\r\nprompt>\x1b[2;3r\x1b[3;8H\x07"] {
        view.update(cx, |view, cx| view.reset(cx));
        assert_eq!(screen(cx, &view, &output, setup).as_deref(), Some("old\nrow\nprompt>"));
        view.update(cx, |view, cx| view.clear(cx));
        assert_eq!(screen(cx, &view, &output, "x\x07").as_deref(), Some("prompt>x"));
    }
}

#[gpui::test]
#[ignore = "erasing above the second row currently leaves the first row behind"]
fn erase_above_includes_the_first_row(cx: &mut TestAppContext) {
    let (view, output) = open(cx, io::sink());
    let before = screen(cx, &view, &output, "old\r\nabc\r\nkeep\x07");
    assert_eq!(before.as_deref(), Some("old\nabc\nkeep"));
    let after = screen(cx, &view, &output, "\x1b[2;2H\x1b[1J\x07");
    assert_eq!(after.as_deref(), Some("\n  c\nkeep"));
}

#[gpui::test]
#[ignore = "a refused paste currently clears the selection and scrolls to the bottom"]
fn refused_paste_keeps_the_reading_position(cx: &mut TestAppContext) {
    let (view, output) = open(cx, io::sink());
    let original = screen(cx, &view, &output, "first\r\n2\r\n3\r\n4\r\nlast\x07");
    assert_eq!(original.as_deref(), Some("first\n2\n3\n4\nlast"));
    let mut events = cx.events::<TerminalEvent, _>(&view);
    view.update(cx, |view, cx| {
        view.scroll_display(TerminalScroll::Top, cx);
        assert_eq!(view.scroll_state().offset, 1);
        assert!(!view.paste_text(&"x".repeat(1024 * 1024 + 1), cx));
    });
    wait(cx, || matches!(events.try_recv(), Ok(TerminalEvent::IoError(_))));
    let after = view.read_with(cx, |view, _| (view.scroll_state().offset, view.selected_text()));
    assert_eq!(after, (1, original));
}

// Write a prefix, then stay nonblocking until the worker releases the stream.
struct PartialWriter(mpsc::Sender<u8>, bool);

impl Write for PartialWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.1 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.0.send(buf[0]).unwrap();
        self.1 = true;
        Ok(1)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[gpui::test]
#[ignore = "output EOF currently cancels partial input silently"]
fn exit_reports_incomplete_writes(cx: &mut TestAppContext) {
    let (tx, written) = mpsc::channel();
    let (view, output) = open(cx, PartialWriter(tx, false));
    let mut events = cx.events::<TerminalEvent, _>(&view);
    assert!(view.update(cx, |view, cx| view.write_bytes("abc", cx)));
    assert_eq!(written.recv_timeout(Duration::from_secs(2)), Ok(b'a'));
    drop(output);
    let mut errors = Vec::new();
    wait(cx, || {
        while let Ok(event) = events.try_recv() {
            match event {
                TerminalEvent::IoError(message) => errors.push(message),
                TerminalEvent::Exit => return true,
                _ => {}
            }
        }
        false
    });
    assert_eq!(
        written.recv_timeout(Duration::from_secs(2)),
        Err(mpsc::RecvTimeoutError::Disconnected),
    );
    assert_eq!(errors.len(), 1, "only the first byte was written before Exit");
}

// Positive control for hosts considering portable-pty's take_writer().
// Keep the master alive and observe the slave directly, without a shell.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[gpui::test]
#[ignore = "requires a disposable Linux PTY"]
fn portable_pty_writer_submits_the_pending_line_on_drop(cx: &mut TestAppContext) {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    // Linux x86-64 fcntl flags. Never claim a controlling terminal or block.
    const O_NOCTTY: i32 = 0o400;
    const O_NONBLOCK: i32 = 0o4000;
    let pair = portable_pty::native_pty_system().openpty(Default::default()).unwrap();
    let mut slave = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOCTTY | O_NONBLOCK)
        .open(pair.master.tty_name().unwrap())
        .unwrap();
    let read_line = |cx: &mut TestAppContext, slave: &mut std::fs::File| {
        let mut buf = [0; 32];
        let mut count = 0;
        wait(cx, || match slave.read(&mut buf) {
            Ok(n) => {
                count = n;
                true
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
            Err(error) => panic!("read failed: {error}"),
        });
        buf[..count].to_vec()
    };

    let (view, output) = open(cx, pair.master.take_writer().unwrap());
    assert!(view.update(cx, |view, cx| view.write_bytes("ready\ndraft", cx)));
    assert_eq!(read_line(cx, &mut slave), b"ready\n");
    let mut pending = [0; 32];
    assert_eq!(slave.read(&mut pending).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    drop(view);
    cx.update(|_| {});
    assert_eq!(read_line(cx, &mut slave), b"draft\n");
    drop(output);
}
