//! Minimal terminal emulator application using gpui-terminal library.
//!
//! This example demonstrates how to embed a terminal in a GPUI application
//! using portable-pty for proper PTY support.

use anyhow::Result;
use gpui::{
    AppContext, Context, Edges, Entity, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Role, StatefulInteractiveElement, Styled, Window, div, px, rgb,
};
use gpui_terminal::{ColorPalette, TerminalConfig, TerminalEvent, TerminalIoStatus, TerminalView};
use parking_lot::Mutex;
use portable_pty::{CommandBuilder, PtySize};
use std::cell::Cell;
use std::rc::Rc;

mod session;

/// Wrapper view that holds the terminal and handles font size shortcuts.
struct TerminalApp {
    terminal: Entity<TerminalView>,
    io_status: TerminalIoStatus,
}

impl TerminalApp {
    fn new(pty: session::Pty, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let master = Mutex::new(pty.master);
        let terminal = cx.new(|cx| {
            TerminalView::new(pty.writer, pty.reader, config(), cx)
                .with_resize_callback(move |cols, rows| {
                    let size = PtySize { cols: cols as u16, rows: rows as u16, ..Default::default() };
                    if let Err(error) = master.lock().resize(size) {
                        eprintln!("Failed to resize PTY: {error}");
                    }
                })
        });
        cx.subscribe(&terminal, |app, _, status: &TerminalIoStatus, cx| {
            app.io_status = *status;
            cx.notify();
        })
        .detach();
        cx.subscribe(&terminal, |app, _, event: &TerminalEvent, cx| match event {
            // Read errors and unconfirmed writes can arrive in the same
            // update as Exit. Keep the warning visible until window close.
            TerminalEvent::Exit if app.io_status != TerminalIoStatus::Failed => cx.quit(),
            TerminalEvent::IoError(message) => eprintln!("Terminal I/O: {message}"),
            _ => {}
        })
        .detach();
        terminal.read(cx).focus_handle().clone().focus(window, cx);
        Self { terminal, io_status: TerminalIoStatus::Ready }
    }

    fn notice(&self) -> Option<&'static str> {
        match self.io_status {
            TerminalIoStatus::Ready => None,
            TerminalIoStatus::InputRefused => Some("Input refused. Wait for space or paste less at a time."),
            TerminalIoStatus::Failed => Some("Terminal I/O failed. Some input may have been lost."),
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;

        // Check for Ctrl++ or Ctrl+= (increase font size)
        if keystroke.modifiers.control && (keystroke.key == "+" || keystroke.key == "=") {
            self.terminal.update(cx, |terminal, cx| {
                let mut config = terminal.config().clone();
                config.font_size += px(1.0);
                terminal.update_config(config, cx);
            });
            cx.stop_propagation();
        } else if keystroke.modifiers.control && keystroke.key == "-" {
            // Check for Ctrl+- (decrease font size)
            self.terminal.update(cx, |terminal, cx| {
                let mut config = terminal.config().clone();
                // Don't go below 6px font size
                if config.font_size > px(6.0) {
                    config.font_size -= px(1.0);
                    terminal.update_config(config, cx);
                }
            });
            cx.stop_propagation();
        }
    }
}

impl Render for TerminalApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .capture_key_down(cx.listener(Self::on_key_down))
            .child(self.terminal.clone())
            // Overlay the warning so a refused paste cannot resize the PTY.
            .children(self.notice().map(|message| {
                div()
                    .id("io-notice")
                    .role(Role::Alert)
                    .aria_label(message)
                    .debug_selector(|| "io-notice".into())
                    .absolute()
                    .top_0()
                    .right_0()
                    .max_w_full()
                    .px_2()
                    .py_1()
                    .bg(rgb(0xc8c874))
                    .text_color(rgb(0x161617))
                    .child(message)
            }))
    }
}

fn main() -> Result<()> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    let mut command = CommandBuilder::new(shell);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");

    let app = gpui_platform::application().with_quit_mode(gpui::QuitMode::LastWindowClosed);
    session::run(command, |pty| {
        let failure = Rc::new(Cell::new(None));
        let window_error = failure.clone();
        app.run(move |cx| {
            let options = gpui::WindowOptions {
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("gpui-terminal".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let window = cx.open_window(options, move |window, cx| {
                cx.new(|cx| TerminalApp::new(pty, window, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(error) = window.await {
                    window_error.set(Some(error.context("opening terminal window")));
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
        failure.take().map_or(Ok(()), Err)
    })
}

fn config() -> TerminalConfig {
    let colors = ColorPalette::builder()
        .background(0x16, 0x16, 0x17)
        .foreground(0xC9, 0xC7, 0xCD)
        .cursor(0xC9, 0xC7, 0xCD)
        // Normal colors
        .black(0x10, 0x10, 0x10)
        .red(0xEF, 0xA6, 0xA2)
        .green(0x80, 0xC9, 0x90)
        .yellow(0xA6, 0x94, 0x60)
        .blue(0xA3, 0xB8, 0xEF)
        .magenta(0xE6, 0xA3, 0xDC)
        .cyan(0x50, 0xCA, 0xCD)
        .white(0x80, 0x80, 0x80)
        // Bright colors
        .bright_black(0x39, 0x41, 0x4E)
        .bright_red(0xE0, 0xAF, 0x85)
        .bright_green(0x5A, 0xCC, 0xAF)
        .bright_yellow(0xC8, 0xC8, 0x74)
        .bright_blue(0xCC, 0xAC, 0xED)
        .bright_magenta(0xF2, 0xA1, 0xC2)
        .bright_cyan(0x74, 0xC3, 0xE4)
        .bright_white(0xC0, 0xC0, 0xC0)
        .build();

    TerminalConfig {
        font_family: "Mononoki Nerd Font".into(),
        font_size: px(14.0),
        cols: 80,
        rows: 24,
        scrollback: 10000,
        line_height_multiplier: 1.0,
        padding: Edges::all(px(8.0)),
        colors,
    }
}
