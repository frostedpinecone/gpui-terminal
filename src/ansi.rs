//! Adapt screen erasure, size queries and color queries.
//!
//! Capture palette overrides when parsing a query. Alacritty normally
//! defers the lookup to its event consumer.
//! By then another command in the same read (or another pair in the
//! same OSC 4) can change the answer.
use crate::event::GpuiEventProxy;
use crate::shell::Shell;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::index::Line;
use alacritty_terminal::term::Term;
use alacritty_terminal::vte::ansi;
use std::sync::Arc;

pub(crate) struct TerminalHandler<'a> {
    pub term: &'a mut Term<GpuiEventProxy>,
    pub events: &'a GpuiEventProxy,
    pub shell: &'a mut Shell,
}

// VTE gives every Handler method a no-op default. Forward all other actions
// to the actual terminal so the byte stream is parsed only once.
macro_rules! forward {
    ($args:tt => $($name:ident),+ $(,)?) => {
        $(forward!(@method $name $args);)+
    };
    (@method $name:ident ($($arg:ident: $ty:ty),*)) => {
        fn $name(&mut self, $($arg: $ty),*) {
            ansi::Handler::$name(self.term, $($arg),*)
        }
    };
}

impl ansi::Handler for TerminalHandler<'_> {
    fn input(&mut self, c: char) {
        self.shell.input(self.term, c);
    }

    fn reset_state(&mut self) {
        *self.shell = Shell::default();
        ansi::Handler::reset_state(self.term);
    }

    fn set_hyperlink(&mut self, mut link: Option<ansi::Hyperlink>) {
        if let Some(record) = &mut link
            && record.id.as_deref() == Some(crate::osc::SHELL_ID)
        {
            if !record.uri.starts_with('8') {
                self.shell.report(&record.uri, self.term, self.events);
                return;
            }
            record.uri.remove(0);
        }
        ansi::Handler::set_hyperlink(self.term, link);
    }

    fn clear_screen(&mut self, mode: ansi::ClearMode) {
        // Alacritty 0.25.1 skips the first row for CSI 1 J on row two.
        // Use its background reset and leave the cursor row and selection
        // to the normal handler. Remove this when using a fixed release.
        if matches!(mode, ansi::ClearMode::Above) && self.term.grid().cursor.point.line == Line(1) {
            self.term.grid_mut().reset_region(..Line(1));
        }
        ansi::Handler::clear_screen(self.term, mode);
    }

    fn text_area_size_pixels(&mut self) {
        // Alacritty 0.25 multiplies in u16. Each factor fits but a large
        // grid or font can make the pixel extent exceed 65535.
        self.events.send_event(Event::TextAreaSizeRequest(Arc::new(|size| {
            let height = u32::from(size.num_lines) * u32::from(size.cell_height);
            let width = u32::from(size.num_cols) * u32::from(size.cell_width);
            format!("\x1b[4;{height};{width}t")
        })));
    }

    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        let color = self.term.colors()[index];
        let terminator = terminator.to_owned();
        let reply = move |default| {
            let ansi::Rgb { r, g, b } = color.unwrap_or(default);
            format!("\x1b]{prefix};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}{terminator}")
        };
        self.events.send_event(Event::ColorRequest(index, Arc::new(reply)));
    }

    forward!(() =>
        backspace, carriage_return, linefeed, bell, substitute, newline, set_horizontal_tabstop,
        save_cursor_position, restore_cursor_position, reverse_index,
        set_keypad_application_mode, unset_keypad_application_mode, decaln, push_title, pop_title,
        text_area_size_chars, report_keyboard_mode, report_modify_other_keys,
    );
    forward!((n: usize) =>
        goto_col, insert_blank, move_up, move_down, device_status, move_forward, move_backward,
        move_down_and_cr, move_up_and_cr, scroll_up, scroll_down, insert_blank_lines, delete_lines,
        erase_chars, delete_chars, reset_color,
    );
    forward!((n: u16) => put_tab, move_backward_tabs, move_forward_tabs, set_tabs, pop_keyboard_modes);
    forward!((line: i32) => goto_line);
    forward!((line: i32, col: usize) => goto);
    forward!((title: Option<String>) => set_title);
    forward!((style: Option<ansi::CursorStyle>) => set_cursor_style);
    forward!((shape: ansi::CursorShape) => set_cursor_shape);
    forward!((intermediate: Option<char>) => identify_terminal);
    forward!((mode: ansi::LineClearMode) => clear_line);
    forward!((mode: ansi::TabulationClearMode) => clear_tabs);
    forward!((attr: ansi::Attr) => terminal_attribute);
    forward!((mode: ansi::Mode) => set_mode, unset_mode, report_mode);
    forward!((mode: ansi::PrivateMode) => set_private_mode, unset_private_mode, report_private_mode);
    forward!((top: usize, bottom: Option<usize>) => set_scrolling_region);
    forward!((index: ansi::CharsetIndex) => set_active_charset);
    forward!((index: ansi::CharsetIndex, charset: ansi::StandardCharset) => configure_charset);
    forward!((index: usize, color: ansi::Rgb) => set_color);
    forward!((target: u8, data: &[u8]) => clipboard_store);
    forward!((target: u8, terminator: &str) => clipboard_load);
    forward!((icon: ansi::cursor_icon::CursorIcon) => set_mouse_cursor_icon);
    forward!((mode: ansi::KeyboardModes) => push_keyboard_mode);
    forward!((mode: ansi::KeyboardModes, apply: ansi::KeyboardModesApplyBehavior) => set_keyboard_mode);
    forward!((mode: ansi::ModifyOtherKeys) => set_modify_other_keys);
    forward!((path: ansi::ScpCharPath, mode: ansi::ScpUpdateMode) => set_scp);
}
