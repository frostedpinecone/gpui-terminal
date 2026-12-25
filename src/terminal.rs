//! Terminal state management.
//!
//! This module provides [`TerminalState`], a thread-safe wrapper around alacritty's
//! [`Term`] structure. It manages the terminal
//! emulator state, including the character grid, cursor position, and VTE parser.
//!
//! # Architecture
//!
//! `TerminalState` wraps the alacritty terminal in `Arc<Mutex<>>` to allow safe
//! concurrent access from:
//!
//! - The async reader task (writing bytes to the terminal)
//! - The render thread (reading the grid for display)
//! - The main thread (handling resize events)
//!
//! # VTE Parsing
//!
//! The terminal uses alacritty's VTE parser to process byte streams. When bytes
//! arrive from the PTY, they are fed through the parser via [`process_bytes`],
//! which calls handler methods on the `Term` to update the grid:
//!
//! ```text
//! PTY bytes → VTE Parser → Term handlers → Grid updates
//!                          ├─ print()     (regular characters)
//!                          ├─ execute()   (control chars: BEL, BS, etc.)
//!                          ├─ esc_dispatch()  (escape sequences)
//!                          └─ csi_dispatch()  (CSI sequences: colors, cursor, etc.)
//! ```
//!
//! # Example
//!
//! ```
//! use std::sync::mpsc::channel;
//! use gpui_terminal::event::GpuiEventProxy;
//! use gpui_terminal::terminal::TerminalState;
//!
//! let (tx, rx) = channel();
//! let event_proxy = GpuiEventProxy::new(tx);
//! let mut terminal = TerminalState::new(80, 24, event_proxy);
//!
//! // Process some output (e.g., colored text)
//! terminal.process_bytes(b"\x1b[31mRed text\x1b[0m");
//! ```
//!
//! [`process_bytes`]: TerminalState::process_bytes

use crate::ansi::TerminalHandler;
use crate::event::GpuiEventProxy;
use crate::osc::OscFilter;
use crate::shell::Shell;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, MIN_COLUMNS, MIN_SCREEN_LINES, Term, TermMode, color};
use alacritty_terminal::vte::ansi::{Handler, Processor};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Instant;

/// Visible dimensions for both the main and alternate grids.
#[derive(Clone, Copy)]
pub(crate) struct TermDimensions {
    columns: usize,
    screen_lines: usize,
}

impl TermDimensions {
    const MAX_ROWS: usize = 1024;
    // Reflow adds the screen height to the history limit. Grid lines and
    // offsets must also remain addressable as signed Alacritty line indices.
    pub(crate) const MAX_HISTORY: usize = i32::MAX as usize - Self::MAX_ROWS;

    // Alacritty grows rows at the old width before changing columns and
    // reserves scrollback in chunks. Limit each axis as well as the area.
    pub(crate) fn checked(columns: usize, screen_lines: usize) -> Option<Self> {
        if !(MIN_COLUMNS..=2048).contains(&columns)
            || !(MIN_SCREEN_LINES..=Self::MAX_ROWS).contains(&screen_lines)
            || columns * screen_lines > 1_048_576
        {
            return None;
        }
        Some(Self { columns, screen_lines })
    }

    // At creation there is no previous grid to keep.
    pub(crate) fn new(columns: usize, screen_lines: usize) -> Self {
        Self::checked(columns.max(MIN_COLUMNS), screen_lines.max(MIN_SCREEN_LINES))
            .unwrap_or(Self { columns: 80, screen_lines: 24 })
    }

    // Check and apply the change under one lock. Notify the PTY after
    // releasing it, and only if the grid actually changed.
    pub(crate) fn apply(self, term: &mut Term<GpuiEventProxy>) -> bool {
        if self.columns == term.columns() && self.screen_lines == term.screen_lines() {
            return false;
        }
        term.resize(self);
        true
    }
}

impl Dimensions for TermDimensions {
    fn total_lines(&self) -> usize {
        // For initial setup, total lines equals screen lines
        // The scrollback buffer will be managed by the Term itself
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }

    fn last_column(&self) -> alacritty_terminal::index::Column {
        alacritty_terminal::index::Column(self.columns.saturating_sub(1))
    }
}

#[derive(Clone, Copy)]
struct GridSnapshot {
    size: TermDimensions,
    mode: TermMode,
}

/// Thread-safe terminal state wrapper.
///
/// This struct wraps alacritty's [`Term`] in an
/// `Arc<parking_lot::Mutex<>>` to allow safe concurrent access from multiple threads.
/// It also manages the VTE parser for processing incoming bytes from the PTY.
///
/// # Thread Safety
///
/// The terminal state can be safely shared across threads:
///
/// - Use [`term_arc`](Self::term_arc) to get a cloned `Arc` for sharing
/// - Use [`with_term`](Self::with_term) for read access to the grid
/// - Use [`with_term_mut`](Self::with_term_mut) for write access
///
/// The mutex is held only for the duration of the closure, minimizing contention.
///
/// # Grid Access
///
/// The terminal grid is accessed through the `Term` structure:
///
/// ```ignore
/// terminal_state.with_term(|term| {
///     let grid = term.grid();
///     let cursor = grid.cursor.point;
///     let cell = &grid[cursor];
///     // Read cell content, colors, flags, etc.
/// });
/// ```
///
/// # Performance Notes
///
/// - `parking_lot::Mutex` is used for faster locking than `std::sync::Mutex`
/// - Lock contention is minimized by keeping critical sections short
/// - The VTE parser state is kept outside the mutex (only accessed from one thread)
pub struct TerminalState {
    /// The underlying alacritty terminal emulator.
    term: Arc<Mutex<Term<GpuiEventProxy>>>,

    // A callback already holds the terminal lock. Nested getters can read
    // the snapshot taken on entry without locking the grid again.
    last_observed: Mutex<GridSnapshot>,

    /// VTE parser for converting byte streams into terminal actions.
    parser: Processor,
    osc: OscFilter,
    pub(crate) shell: Shell,
    event_proxy: GpuiEventProxy,
}

impl TerminalState {
    /// Create a new terminal state with the given dimensions.
    ///
    /// Dimensions below 2 columns or 1 row are raised to those minima.
    /// Requests above 2048 columns, 1024 rows or 1,048,576 visible cells
    /// fall back to 80 columns by 24 rows.
    ///
    /// # Arguments
    ///
    /// * `cols` - The number of columns (character width) of the terminal
    /// * `rows` - The number of rows (lines) of the terminal
    /// * `event_proxy` - The event proxy for forwarding terminal events to GPUI
    ///
    /// # Returns
    ///
    /// A new `TerminalState` instance.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::mpsc::channel;
    /// use gpui_terminal::event::GpuiEventProxy;
    /// use gpui_terminal::terminal::TerminalState;
    ///
    /// let (tx, rx) = channel();
    /// let event_proxy = GpuiEventProxy::new(tx);
    /// let terminal = TerminalState::new(80, 24, event_proxy);
    /// ```
    pub fn new(cols: usize, rows: usize, event_proxy: GpuiEventProxy) -> Self {
        Self::with_config(cols, rows, event_proxy, Config::default())
    }

    pub(crate) fn with_config(
        cols: usize,
        rows: usize,
        event_proxy: GpuiEventProxy,
        config: Config,
    ) -> Self {

        // Create dimensions for terminal initialization
        let dimensions = TermDimensions::new(cols, rows);

        // Create the terminal with the given configuration and dimensions
        let term = Term::new(config, &dimensions, event_proxy.clone());

        // Create the VTE parser for processing incoming bytes
        let parser = Processor::new();

        Self {
            last_observed: Mutex::new(GridSnapshot { size: dimensions, mode: *term.mode() }),
            term: Arc::new(Mutex::new(term)),
            parser,
            osc: OscFilter::new(1024 * 1024),
            shell: Shell::default(),
            event_proxy,
        }
    }

    /// Process incoming bytes from the PTY.
    ///
    /// This method feeds the bytes through the VTE parser, which will call
    /// the appropriate handler methods on the terminal to update its state.
    /// OSC commands over 1 MiB between introducer and terminator are ignored
    /// in full. The limit includes the selector and any separators.
    /// Direct users should also honour [`Self::sync_deadline`] during idle
    /// periods and call [`Self::finish_sync`] at EOF. TerminalView does both.
    ///
    /// # Arguments
    ///
    /// * `bytes` - The bytes received from the PTY
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let mut terminal = TerminalState::new(80, 24, event_proxy);
    /// // Process some output from the PTY
    /// terminal.process_bytes(b"Hello, world!\r\n");
    /// ```
    pub fn process_bytes(&mut self, bytes: &[u8]) {
        // A busy reader can keep winning the race against the idle timer.
        self.expire_sync(Instant::now());
        let mut term = self.term.lock();
        let mut handler = TerminalHandler { term: &mut term, events: &self.event_proxy, shell: &mut self.shell };
        self.osc.feed(bytes, |chunk| self.parser.advance(&mut handler, chunk));
        repair_grid(&mut term);
        self.remember(&term);
    }

    /// VTE's current deadline for a synchronized update (DEC mode 2026).
    /// A later begin marker can extend it. Recheck before ending an idle update.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    pub(crate) fn expire_sync(&mut self, now: Instant) {
        if self.sync_deadline().is_some_and(|deadline| now >= deadline) {
            self.finish_sync();
        }
    }

    /// Apply any buffered output and deliver its events, even before the deadline.
    pub fn finish_sync(&mut self) {
        if self.sync_deadline().is_none() {
            return;
        }
        let mut term = self.term.lock();
        let mut handler = TerminalHandler { term: &mut term, events: &self.event_proxy, shell: &mut self.shell };
        self.parser.stop_sync(&mut handler);
        repair_grid(&mut term);
        self.remember(&term);
    }

    /// Abandon partial sequences and synchronized output without executing
    /// buffered commands. Reset in place so the canvas keeps the same grid
    /// handle, dimensions, host options and event proxy.
    pub(crate) fn reset(&mut self) {
        self.parser = Processor::new();
        self.osc.reset();
        self.shell = Shell::default();
        self.with_term_mut(|term| {
            term.reset_state();
            // Alacritty 0.25 keeps palette overrides and clears its title
            // without notifying listeners. Restore both explicitly.
            for index in 0..color::COUNT {
                term.reset_color(index);
            }
            term.set_title(None);
        });
    }

    /// Resize the terminal to new dimensions.
    ///
    /// Sizes outside the limits of [`Self::new`] leave the grid unchanged,
    /// including requests for fewer than two columns or one row.
    ///
    /// # Arguments
    ///
    /// * `cols` - The new number of columns
    /// * `rows` - The new number of rows
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let mut terminal = TerminalState::new(80, 24, event_proxy);
    /// // Resize to 120x30
    /// terminal.resize(120, 30);
    /// ```
    pub fn resize(&mut self, cols: usize, rows: usize) {
        if let Some(size) = TermDimensions::checked(cols, rows) {
            self.with_term_mut(|term| size.apply(term));
        }
    }

    /// Get the current terminal mode.
    ///
    /// The terminal mode affects how certain key sequences are interpreted,
    /// particularly arrow keys in application cursor mode.
    ///
    /// # Returns
    ///
    /// The current flags, or the last observed flags while the grid is locked.
    /// Inside a mutable callback this is the mode at entry. Read `*term.mode()`
    /// on the borrowed terminal to see changes made during the callback.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let terminal = TerminalState::new(80, 24, event_proxy);
    /// use alacritty_terminal::term::TermMode;
    ///
    /// let mode = terminal.mode();
    /// if mode.contains(TermMode::APP_CURSOR) {
    ///     println!("Application cursor mode is enabled");
    /// }
    /// ```
    pub fn mode(&self) -> TermMode {
        self.snapshot().mode
    }

    /// Execute a function with read access to the terminal.
    ///
    /// This method provides safe read access to the underlying `Term` structure.
    /// The terminal is locked for the duration of the function call.
    /// With `alacritty_terminal::grid::Dimensions` in scope, use `term.columns()`
    /// and `term.screen_lines()` to read the borrowed grid directly.
    ///
    /// # Arguments
    ///
    /// * `f` - A function that takes a reference to the `Term` and returns a value
    ///
    /// # Returns
    ///
    /// The value returned by the function `f`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let terminal = TerminalState::new(80, 24, event_proxy);
    /// let cursor_pos = terminal.with_term(|term| {
    ///     term.grid().cursor.point
    /// });
    /// ```
    pub fn with_term<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&Term<GpuiEventProxy>) -> R,
    {
        let term = self.term.lock();
        self.remember(&term);
        f(&term)
    }

    /// Execute a function with mutable access to the terminal.
    ///
    /// This method provides safe write access to the underlying `Term` structure.
    /// The terminal is locked for the duration of the function call.
    /// During the callback, `cols()` and `rows()` report the size at entry.
    /// After resizing, read `term.columns()` and `term.screen_lines()` on
    /// the borrowed terminal to see the new dimensions immediately.
    ///
    /// # Arguments
    ///
    /// * `f` - A function that takes a mutable reference to the `Term` and returns a value
    ///
    /// # Returns
    ///
    /// The value returned by the function `f`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let terminal = TerminalState::new(80, 24, event_proxy);
    /// terminal.with_term_mut(|term| {
    ///     // Perform some mutation on the term
    ///     term.scroll_display(alacritty_terminal::grid::Scroll::Delta(5));
    /// });
    /// ```
    pub fn with_term_mut<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Term<GpuiEventProxy>) -> R,
    {
        let mut term = self.term.lock();
        self.remember(&term);
        let result = f(&mut term);
        repair_grid(&mut term);
        self.remember(&term);
        result
    }

    fn remember(&self, term: &Term<GpuiEventProxy>) -> GridSnapshot {
        let snapshot = GridSnapshot {
            // A caller with raw access can also resize the underlying Term.
            size: TermDimensions { columns: term.columns(), screen_lines: term.screen_lines() },
            mode: *term.mode(),
        };
        *self.last_observed.lock() = snapshot;
        snapshot
    }

    fn snapshot(&self) -> GridSnapshot {
        // The canvas and term_arc() users can resize the grid independently.
        match self.term.try_lock() {
            Some(term) => self.remember(&term),
            None => *self.last_observed.lock(),
        }
    }

    /// Get the number of columns in the terminal.
    ///
    /// # Returns
    ///
    /// The current number of columns, or the last observed size while locked.
    pub fn cols(&self) -> usize {
        self.snapshot().size.columns
    }

    /// Get the number of rows in the terminal.
    ///
    /// # Returns
    ///
    /// The current number of rows, or the last observed size while locked.
    pub fn rows(&self) -> usize {
        self.snapshot().size.screen_lines
    }

    /// Get a cloned reference to the underlying terminal Arc.
    ///
    /// This allows sharing the terminal state across multiple threads or components.
    ///
    /// # Returns
    ///
    /// A cloned `Arc<Mutex<Term<GpuiEventProxy>>>`.
    pub fn term_arc(&self) -> Arc<Mutex<Term<GpuiEventProxy>>> {
        Arc::clone(&self.term)
    }
}

/// Clamp scrollback offset and clear orphaned wide-char spacers at column 0
/// that Alacritty 0.25.1 can leave behind and later panic on while rendering.
pub(crate) fn repair_grid(term: &mut Term<GpuiEventProxy>) {
    if term.grid().display_offset() > term.grid().history_size() {
        term.scroll_display(Scroll::Delta(0));
    }
    let cursor = term.grid().cursor.point;
    if cursor.column == Column(0) {
        term.grid_mut()[cursor].flags.remove(Flags::WIDE_CHAR_SPACER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn test_terminal_creation() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        assert_eq!(terminal.cols(), 80);
        assert_eq!(terminal.rows(), 24);
    }

    #[test]
    fn test_process_bytes() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let mut terminal = TerminalState::new(80, 24, event_proxy);

        // Process some text
        terminal.process_bytes(b"Hello, world!");

        // Verify the text was written to the grid
        terminal.with_term(|term| {
            let grid = term.grid();
            // The text should be at the cursor position
            // We can't easily test the exact content without more complex grid inspection
            assert!(grid.columns() == 80);
        });
    }

    #[test]
    fn grid_limits_are_checked_before_allocating() {
        // Exercise extreme inputs on the dimension value alone. Even a
        // regression here must not ask Alacritty to allocate that grid.
        for (cols, rows) in [
            (usize::MAX, usize::MAX), (2049, 1), (2, 1025), (2048, 513),
        ] {
            let size = TermDimensions::new(cols, rows);
            assert_eq!((size.columns(), size.screen_lines()), (80, 24), "{cols}x{rows}");
        }
        for (cols, rows) in [(2, 1), (2048, 512), (1024, 1024)] {
            let size = TermDimensions::new(cols, rows);
            assert_eq!((size.columns(), size.screen_lines()), (cols, rows));
        }
        let (tx, _) = channel();
        let mut state = TerminalState::new(2049, 1, GpuiEventProxy::new(tx));
        assert_eq!((state.cols(), state.rows()), (80, 24));
        state.resize(12, 4);
        state.resize(2, 1025);
        assert_eq!((state.cols(), state.rows()), (12, 4));
    }

    #[test]
    fn test_resize() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let mut terminal = TerminalState::new(80, 24, event_proxy);

        terminal.resize(120, 30);

        assert_eq!(terminal.cols(), 120);
        assert_eq!(terminal.rows(), 30);

        terminal.with_term(|term| {
            let grid = term.grid();
            assert_eq!(grid.columns(), 120);
            assert_eq!(grid.screen_lines(), 30);
        });
    }

    #[test]
    fn test_mode() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        let mode = terminal.mode();
        // Mode should be a valid TermMode value (just verify we can get it)
        let _bits = mode.bits();
    }

    #[test]
    fn test_with_term() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        let cols = terminal.with_term(|term| term.grid().columns());
        assert_eq!(cols, 80);
    }

    #[test]
    fn test_with_term_mut() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        terminal.with_term_mut(|term| {
            // Just verify we can get mutable access
            let _grid = term.grid_mut();
        });
    }

    #[test]
    fn erase_above_uses_the_background_and_preserves_unaffected_rows() {
        use alacritty_terminal::index::{Line, Point, Side};
        use alacritty_terminal::selection::{Selection, SelectionType};
        use alacritty_terminal::vte::ansi::{Color, NamedColor};

        let rows = ["hist", "abcd", "efgh", "ijkl", "keep"];
        for line in 0..=2 {
            let cursor = Point::new(Line(line), Column(1));
            for selected in -1..=3 {
                let (tx, _rx) = channel();
                let mut state = TerminalState::new(4, 4, GpuiEventProxy::new(tx));
                state.process_bytes(rows.join("\r\n").as_bytes());
                state.process_bytes(format!("\x1b[{};2H\x1b[48;5;123m", line + 1).as_bytes());
                let point = Point::new(Line(selected), Column(0));
                let mut selection = Selection::new(SelectionType::Simple, point, Side::Left);
                selection.update(point, Side::Right);
                state.with_term_mut(|term| {
                    term.scroll_display(Scroll::Top);
                    assert_eq!(term.grid().display_offset(), 1);
                    assert_eq!(term.grid().cursor.point, cursor);
                    term.selection = Some(selection.clone());
                });

                state.process_bytes(b"\x1b[1J");
                state.with_term(|term| {
                    let grid = term.grid();
                    assert_eq!(grid.cursor.point, cursor);
                    assert_eq!((grid.history_size(), grid.display_offset()), (1, 1));
                    let touched = (0..=line).contains(&selected);
                    assert_eq!(term.selection, (!touched).then_some(selection));
                    for (row, text) in (-1..=3).zip(rows) {
                        for (col, ch) in text.chars().enumerate() {
                            let point = Point::new(Line(row), Column(col));
                            let expected = if row >= 0 && point <= cursor {
                                (' ', Color::Indexed(123))
                            } else {
                                (ch, Color::Named(NamedColor::Background))
                            };
                            let cell = &grid[point];
                            assert_eq!((cell.c, cell.bg), expected, "cursor {cursor:?}, cell {point:?}");
                        }
                    }
                });
            }
        }
    }

    #[test]
    fn osc_limits_preserve_whole_commands_at_every_read_boundary() {
        use crate::TerminalEvent;
        use alacritty_terminal::index::{Line, Point};
        use alacritty_terminal::vte::ansi::Rgb;

        // The byte limit includes the OSC selector and separators. The
        // first three titles are 15, 16 and 17 bytes. Both copies are
        // valid base64, so decoding alone cannot reject the second one.
        let input = concat!(
            "A\x1b]2;1234567890123\x07",
            "\x1b]2;12345678901234\x1b\\",
            "\x1b]2;123456789012345\x07",
            "\x1b]4;1;#123456\x07",
            "\x1b]52;c;aGk=\x1b\\",
            "\x1b]52;c;YWJjZGVmZ2hp\x1b\\B",
        );
        for split in 0..=input.len() {
            let (tx, rx) = channel();
            let mut state = TerminalState::new(8, 2, GpuiEventProxy::new(tx));
            state.osc = OscFilter::new(16);
            state.process_bytes(&input.as_bytes()[..split]);
            state.process_bytes(&input.as_bytes()[split..]);
            let changes: Vec<_> = rx.try_iter().filter_map(|event| match event {
                TerminalEvent::Title(text) => Some(("title", text)),
                TerminalEvent::ClipboardStore(text) => Some(("copy", text)),
                _ => None,
            }).collect();
            assert_eq!(changes, [
                ("title", "1234567890123".into()),
                ("title", "12345678901234".into()),
                ("copy", "hi".into()),
            ], "split at {split}");
            state.with_term(|term| {
                assert_eq!(term.colors()[1], Some(Rgb { r: 0x12, g: 0x34, b: 0x56 }));
                let text = term.bounds_to_string(Point::new(Line(0), Column(0)), Point::new(Line(0), Column(1)));
                assert_eq!(text, "AB", "split at {split}");
            });
        }
    }

    #[test]
    fn synchronized_output_waits_for_the_latest_deadline_and_replies_once() {
        use crate::TerminalEvent;
        use alacritty_terminal::event::Event;

        let (tx, rx) = channel();
        let mut state = TerminalState::new(80, 24, GpuiEventProxy::new(tx));
        let col = |state: &TerminalState| state.with_term(|term| term.grid().cursor.point.column.0);
        state.process_bytes(b"A\x1b[?2026hB");
        let first = state.sync_deadline().unwrap();
        assert_eq!(col(&state), 1);
        state.process_bytes(b"\x1b[?2026hC\x1b[6n");
        let renewed = state.sync_deadline().unwrap();
        assert!(renewed > first);
        state.expire_sync(first);
        assert_eq!(col(&state), 1);
        assert!(!rx.try_iter().any(|e| matches!(e, TerminalEvent::Request(_))));

        state.expire_sync(renewed);
        assert_eq!(col(&state), 3);
        assert!(state.sync_deadline().is_none());
        state.expire_sync(renewed);
        state.process_bytes(b"D\x1b[?2026l");
        assert_eq!(col(&state), 4);
        let replies: Vec<_> = rx.try_iter().filter_map(|event| match event {
            TerminalEvent::Request(Event::PtyWrite(reply)) => Some(reply),
            _ => None,
        }).collect();
        assert_eq!(replies, ["\x1b[1;4R"]);
    }

    #[test]
    fn synchronized_output_flushes_on_end_marker_or_eof() {
        use alacritty_terminal::index::{Column, Line, Point};

        let (tx, _rx) = channel();
        let mut state = TerminalState::new(80, 24, GpuiEventProxy::new(tx));
        let text = |state: &TerminalState| state.with_term(|term| {
            term.bounds_to_string(Point::new(Line(0), Column(0)), Point::new(Line(0), Column(3)))
        });
        state.process_bytes(b"A\x1b[?2026hB");
        assert_eq!(text(&state), "A");
        state.process_bytes(b"C\x1b[?2026l");
        assert_eq!(text(&state), "ABC");
        assert!(state.sync_deadline().is_none());
        state.process_bytes(b"\x1b[?2026hD");
        assert_eq!(text(&state), "ABC");
        state.finish_sync();
        assert_eq!(text(&state), "ABCD");
        assert!(state.sync_deadline().is_none());
    }

    #[test]
    fn mode_reads_inside_callbacks_observe_entry_and_return_state() {
        use alacritty_terminal::vte::ansi::{Handler, NamedPrivateMode};
        use std::time::Duration;

        let (done, result) = channel();
        let worker = std::thread::spawn(move || {
            let (tx, _rx) = channel();
            let mut state = TerminalState::new(80, 24, GpuiEventProxy::new(tx));
            assert!(!state.mode().contains(TermMode::APP_CURSOR));
            state.process_bytes(b"\x1b[?1h");
            let read = state.with_term(|_| state.mode());
            let write = state.with_term_mut(|term| {
                term.unset_private_mode(NamedPrivateMode::CursorKeys.into());
                state.mode()
            });
            let key = gpui::Keystroke::parse("left").unwrap();
            let after = crate::input::keystroke_to_bytes(&key, state.mode());
            done.send((read, write, after)).unwrap();
        });
        let (read, write, after) = result.recv_timeout(Duration::from_secs(2))
            .expect("mode getter blocked inside a terminal callback");
        worker.join().unwrap();
        assert!(read.contains(TermMode::APP_CURSOR));
        assert_eq!(write, read);
        assert_eq!(after, Some(b"\x1b[D".to_vec()));
    }

    #[test]
    fn dimensions_are_available_while_the_terminal_is_borrowed() {
        use std::time::Duration;

        let (done, result) = channel();
        let worker = std::thread::spawn(move || {
            let (tx, _rx) = channel();
            let state = TerminalState::new(80, 24, GpuiEventProxy::new(tx));
            let dimensions = || (state.cols(), state.rows());
            assert_eq!(dimensions(), (80, 24));
            state.term_arc().lock().resize(TermDimensions::new(47, 13));
            let read = state.with_term(|_| dimensions());
            let write = state.with_term_mut(|term| {
                let before = dimensions();
                term.resize(TermDimensions::new(33, 11));
                before
            });
            done.send((read, write, dimensions())).unwrap();
        });
        let sizes = result.recv_timeout(Duration::from_secs(2))
            .expect("dimension getters blocked inside a terminal callback");
        worker.join().unwrap();
        assert_eq!(sizes, ((47, 13), (47, 13), (33, 11)));
    }

    #[test]
    fn test_term_arc() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        let arc1 = terminal.term_arc();
        let arc2 = terminal.term_arc();

        // Both Arcs should point to the same terminal
        assert!(Arc::ptr_eq(&arc1, &arc2));
    }
}
