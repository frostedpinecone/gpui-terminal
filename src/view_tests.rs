//! The view in a GPUI test window: its I/O workers, keys, mouse, focus and exit.
//!
//! GPUI's test platform needs no display. The stream workers are real threads,
//! so each test allows parking and waits for their effects with a bounded
//! poll. Where a test must show that nothing was sent, it types a key last:
//! the input queue keeps order, so anything sent earlier would come before it.
//!
//! Import items by name here. `#[gpui::test]` expands to `#[test]`, and a glob
//! import of gpui would make that name gpui's macro again.

use super::{TerminalConfig, TerminalView};
use crate::event::TerminalEvent;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point as GridPoint};
use alacritty_terminal::term::TermMode;
use gpui::{
    AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    Modifiers, MouseButton, ParentElement, Pixels, Point, Render, ScrollDelta, ScrollEvent,
    Styled, Subscription, TestAppContext, VisualTestContext, Window, WindowHandle, div, point, px,
};
use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// What the program prints, fed by the test. Dropping the sender ends it.
struct Printed(mpsc::Receiver<Vec<u8>>, Vec<u8>);

impl Read for Printed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.1.is_empty() {
            match self.0.recv() {
                Ok(bytes) => self.1 = bytes,
                Err(_) => return Ok(0),
            }
        }
        let count = self.1.len().min(buf.len());
        buf[..count].copy_from_slice(&self.1[..count]);
        self.1.drain(..count);
        Ok(count)
    }
}

/// Records what the view sends to the program, or refuses it.
#[derive(Clone, Default)]
struct Typed {
    bytes: Arc<Mutex<Vec<u8>>>,
    broken: Arc<AtomicBool>,
}

impl Write for Typed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
        }
        self.bytes.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A host window: the terminal in its top-left corner, an empty area that
/// can take the focus beside it, and a key handler above both.
struct Host {
    terminal: Entity<TerminalView>,
    elsewhere: FocusHandle,
    keys: Rc<RefCell<Vec<String>>>,
    _events: Subscription,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let keys = self.keys.clone();
        div()
            .size_full()
            .flex()
            .on_key_down(move |event: &KeyDownEvent, _, _| {
                let platform = if event.keystroke.modifiers.platform { "cmd-" } else { "" };
                keys.borrow_mut().push(format!("{platform}{}", event.keystroke.key));
            })
            .child(div().w(px(424.)).h(px(225.)).child(self.terminal.clone()))
            .child(div().flex_1().track_focus(&self.elsewhere))
    }
}

/// A point of the window outside the terminal.
fn outside() -> Point<Pixels> {
    point(px(700.), px(500.))
}

struct Fixture {
    window: WindowHandle<Host>,
    terminal: Entity<TerminalView>,
    print: Option<mpsc::Sender<Vec<u8>>>,
    typed: Typed,
    /// Exit, bell and I/O error events, in order.
    events: Rc<RefCell<Vec<String>>>,
    /// Keystrokes that reached the host.
    keys: Rc<RefCell<Vec<String>>>,
    exit_callback_ran: Rc<Cell<bool>>,
}

fn open(cx: &mut TestAppContext) -> Fixture {
    cx.executor().allow_parking();
    let (print, printed) = mpsc::channel();
    let typed = Typed::default();
    let events = Rc::new(RefCell::new(Vec::new()));
    let keys = Rc::new(RefCell::new(Vec::new()));
    let exit_callback_ran = Rc::new(Cell::new(false));
    let (writer, log, host_keys, exited) =
        (typed.clone(), events.clone(), keys.clone(), exit_callback_ran.clone());
    let window = cx.add_window(|_, cx| {
        let terminal = cx.new(|cx| {
            TerminalView::new(writer, Printed(printed, Vec::new()), TerminalConfig::default(), cx)
                .with_exit_callback(move |_, _| exited.set(true))
        });
        let _events = cx.subscribe(&terminal, move |_, _, event: &TerminalEvent, _| {
            log.borrow_mut().push(match event {
                TerminalEvent::Exit => "exit".to_string(),
                TerminalEvent::Bell => "bell".to_string(),
                TerminalEvent::IoError(message) => format!("error: {message}"),
                _ => return,
            });
        });
        Host { terminal, elsewhere: cx.focus_handle(), keys: host_keys, _events }
    });
    // Focus is only reported in the active window.
    cx.update_window(window.into(), |_, window, _| window.activate_window()).unwrap();
    cx.run_until_parked();
    let terminal = window.read_with(cx, |host, _| host.terminal.clone()).unwrap();
    Fixture { window, terminal, print: Some(print), typed, events, keys, exit_callback_ran }
}

/// Polls until `done`, for at most three seconds. The test clock stands still.
fn wait(cx: &mut TestAppContext, what: &str, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

impl Fixture {
    fn print(&self, text: &str) {
        self.print.as_ref().unwrap().send(text.as_bytes().to_vec()).unwrap();
    }

    fn typed(&self) -> Vec<u8> {
        self.typed.bytes.lock().unwrap().clone()
    }

    fn wait_for_typed(&self, cx: &mut TestAppContext, expected: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            let typed = self.typed();
            if typed == expected {
                return;
            }
            assert!(
                Instant::now() < deadline && expected.starts_with(&typed),
                "the program received {:?}, not {:?}",
                String::from_utf8_lossy(&typed),
                String::from_utf8_lossy(expected),
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_for_mode(&self, cx: &mut TestAppContext, flag: TermMode, on: bool) {
        wait(cx, "the terminal mode", |cx| self.mode(cx).contains(flag) == on);
    }

    fn mode(&self, cx: &mut TestAppContext) -> TermMode {
        self.terminal.read_with(cx, |view, _| view.state.mode())
    }

    /// The first ten cells of the first row.
    fn text(&self, cx: &mut TestAppContext) -> String {
        self.terminal.read_with(cx, |view, _| {
            view.state.with_term(|term| {
                term.bounds_to_string(GridPoint::new(Line(0), Column(0)), GridPoint::new(Line(0), Column(9)))
            })
        })
    }

    /// Renders and paints one frame. Focus changes are delivered by a frame.
    fn frame(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window.into(), |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn focus_terminal(&self, cx: &mut TestAppContext) {
        self.window
            .update(cx, |host, window, cx| {
                let handle = host.terminal.read(cx).focus_handle().clone();
                window.focus(&handle, cx);
            })
            .unwrap();
        self.frame(cx);
    }

    fn focus_elsewhere(&self, cx: &mut TestAppContext) {
        self.window.update(cx, |host, window, cx| window.focus(&host.elsewhere, cx)).unwrap();
        self.frame(cx);
    }

    fn keys(&self, cx: &mut TestAppContext, keystrokes: &str) {
        cx.simulate_keystrokes(self.window.into(), keystrokes);
    }

    fn mouse(&self, cx: &mut TestAppContext) -> VisualTestContext {
        VisualTestContext::from_window(self.window.into(), cx)
    }

    /// Turns the wheel over the terminal. Positive lines scroll up.
    fn wheel(&self, cx: &mut TestAppContext, lines: f32) {
        let position = self.cell(cx, 1.5, 1.5);
        self.mouse(cx).simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Lines(point(0., lines)),
            ..Default::default()
        });
    }

    /// How many lines the view is scrolled into its history, and their number.
    fn scrolled(&self, cx: &mut TestAppContext) -> (usize, usize) {
        self.terminal.read_with(cx, |view, _| {
            view.state.with_term(|term| (term.grid().display_offset(), term.grid().history_size()))
        })
    }

    /// The pixel at a position inside the grid, in cells from its corner.
    fn cell(&self, cx: &mut TestAppContext, column: f32, row: f32) -> Point<Pixels> {
        self.terminal.read_with(cx, |view, _| {
            let geometry = view.geometry.get().expect("the view was painted");
            geometry.origin + point(geometry.width * column, geometry.height * row)
        })
    }
}

#[gpui::test]
fn queries_are_answered_while_the_view_was_never_painted(cx: &mut TestAppContext) {
    cx.skip_drawing();
    let fixture = open(cx);
    fixture.print("\x1b[6n\x1b[18t");
    fixture.wait_for_typed(cx, b"\x1b[1;1R\x1b[8;24;80t");
    assert!(fixture.terminal.read_with(cx, |view, _| view.geometry.get().is_none()));
}

#[gpui::test]
fn the_first_frame_sizes_the_grid_to_the_view(cx: &mut TestAppContext) {
    let fixture = open(cx);
    assert_eq!(fixture.terminal.read_with(cx, |view, _| view.config().cols), 80);
    fixture.frame(cx);
    let (columns, rows) = fixture.terminal.read_with(cx, |view, _| view.dimensions());
    let (width, height) = fixture.terminal.read_with(cx, |view, _| {
        let geometry = view.geometry.get().unwrap();
        (geometry.width, geometry.height)
    });
    assert_eq!((columns, rows), ((px(424.) / width) as usize, (px(225.) / height) as usize));
    assert!(columns > 2 && columns != 80 && rows > 1 && rows != 24, "{columns}x{rows}");
    fixture.print("\x1b[18t");
    fixture.wait_for_typed(cx, format!("\x1b[8;{rows};{columns}t").as_bytes());
}

#[gpui::test]
fn a_synchronized_update_left_open_shows_at_its_deadline(cx: &mut TestAppContext) {
    let fixture = open(cx);
    let deadline = |cx: &mut TestAppContext| fixture.terminal.read_with(cx, |view, _| view.state.sync_deadline());
    fixture.print("A\x1b[?2026hB\x1b[6n");
    wait(cx, "the update to begin", |cx| deadline(cx).is_some());
    assert_eq!(fixture.text(cx), "A");
    assert!(fixture.typed().is_empty());

    // The parser's deadline is on the real clock and the reader's timer on the
    // test clock: nothing shows until both have passed.
    let end = deadline(cx).unwrap();
    std::thread::sleep(end.saturating_duration_since(Instant::now()) + Duration::from_millis(10));
    cx.run_until_parked();
    assert_eq!(fixture.text(cx), "A");
    wait(cx, "the buffered output", |cx| {
        cx.executor().advance_clock(Duration::from_millis(200));
        fixture.text(cx) == "AB"
    });
    fixture.wait_for_typed(cx, b"\x1b[1;3R");
    assert!(deadline(cx).is_none());
}

#[gpui::test]
fn the_end_of_output_shows_buffered_text_and_reports_the_exit(cx: &mut TestAppContext) {
    let mut fixture = open(cx);
    fixture.frame(cx);
    fixture.print("A\x1b[?2026hB");
    wait(cx, "the update to begin", |cx| {
        fixture.terminal.read_with(cx, |view, _| view.state.sync_deadline().is_some())
    });
    assert_eq!(fixture.text(cx), "A");
    assert!(!fixture.exit_callback_ran.get());

    fixture.print = None;
    wait(cx, "the exit event", |_| !fixture.events.borrow().is_empty());
    assert_eq!(*fixture.events.borrow(), ["exit"]);
    assert_eq!(fixture.text(cx), "AB");
    // The callback takes a window, so it runs with the next frame.
    fixture.frame(cx);
    assert!(fixture.exit_callback_ran.get());

    // Keys after the end go nowhere and report nothing.
    fixture.focus_terminal(cx);
    fixture.keys(cx, "a");
    cx.run_until_parked();
    assert!(fixture.typed().is_empty());
    assert_eq!(*fixture.events.borrow(), ["exit"]);
}

#[gpui::test]
fn a_failed_write_is_reported_and_later_keys_are_refused(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.focus_terminal(cx);
    fixture.keys(cx, "a");
    fixture.wait_for_typed(cx, b"a");
    assert!(fixture.events.borrow().is_empty());

    fixture.typed.broken.store(true, Ordering::Relaxed);
    fixture.keys(cx, "b");
    wait(cx, "the write error", |_| !fixture.events.borrow().is_empty());
    assert_eq!(*fixture.events.borrow(), ["error: Terminal write: pipe closed"]);
    // The worker has stopped. A key pressed once it is gone is refused at once.
    wait(cx, "input to close", |cx| {
        fixture.keys(cx, "c");
        fixture.events.borrow().last().unwrap() == "error: Terminal input is closed"
    });
    assert_eq!(fixture.typed(), b"a");
}

#[gpui::test]
fn a_drag_that_ends_outside_the_view_releases_the_button_once(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.print("\x1b[?1002h\x1b[?1006h");
    fixture.wait_for_mode(cx, TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE, true);
    fixture.frame(cx);
    let (columns, rows) = fixture.terminal.read_with(cx, |view, _| view.dimensions());
    let (press, drag) = (fixture.cell(cx, 2.5, 1.5), fixture.cell(cx, 4.5, 1.5));
    let none = Modifiers::none();

    let mut mouse = fixture.mouse(cx);
    mouse.simulate_mouse_down(press, MouseButton::Left, none);
    mouse.simulate_mouse_move(drag, MouseButton::Left, none);
    mouse.simulate_mouse_move(outside(), MouseButton::Left, none);
    mouse.simulate_mouse_up(outside(), MouseButton::Left, none);
    // The release is reported at the nearest cell. The pointer's way there,
    // outside the view, is not.
    let reports = format!("\x1b[<0;3;2M\x1b[<32;5;2M\x1b[<0;{columns};{rows}m");
    fixture.wait_for_typed(cx, reports.as_bytes());

    // A second release outside belongs to nobody. The press gave the view the
    // keyboard, so a key shows that nothing else was sent.
    mouse.simulate_mouse_up(outside(), MouseButton::Left, none);
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, format!("{reports}z").as_bytes());
}

#[gpui::test]
fn focus_changes_are_reported_while_the_program_asks_for_them(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    fixture.print("\x1b[?1004h");
    fixture.wait_for_mode(cx, TermMode::FOCUS_IN_OUT, true);
    fixture.focus_terminal(cx);
    fixture.wait_for_typed(cx, b"\x1b[I");
    fixture.focus_elsewhere(cx);
    fixture.wait_for_typed(cx, b"\x1b[I\x1b[O");
    // Leaving the window counts as losing the focus, and returning as gaining it.
    fixture.focus_terminal(cx);
    fixture.wait_for_typed(cx, b"\x1b[I\x1b[O\x1b[I");
    fixture.mouse(cx).deactivate_window();
    fixture.frame(cx);
    fixture.wait_for_typed(cx, b"\x1b[I\x1b[O\x1b[I\x1b[O");
    cx.update_window(fixture.window.into(), |_, window, _| window.activate_window()).unwrap();
    fixture.frame(cx);
    fixture.wait_for_typed(cx, b"\x1b[I\x1b[O\x1b[I\x1b[O\x1b[I");

    fixture.print("\x1b[?1004l");
    fixture.wait_for_mode(cx, TermMode::FOCUS_IN_OUT, false);
    fixture.focus_elsewhere(cx);
    fixture.focus_terminal(cx);
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, b"\x1b[I\x1b[O\x1b[I\x1b[O\x1b[Iz");
}

#[gpui::test]
fn a_platform_shortcut_reaches_the_host_and_types_nothing(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.focus_terminal(cx);
    fixture.keys(cx, "a");
    fixture.wait_for_typed(cx, b"a");
    assert!(fixture.keys.borrow().is_empty(), "the terminal consumes the keys it types");

    fixture.keys(cx, "cmd-k");
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, b"az");
    assert_eq!(*fixture.keys.borrow(), ["cmd-k"]);
}

#[gpui::test]
fn losing_the_focus_ends_a_drag_before_the_focus_report(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.print("\x1b[?1002h\x1b[?1006h\x1b[?1004h");
    fixture.wait_for_mode(cx, TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE | TermMode::FOCUS_IN_OUT, true);
    fixture.frame(cx);
    let press = fixture.cell(cx, 2.5, 1.5);
    let mut mouse = fixture.mouse(cx);
    // The press gives the view the keyboard, which the next frame reports.
    mouse.simulate_mouse_down(press, MouseButton::Left, Modifiers::none());
    fixture.frame(cx);
    fixture.wait_for_typed(cx, b"\x1b[<0;3;2M\x1b[I");

    fixture.focus_elsewhere(cx);
    fixture.wait_for_typed(cx, b"\x1b[<0;3;2M\x1b[I\x1b[<0;3;2m\x1b[O");
    // The button's real release, later and elsewhere, is not reported again.
    mouse.simulate_mouse_up(outside(), MouseButton::Left, Modifiers::none());
    fixture.focus_terminal(cx);
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, b"\x1b[<0;3;2M\x1b[I\x1b[<0;3;2m\x1b[O\x1b[Iz");
}

#[gpui::test]
fn the_wheel_scrolls_history_or_goes_to_the_program(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    let rows = fixture.terminal.read_with(cx, |view, _| view.dimensions()).1;
    fixture.print(&"line\r\n".repeat(rows + 10));
    wait(cx, "ten lines of history", |cx| fixture.scrolled(cx).1 >= 10);
    fixture.focus_terminal(cx);

    // On the primary screen the wheel moves the view and sends nothing.
    fixture.wheel(cx, 3.);
    assert_eq!(fixture.scrolled(cx).0, 3);
    fixture.wheel(cx, -1.);
    assert_eq!(fixture.scrolled(cx).0, 2);

    // On the alternate screen it sends arrow keys, unless the program turned
    // that off, and wheel reports once the program tracks the mouse.
    fixture.print("\x1b[?1049h");
    fixture.wait_for_mode(cx, TermMode::ALT_SCREEN, true);
    fixture.wheel(cx, 2.);
    fixture.wait_for_typed(cx, b"\x1b[A\x1b[A");
    fixture.print("\x1b[?1007l");
    fixture.wait_for_mode(cx, TermMode::ALTERNATE_SCROLL, false);
    fixture.wheel(cx, 2.);
    fixture.print("\x1b[?1000h\x1b[?1006h");
    fixture.wait_for_mode(cx, TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE, true);
    fixture.wheel(cx, -1.);
    fixture.wait_for_typed(cx, b"\x1b[A\x1b[A\x1b[<65;2;2M");
}
