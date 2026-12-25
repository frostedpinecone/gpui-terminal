//! Headless checks of the public view API. The opt-in PTY check uses
//! a disposable Linux terminal on x86-64.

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
fn reset_restores_plain_text_parsing(cx: &mut TestAppContext) {
    // Without a reset the unfinished CSI consumes 'f' and the title eats
    // everything up to BEL. The second word is visible in either case.
    for interrupted in ["old\x07\x1b[1;", "old\x07\x1b]2;partial"] {
        let (view, output) = open(cx, io::sink());
        assert_eq!(screen(cx, &view, &output, interrupted).as_deref(), Some("old"));
        view.update(cx, |view, cx| view.reset(cx));
        let after = screen(cx, &view, &output, "fresh\x07\x1b[0m end\x07");
        assert_eq!(after.as_deref(), Some("fresh end"), "after {interrupted:?}");
    }
}

#[gpui::test]
fn clear_keeps_the_prompt_with_scroll_margins(cx: &mut TestAppContext) {
    let (view, output) = open(cx, io::sink());
    for (setup, expected) in [
        ("old\r\nrow\r\nprompt>\x07", "prompt>x\n\nmove\nnext"),
        ("old\r\nrow\r\nprompt>\x1b[2;3r\x1b[3;8H\x07", "prompt>x\nmove\nnext\nhold"),
    ] {
        view.update(cx, |view, cx| view.reset(cx));
        assert_eq!(screen(cx, &view, &output, setup).as_deref(), Some("old\nrow\nprompt>"));
        view.update(cx, |view, cx| view.clear(cx));
        assert_eq!(screen(cx, &view, &output, "x\x07").as_deref(), Some("prompt>x"));

        // A line feed on row three scrolls only with the custom margins.
        // In that case the first and fourth rows must both stay put.
        let scrolled = screen(cx, &view, &output, "\x1b[4;1Hhold\x1b[3;1Hmove\r\nnext\x07");
        assert_eq!(scrolled.as_deref(), Some(expected));
    }
}

#[gpui::test]
fn clear_above_the_scroll_region_keeps_later_rows_and_discards_history(cx: &mut TestAppContext) {
    let (view, output) = open(cx, io::sink());
    // Keep rows three and four scrollable. The prompt is on row two.
    let setup = "history\r\nold\r\nprompt>\r\nthird\r\nlast\x1b[3;4r\x1b[2;8H\x07";
    let before = screen(cx, &view, &output, setup);
    assert_eq!(before.as_deref(), Some("history\nold\nprompt>\nthird\nlast"));
    view.update(cx, |view, cx| {
        view.scroll_display(TerminalScroll::Top, cx);
        assert_eq!(view.scroll_state().offset, 1);
        view.clear(cx);
        assert_eq!(view.scroll_state().history, 0);
        assert_eq!(view.scroll_state().offset, 0);
        assert_eq!(view.selected_text(), None);
    });
    let after = screen(cx, &view, &output, "x\x07");
    assert_eq!(after.as_deref(), Some("prompt>x\nthird\nlast"));
}

#[gpui::test]
fn clear_below_the_scroll_region_preserves_a_pending_wrap(cx: &mut TestAppContext) {
    let (view, output) = open(cx, io::sink());
    // Fill all 16 columns of row four. Only rows two and three scroll.
    let setup = "old\r\ntwo\r\nthree\x1b[2;3r\x1b[4;1H123456789prompt>\x07";
    let before = screen(cx, &view, &output, setup);
    assert_eq!(before.as_deref(), Some("old\ntwo\nthree\n123456789prompt>"));
    view.update(cx, |view, cx| view.clear(cx));
    // The next character wraps to the second row, joined on copy.
    let after = screen(cx, &view, &output, "x\x07");
    assert_eq!(after.as_deref(), Some("123456789prompt>x"));
}

#[gpui::test]
fn erase_above_includes_the_first_row(cx: &mut TestAppContext) {
    // At the same cursor position, erasing below must leave row one alone.
    for (command, expected) in [("\x1b[1J\x07", "\n  c\nkeep"), ("\x1b[J\x07", "old\na")] {
        let (view, output) = open(cx, io::sink());
        let before = screen(cx, &view, &output, "old\r\nabc\r\nkeep\x1b[2;2H\x07");
        assert_eq!(before.as_deref(), Some("old\nabc\nkeep"));
        let after = screen(cx, &view, &output, command);
        assert_eq!(after.as_deref(), Some(expected), "{command:?}");
    }
}

#[gpui::test]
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

fn wait_for_exit(
    cx: &mut TestAppContext,
    mut next: impl FnMut() -> Option<TerminalEvent>,
) -> Vec<TerminalEvent> {
    let mut log = Vec::new();
    wait(cx, || {
        while let Some(event) = next() {
            log.push(event);
        }
        log.iter().any(|e| matches!(e, TerminalEvent::Exit))
    });
    log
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
fn exit_reports_incomplete_writes(cx: &mut TestAppContext) {
    let (tx, written) = mpsc::channel();
    let (view, output) = open(cx, PartialWriter(tx, false));
    let mut events = cx.events::<TerminalEvent, _>(&view);
    assert!(view.update(cx, |view, cx| view.write_bytes("abc", cx)));
    assert_eq!(written.recv_timeout(Duration::from_secs(2)), Ok(b'a'));
    drop(output);
    let log = wait_for_exit(cx, || events.try_recv().ok());
    assert_eq!(
        written.recv_timeout(Duration::from_secs(2)),
        Err(mpsc::RecvTimeoutError::Disconnected),
    );
    assert!(matches!(log.as_slice(),
        [TerminalEvent::IoError(error), TerminalEvent::Exit] if error.contains("unconfirmed")
    ), "only the first byte was written before Exit: {log:?}");
    cx.run_until_parked();
    assert!(events.try_recv().is_err(), "unexpected event after Exit");
}

#[gpui::test]
fn read_failure_does_not_hide_unconfirmed_input(cx: &mut TestAppContext) {
    struct FailAfterByte(mpsc::Receiver<u8>);
    impl Read for FailAfterByte {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            assert_eq!(self.0.recv_timeout(Duration::from_secs(2)), Ok(b'a'));
            Err(io::Error::other("read failed"))
        }
    }

    cx.executor().allow_parking();
    let (tx, written) = mpsc::channel();
    let view = cx.new(|cx| {
        TerminalView::new(PartialWriter(tx, false), FailAfterByte(written), TerminalConfig::default(), cx)
    });
    let mut events = cx.events::<TerminalEvent, _>(&view);
    assert!(view.update(cx, |view, cx| view.write_bytes("abc", cx)));
    let log = wait_for_exit(cx, || events.try_recv().ok());
    assert!(matches!(log.as_slice(),
        [TerminalEvent::IoError(read), TerminalEvent::IoError(write), TerminalEvent::Exit]
        if read == "Terminal read: read failed" && write.contains("unconfirmed")
    ), "{log:?}");
}

// Hold a real worker call open while the headless view handles EOF.
struct GatedWriter {
    block_flush: bool,
    calls: mpsc::Sender<Option<Vec<u8>>>,
    release: mpsc::Receiver<io::Result<()>>,
}

impl Write for GatedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.calls.send(Some(buf.to_vec())).unwrap();
        if !self.block_flush {
            self.release.recv_timeout(Duration::from_secs(5)).unwrap()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.calls.send(None).unwrap();
        self.release.recv_timeout(Duration::from_secs(5)).unwrap()
    }
}

#[gpui::test]
fn exit_reports_a_blocked_write_or_flush_once(cx: &mut TestAppContext) {
    enum AtEof { Failed, Writing, Flushing }

    let timeout = Duration::from_secs(2);
    for state in [AtEof::Failed, AtEof::Writing, AtEof::Flushing] {
        let block_flush = matches!(state, AtEof::Flushing);
        let fail_first = matches!(state, AtEof::Failed);
        let (calls, called) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (view, output) = open(cx, GatedWriter { block_flush, calls, release: gate });
        let mut events = cx.events::<TerminalEvent, _>(&view);
        assert!(view.update(cx, |view, cx| view.write_bytes("first", cx)));
        assert_eq!(called.recv_timeout(timeout), Ok(Some(b"first".to_vec())));
        if block_flush {
            // All bytes written, only the flush is outstanding.
            assert_eq!(called.recv_timeout(timeout), Ok(None));
        } else {
            assert!(view.update(cx, |view, cx| view.write_bytes("queued", cx)));
        }

        let fail = || release.send(Err(io::Error::other("write failed"))).unwrap();
        if fail_first {
            fail();
            // The writer's error is queued before the reader announces EOF.
            assert_eq!(called.recv_timeout(timeout), Err(mpsc::RecvTimeoutError::Disconnected));
        }
        drop(output);
        let log = wait_for_exit(cx, || events.try_recv().ok());
        if !fail_first {
            // Exit must arrive before we unblock the write or flush.
            if block_flush {
                release.send(Ok(())).unwrap();
            } else {
                fail();
            }
            assert_eq!(called.recv_timeout(timeout), Err(mpsc::RecvTimeoutError::Disconnected));
        }
        cx.run_until_parked();
        assert!(events.try_recv().is_err(), "unexpected event after Exit");
        let [TerminalEvent::IoError(error), TerminalEvent::Exit] = log.as_slice() else {
            panic!("expected one error before Exit, got {log:?}");
        };
        if fail_first {
            assert_eq!(error, "Terminal write: write failed");
        } else {
            assert!(error.contains("unconfirmed"), "{error}");
        }
    }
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
