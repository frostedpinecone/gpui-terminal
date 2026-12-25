//! The view in a GPUI test window: its I/O workers, keys, mouse, focus and exit.
//!
//! GPUI's test platform needs no display. The stream workers are real threads,
//! so each test allows parking and waits for their effects with a bounded
//! poll. Where a test must show that nothing was sent, it types a key last:
//! the input queue keeps order, so anything sent earlier would come before it.
//!
//! Import items by name here. `#[gpui::test]` expands to `#[test]`, and a glob
//! import of gpui would make that name gpui's macro again.

use super::{ScrollState, TerminalConfig, TerminalScroll, TerminalView};
use crate::event::TerminalEvent;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point as GridPoint};
use alacritty_terminal::term::TermMode;
use gpui::{
    AppContext, ClipboardItem, Context, Entity, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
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
    flush_gate: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
}

impl Typed {
    // Install before sending input. Once the first bytes are visible the
    // writer owns that message but cannot finish it or take the next one.
    fn pause_flush(&self) -> mpsc::Sender<()> {
        let (release, gate) = mpsc::channel();
        *self.flush_gate.lock().unwrap() = Some(gate);
        release
    }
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
        if let Some(gate) = self.flush_gate.lock().unwrap().take() {
            gate.recv_timeout(Duration::from_secs(5)).map_err(io::Error::other)?;
        }
        Ok(())
    }
}

/// A host window: the terminal with room on every side, an empty area that
/// can take the focus beside it, and a key handler above both.
struct Host {
    terminal: Entity<TerminalView>,
    elsewhere: FocusHandle,
    keys: Rc<RefCell<Vec<String>>>,
    clicks: Rc<RefCell<Vec<&'static str>>>,
    _events: Subscription,
}

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let keys = self.keys.clone();
        let pressed = |button: &'static str| {
            let clicks = self.clicks.clone();
            move |_: &gpui::MouseDownEvent, _: &mut Window, _: &mut gpui::App| clicks.borrow_mut().push(button)
        };
        div()
            .size_full()
            .flex()
            .pl(px(60.))
            .pt(px(150.))
            .on_mouse_down(MouseButton::Left, pressed("left"))
            .on_mouse_down(MouseButton::Middle, pressed("middle"))
            .on_mouse_down(MouseButton::Right, pressed("right"))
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
    /// Mouse presses that reached the host.
    clicks: Rc<RefCell<Vec<&'static str>>>,
    exit_callback_ran: Rc<Cell<bool>>,
}

fn open(cx: &mut TestAppContext) -> Fixture {
    cx.executor().allow_parking();
    let (print, printed) = mpsc::channel();
    let typed = Typed::default();
    let events = Rc::new(RefCell::new(Vec::new()));
    let keys = Rc::new(RefCell::new(Vec::new()));
    let clicks = Rc::new(RefCell::new(Vec::new()));
    let exit_callback_ran = Rc::new(Cell::new(false));
    let (writer, log, host_keys, host_clicks, exited) =
        (typed.clone(), events.clone(), keys.clone(), clicks.clone(), exit_callback_ran.clone());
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
        Host { terminal, elsewhere: cx.focus_handle(), keys: host_keys, clicks: host_clicks, _events }
    });
    // Focus is only reported in the active window.
    cx.update_window(window.into(), |_, window, _| window.activate_window()).unwrap();
    cx.run_until_parked();
    let terminal = window.read_with(cx, |host, _| host.terminal.clone()).unwrap();
    Fixture { window, terminal, print: Some(print), typed, events, keys, clicks, exit_callback_ran }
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

    fn wait_for_flush(&self, cx: &mut TestAppContext) {
        wait(cx, "input to flush", |cx| {
            self.terminal.read_with(cx, |view, _| !view.input.as_ref().unwrap().has_pending())
        });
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

    /// One row of the screen, without trailing blanks.
    fn row(&self, cx: &mut TestAppContext, row: usize) -> String {
        self.terminal.read_with(cx, |view, _| {
            view.state.with_term(|term| {
                let line = Line(row as i32);
                term.bounds_to_string(GridPoint::new(line, Column(0)), GridPoint::new(line, term.last_column()))
            })
        })
    }

    fn state(&self, cx: &mut TestAppContext) -> ScrollState {
        self.terminal.read_with(cx, |view, _| view.scroll_state())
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
fn a_hidden_view_drops_oversized_titles_and_still_answers_queries(cx: &mut TestAppContext) {
    cx.skip_drawing();
    let fixture = open(cx);
    fixture.print("\x1b]2;original\x07A\x1b[?2026h\x1b]2;");
    fixture.print(&"x".repeat(1024 * 1024));
    fixture.print("\x1b");
    fixture.print("\\B\x1b[?2026l\x1b[6n");
    // Let the foreground reader yield between its 32 KiB batches.
    wait(cx, "the cursor reply", |cx| {
        cx.executor().advance_clock(Duration::from_millis(2));
        !fixture.typed().is_empty()
    });
    assert_eq!(fixture.typed(), b"\x1b[1;3R");
    assert_eq!(fixture.text(cx), "AB");
    fixture.terminal.read_with(cx, |view, _| {
        assert!(view.geometry.get().is_none());
        assert!(view.pending.title.as_deref() == Some("original"), "oversized title was dispatched");
    });
}

#[gpui::test]
fn invalid_metrics_are_repaired_before_measurement_and_on_cache_hits(cx: &mut TestAppContext) {
    let window = cx.add_empty_window();
    window.update(|window, _| {
        for bad in [0., -1., f32::MIN_POSITIVE, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, f32::MAX] {
            let mut renderer = crate::TerminalRenderer::new(
                "monospace".into(), px(bad), bad, Default::default(),
            );
            assert!((6.0..=256.).contains(&f32::from(renderer.font_size)), "{bad}");
            assert_eq!(renderer.line_height_multiplier, 1.);
            renderer.measure_cell(window);
            let cell = (renderer.cell_width, renderer.cell_height);
            assert!(cell.0 >= px(1.) && cell.1 >= px(1.));
            renderer.cell_width = px(bad);
            renderer.cell_height = px(bad);
            renderer.measure_cell(window);
            assert_eq!((renderer.cell_width, renderer.cell_height), cell, "{bad}");
            renderer.font_size = px(bad);
            renderer.line_height_multiplier = bad;
            renderer.measure_cell(window);
            assert_eq!((renderer.cell_width, renderer.cell_height), cell);
        }
    });
}

#[gpui::test]
fn view_normalizes_initial_and_updated_metrics(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let invalid = TerminalConfig {
        font_size: px(-5.),
        line_height_multiplier: f32::MIN_POSITIVE,
        padding: gpui::Edges {
            top: px(-1.), right: px(f32::NAN), bottom: px(f32::INFINITY), left: px(3.),
        },
        ..Default::default()
    };
    let terminal = cx.new(|cx| TerminalView::new(io::sink(), io::empty(), invalid.clone(), cx));
    terminal.update(cx, |view, cx| {
        let check = |view: &TerminalView| {
            let config = view.config();
            assert_eq!(config.font_size, px(6.));
            assert_eq!(config.line_height_multiplier, 1.);
            assert_eq!(view.renderer.font_size, config.font_size);
            assert_eq!(view.renderer.line_height_multiplier, config.line_height_multiplier);
            assert_eq!(config.padding, gpui::Edges { left: px(3.), ..Default::default() });
        };
        check(view);
        view.update_config(TerminalConfig::default(), cx);
        assert_eq!(view.config().font_size, px(14.));
        view.update_config(invalid, cx);
        check(view);
    });
}

#[cfg(target_os = "linux")]
#[gpui::test]
fn unusable_frames_preserve_history_and_pty_size_until_the_next_resize(cx: &mut TestAppContext) {
    use portable_pty::PtySize;

    cx.executor().allow_parking();
    let initial = PtySize { cols: 12, rows: 3, ..Default::default() };
    let pair = portable_pty::native_pty_system().openpty(initial).unwrap();
    let master = Mutex::new(pair.master);
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let observed = sizes.clone();
    let typed = Typed::default();
    let (output, printed) = mpsc::channel();
    let config = TerminalConfig { cols: 12, rows: 3, ..Default::default() };
    let terminal = cx.new(|cx| {
        TerminalView::new(typed.clone(), Printed(printed, Vec::new()), config, cx)
            .with_resize_callback(move |cols, rows| {
                let master = master.lock().unwrap();
                master.resize(PtySize {
                    cols: cols.try_into().unwrap(), rows: rows.try_into().unwrap(), ..Default::default()
                }).unwrap();
                let size = master.get_size().unwrap();
                observed.lock().unwrap().push((size.cols, size.rows));
            })
    });
    let window = cx.add_empty_window();
    let draw = |window: &mut VisualTestContext, width, height| {
        window.draw(Point::default(), gpui::size(px(width), px(height)), |_, _| {
            div().size_full().child(terminal.clone())
        });
    };
    let history = terminal.update(window, |view, cx| {
        view.state.process_bytes(b"first\r\nsecond\r\nthird\r\nfourth\r\nfifth");
        view.scroll_display(TerminalScroll::Top, cx);
        view.scroll_state()
    });
    assert_eq!(history, ScrollState { offset: 2, history: 2, rows: 3 });
    for (width, height, padding) in [
        (0., 0., 0.), (1., 150., 0.), (300., 1., 0.), (30_000., 150., 0.), (300., 150., 299.),
    ] {
        if padding > 0. {
            terminal.update(window, |view, cx| {
                let mut config = view.config().clone();
                config.padding.right = px(padding);
                view.update_config(config, cx);
            });
        }
        draw(window, width, height);
        terminal.read_with(window, |view, _| {
            assert_eq!(view.dimensions(), (12, 3), "{width}x{height}");
            assert_eq!(view.scroll_state(), history);
            assert!(view.hit(Point::default()).is_none());
        });
        assert!(sizes.lock().unwrap().is_empty());
    }
    terminal.update(window, |view, cx| {
        view.resize(1, 3);
        view.resize(2049, 1);
        view.resize(12, 3);
        assert_eq!(view.dimensions(), (12, 3));
        view.select_all(cx);
        assert_eq!(view.selected_text().unwrap().trim(), "first\nsecond\nthird\nfourth\nfifth");
        view.update_config(TerminalConfig::default(), cx);
    });
    draw(window, 300., 150.);
    draw(window, 300., 150.);
    let (cols, rows, width, height) = terminal.read_with(cx, |view, _| {
        let (cols, rows) = view.dimensions();
        let g = view.geometry.get().unwrap();
        let width = f32::from(g.width).round() as usize * cols;
        let height = f32::from(g.height).round() as usize * rows;
        (cols, rows, width, height)
    });
    assert!(cols > 12 && rows > 3);
    assert_eq!(*sizes.lock().unwrap(), [(cols as u16, rows as u16)]);
    output.send(b"\x1b[18t\x1b[14t".to_vec()).unwrap();
    let expected = format!("\x1b[8;{rows};{cols}t\x1b[4;{height};{width}t");
    wait(cx, "both size replies", |_| typed.bytes.lock().unwrap().len() >= expected.len());
    assert_eq!(*typed.bytes.lock().unwrap(), expected.as_bytes());
    terminal.update(cx, |view, _| view.resize(2, 1));
    assert_eq!(*sizes.lock().unwrap(), [(cols as u16, rows as u16), (2, 1)]);
}

#[gpui::test]
fn history_limits_leave_room_for_the_screen_during_reflow(cx: &mut TestAppContext) {
    cx.skip_drawing();
    let fixture = open(cx);
    fixture.terminal.update(cx, |view, cx| {
        let mut config = view.config().clone();
        config.scrollback = usize::MAX;
        view.update_config(config, cx);
        assert!(view.config().scrollback <= i32::MAX as usize - 1024);
        view.resize(40, 4);
        assert_eq!(view.dimensions(), (40, 4));
    });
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

// Compare the ink in two real GPU captures. The first row includes descenders,
// the second has a solid underline wider than the ink in the narrow glyphs.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a headless GPU adapter and DejaVu Sans Mono"]
fn line_spacing_centers_glyphs_and_underlines() -> anyhow::Result<()> {
    use gpui_renderer_wgpu::{CosmicTextSystem, WgpuHeadlessRenderer};

    let mut cx = gpui::HeadlessAppContext::with_platform(
        Arc::new(CosmicTextSystem::new("DejaVu Sans Mono")),
        Arc::new(()),
        || Ok(Some(Box::new(WgpuHeadlessRenderer::new()?))),
    );
    let window = cx.open_window(gpui::size(px(200.), px(140.)), |_, cx| {
        cx.new(|cx| {
            let config = TerminalConfig {
                font_family: "DejaVu Sans Mono".into(),
                font_size: px(24.),
                ..Default::default()
            };
            let mut view = TerminalView::new(io::sink(), io::empty(), config, cx);
            view.state.process_bytes(b"\x1b[?25l\x1b[38;2;255;0;0mHgy\r\n\x1b[4;38;2;0;255;0miiiiii");
            view
        })
    })?;
    let mut capture = |multiplier| -> anyhow::Result<_> {
        window.update(&mut cx, |view, _, cx| {
            let mut config = view.config().clone();
            config.line_height_multiplier = multiplier;
            view.update_config(config, cx);
        })?;
        let scale = cx.update_window(window.into(), |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            window.scale_factor()
        })?;
        let cell = window.read_with(&cx, |view, _| view.geometry.get().unwrap())?;
        let height = f32::from(cell.height) * scale;
        let width = f32::from(cell.width) * scale;
        let image = cx.capture_screenshot(window.into())?;
        let mut glyph = Vec::new();
        let mut underline = Vec::new();
        for (y, row) in image.rows().enumerate() {
            if row.clone().any(|p| p[0] > 128 && p[1] < 64) {
                glyph.push(y as f32);
            }
            if row.filter(|p| p[1] > 128 && p[0] < 64).count() as f32 > 5. * width {
                underline.push(y as f32 - height);
            }
        }
        assert!(glyph.len() > 10 && !underline.is_empty(), "missing glyphs or underline");
        let ink = [glyph[0], *glyph.last().unwrap(), *underline.last().unwrap()];
        assert!(ink.iter().all(|y| (0.0..height).contains(y)), "{ink:?} in {height}px");
        Ok((height, ink))
    };
    let (normal, before) = capture(1.)?;
    let (tall, after) = capture(1.5)?;
    assert_eq!(tall, normal * 1.5);
    for (a, b) in before.into_iter().zip(after) {
        assert!((b - a - (tall - normal) / 2.).abs() <= 1., "{before:?} -> {after:?}");
    }
    Ok(())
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
    let mut fixture = open(cx);
    fixture.focus_terminal(cx);
    fixture.keys(cx, "a");
    fixture.wait_for_typed(cx, b"a");
    fixture.wait_for_flush(cx);
    assert!(fixture.events.borrow().is_empty());

    // A failed write stays pending until EOF, even if it used the whole budget.
    fixture.typed.broken.store(true, Ordering::Relaxed);
    assert!(fixture.terminal.update(cx, |view, cx| view.write_bytes(vec![b'b'; 1024 * 1024], cx)));
    wait(cx, "the write error", |_| !fixture.events.borrow().is_empty());
    let failed = "error: Terminal write: pipe closed";
    let closed = "error: Terminal input is closed";
    assert_eq!(*fixture.events.borrow(), [failed]);
    fixture.keys(cx, "c");
    assert_eq!(*fixture.events.borrow(), [failed, closed]);
    fixture.print = None;
    wait(cx, "exit", |_| fixture.events.borrow().iter().any(|e| e == "exit"));
    assert_eq!(*fixture.events.borrow(), [failed, closed, "exit"]);
    assert_eq!(fixture.typed(), b"a");
}

#[gpui::test]
fn byte_limit_keeps_mouse_releases(cx: &mut TestAppContext) {
    check_mouse_queue(cx, QueueLimit::Bytes);
}

#[gpui::test]
fn message_limit_keeps_mouse_releases(cx: &mut TestAppContext) {
    check_mouse_queue(cx, QueueLimit::Messages);
}

#[derive(Clone, Copy, Debug)]
enum QueueLimit {
    Bytes,
    Messages,
}

fn check_mouse_queue(cx: &mut TestAppContext, limit: QueueLimit) {
    use MouseButton::{Left, Middle, Right};

    for (sgr, blur) in [(true, false), (true, true), (false, false), (false, true)] {
        let fixture = open(cx);
        fixture.focus_terminal(cx);
        fixture.print(if sgr {
            "\x1b[?1002h\x1b[?1006h\x1b[?1004h"
        } else {
            "\x1b[?1002h\x1b[?1004h"
        });
        fixture.wait_for_mode(cx, TermMode::FOCUS_IN_OUT, true);
        let press = fixture.cell(cx, 2.5, 1.5);
        let outside = point(px(1.), px(1.));
        let none = Modifiers::none();
        let mut mouse = fixture.mouse(cx);
        let gate = fixture.typed.pause_flush();
        mouse.simulate_mouse_down(press, Left, none);
        let left = if sgr { "\x1b[<0;3;2M" } else { "\x1b[M #\"" };
        let middle = if sgr { "\x1b[<1;3;2M" } else { "\x1b[M!#\"" };
        fixture.wait_for_typed(cx, left.as_bytes());
        let mut prefix = left.to_string();
        if blur {
            mouse.simulate_mouse_down(press, Middle, none);
            prefix.push_str(middle);
        }

        // Fill with single bytes to hit the exact boundary, starting with
        // a large message for the byte case. The first press is in flush.
        let filled = fixture.terminal.update(cx, |view, cx| {
            let mut n = 0;
            if matches!(limit, QueueLimit::Bytes) {
                n = 1024 * 1024 - 128;
                assert!(view.write_bytes(vec![b'x'; n], cx));
            }
            for _ in 0..=256 {
                if !view.write_bytes("x", cx) {
                    return n;
                }
                n += 1;
            }
            panic!("input never hit the {limit:?} limit");
        });
        let error = match limit {
            QueueLimit::Bytes => "error: Terminal input exceeds the 1 MiB queue limit",
            QueueLimit::Messages => "error: Terminal input queue is full",
        };
        assert_eq!(*fixture.events.borrow(), [error]);
        mouse.simulate_mouse_down(press, Right, none);
        assert_eq!(*fixture.events.borrow(), [error, error], "right press must be refused");
        if blur {
            fixture.focus_elsewhere(cx);
        } else {
            mouse.simulate_mouse_up(outside, Left, none);
        }
        gate.send(()).unwrap();
        fixture.wait_for_flush(cx);

        // Late releases (including the refused press) must be silent even
        // with room again. A new press and a key delimit the previous drag.
        for button in [Left, Middle, Right] {
            mouse.simulate_mouse_up(outside, button, none);
        }
        if blur {
            fixture.focus_terminal(cx);
        }
        mouse.simulate_mouse_down(press, Left, none);
        mouse.simulate_mouse_up(press, Left, none);
        fixture.keys(cx, "z");
        fixture.wait_for_flush(cx);

        let released = if sgr { "\x1b[<0;3;2m" } else { "\x1b[M##\"" };
        let end = match (sgr, blur) {
            (true, false) => "\x1b[<0;1;1m",
            (true, true) => "\x1b[<0;3;2m\x1b[<1;3;2m\x1b[O\x1b[I",
            (false, false) => "\x1b[M#!!",
            (false, true) => "\x1b[M##\"\x1b[M##\"\x1b[O\x1b[I",
        };
        let bytes = fixture.typed();
        let (start, rest) = bytes.split_at(prefix.len());
        assert_eq!(start, prefix.as_bytes());
        assert!(rest.len() >= filled && rest[..filled].iter().all(|&b| b == b'x'));
        let expected = format!("{end}{left}{released}z");
        assert_eq!(&rest[filled..], expected.as_bytes(), "{limit:?} sgr={sgr} blur={blur}");
        assert_eq!(*fixture.events.borrow(), [error, error]);

        // The first press consumes bytes until flushed, but the writer
        // has already removed it from the waiting message count.
        let held = if blur { 2 } else { 1 };
        match limit {
            QueueLimit::Bytes => assert_eq!(filled + prefix.len() + 21 * held, 1024 * 1024),
            QueueLimit::Messages => assert_eq!(filled + (held - 1) + held, 256),
        }
    }
}

#[gpui::test]
fn a_press_must_fit_together_with_its_release(cx: &mut TestAppContext) {
    for limit in [QueueLimit::Bytes, QueueLimit::Messages] {
        let fixture = open(cx);
        fixture.focus_terminal(cx);
        fixture.print("\x1b[?1002h\x1b[?1006h");
        fixture.wait_for_mode(cx, TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE, true);
        let gate = fixture.typed.pause_flush();
        fixture.keys(cx, "a");
        fixture.wait_for_typed(cx, b"a");
        // Leave just enough space for the press itself.
        let count = fixture.terminal.update(cx, |view, cx| match limit {
            QueueLimit::Bytes => {
                let n = 1024 * 1024 - 1 - b"\x1b[<0;3;2M".len();
                assert!(view.write_bytes(vec![b'x'; n], cx));
                n
            }
            QueueLimit::Messages => {
                for _ in 0..255 {
                    assert!(view.write_bytes("x", cx));
                }
                255
            }
        });
        let press = fixture.cell(cx, 2.5, 1.5);
        let mut mouse = fixture.mouse(cx);
        mouse.simulate_mouse_down(press, MouseButton::Left, Modifiers::none());
        gate.send(()).unwrap();
        fixture.wait_for_flush(cx);
        mouse.simulate_mouse_up(press, MouseButton::Left, Modifiers::none());
        fixture.keys(cx, "z");
        fixture.wait_for_flush(cx);
        let bytes = fixture.typed();
        assert_eq!(bytes[0], b'a');
        assert!(bytes[1..=count].iter().all(|&b| b == b'x'));
        assert_eq!(&bytes[count + 1..], b"z", "{limit:?} admitted an unpaired press");
        assert_eq!(fixture.events.borrow().len(), 1);
    }
}

#[gpui::test]
fn reset_or_disconnection_forgets_held_buttons(cx: &mut TestAppContext) {
    #[derive(Debug)]
    enum End { WriterFailure, Eof, Reset }

    for end in [End::WriterFailure, End::Eof, End::Reset] {
        let mut fixture = open(cx);
        fixture.focus_terminal(cx);
        fixture.print("\x1b[?1002h\x1b[?1006h");
        fixture.wait_for_mode(cx, TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE, true);
        let press = fixture.cell(cx, 2.5, 1.5);
        let mut mouse = fixture.mouse(cx);
        mouse.simulate_mouse_down(press, MouseButton::Left, Modifiers::none());
        fixture.wait_for_typed(cx, b"\x1b[<0;3;2M");
        fixture.wait_for_flush(cx);
        let held = |cx: &TestAppContext| {
            fixture.terminal.read_with(cx, |view, _| view.mouse_reports.holds(MouseButton::Left))
        };
        assert!(held(cx));
        match end {
            End::WriterFailure => {
                fixture.typed.broken.store(true, Ordering::Relaxed);
                fixture.keys(cx, "x");
                wait(cx, "writer failure", |_| !fixture.events.borrow().is_empty());
                assert_eq!(*fixture.events.borrow(), ["error: Terminal write: pipe closed"]);
            }
            End::Eof => {
                fixture.print = None;
                wait(cx, "output closure", |_| !fixture.events.borrow().is_empty());
                assert_eq!(*fixture.events.borrow(), ["exit"]);
            }
            End::Reset => {
                fixture.terminal.update(cx, |view, cx| view.reset(cx));
                fixture.print("\x1b[?1002h\x1b[?1006h");
                fixture.wait_for_mode(cx, TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE, true);
            }
        }
        assert!(!held(cx), "stale drag after {end:?}");
        mouse.simulate_mouse_up(press, MouseButton::Left, Modifiers::none());
        if matches!(end, End::Reset) {
            assert!(fixture.terminal.update(cx, |view, cx| view.write_bytes(vec![b'z'; 1024 * 1024], cx)));
            fixture.wait_for_flush(cx);
            assert_eq!(fixture.typed().len(), b"\x1b[<0;3;2M".len() + 1024 * 1024);
            assert!(fixture.events.borrow().is_empty());
        } else {
            cx.run_until_parked();
            assert_eq!(fixture.events.borrow().len(), 1);
        }
    }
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
    // Beyond the view the drag goes on at the nearest cell, where the release
    // is reported too.
    let reports = format!("\x1b[<0;3;2M\x1b[<32;5;2M\x1b[<32;{columns};{rows}M\x1b[<0;{columns};{rows}m");
    fixture.wait_for_typed(cx, reports.as_bytes());

    // A second release outside belongs to nobody. The press gave the view the
    // keyboard, so a key shows that nothing else was sent.
    mouse.simulate_mouse_up(outside(), MouseButton::Left, none);
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, format!("{reports}z").as_bytes());
}

#[gpui::test]
fn collapsing_the_grid_during_a_drag_releases_at_the_last_cell(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.print("\x1b[?1002h\x1b[?1006h");
    fixture.wait_for_mode(cx, TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE, true);
    fixture.frame(cx);
    let press = fixture.cell(cx, 2.5, 1.5);
    fixture.mouse(cx).simulate_mouse_down(press, MouseButton::Left, Modifiers::none());
    fixture.wait_for_typed(cx, b"\x1b[<0;3;2M");

    fixture.terminal.update(cx, |view, cx| {
        let mut config = view.config().clone();
        config.padding.right = px(424.);
        view.update_config(config, cx);
    });
    fixture.frame(cx);
    assert!(fixture.terminal.read_with(cx, |view, _| view.hit(press).is_none()));
    fixture.mouse(cx).simulate_mouse_up(outside(), MouseButton::Left, Modifiers::none());
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, b"\x1b[<0;3;2M\x1b[<0;3;2mz");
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
    fixture.wheel(cx, i32::MAX as f32);
    let (offset, history) = fixture.scrolled(cx);
    assert_eq!(offset, history);
    fixture.wheel(cx, i32::MIN as f32);
    assert_eq!(fixture.scrolled(cx).0, 0);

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

#[gpui::test]
fn extreme_wheel_deltas_leave_the_next_scroll_usable(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    let rows = fixture.state(cx).rows;
    fixture.print(&"line\r\n".repeat(rows + 4));
    wait(cx, "five lines of history", |cx| fixture.state(cx).history == 5);

    fixture.wheel(cx, f32::MAX);
    assert_eq!(fixture.state(cx).offset, 5);
    fixture.wheel(cx, -1.);
    assert_eq!(fixture.state(cx).offset, 4);
    fixture.wheel(cx, f32::MIN);
    assert_eq!(fixture.state(cx).offset, 0);
    fixture.wheel(cx, 1.);
    assert_eq!(fixture.state(cx).offset, 1);

    // Keep a fractional line across invalid input and finish it with pixels.
    fixture.wheel(cx, 0.5);
    for delta in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        fixture.wheel(cx, delta);
        assert_eq!(fixture.state(cx).offset, 1);
    }
    let height = fixture.terminal.read_with(cx, |view, _| view.geometry.get().unwrap().height);
    let position = fixture.cell(cx, 1.5, 1.5);
    fixture.mouse(cx).simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(0.), height * 0.5)),
        ..Default::default()
    });
    assert_eq!(fixture.state(cx).offset, 2);
}

#[gpui::test]
fn written_and_pasted_text_goes_through_the_input_queue(cx: &mut TestAppContext) {
    let mut fixture = open(cx);
    fixture.frame(cx);
    let rows = fixture.state(cx).rows;
    fixture.print(&"line\r\n".repeat(rows + 5));
    wait(cx, "some history", |cx| fixture.state(cx).history >= 5);

    // Like typing, writing returns to the live screen and drops the selection.
    fixture.terminal.update(cx, |view, cx| {
        view.scroll_display(TerminalScroll::Lines(3), cx);
        view.select_all(cx);
        assert_eq!(view.scroll_state().offset, 3);
        assert!(view.selected_text().is_some());
        assert!(view.write_bytes("ls\r", cx));
        assert_eq!(view.scroll_state().offset, 0);
        assert_eq!(view.selected_text(), None);
    });
    fixture.wait_for_typed(cx, b"ls\r");

    // Pasting follows the mode the program asked for.
    fixture.terminal.update(cx, |view, cx| assert!(view.paste_text("a\r\nb\n", cx)));
    fixture.wait_for_typed(cx, b"ls\ra\rb\r");
    fixture.print("\x1b[?2004h");
    fixture.wait_for_mode(cx, TermMode::BRACKETED_PASTE, true);
    fixture.terminal.update(cx, |view, cx| assert!(view.paste_text("x\x03\ny", cx)));
    let typed = b"ls\ra\rb\r\x1b[200~x\ny\x1b[201~";
    fixture.wait_for_typed(cx, typed);

    // More than the queue holds is refused and reported.
    let queued = fixture.terminal.update(cx, |view, cx| view.write_bytes(vec![b'x'; 1024 * 1024 + 1], cx));
    assert!(!queued);
    assert_eq!(*fixture.events.borrow(), ["error: Terminal input exceeds the 1 MiB queue limit"]);

    // Seeing the bytes in write() alone does not confirm flush().
    fixture.wait_for_flush(cx);
    fixture.print = None;
    wait(cx, "the exit event", |_| fixture.events.borrow().iter().any(|e| e == "exit"));
    // The user can still read and select history after the output ends.
    fixture.terminal.update(cx, |view, cx| {
        view.scroll_display(TerminalScroll::Lines(2), cx);
        view.select_all(cx);
        let selected = view.selected_text().unwrap();
        assert_eq!(view.scroll_state().offset, 2);
        assert!(!view.write_bytes("q", cx));
        assert!(!view.paste_text("q", cx));
        assert_eq!(view.scroll_state().offset, 2);
        assert_eq!(view.selected_text(), Some(selected));
    });
    cx.run_until_parked();
    assert_eq!(fixture.typed(), typed);
    assert_eq!(*fixture.events.borrow(), ["error: Terminal input exceeds the 1 MiB queue limit", "exit"]);
}

#[gpui::test]
fn a_full_queue_preserves_the_reading_position(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.focus_terminal(cx);
    let rows = fixture.state(cx).rows;
    fixture.print(&"line\r\n".repeat(rows + 5));
    wait(cx, "some history", |cx| fixture.state(cx).history >= 5);

    let gate = fixture.typed.pause_flush();
    fixture.keys(cx, "a");
    fixture.wait_for_typed(cx, b"a");
    fixture.terminal.update(cx, |view, cx| {
        for _ in 0..256 {
            assert!(view.write_bytes("x", cx));
        }
    });
    let mut mouse = fixture.mouse(cx);
    mouse.simulate_mouse_down(fixture.cell(cx, 1.2, 3.5), MouseButton::Left, Modifiers::none());
    mouse.simulate_mouse_move(fixture.cell(cx, 1.2, -0.3), MouseButton::Left, Modifiers::none());
    tick(cx, 1);
    fixture.terminal.update(cx, |view, cx| {
        let selected = view.selected_text().unwrap();
        assert_eq!(view.scroll_state().offset, 1);
        assert!(!view.write_bytes("y", cx));
        assert_eq!(view.scroll_state().offset, 1);
        assert_eq!(view.selected_text(), Some(selected));
    });
    assert_eq!(*fixture.events.borrow(), ["error: Terminal input queue is full"]);
    tick(cx, 1);
    assert_eq!(fixture.state(cx).offset, 2, "a refusal must leave the drag active");

    gate.send(()).unwrap();
    fixture.wait_for_flush(cx);
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, format!("a{}z", "x".repeat(256)).as_bytes());
    assert_eq!(fixture.state(cx).offset, 0);
    assert_eq!(fixture.terminal.read_with(cx, |view, _| view.selected_text()), None);
}

#[gpui::test]
fn the_host_can_select_copy_and_clear_the_selection(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    let rows = fixture.state(cx).rows;
    let lines: Vec<String> = (0..rows + 3).map(|n| format!("line {n}")).collect();
    fixture.print(&format!("{}\r\nlast", lines.join("\r\n")));
    wait(cx, "the output", |cx| fixture.state(cx).history == 4 && fixture.row(cx, rows - 1) == "last");
    cx.write_to_clipboard(ClipboardItem::new_string("kept".to_string()));
    let clipboard = |cx: &mut TestAppContext| cx.read_from_clipboard().and_then(|item| item.text());

    // Nothing is selected, so there is nothing to read or copy.
    fixture.terminal.update(cx, |view, cx| {
        assert_eq!(view.selected_text(), None);
        assert!(!view.copy_selection(cx));
    });
    assert_eq!(clipboard(cx).as_deref(), Some("kept"));

    // Everything means the history too, joined as it was printed.
    let everything = format!("{}\nlast", lines.join("\n"));
    fixture.terminal.update(cx, |view, cx| {
        view.select_all(cx);
        assert_eq!(view.selected_text().as_deref(), Some(everything.as_str()));
        assert!(view.copy_selection(cx));
    });
    assert_eq!(clipboard(cx).as_deref(), Some(everything.as_str()));

    fixture.terminal.update(cx, |view, cx| {
        view.clear_selection(cx);
        assert_eq!(view.selected_text(), None);
        // An empty terminal has nothing to select.
        view.reset(cx);
        view.select_all(cx);
        assert_eq!(view.selected_text(), None);
    });
}

#[gpui::test]
fn clear_keeps_the_cursor_line_and_reset_starts_over(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    let rows = fixture.state(cx).rows;
    fixture.print(&format!("{}prompt>", "line\r\n".repeat(rows + 3)));
    wait(cx, "the output", |cx| fixture.state(cx).history == 4 && fixture.row(cx, rows - 1) == "prompt>");
    fixture.terminal.update(cx, |view, cx| {
        view.scroll_display(TerminalScroll::Lines(2), cx);
        view.select_all(cx);
        view.clear(cx);
        assert_eq!(view.scroll_state(), ScrollState { offset: 0, history: 0, rows });
        assert_eq!(view.selected_text(), None);
    });
    assert_eq!(fixture.row(cx, 0), "prompt>");
    assert!((1..rows).all(|row| fixture.row(cx, row).is_empty()));
    // The cursor moved up with its line.
    fixture.print("x\x07");
    wait(cx, "the next output", |_| fixture.events.borrow().iter().any(|e| e == "bell"));
    assert_eq!(fixture.row(cx, 0), "prompt>x");

    // A full-screen program's screen is not the view's to clear.
    fixture.print("\x1b[?1049h\x1b[H\x1b[?1000h\x1b[?25lFULL\r\nsecond");
    wait(cx, "the alternate screen", |cx| fixture.row(cx, 1) == "second");
    fixture.terminal.update(cx, |view, cx| {
        view.select_all(cx);
        assert_eq!(view.selected_text().as_deref(), Some("FULL\nsecond"));
        view.clear(cx);
        assert_eq!(view.selected_text(), None);
    });
    assert_eq!((fixture.row(cx, 0), fixture.row(cx, 1)), ("FULL".to_string(), "second".to_string()));
    assert!(fixture.mode(cx).contains(TermMode::ALT_SCREEN | TermMode::MOUSE_REPORT_CLICK));
    assert!(!fixture.mode(cx).contains(TermMode::SHOW_CURSOR));

    // Reset is for what such a program left behind.
    fixture.terminal.update(cx, |view, cx| view.reset(cx));
    let mode = fixture.mode(cx);
    assert!(!mode.intersects(TermMode::ALT_SCREEN | TermMode::MOUSE_MODE), "{mode:?}");
    assert!(mode.contains(TermMode::SHOW_CURSOR));
    assert!((0..rows).all(|row| fixture.row(cx, row).is_empty()));
    assert_eq!(fixture.state(cx), ScrollState { offset: 0, history: 0, rows });
}

#[gpui::test]
fn reset_restores_the_configured_palette_on_the_same_grid(cx: &mut TestAppContext) {
    cx.skip_drawing();
    let fixture = open(cx);
    let shared = fixture.terminal.update(cx, |view, cx| {
        let mut config = view.config().clone();
        config.scrollback = 2;
        config.colors = crate::ColorPalette::builder().foreground(1, 2, 3).green(4, 5, 6).build();
        view.update_config(config, cx);
        view.resize(13, 3);
        view.state.term_arc()
    });
    fixture.print("\x1b]10;#112233\x07\x1b]4;2;#abcdef\x07\x1b]10;?\x07\x1b]4;2;?\x07");
    let before = "\x1b]10;rgb:1111/2222/3333\x07\x1b]4;2;rgb:abab/cdcd/efef\x07";
    fixture.wait_for_typed(cx, before.as_bytes());
    fixture.terminal.update(cx, |view, cx| {
        view.reset(cx);
        assert!(Arc::ptr_eq(&shared, &view.state.term_arc()));
        assert_eq!(view.dimensions(), (13, 3));
    });
    fixture.print("\x1b]10;?\x07\x1b]4;2;?\x071\r\n2\r\n3\r\n4\r\n5\r\n6\x1b[6n");
    let after = "\x1b]10;rgb:0101/0202/0303\x07\x1b]4;2;rgb:0404/0505/0606\x07\x1b[3;2R";
    wait(cx, "the final cursor reply", |_| fixture.typed().ends_with(b"\x1b[3;2R"));
    assert_eq!(String::from_utf8(fixture.typed()).unwrap(), format!("{before}{after}"));
    assert_eq!(shared.lock().grid().history_size(), 2);
}

#[gpui::test]
fn reset_replaces_an_unpainted_title_after_eof(cx: &mut TestAppContext) {
    // Keep the entity out of the window until after reset. A window that
    // already contains it can redraw automatically on a reader notification.
    cx.executor().allow_parking();
    let (print, printed) = mpsc::channel();
    let titles = Rc::new(RefCell::new(Vec::new()));
    let exits = Rc::new(Cell::new(0));
    let (log, count) = (titles.clone(), exits.clone());
    let terminal = cx.new(|cx| {
        TerminalView::new(io::sink(), Printed(printed, Vec::new()), TerminalConfig::default(), cx)
            .with_title_callback(move |_, _, title| log.borrow_mut().push(title.to_owned()))
            .with_exit_callback(move |_, _| count.set(count.get() + 1))
    });
    let mut events = cx.events::<TerminalEvent, _>(&terminal);
    print.send(b"\x1b]2;old title\x07old text".to_vec()).unwrap();
    drop(print);
    wait(cx, "output closure", |cx| terminal.read_with(cx, |view, _| view.pending.exit));
    assert!(matches!(events.try_recv(), Ok(TerminalEvent::Title(t)) if t == "old title"));
    assert!(matches!(events.try_recv(), Ok(TerminalEvent::Exit)));
    assert!(terminal.read_with(cx, |view, _| view.pending.title.as_deref() == Some("old title")));

    terminal.update(cx, |view, cx| view.reset(cx));
    cx.run_until_parked();
    assert!(matches!(events.try_recv(), Ok(TerminalEvent::Title(t)) if t.is_empty()));
    assert!(!terminal.update(cx, |view, cx| view.write_bytes("x", cx)));
    assert!(titles.borrow().is_empty());
    let window = cx.add_empty_window();
    for _ in 0..2 {
        window.draw(Point::default(), gpui::size(px(420.), px(225.)), |_, _| {
            div().size_full().child(terminal.clone())
        });
    }
    assert_eq!(*titles.borrow(), [""]);
    assert_eq!(exits.get(), 1);
    assert!(events.try_recv().is_err());
}

#[gpui::test]
fn reset_discards_an_unfinished_synchronized_update(cx: &mut TestAppContext) {
    cx.skip_drawing();
    let fixture = open(cx);
    let deadline = |cx: &mut TestAppContext| fixture.terminal.read_with(cx, |view, _| view.state.sync_deadline());
    fixture.print("A\x1b[?2026hB\x1b[6n");
    wait(cx, "the update to begin", |cx| deadline(cx).is_some());
    assert_eq!(fixture.text(cx), "A");
    fixture.terminal.update(cx, |view, cx| view.reset(cx));
    assert!(deadline(cx).is_none());
    assert_eq!(fixture.text(cx), "");
    fixture.print("new\x1b[6n");
    // The reply to the new query must be the first one sent.
    wait(cx, "the new cursor reply", |_| fixture.typed().ends_with(b"\x1b[1;4R"));
    assert_eq!(fixture.typed(), b"\x1b[1;4R");
    assert_eq!(fixture.text(cx), "new");
}

#[gpui::test]
fn reset_clears_fractional_wheel_motion(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    fixture.wheel(cx, 0.75);
    assert!(fixture.terminal.read_with(cx, |view, _| view.scroll_remainder > 0.5));
    fixture.terminal.update(cx, |view, cx| view.reset(cx));
    fixture.print(&"line\r\n".repeat(fixture.state(cx).rows + 2));
    wait(cx, "fresh history", |cx| fixture.state(cx).history >= 2);
    fixture.wheel(cx, 0.5);
    assert_eq!(fixture.state(cx).offset, 0);
    fixture.wheel(cx, 0.75);
    assert_eq!(fixture.state(cx).offset, 1);
}

#[gpui::test]
fn shell_reports_keep_prompts_and_diagnostics_in_history(cx: &mut TestAppContext) {
    use crate::{ShellMarker, TerminalLink};
    use std::path::Path;

    let fixture = open(cx);
    fixture.frame(cx);
    let rows = fixture.state(cx).rows;
    let mut events = cx.events::<TerminalEvent, _>(&fixture.terminal);
    let mut links = cx.events::<TerminalLink, _>(&fixture.terminal);
    fixture.print("main.rs:2\r\n\x1b]7;file:///one\x07\x1b]133;A\x07main.rs:2\r\n");
    fixture.print("output\r\n\x1b]7;file:///two\x1b\\\x1b]133;A\x07main.rs:2\r\n");
    fixture.print(&"more\r\n".repeat(rows));
    fixture.print("\x1b]133;A\x07last\x07");
    let mut directories = Vec::new();
    wait(cx, "final prompt", |_| match events.try_recv() {
        Ok(TerminalEvent::CurrentDirectory(path)) => {
            directories.push(path);
            false
        }
        Ok(TerminalEvent::Bell) => true,
        _ => false,
    });
    assert_eq!(directories, [Path::new("/one"), Path::new("/two")]);
    fixture.terminal.update(cx, |view, cx| {
        assert_eq!(view.current_directory(), Some(Path::new("/two")));
        assert_eq!(view.marker_rows(ShellMarker::Prompt), [-4, -2, rows as i32 - 1]);
        for (step, offset) in [
            (TerminalScroll::PreviousPrompt, 2),
            (TerminalScroll::PreviousPrompt, 4),
            (TerminalScroll::PreviousPrompt, 4),
            (TerminalScroll::NextPrompt, 2),
            (TerminalScroll::NextPrompt, 0),
            (TerminalScroll::Top, 5),
        ] {
            view.scroll_display(step, cx);
            assert_eq!(view.scroll_state().offset, offset);
        }
    });
    fixture.frame(cx);
    for (row, path) in [(0., "main.rs"), (1., "/one/main.rs"), (3., "/two/main.rs")] {
        let position = fixture.cell(cx, 1.5, row + 0.5);
        fixture.mouse(cx).simulate_click(position, Modifiers::control());
        assert_eq!(links.try_recv().unwrap(), TerminalLink::File {
            path: path.into(), line: Some(2), column: None,
        });
    }
    fixture.terminal.update(cx, |view, cx| {
        view.reset(cx);
        assert_eq!(view.current_directory(), None);
        assert!(view.marker_rows(ShellMarker::Prompt).is_empty());
    });
}

#[gpui::test]
fn the_host_can_scroll_through_the_history(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    let rows = fixture.state(cx).rows;
    let history = rows * 2 + 1;
    fixture.print(&"line\r\n".repeat(rows * 3));
    wait(cx, "the output", |cx| fixture.state(cx).history == history);
    let mut scroll = |step| {
        fixture.terminal.update(cx, |view, cx| {
            view.scroll_display(step, cx);
            view.scroll_state()
        })
    };
    assert_eq!(scroll(TerminalScroll::Lines(3)), ScrollState { offset: 3, history, rows });
    assert_eq!(scroll(TerminalScroll::Lines(-1)).offset, 2);
    assert_eq!(scroll(TerminalScroll::PageUp).offset, 2 + rows);
    assert_eq!(scroll(TerminalScroll::Top).offset, history);
    assert_eq!(scroll(TerminalScroll::Lines(5)).offset, history);
    assert_eq!(scroll(TerminalScroll::PageDown).offset, history - rows);
    assert_eq!(scroll(TerminalScroll::Bottom).offset, 0);
    assert_eq!(scroll(TerminalScroll::Lines(-5)).offset, 0);
    assert_eq!(scroll(TerminalScroll::Lines(1)).offset, 1);
    assert_eq!(scroll(TerminalScroll::Lines(i32::MAX)).offset, history);
    assert_eq!(scroll(TerminalScroll::Lines(1 - history as i32)).offset, 1);
    assert_eq!(scroll(TerminalScroll::Lines(i32::MIN)).offset, 0);

    // Scrolling tells the program nothing.
    fixture.focus_terminal(cx);
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, b"z");
}

#[gpui::test]
fn right_and_middle_presses_reach_the_host_unless_the_program_tracks_the_mouse(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    let cell = fixture.cell(cx, 2.5, 1.5);
    let mut mouse = fixture.mouse(cx);
    let mut click = |button| {
        mouse.simulate_mouse_down(cell, button, Modifiers::none());
        mouse.simulate_mouse_up(cell, button, Modifiers::none());
    };
    click(MouseButton::Right);
    click(MouseButton::Middle);
    // The left button selects text, so it stays with the view.
    click(MouseButton::Left);
    assert_eq!(*fixture.clicks.borrow(), ["right", "middle"]);

    fixture.print("\x1b[?1000h\x1b[?1006h");
    fixture.wait_for_mode(cx, TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE, true);
    click(MouseButton::Right);
    fixture.wait_for_typed(cx, b"\x1b[<2;3;2M\x1b[<2;3;2m");
    assert_eq!(*fixture.clicks.borrow(), ["right", "middle"]);
}

#[gpui::test]
fn shift_selects_text_while_the_program_tracks_the_mouse(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    fixture.print("hello world");
    wait(cx, "the text", |cx| fixture.row(cx, 0) == "hello world");
    let (h, o, d) = (fixture.cell(cx, 0.2, 0.5), fixture.cell(cx, 4.8, 0.5), fixture.cell(cx, 10.8, 0.5));
    let selected = |cx: &mut TestAppContext| fixture.terminal.read_with(cx, |view, _| view.selected_text());
    let (none, shift) = (Modifiers::none(), Modifiers::shift());
    let mut mouse = fixture.mouse(cx);

    // Without mouse tracking a plain drag selects.
    mouse.simulate_mouse_down(h, MouseButton::Left, none);
    mouse.simulate_mouse_move(o, MouseButton::Left, none);
    mouse.simulate_mouse_up(o, MouseButton::Left, none);
    assert_eq!(selected(cx).as_deref(), Some("hello"));
    fixture.terminal.update(cx, |view, cx| view.clear_selection(cx));

    // With it, Shift on the press keeps the whole drag for the view, even
    // after Shift is let go.
    fixture.print("\x1b[?1002h\x1b[?1006h");
    fixture.wait_for_mode(cx, TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE, true);
    mouse.simulate_mouse_down(h, MouseButton::Left, shift);
    mouse.simulate_mouse_move(o, MouseButton::Left, shift);
    assert_eq!(selected(cx).as_deref(), Some("hello"));
    mouse.simulate_mouse_move(d, MouseButton::Left, none);
    mouse.simulate_mouse_up(d, MouseButton::Left, none);
    assert_eq!(selected(cx).as_deref(), Some("hello world"));
    cx.write_to_clipboard(ClipboardItem::new_string("old".to_string()));
    fixture.keys(cx, "ctrl-shift-c");
    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("hello world"));

    // Shift leaves the other buttons to the host as well.
    mouse.simulate_mouse_down(h, MouseButton::Right, shift);
    mouse.simulate_mouse_up(h, MouseButton::Right, shift);
    assert_eq!(*fixture.clicks.borrow(), ["right"]);

    // A plain drag still goes to the program as a press, a move and a
    // release, and they are the first mouse bytes it receives.
    mouse.simulate_mouse_down(h, MouseButton::Left, none);
    mouse.simulate_mouse_move(o, MouseButton::Left, none);
    mouse.simulate_mouse_up(o, MouseButton::Left, none);
    fixture.wait_for_typed(cx, b"\x1b[<0;1;1M\x1b[<32;5;1M\x1b[<0;5;1m");
}

#[gpui::test]
fn a_drag_continues_beyond_the_sides_of_the_view(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    fixture.print("abcdef");
    wait(cx, "the text", |cx| fixture.row(cx, 0) == "abcdef");
    let columns = fixture.terminal.read_with(cx, |view, _| view.dimensions()).0;
    let selected = |cx: &mut TestAppContext| fixture.terminal.read_with(cx, |view, _| view.selected_text());
    let (c, right, left) = (
        fixture.cell(cx, 2.2, 0.5),
        fixture.cell(cx, columns as f32 + 6., 0.5),
        fixture.cell(cx, -4., 0.5),
    );
    let none = Modifiers::none();
    let mut mouse = fixture.mouse(cx);

    // A selection reaches the last column and the first one.
    mouse.simulate_mouse_down(c, MouseButton::Left, none);
    mouse.simulate_mouse_move(right, MouseButton::Left, none);
    assert_eq!(selected(cx).as_deref(), Some("cdef"));
    mouse.simulate_mouse_move(left, MouseButton::Left, none);
    assert_eq!(selected(cx).as_deref(), Some("ab"));
    mouse.simulate_mouse_up(left, MouseButton::Left, none);
    // Once the button is up, the pointer no longer moves the selection.
    mouse.simulate_mouse_move(right, None, none);
    assert_eq!(selected(cx).as_deref(), Some("ab"));

    // A program that tracks the mouse hears of a drag beyond the view, but
    // not of a pointer that merely passes there.
    fixture.print("\x1b[?1003h\x1b[?1006h");
    fixture.wait_for_mode(cx, TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE, true);
    mouse.simulate_mouse_move(left, None, none);
    mouse.simulate_mouse_move(right, None, none);
    mouse.simulate_mouse_down(c, MouseButton::Left, none);
    mouse.simulate_mouse_move(right, MouseButton::Left, none);
    mouse.simulate_mouse_up(right, MouseButton::Left, none);
    mouse.simulate_mouse_move(left, None, none);
    fixture.keys(cx, "z");
    fixture.wait_for_typed(cx, format!("\x1b[<0;3;1M\x1b[<32;{columns};1M\x1b[<0;{columns};1mz").as_bytes());
}

fn tick(cx: &mut TestAppContext, times: usize) {
    for _ in 0..times {
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn clearing_or_replacing_a_selection_stops_the_drag(cx: &mut TestAppContext) {
    #[derive(Debug)]
    enum Action { Type, ClearSelection, SelectAll, Clear, Erase }

    for action in [Action::Type, Action::ClearSelection, Action::SelectAll, Action::Clear, Action::Erase] {
        let fixture = open(cx);
        fixture.focus_terminal(cx);
        let rows = fixture.state(cx).rows;
        let lines = "line\r\n".repeat(rows + 8);
        fixture.print(&lines);
        wait(cx, "history", |cx| fixture.state(cx).history >= 8);
        let selected = |cx: &TestAppContext| fixture.terminal.read_with(cx, |view, _| view.selected_text());
        let anchor = fixture.cell(cx, 1.2, 3.5);
        let above = fixture.cell(cx, 1.2, -0.3);
        let mut mouse = fixture.mouse(cx);
        mouse.simulate_mouse_down(anchor, MouseButton::Left, Modifiers::none());
        mouse.simulate_mouse_move(above, MouseButton::Left, Modifiers::none());
        tick(cx, 1);
        assert_eq!(fixture.state(cx).offset, 1);
        assert!(selected(cx).is_some());

        match action {
            Action::Type => {
                fixture.keys(cx, "a");
                fixture.wait_for_typed(cx, b"a");
                assert_eq!(fixture.state(cx).offset, 0);
            }
            Action::ClearSelection => fixture.terminal.update(cx, |view, cx| view.clear_selection(cx)),
            Action::SelectAll => fixture.terminal.update(cx, |view, cx| view.select_all(cx)),
            Action::Clear => {
                fixture.terminal.update(cx, |view, cx| view.clear(cx));
                assert_eq!(fixture.state(cx).history, 0);
                fixture.print(&lines);
                wait(cx, "new history", |cx| fixture.state(cx).history >= 8);
            }
            Action::Erase => {
                fixture.print("\x1b[2J\x07");
                wait(cx, "erase", |_| fixture.events.borrow().iter().any(|e| e == "bell"));
            }
        }
        let offset = fixture.state(cx).offset;
        assert!(offset < fixture.state(cx).history, "room to scroll after {action:?}");
        let after = selected(cx);
        assert_eq!(after.is_some(), matches!(action, Action::SelectAll));
        if !matches!(action, Action::Erase) {
            fixture.terminal.read_with(cx, |view, _| {
                assert!(!view.selecting && view.edge_scroll.is_none(), "active drag after {action:?}");
            });
        }
        tick(cx, 3);
        assert_eq!(fixture.state(cx).offset, offset, "timer after {action:?}");
        // Moving the still-held button must not restart the old drag.
        mouse.simulate_mouse_move(fixture.cell(cx, 2.2, -0.5), MouseButton::Left, Modifiers::none());
        tick(cx, 3);
        assert_eq!(fixture.state(cx).offset, offset, "motion after {action:?}");
        assert_eq!(selected(cx), after, "selection after {action:?}");
    }
}

#[gpui::test]
fn a_selection_drag_held_above_or_below_scrolls_until_it_ends(cx: &mut TestAppContext) {
    let fixture = open(cx);
    fixture.frame(cx);
    let rows = fixture.state(cx).rows;
    let lines: Vec<String> = (0..rows * 3).map(|n| format!("line {n}")).collect();
    fixture.print(&format!("{}\r\n", lines.join("\r\n")));
    let history = rows * 2 + 1;
    wait(cx, "the output", |cx| fixture.state(cx).history == history);
    let selected = |cx: &mut TestAppContext| fixture.terminal.read_with(cx, |view, _| view.selected_text());
    let offset = |cx: &mut TestAppContext| fixture.state(cx).offset;
    let (anchor, above, far_above, below) = (
        fixture.cell(cx, 1.2, 3.5),
        fixture.cell(cx, 1.2, -0.3),
        fixture.cell(cx, 1.2, -12.),
        fixture.cell(cx, 1.2, rows as f32 + 0.3),
    );
    let none = Modifiers::none();
    let mut mouse = fixture.mouse(cx);

    // Just above the top edge the view scrolls a line per tick, and the
    // selection grows from the pressed cell to the row that came into view.
    mouse.simulate_mouse_down(anchor, MouseButton::Left, none);
    mouse.simulate_mouse_move(above, MouseButton::Left, none);
    assert_eq!(offset(cx), 0);
    tick(cx, 3);
    assert_eq!(offset(cx), 3);
    // The screen began at line `history`. Three lines above it are in view,
    // and the press was on the fourth row.
    let expected = format!("{}\nl", &lines[history - 3..history + 3].join("\n")[1..]);
    assert_eq!(selected(cx).as_deref(), Some(expected.as_str()));
    // Further away it scrolls faster, but no more than five lines a tick.
    mouse.simulate_mouse_move(far_above, MouseButton::Left, none);
    tick(cx, 2);
    assert_eq!(offset(cx), 13);
    // Even a distance too large for an i32 keeps the five-line cap.
    mouse.simulate_mouse_move(point(anchor.x, px(f32::MAX)), MouseButton::Left, none);
    tick(cx, 1);
    assert_eq!(offset(cx), 8);
    mouse.simulate_mouse_move(point(anchor.x, px(f32::MIN)), MouseButton::Left, none);
    tick(cx, 1);
    assert_eq!(offset(cx), 13);
    // Back over the grid the scrolling stops.
    mouse.simulate_mouse_move(anchor, MouseButton::Left, none);
    tick(cx, 4);
    assert_eq!(offset(cx), 13);

    // Below the bottom edge it scrolls back, and stops with the release.
    mouse.simulate_mouse_move(below, MouseButton::Left, none);
    tick(cx, 2);
    assert_eq!(offset(cx), 11);
    mouse.simulate_mouse_up(below, MouseButton::Left, none);
    tick(cx, 4);
    assert_eq!(offset(cx), 11);

    // Losing the focus ends it as well.
    mouse.simulate_mouse_down(anchor, MouseButton::Left, none);
    mouse.simulate_mouse_move(above, MouseButton::Left, none);
    tick(cx, 1);
    assert_eq!(offset(cx), 12);
    fixture.focus_elsewhere(cx);
    tick(cx, 4);
    assert_eq!(offset(cx), 12);
    // And the next drag scrolls again.
    mouse.simulate_mouse_up(above, MouseButton::Left, none);
    mouse.simulate_mouse_down(anchor, MouseButton::Left, none);
    mouse.simulate_mouse_move(above, MouseButton::Left, none);
    tick(cx, 1);
    assert_eq!(offset(cx), 13);
}
