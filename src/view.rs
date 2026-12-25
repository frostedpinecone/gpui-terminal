//! Main terminal view component for GPUI.
//!
//! This module provides [`TerminalView`], the primary component for embedding terminals
//! in GPUI applications. It manages:
//!
//! - **I/O Streams**: Accepts arbitrary [`Read`]/[`Write`]
//!   streams, allowing integration with any PTY implementation
//! - **Event Handling**: Keyboard and mouse input, with configurable callbacks
//! - **Rendering**: Efficient canvas-based rendering via [`TerminalRenderer`]
//! - **Configuration**: Font, colors, dimensions, and padding via [`TerminalConfig`]
//!
//! # Architecture
//!
//! The terminal uses a push-based async I/O architecture:
//!
//! 1. A background thread reads bytes from the PTY stdout in 4KB chunks
//! 2. Bytes are sent through a [flume](https://docs.rs/flume) channel to an async task
//! 3. The async task processes bytes through the VTE parser and calls `cx.notify()`
//! 4. GPUI repaints the terminal with the updated grid
//!
//! The GPUI task sleeps while the queue is empty. Nonblocking I/O workers
//! retry after a short delay when their stream would block.
//!
//! # Thread Safety
//!
//! - [`TerminalView`] itself is not `Send` (it contains GPUI handles)
//! - Separate workers own the reader and writer, with bounded queues in both directions
//! - Callbacks ([`ResizeCallback`], [`KeyHandler`]) must be `Send + Sync`
//!
//! # Example
//!
//! ```ignore
//! use gpui::{Context, Edges, px};
//! use gpui_terminal::{ColorPalette, TerminalConfig, TerminalView};
//!
//! // In a GPUI window context:
//! let terminal = cx.new(|cx| {
//!     TerminalView::new(pty_writer, pty_reader, TerminalConfig::default(), cx)
//!         .with_resize_callback(move |cols, rows| {
//!             // Notify PTY of new dimensions
//!         })
//!         .with_exit_callback(|_, cx| {
//!             cx.quit();
//!         })
//! });
//!
//! // Focus the terminal to receive keyboard input
//! terminal.read(cx).focus_handle().clone().focus(window, cx);
//! ```

use crate::colors::ColorPalette;
use crate::event::{GpuiEventProxy, TerminalEvent};
use crate::input::keystroke_to_bytes;
use crate::link::{self, LinkMatcher, TerminalLink};
use crate::render::{TerminalRenderer, font_metrics, valid_padding};
use crate::mouse;
use crate::shell::{Shell, ShellMarker};
use crate::stream::{self, InputError, Output};
use crate::terminal::{TermDimensions, TerminalState, repair_grid};
use alacritty_terminal::event::{Event, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::LineLength;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{ClearMode, Color, Handler, NamedColor, Rgb};
use gpui::{Edges, *};
use std::cell::Cell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

// How often a selection drag held beyond the top or bottom edge scrolls.
const EDGE_SCROLL_TICK: Duration = Duration::from_millis(50);

#[derive(Clone, Copy)]
struct Geometry {
    origin: Point<Pixels>,
    width: Pixels,
    height: Pixels,
}

// Window callbacks require a paint. Retain at most the latest value of each
// while hidden. GPUI subscribers and protocol replies run immediately.
#[derive(Default)]
struct Pending {
    bell: bool,
    title: Option<String>,
    clipboard: Option<String>,
    exit: bool,
}

/// Configuration for terminal creation and runtime updates.
///
/// This struct defines the terminal's appearance and behavior, including
/// grid dimensions, font settings, scrollback buffer, and color scheme.
///
/// # Default Values
///
/// | Field | Default |
/// |-------|---------|
/// | `cols` | 80 |
/// | `rows` | 24 |
/// | `font_family` | "monospace" |
/// | `font_size` | 14px |
/// | `scrollback` | 10000 |
/// | `line_height_multiplier` | 1.0 |
/// | `padding` | 0px all sides |
/// | `colors` | Default palette |
///
/// # Example
///
/// ```ignore
/// use gpui::{Edges, px};
/// use gpui_terminal::{ColorPalette, TerminalConfig};
///
/// let config = TerminalConfig {
///     cols: 120,
///     rows: 40,
///     font_family: "JetBrains Mono".into(),
///     font_size: px(13.0),
///     scrollback: 50000,
///     line_height_multiplier: 1.0,
///     padding: Edges::all(px(10.0)),
///     colors: ColorPalette::builder()
///         .background(0x1a, 0x1a, 0x1a)
///         .foreground(0xe0, 0xe0, 0xe0)
///         .build(),
/// };
/// ```
///
/// # Runtime Updates
///
/// Configuration can be updated at runtime via [`TerminalView::update_config`].
/// This is useful for implementing features like dynamic font sizing:
///
/// ```ignore
/// terminal.update(cx, |terminal, cx| {
///     let mut config = terminal.config().clone();
///     config.font_size += px(1.0);
///     terminal.update_config(config, cx);
/// });
/// ```
#[derive(Clone, Debug)]
pub struct TerminalConfig {
    /// Initial columns, subject to the grid limits in [`TerminalState::new`].
    pub cols: usize,

    /// Initial rows, subject to the grid limits in [`TerminalState::new`].
    pub rows: usize,

    /// Font family name (e.g., "Fira Code", "JetBrains Mono")
    pub font_family: String,

    /// Font size in pixels, clamped to 6–256. Nonfinite values use 14.
    pub font_size: Pixels,

    /// Maximum lines of history, limited to fit signed grid indices with the screen.
    pub scrollback: usize,

    /// Multiplier for line height to accommodate tall glyphs (e.g., nerd fonts)
    /// Values outside 0.5–8.0 use the default 1.0 (no extra height).
    pub line_height_multiplier: f32,

    /// Padding around the terminal content (top, right, bottom, left)
    /// Negative or nonfinite edges are treated as zero.
    pub padding: Edges<Pixels>,

    /// Color palette for terminal colors (16 ANSI colors, 256 extended colors,
    /// foreground, background, and cursor colors)
    pub colors: ColorPalette,
}

impl TerminalConfig {
    fn normalize(&mut self) {
        let size = TermDimensions::new(self.cols, self.rows);
        self.cols = size.columns();
        self.rows = size.screen_lines();
        self.scrollback = self.scrollback.min(TermDimensions::MAX_HISTORY);
        (self.font_size, self.line_height_multiplier) =
            font_metrics(self.font_size, self.line_height_multiplier);
        self.padding = valid_padding(self.padding);
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            font_family: "monospace".into(),
            font_size: px(14.0),
            scrollback: 10000,
            line_height_multiplier: 1.0,
            padding: Edges::all(px(0.0)),
            colors: ColorPalette::default(),
        }
    }
}

/// Subscribe on a [`TerminalView`] for changes to its I/O warning, without
/// inspecting input or parsing [`TerminalEvent::IoError`] diagnostics.
/// A clean [`TerminalEvent::Exit`] does not change the warning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalIoStatus {
    /// Initial state. Emitted when [`TerminalView::write_bytes`] (including
    /// keys and pastes) succeeds after a refusal. Delivery can still fail.
    Ready,
    /// The bounded queue refused input. No bytes from that message were queued.
    InputRefused,
    /// A stream failed or output closed with unconfirmed input. This persists
    /// even if further input is refused.
    Failed,
}

/// A step through the scrollback, for [`TerminalView::scroll_display`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalScroll {
    /// Lines towards older output when positive, towards newer when negative.
    /// Stops at the oldest retained line or the live screen, even for
    /// `i32::MAX` and `i32::MIN`.
    Lines(i32),
    /// One screen towards older output.
    PageUp,
    /// One screen towards newer output.
    PageDown,
    /// The oldest line that is kept.
    Top,
    /// The live screen.
    Bottom,
    /// Align the preceding OSC 133 prompt with the top of the viewport.
    PreviousPrompt,
    /// Align the following prompt with the top, stopping at the live screen.
    NextPrompt,
}

impl TerminalScroll {
    fn apply(self, term: &mut Term<GpuiEventProxy>, shell: &Shell) {
        let scroll = match self {
            TerminalScroll::Lines(lines) => {
                // Alacritty adds the delta in i32 before clamping. Both
                // offsets fit in i32 thanks to TermDimensions::MAX_HISTORY.
                let offset = term.grid().display_offset() as i32;
                let history = term.grid().history_size() as i32;
                Scroll::Delta(lines.clamp(-offset, history - offset))
            }
            TerminalScroll::PageUp => Scroll::PageUp,
            TerminalScroll::PageDown => Scroll::PageDown,
            TerminalScroll::Top => Scroll::Top,
            TerminalScroll::Bottom => Scroll::Bottom,
            TerminalScroll::PreviousPrompt | TerminalScroll::NextPrompt => {
                let top = -(term.grid().display_offset() as i32);
                let target = if self == TerminalScroll::PreviousPrompt {
                    shell.rows(term, ShellMarker::Prompt, term.topmost_line().0..top).next_back()
                } else {
                    shell.rows(term, ShellMarker::Prompt, top + 1..term.bottommost_line().0 + 1).next()
                };
                let Some(row) = target else { return };
                Scroll::Delta(top - row.min(0))
            }
        };
        term.scroll_display(scroll);
    }
}

/// Where the view is in its scrollback, from [`TerminalView::scroll_state`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrollState {
    /// Lines between the live screen and what the view shows. Zero at the bottom.
    pub offset: usize,
    /// Lines of history kept above the screen.
    pub history: usize,
    /// Rows the view shows.
    pub rows: usize,
}

/// Callback type for PTY resize notifications.
///
/// This callback is invoked when the terminal grid dimensions change,
/// typically due to window resizing. The callback receives the new
/// column and row counts.
///
/// # Arguments
///
/// * `cols` - New number of columns (characters wide)
/// * `rows` - New number of rows (lines tall)
///
/// # Thread Safety
///
/// This callback must be `Send + Sync` as it may be called from the render thread.
///
/// # Example
///
/// ```ignore
/// use portable_pty::PtySize;
///
/// let pty = Arc::new(Mutex::new(pty_master));
/// let pty_clone = pty.clone();
///
/// terminal.with_resize_callback(move |cols, rows| {
///     pty_clone.lock().resize(PtySize {
///         cols: cols as u16,
///         rows: rows as u16,
///         pixel_width: 0,
///         pixel_height: 0,
///     }).ok();
/// });
/// ```
pub type ResizeCallback = Box<dyn Fn(usize, usize) + Send + Sync>;

/// Callback type for key event interception.
///
/// This callback is invoked before the terminal processes a key event,
/// allowing you to intercept and handle specific key combinations.
///
/// # Arguments
///
/// * `event` - The key down event from GPUI
///
/// # Returns
///
/// * `true` - Consume the event (terminal will not process it)
/// * `false` - Let the terminal handle the event normally
///
/// # Thread Safety
///
/// This callback must be `Send + Sync`.
///
/// # Example
///
/// ```ignore
/// terminal.with_key_handler(|event| {
///     let keystroke = &event.keystroke;
///
///     // Intercept Ctrl++ for font size increase
///     if keystroke.modifiers.control && (keystroke.key == "+" || keystroke.key == "=") {
///         // Handle font size increase
///         return true; // Consume the event
///     }
///
///     // Intercept Ctrl+- for font size decrease
///     if keystroke.modifiers.control && keystroke.key == "-" {
///         // Handle font size decrease
///         return true;
///     }
///
///     false // Let terminal handle all other keys
/// });
/// ```
pub type KeyHandler = Box<dyn Fn(&KeyDownEvent) -> bool + Send + Sync>;

/// Callback for terminal bell events.
///
/// This callback is invoked when the terminal bell is triggered (BEL character,
/// ASCII 0x07), allowing you to play a sound or show a visual indicator.
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
///
/// # Example
///
/// ```ignore
/// terminal.with_bell_callback(|window, cx| {
///     // Option 1: Visual bell (flash the window or show an indicator)
///     // Option 2: Play a sound
///     // Option 3: Notify the user via system notification
/// });
/// ```
pub type BellCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>)>;

/// Callback for terminal title changes.
///
/// The next render delivers the latest title from OSC 0 or OSC 2.
/// [`TerminalView::reset`] replaces a pending title with an empty string.
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
/// * `title` - The new title string
///
/// # Example
///
/// ```ignore
/// terminal.with_title_callback(|window, cx, title| {
///     // Update the window title
///     // Or update a tab label in a tabbed interface
///     println!("Terminal title changed to: {}", title);
/// });
/// ```
pub type TitleCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>, &str)>;

/// Callback for clipboard store requests.
///
/// This callback is invoked when the terminal wants to store data to the clipboard
/// via OSC 52 escape sequence. Applications like tmux and vim can use this to
/// copy text to the system clipboard.
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
/// * `text` - The text to store in the clipboard
///
/// # Example
///
/// ```ignore
/// use gpui_terminal::Clipboard;
///
/// terminal.with_clipboard_store_callback(|window, cx, text| {
///     if let Ok(mut clipboard) = Clipboard::new() {
///         clipboard.copy(text).ok();
///     }
/// });
/// ```
pub type ClipboardStoreCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>, &str)>;

/// Window callback for output stream closure.
///
/// Runs on the first render after EOF or a read error. A hidden view might
/// never render again. Subscribe to [`TerminalEvent::IoError`] and
/// [`TerminalEvent::Exit`] to handle errors and closure even while hidden.
/// The host must wait for the child separately to learn its exit status.
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
///
/// # Example
///
/// ```ignore
/// terminal.with_exit_callback(|window, cx| {
///     // Option 1: Quit the application
///     cx.quit();
///
///     // Option 2: Close this terminal tab/pane
///     // terminal_manager.close_terminal(terminal_id);
///
///     // Option 3: Show an exit message
///     // show_notification("Terminal exited");
/// });
/// ```
pub type ExitCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>)>;

/// The main terminal view component for GPUI applications.
///
/// `TerminalView` implements [`Render`] and exchanges bytes with streams
/// supplied by the host application.
///
/// # Responsibilities
///
/// - **Terminal State**: Manages the grid, cursor, and colors via [`TerminalState`]
/// - **I/O Streams**: Reads from PTY stdout and writes to PTY stdin
/// - **Event Handling**: Processes keyboard, mouse, and resize events
/// - **Rendering**: Paints text, backgrounds, and cursor via [`TerminalRenderer`]
/// - **Callbacks**: Dispatches events to user-provided callbacks
///
/// # Creating a Terminal
///
/// Use [`TerminalView::new`] within a GPUI entity context:
///
/// ```ignore
/// let terminal = cx.new(|cx| {
///     TerminalView::new(writer, reader, config, cx)
///         .with_resize_callback(resize_callback)
///         .with_exit_callback(|_, cx| cx.quit())
/// });
/// ```
///
/// # Focus
///
/// The terminal must be focused to receive keyboard input:
///
/// ```ignore
/// terminal.read(cx).focus_handle().clone().focus(window, cx);
/// ```
///
/// # Callbacks
///
/// Configure behavior through builder methods:
///
/// - [`with_resize_callback`](Self::with_resize_callback) - PTY size changes
/// - [`with_exit_callback`](Self::with_exit_callback) - Output stream closure
/// - [`with_key_handler`](Self::with_key_handler) - Key event interception
/// - [`with_bell_callback`](Self::with_bell_callback) - Terminal bell
/// - [`with_title_callback`](Self::with_title_callback) - Title changes
/// - [`with_clipboard_store_callback`](Self::with_clipboard_store_callback) - Clipboard writes
/// - [`with_link_matcher`](Self::with_link_matcher) - Link formats of the host's own
///
/// # Driving the view
///
/// A host's menus, toolbars and key bindings can act on the view directly:
/// [`write_bytes`](Self::write_bytes) and [`paste_text`](Self::paste_text),
/// [`selected_text`](Self::selected_text), [`copy_selection`](Self::copy_selection),
/// [`select_all`](Self::select_all) and [`clear_selection`](Self::clear_selection),
/// [`clear`](Self::clear) and [`reset`](Self::reset), and
/// [`scroll_display`](Self::scroll_display) with [`scroll_state`](Self::scroll_state).
/// The view leaves right and middle clicks to the host unless the program
/// tracks the mouse. Holding Shift keeps the mouse for the view and the host
/// even then, so a Shift+drag selects text in a full-screen program.
/// Each accepted mouse press reserves queue space for its release. On blur,
/// the view queues those releases before the optional focus-out report.
///
/// # Thread Safety
///
/// Workers stop on disconnect. Use nonblocking streams if the peer can
/// outlive this view, since a generic blocking read or write cannot be cancelled.
pub struct TerminalView {
    /// The terminal state managing the grid and VTE parser
    state: TerminalState,

    /// The renderer for drawing terminal content
    renderer: TerminalRenderer,

    /// Focus handle for keyboard event handling
    focus_handle: FocusHandle,
    focus_listeners: Option<(AnyWindowHandle, [Subscription; 2])>,

    /// Writer for sending input to the terminal process
    input: Option<stream::Input>,
    io_status: TerminalIoStatus,
    geometry: Rc<Cell<Option<Geometry>>>,
    mouse_reports: mouse::MouseReports,
    selecting: bool,
    /// Where the pointer last was during a selection drag
    drag_pointer: Point<Pixels>,
    /// Scrolls while a selection drag is held above or below the grid
    edge_scroll: Option<Task<()>>,
    link_press: Option<(GridPoint, Side, TerminalLink)>,
    link_matcher: Option<LinkMatcher>,
    scroll_remainder: f32,
    pending: Pending,

    /// Receiver for terminal events from the event proxy
    event_rx: mpsc::Receiver<TerminalEvent>,

    /// Configuration used to create this terminal
    config: TerminalConfig,

    /// Async task that reads bytes and notifies the view (push-based)
    #[allow(dead_code)]
    _reader_task: Task<()>,

    /// Callback to notify the PTY about size changes
    resize_callback: Option<Arc<ResizeCallback>>,

    /// Optional callback to intercept key events before terminal processing
    key_handler: Option<Arc<KeyHandler>>,

    /// Callback for terminal bell events
    bell_callback: Option<BellCallback>,

    /// Callback for terminal title changes
    title_callback: Option<TitleCallback>,

    /// Callback for clipboard store requests
    clipboard_store_callback: Option<ClipboardStoreCallback>,

    /// Callback for terminal exit events
    exit_callback: Option<ExitCallback>,
}

impl EventEmitter<TerminalEvent> for TerminalView {}
impl EventEmitter<TerminalIoStatus> for TerminalView {}
impl EventEmitter<TerminalLink> for TerminalView {}

impl TerminalView {
    /// Create a new terminal with provided I/O streams.
    ///
    /// This method initializes a new terminal emulator with the given stdin writer
    /// and stdout reader. It spawns a background task to read from stdout and
    /// process incoming bytes through the VTE parser.
    ///
    /// # Arguments
    ///
    /// * `stdin_writer` - Writer for sending input bytes to the terminal process
    /// * `stdout_reader` - Reader for receiving output bytes from the terminal process
    /// * `config` - Terminal configuration (dimensions, font, etc.)
    /// * `cx` - GPUI context for this view
    ///
    /// # Returns
    ///
    /// A new `TerminalView` instance ready to be rendered.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // In a GPUI window context:
    /// let terminal = cx.new(|cx| {
    ///     TerminalView::new(stdin_writer, stdout_reader, TerminalConfig::default(), cx)
    /// });
    /// ```
    pub fn new<W, R>(
        stdin_writer: W,
        stdout_reader: R,
        mut config: TerminalConfig,
        cx: &mut Context<Self>,
    ) -> Self
    where
        W: Write + Send + 'static,
        R: Read + Send + 'static,
    {
        config.normalize();
        // Create event channel for terminal events
        let (event_tx, event_rx) = mpsc::channel();

        // Create event proxy for alacritty
        let event_proxy = GpuiEventProxy::new(event_tx);

        // Create terminal state
        let state = TerminalState::with_config(
            config.cols,
            config.rows,
            event_proxy,
            Config { scrolling_history: config.scrollback, ..Default::default() },
        );

        // Create renderer with font settings and color palette
        let renderer = TerminalRenderer::new(
            config.font_family.clone(),
            config.font_size,
            config.line_height_multiplier,
            config.colors.clone(),
        );

        // Create focus handle
        let focus_handle = cx.focus_handle();

        let (input, output) = stream::start(stdin_writer, stdout_reader);
        let reader_task = cx.spawn(async move |this, cx| {
            let mut deadline: Option<Instant> = None;
            let mut write_error_reported = false;
            loop {
                // Only arm a timer while VTE buffers a synchronized update.
                // This task also runs when the host hides the terminal.
                let receive = output.recv_async();
                let first = match deadline {
                    Some(end) => {
                        let wait = end.saturating_duration_since(Instant::now());
                        receive.with_timeout(wait, cx.background_executor()).await.ok()
                    }
                    None => Some(receive.await),
                };
                let first = first.map(|packet| packet.unwrap_or(Output::Closed));
                let result = this.update(cx, |view, cx| {
                    if first.is_none() {
                        view.state.expire_sync(Instant::now());
                        view.drain_events(cx);
                    }
                    // Limit one update to 32 KiB so a noisy program cannot
                    // monopolize the foreground executor.
                    for packet in first.into_iter().chain(output.try_iter().take(7)) {
                        match packet {
                            Output::Bytes(bytes) => {
                                view.state.process_bytes(&bytes);
                                view.drain_events(cx);
                            }
                            Output::ReadError(error) => {
                                view.set_io_status(TerminalIoStatus::Failed, cx);
                                cx.emit(TerminalEvent::IoError(error));
                            }
                            Output::WriteError(error) => {
                                view.mouse_reports = mouse::MouseReports::default();
                                view.set_io_status(TerminalIoStatus::Failed, cx);
                                write_error_reported = true;
                                cx.emit(TerminalEvent::IoError(error));
                            }
                            Output::Closed => {
                                view.mouse_reports = mouse::MouseReports::default();
                                view.state.finish_sync();
                                view.drain_events(cx);
                                // The writer may still be blocked or its error queued
                                // behind Closed. Never wait for it on the UI thread.
                                let pending = view.input.take().is_some_and(|input| input.has_pending());
                                if pending && !write_error_reported {
                                    view.set_io_status(TerminalIoStatus::Failed, cx);
                                    cx.emit(TerminalEvent::IoError(
                                        "Terminal output closed with unconfirmed input".into(),
                                    ));
                                }
                                view.pending.exit = true;
                                cx.emit(TerminalEvent::Exit);
                                break;
                            }
                        }
                    }
                    deadline = view.state.sync_deadline();
                    cx.notify();
                    view.input.is_some()
                });
                if !matches!(result, Ok(true)) {
                    break;
                }
                if !output.is_empty() {
                    cx.background_executor().timer(Duration::from_millis(1)).await;
                }
            }
        });

        Self {
            state,
            renderer,
            focus_handle,
            focus_listeners: None,
            input: Some(input),
            io_status: TerminalIoStatus::Ready,
            geometry: Rc::new(Cell::new(None)),
            mouse_reports: mouse::MouseReports::default(),
            selecting: false,
            drag_pointer: Point::default(),
            edge_scroll: None,
            link_press: None,
            link_matcher: None,
            scroll_remainder: 0.,
            pending: Pending::default(),
            event_rx,
            config,
            _reader_task: reader_task,
            resize_callback: None,
            key_handler: None,
            bell_callback: None,
            title_callback: None,
            clipboard_store_callback: None,
            exit_callback: None,
        }
    }

    /// Set a callback to be invoked when the terminal is resized.
    ///
    /// This callback should resize the underlying PTY to match the new dimensions.
    /// The callback receives (cols, rows) as arguments.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called with (cols, rows) on resize
    pub fn with_resize_callback(
        mut self,
        callback: impl Fn(usize, usize) + Send + Sync + 'static,
    ) -> Self {
        self.resize_callback = Some(Arc::new(Box::new(callback)));
        self
    }

    /// Set a callback to intercept key events before terminal processing.
    ///
    /// The callback receives the key event and should return `true` to consume
    /// the event (prevent the terminal from processing it), or `false` to allow
    /// normal terminal processing.
    ///
    /// # Arguments
    ///
    /// * `handler` - A function that receives key events and returns whether to consume them
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_key_handler(|event| {
    ///     // Handle Ctrl++ to increase font size
    ///     if event.keystroke.modifiers.control && event.keystroke.key == "+" {
    ///         // Handle the event
    ///         return true; // Consume the event
    ///     }
    ///     false // Let terminal handle it
    /// })
    /// ```
    pub fn with_key_handler(
        mut self,
        handler: impl Fn(&KeyDownEvent) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.key_handler = Some(Arc::new(Box::new(handler)));
        self
    }

    /// Set a callback to be invoked when the terminal bell is triggered.
    ///
    /// The callback receives a mutable reference to the window and context,
    /// allowing you to play a sound or show a visual indicator.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called when the bell is triggered
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_bell_callback(|window, cx| {
    ///     // Play a sound or flash the screen
    /// })
    /// ```
    pub fn with_bell_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>) + 'static,
    ) -> Self {
        self.bell_callback = Some(Box::new(callback));
        self
    }

    /// Set a callback to be invoked when the terminal title changes.
    ///
    /// The callback receives a mutable reference to the window and context,
    /// along with the new title string.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called with the new title
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_title_callback(|window, cx, title| {
    ///     // Update window title or tab title
    /// })
    /// ```
    pub fn with_title_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>, &str) + 'static,
    ) -> Self {
        self.title_callback = Some(Box::new(callback));
        self
    }

    /// Set a callback to be invoked when the terminal wants to store data to the clipboard.
    ///
    /// The callback receives a mutable reference to the window and context,
    /// along with the text to store. This is typically triggered by OSC 52 escape sequences.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called with the text to store
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_clipboard_store_callback(|window, cx, text| {
    ///     // Store text to system clipboard
    /// })
    /// ```
    pub fn with_clipboard_store_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>, &str) + 'static,
    ) -> Self {
        self.clipboard_store_callback = Some(Box::new(callback));
        self
    }

    /// Set an [`ExitCallback`] for the first render after output closes.
    ///
    /// The callback receives a mutable reference to the window and context,
    /// allowing you to close the terminal view or show an exit message.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that receives the window and view context
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_exit_callback(|window, cx| {
    ///     // Close the terminal tab or show exit message
    /// })
    /// ```
    pub fn with_exit_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>) + 'static,
    ) -> Self {
        self.exit_callback = Some(Box::new(callback));
        self
    }

    /// Set a matcher for link formats the widget does not know.
    ///
    /// On a Ctrl+click the matcher runs before the built-in parser. It
    /// receives the clicked line as displayed (soft-wrapped rows joined,
    /// concealed cells blank) and the byte offset of the clicked character.
    /// Return a [`TerminalLink`] to emit it, or `None` to fall back to the
    /// built-in formats. The matcher sees text a program printed, so treat
    /// it as untrusted.
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_link_matcher(|line, offset| {
    ///     // `at com.example.Main.run(Main.java:42)`
    ///     let open = line[..offset].rfind('(')?;
    ///     let (file, number) = line[open + 1..].split_once(')')?.0.split_once(':')?;
    ///     Some(TerminalLink::File {
    ///         path: source_root.join(file),
    ///         line: number.parse().ok(),
    ///         column: None,
    ///     })
    /// })
    /// ```
    pub fn with_link_matcher(
        mut self,
        matcher: impl Fn(&str, usize) -> Option<TerminalLink> + 'static,
    ) -> Self {
        self.link_matcher = Some(Box::new(matcher));
        self
    }

    fn set_io_status(&mut self, status: TerminalIoStatus, cx: &mut Context<Self>) {
        if self.io_status != status && self.io_status != TerminalIoStatus::Failed {
            self.io_status = status;
            cx.emit(status);
        }
    }

    fn send(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) -> bool {
        // Mouse-up and blur remove buttons before sending, so their
        // reports can use the space reserved when the press was queued.
        self.send_reserving_releases(bytes, self.mouse_reports.held_count(), cx)
    }

    fn send_reserving_releases(&mut self, bytes: Vec<u8>, held: usize, cx: &mut Context<Self>) -> bool {
        let Some(input) = &mut self.input else { return false };
        if let Err(error) = input.send(bytes, held) {
            let status = match error {
                InputError::Closed => TerminalIoStatus::Failed,
                InputError::ByteLimit | InputError::Full => TerminalIoStatus::InputRefused,
            };
            self.set_io_status(status, cx);
            cx.emit(TerminalEvent::IoError(error.into()));
            return false;
        }
        true
    }

    fn drain_events(&mut self, cx: &mut Context<Self>) {
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                TerminalEvent::Request(request) => {
                    let geometry = self.geometry.get();
                    let size = WindowSize {
                        num_cols: self.state.cols() as u16,
                        num_lines: self.state.rows() as u16,
                        cell_width: f32::from(geometry.map_or(self.renderer.cell_width, |g| g.width)).round() as u16,
                        cell_height: f32::from(geometry.map_or(self.renderer.cell_height, |g| g.height)).round() as u16,
                    };
                    let reply = query_reply(request, size, &self.renderer.palette);
                    if let Some(reply) = reply {
                        self.send(reply.into_bytes(), cx);
                    }
                    continue;
                }
                TerminalEvent::Bell => self.pending.bell = true,
                TerminalEvent::Title(ref title) => self.pending.title = Some(title.clone()),
                TerminalEvent::ClipboardStore(ref text) => self.pending.clipboard = Some(text.clone()),
                TerminalEvent::Exit => self.pending.exit = true,
                TerminalEvent::Wakeup => continue,
                TerminalEvent::ClipboardLoad | TerminalEvent::IoError(_) | TerminalEvent::CurrentDirectory(_) => {}
            }
            cx.emit(event);
        }
    }

    fn process_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = std::mem::take(&mut self.pending);
        if pending.bell && let Some(callback) = &self.bell_callback {
            callback(window, cx);
        }
        if let (Some(title), Some(callback)) = (pending.title, &self.title_callback) {
            callback(window, cx, &title);
        }
        if let (Some(text), Some(callback)) = (pending.clipboard, &self.clipboard_store_callback) {
            callback(window, cx, &text);
        }
        if pending.exit && let Some(callback) = &self.exit_callback {
            callback(window, cx);
        }
    }

    // GPUI's focus path excludes inactive windows and views removed from
    // layout. Keep listening while the host hides an existing session.
    fn track_window_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = window.window_handle();
        if self.focus_listeners.as_ref().is_some_and(|(current, _)| *current == handle) {
            return;
        }
        let focus = cx.on_focus(&self.focus_handle, window, |view, _, cx| {
            view.on_focus_change(true, cx);
        });
        let blur = cx.on_blur(&self.focus_handle, window, |view, _, cx| {
            view.on_focus_change(false, cx);
        });
        self.focus_listeners = Some((handle, [focus, blur]));
    }

    fn on_focus_change(&mut self, focused: bool, cx: &mut Context<Self>) {
        if !focused {
            self.end_selection_drag();
        }
        let bytes = focus_change(focused, self.state.mode(), &mut self.mouse_reports);
        if !bytes.is_empty() {
            self.send(bytes, cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.key_handler.as_ref().is_some_and(|handler| handler(event)) {
            cx.stop_propagation();
            return;
        }
        let key = &event.keystroke;
        let mods = key.modifiers;
        let clipboard = mods.control && mods.shift && !mods.alt && !mods.platform;
        if clipboard && key.key.eq_ignore_ascii_case("c") {
            self.copy_selection(cx);
            cx.stop_propagation();
        } else if clipboard && key.key.eq_ignore_ascii_case("v") {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.paste_text(&text, cx);
            }
            cx.stop_propagation();
        } else if let Some(bytes) = keystroke_to_bytes(key, self.state.mode()) {
            self.write_bytes(bytes, cx);
            cx.stop_propagation();
        }
    }

    // Mouse reports use viewport coordinates. Selection anchors include
    // negative line numbers when the user has scrolled into history.
    fn hit(&self, position: Point<Pixels>) -> Option<(GridPoint, Side)> {
        let g = self.geometry.get()?;
        let mut point = mouse::pixel_to_cell(position, g.origin, g.width, g.height);
        point.column.0 = point.column.0.min(self.state.cols() - 1);
        point.line.0 = point.line.0.min(self.state.rows() as i32 - 1);
        let x = (position.x - g.origin.x) / g.width;
        let side = if x < point.column.0 as f32 + 0.5 { Side::Left } else { Side::Right };
        Some((point, side))
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.link_press = None;
        window.focus(&self.focus_handle, cx);
        let Some((mut point, side)) = self.hit(event.position) else { return };
        let mode = self.state.mode();
        // Shift keeps the mouse for the view while a program tracks it, as
        // xterm does, so text in a full-screen program can be selected.
        if mode.intersects(TermMode::MOUSE_MODE) && !event.modifiers.shift {
            if !self.mouse_reports.holds(event.button)
                && let Some(bytes) = mouse::mouse_button_report(
                    event.button, true, point, modifiers(event.modifiers), mode,
                )
                && self.send_reserving_releases(bytes, self.mouse_reports.held_count() + 1, cx)
            {
                self.mouse_reports.pressed(event.button, point);
            }
        } else if event.button == MouseButton::Left {
            self.end_selection_drag();
            if event.click_count == 1 && event.modifiers == Modifiers::control() {
                self.link_press = self.link_at(event.position, point).map(|link| (point, side, link));
            }
            self.selecting = true;
            let kind = match event.click_count {
                1 => SelectionType::Simple,
                2 => SelectionType::Semantic,
                _ => SelectionType::Lines,
            };
            self.state.with_term_mut(|term| {
                point.line.0 -= term.grid().display_offset() as i32;
                term.selection = Some(Selection::new(kind, point, side));
            });
        } else {
            // Not the view's button: a host can open a context menu on it.
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    // Selection clamps to the edges. A link needs an actual cell under the pointer.
    fn link_at(&self, position: Point<Pixels>, point: GridPoint) -> Option<TerminalLink> {
        let g = self.geometry.get()?;
        if position.x < g.origin.x || position.y < g.origin.y
            || mouse::pixel_to_cell(position, g.origin, g.width, g.height) != point
        {
            return None;
        }
        let (clicked, directory) = self.state.with_term(|term| {
            let clicked = link::clicked(term, point)?;
            let directory = self.state.shell.directory_at(&term.grid()[clicked.hit]);
            Some((clicked, directory))
        })?;
        let mut link = clicked.resolve(self.link_matcher.as_ref())?;
        if let TerminalLink::File { path, .. } = &mut link
            && path.is_relative()
            && let Some(directory) = directory
        {
            *path = directory.join(&*path);
        }
        Some(link)
    }

    fn end_selection_drag(&mut self) {
        self.selecting = false;
        self.edge_scroll = None;
        self.link_press = None;
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let press = self.link_press.take();
        if event.button == MouseButton::Left {
            self.end_selection_drag();
        }
        let hit = self.hit(event.position);
        let mode = self.state.mode();
        if let Some((start, edge, link)) = press
            && let Some((point, side)) = hit
            && event.button == MouseButton::Left
            && event.modifiers == Modifiers::control()
            && !mode.intersects(TermMode::MOUSE_MODE)
            && (point, side) == (start, edge)
            && self.link_at(event.position, point).as_ref() == Some(&link)
        {
            cx.emit(link);
        }
        if let Some(bytes) = self.mouse_reports.release(
            event.button, hit.map(|(point, _)| point), modifiers(event.modifiers), mode,
        ) {
            self.send(bytes, cx);
        }
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.pointer_moved(event, true, cx);
    }

    // Moves over the view come from its element. Moves beyond it come from
    // the window and only continue a drag that began here, at the nearest cell.
    fn pointer_moved(&mut self, event: &MouseMoveEvent, inside: bool, cx: &mut Context<Self>) {
        let Some((point, side)) = self.hit(event.position) else { return };
        let mode = self.state.mode();
        if let Some((start, edge, _)) = &self.link_press
            && ((point, side) != (*start, *edge) || mode.intersects(TermMode::MOUSE_MODE))
        {
            self.link_press = None;
        }
        // A selection the view started keeps its drag, whatever the mode
        // and whether Shift is still held, and none of it is reported.
        if self.selecting && event.pressed_button == Some(MouseButton::Left) {
            if !self.extend_selection(point, side, 0) {
                return;
            }
            self.drag_pointer = event.position;
            if self.edge_scroll_lines() == 0 {
                // Over the grid a tick would scroll nothing. Dropping the
                // timer here only saves its wake-ups.
                self.edge_scroll = None;
            } else if self.edge_scroll.is_none() {
                // Dropping the handle ends the timer when the pointer
                // returns to the grid or the selection drag ends.
                self.edge_scroll = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(EDGE_SCROLL_TICK).await;
                        if this.update(cx, |view, cx| view.edge_scroll_tick(cx)).is_err() {
                            break;
                        }
                    }
                }));
            }
            cx.notify();
        } else if mode.intersects(TermMode::MOUSE_MODE)
            && (inside || event.pressed_button.is_some_and(|button| self.mouse_reports.holds(button)))
            && let Some(bytes) = self.mouse_reports.motion(
                event.pressed_button, point, modifiers(event.modifiers), mode,
            )
        {
            self.send(bytes, cx);
        }
    }

    // Lines to scroll per tick while a selection drag is held above the grid
    // (positive) or below it (negative): more the further away, up to five.
    fn edge_scroll_lines(&self) -> i32 {
        let Some(g) = self.geometry.get() else { return 0 };
        let top = g.origin.y;
        let bottom = top + g.height * self.state.rows() as f32;
        let y = self.drag_pointer.y;
        let beyond = if y < top {
            top - y
        } else if y >= bottom {
            y - bottom
        } else {
            return 0;
        };
        let lines = 1 + (beyond / (g.height * 2.)).min(4.) as i32;
        if y < top { lines } else { -lines }
    }

    // Scrolls one step and moves the selection's end to the row that came
    // into view.
    fn edge_scroll_tick(&mut self, cx: &mut Context<Self>) {
        let Some((point, side)) = self.hit(self.drag_pointer) else { return };
        if self.extend_selection(point, side, self.edge_scroll_lines()) {
            cx.notify();
        }
    }

    fn extend_selection(&mut self, mut point: GridPoint, side: Side, lines: i32) -> bool {
        let extended = self.state.with_term_mut(|term| {
            // Output or a resize can remove the selection between ticks.
            if lines != 0 && term.selection.is_some() {
                TerminalScroll::Lines(lines).apply(term, &self.state.shell);
            }
            point.line.0 -= term.grid().display_offset() as i32;
            let Some(selection) = &mut term.selection else { return false };
            selection.update(point, side);
            true
        });
        if !extended {
            self.end_selection_drag();
        }
        extended
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.link_press = None;
        let Some(g) = self.geometry.get() else { return };
        let Some((point, _)) = self.hit(event.position) else { return };
        cx.stop_propagation();
        // Converting a large line delta to pixels and back can overflow
        // and leave a NaN remainder that swallows all subsequent events.
        let delta = match event.delta {
            ScrollDelta::Lines(delta) => delta.y,
            ScrollDelta::Pixels(delta) => delta.y / g.height,
        };
        if !delta.is_finite() {
            return;
        }
        let total = self.scroll_remainder + delta;
        let lines = total as i32;
        self.scroll_remainder = total.fract();
        if lines == 0 {
            return;
        }
        let mode = self.state.mode();
        if let Some(bytes) = mouse::scroll_report(lines, point, modifiers(event.modifiers), mode) {
            let count = if mode.intersects(TermMode::MOUSE_MODE) {
                lines.unsigned_abs().min(32) as usize
            } else {
                1
            };
            self.send(bytes.repeat(count), cx);
        } else if !mode.intersects(TermMode::MOUSE_MODE | TermMode::ALT_SCREEN) {
            self.scroll_display(TerminalScroll::Lines(lines), cx);
        }
    }

    /// Get the current terminal dimensions.
    ///
    /// # Returns
    ///
    /// A tuple of (columns, rows).
    pub fn dimensions(&self) -> (usize, usize) {
        self.state.with_term(|term| (term.columns(), term.screen_lines()))
    }

    /// Resize the grid of a view that is not painted, such as a hidden one.
    ///
    /// A painted view takes its size from its bounds on each usable frame.
    /// Sizes outside the limits of [`TerminalState::resize`] keep the grid
    /// and scrollback unchanged. Only a change triggers the resize callback.
    ///
    /// # Arguments
    ///
    /// * `cols` - New number of columns
    /// * `rows` - New number of rows
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let Some(size) = TermDimensions::checked(cols, rows) else { return };
        let changed = self.state.with_term_mut(|term| size.apply(term));
        if changed && let Some(callback) = &self.resize_callback {
            callback(cols, rows);
        }
    }

    /// Get the current terminal configuration.
    ///
    /// # Returns
    ///
    /// A reference to the current configuration.
    pub fn config(&self) -> &TerminalConfig {
        &self.config
    }

    /// Get the focus handle for this terminal view.
    ///
    /// # Returns
    ///
    /// A reference to the focus handle.
    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// Update the terminal configuration.
    ///
    /// This method updates the terminal's configuration, including font settings,
    /// padding, and color palette. Changes take effect on the next render.
    ///
    /// # Arguments
    ///
    /// * `config` - The new configuration to apply
    /// * `cx` - The context for triggering a repaint
    pub fn update_config(&mut self, mut config: TerminalConfig, cx: &mut Context<Self>) {
        config.normalize();
        if self.config.scrollback != config.scrollback {
            self.state.with_term_mut(|term| term.set_options(Config {
                scrolling_history: config.scrollback,
                ..Default::default()
            }));
            self.drain_events(cx);
        }
        // Update renderer with new font settings and palette
        self.renderer.font_family = config.font_family.clone();
        self.renderer.font_size = config.font_size;
        self.renderer.line_height_multiplier = config.line_height_multiplier;
        self.renderer.palette = config.colors.clone();

        // Store the new config
        self.config = config;

        // Trigger a repaint - cell dimensions will be recalculated via measure_cell()
        cx.notify();
    }

    /// Send bytes to the program as if they were typed.
    ///
    /// Bytes share the keyboard's bounded queue. Accepted input ends any
    /// selection drag, clears the selection and returns to the live screen.
    /// Refused input leaves the selection and scroll position unchanged.
    /// A full or disconnected queue returns `false` and emits
    /// [`TerminalEvent::IoError`]. After [`TerminalEvent::Exit`] calls return
    /// `false` silently.
    ///
    /// `true` means the queue accepted the bytes. The writer can still fail.
    /// If output closes before all input is flushed, the view reports the
    /// write failure or unconfirmed input once before [`TerminalEvent::Exit`].
    /// Some bytes may already have reached the program. Avoid blind retries.
    pub fn write_bytes(&mut self, bytes: impl Into<Vec<u8>>, cx: &mut Context<Self>) -> bool {
        if !self.send(bytes.into(), cx) {
            return false;
        }
        self.end_selection_drag();
        self.state.with_term_mut(|term| {
            term.selection = None;
            term.scroll_display(Scroll::Bottom);
        });
        // Protocol replies and focus reports must not dismiss a refused paste.
        self.set_io_status(TerminalIoStatus::Ready, cx);
        cx.notify();
        true
    }

    /// Paste text as Ctrl+Shift+V does.
    ///
    /// While the program asks for bracketed paste, the text is wrapped in the
    /// paste markers and loses its control characters except tab and line
    /// breaks. Otherwise line breaks become carriage returns. Returns what
    /// [`write_bytes`](Self::write_bytes) returns.
    pub fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let bytes = paste(text, self.state.mode());
        self.write_bytes(bytes, cx)
    }

    /// The selected text as Ctrl+Shift+C copies it: soft-wrapped rows joined
    /// and concealed characters blank. `None` without a selection.
    pub fn selected_text(&self) -> Option<String> {
        self.state.with_term(crate::clipboard::selection_text)
    }

    /// Copy the selection to the clipboard. Returns `false`, and leaves the
    /// clipboard alone, when nothing is selected.
    pub fn copy_selection(&self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.selected_text() else { return false };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    /// Select everything from the oldest line of history to the last line
    /// that has text. An empty terminal has no selection afterwards.
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.end_selection_drag();
        self.state.with_term_mut(|term| {
            let last = (term.topmost_line().0..=term.bottommost_line().0)
                .rev()
                .map(Line)
                .find(|line| term.grid()[*line].line_length().0 > 0);
            term.selection = last.map(|line| {
                let start = GridPoint::new(term.topmost_line(), Column(0));
                let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
                selection.update(GridPoint::new(line, term.last_column()), Side::Right);
                selection
            });
        });
        cx.notify();
    }

    /// Remove the selection.
    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.end_selection_drag();
        self.state.with_term_mut(|term| term.selection = None);
        cx.notify();
    }

    /// Clear the scrollback and move the cursor's line to the first row,
    /// keeping the cursor column, pending wrap and the lines below it.
    ///
    /// The program keeps its scroll margins and modes. On the alternate
    /// screen only the selection is cleared. See also [`reset`](Self::reset).
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.end_selection_drag();
        self.state.with_term_mut(|term| {
            term.selection = None;
            if term.mode().contains(TermMode::ALT_SCREEN) {
                return;
            }
            // Handler::scroll_up would move only the program's scrolling
            // region. Scroll the whole grid without changing its margins.
            let grid = term.grid_mut();
            let visible = Line(0)..grid.bottommost_line() + 1;
            let above = grid.cursor.point.line.0.max(0) as usize;
            grid.scroll_up(&visible, above);
            grid.cursor.point.line = Line(0);
            Handler::clear_screen(term, ClearMode::Saved);
        });
        cx.notify();
    }

    /// Clear both screens and scrollback, restore program modes and colors
    /// to their defaults, and emit [`TerminalEvent::Title`] with an empty title.
    /// Discard unfinished escape sequences and buffered synchronized output.
    /// The grid size, host configuration and stream connections stay as they are.
    ///
    /// Use it after a program ended without restoring the terminal, leaving
    /// mouse reporting, the alternate screen or a hidden cursor behind. The
    /// PTY's own line settings are the host's to restore.
    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.state.reset();
        self.mouse_reports = mouse::MouseReports::default();
        self.scroll_remainder = 0.;
        self.end_selection_drag();
        self.drain_events(cx);
        cx.notify();
    }

    /// The last local OSC 7 directory reported since reset. Treat this
    /// as untrusted output, not as the process's verified working directory.
    pub fn current_directory(&self) -> Option<&std::path::Path> {
        self.state.shell.directory()
    }

    /// Retained OSC 133 rows in screen order. Zero is the top of the live
    /// screen and negative rows are in history. This scans the retained grid.
    pub fn marker_rows(&self, marker: ShellMarker) -> Vec<i32> {
        self.state.with_term(|term| {
            let range = term.topmost_line().0..term.bottommost_line().0 + 1;
            self.state.shell.rows(term, marker, range).collect()
        })
    }

    /// Move the view through its scrollback without telling the program.
    pub fn scroll_display(&mut self, scroll: TerminalScroll, cx: &mut Context<Self>) {
        self.state.with_term_mut(|term| scroll.apply(term, &self.state.shell));
        cx.notify();
    }

    /// Where the view is in its scrollback.
    pub fn scroll_state(&self) -> ScrollState {
        self.state.with_term(|term| ScrollState {
            offset: term.grid().display_offset(),
            history: term.grid().history_size(),
            rows: term.screen_lines(),
        })
    }
}

fn modifiers(mods: Modifiers) -> u8 {
    mouse::encode_modifiers(mods.shift, mods.alt, mods.control)
}

fn focus_change(focused: bool, mode: TermMode, mouse: &mut mouse::MouseReports) -> Vec<u8> {
    let mut bytes = if focused { Vec::new() } else { mouse.finish_drags(mode) };
    if mode.contains(TermMode::FOCUS_IN_OUT) {
        bytes.extend_from_slice(if focused { b"\x1b[I" } else { b"\x1b[O" });
    }
    bytes
}

fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    let text = text.replace("\r\n", "\n");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // Drop control characters (C0, DEL, C1) except tab, LF and CR so
        // pasted bytes cannot interrupt the shell or close the bracket early.
        let mut sanitized = String::with_capacity(text.len() + 12);
        sanitized.push_str("\x1b[200~");
        sanitized.extend(
            text.chars()
                .filter(|&c| !c.is_control() || matches!(c, '\t' | '\n' | '\r')),
        );
        sanitized.push_str("\x1b[201~");
        sanitized.into_bytes()
    } else {
        text.replace('\n', "\r").into_bytes()
    }
}

fn query_reply(
    event: Event,
    size: WindowSize,
    palette: &ColorPalette,
) -> Option<String> {
    match event {
        Event::PtyWrite(reply) => Some(reply),
        Event::TextAreaSizeRequest(format) => Some(format(size)),
        Event::ColorRequest(index, format) => {
            let color = match index {
                0..=255 => Color::Indexed(index as u8),
                i if i == NamedColor::Foreground as usize => Color::Named(NamedColor::Foreground),
                i if i == NamedColor::Background as usize => Color::Named(NamedColor::Background),
                i if i == NamedColor::Cursor as usize => Color::Named(NamedColor::Cursor),
                _ => return None,
            };
            // The request already captured any override. Only supply the
            // configured default here, independent of later palette changes.
            let rgb = palette.resolve(color, &Default::default()).to_rgb();
            let component = |value: f32| (value * 255.).round() as u8;
            Some(format(Rgb { r: component(rgb.r), g: component(rgb.g), b: component(rgb.b) }))
        }
        _ => None,
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.track_window_focus(window, cx);
        // Process any pending events
        self.process_events(window, cx);
        self.renderer.measure_cell(window);

        let state = self.state.term_arc();
        let renderer = self.renderer.clone();
        let geometry = self.geometry.clone();
        let resize_callback = self.resize_callback.clone();
        let padding = self.config.padding;
        let view = cx.weak_entity();

        div()
            .size_full()
            .overflow_hidden()
            .bg(renderer.palette.background())
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        // Collapsed panes must not reflow history to a 2×1 grid.
                        // Leave no stale hit target while the grid is hidden.
                        let width = bounds.size.width - padding.left - padding.right;
                        let height = bounds.size.height - padding.top - padding.bottom;
                        let Some(size) = TermDimensions::checked(
                            (width / renderer.cell_width) as usize,
                            (height / renderer.cell_height) as usize,
                        ) else {
                            geometry.set(None);
                            return;
                        };
                        // The element only hears of moves over it. A drag
                        // that leaves the view goes on through the window.
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                            if phase == DispatchPhase::Bubble && !bounds.contains(&event.position) {
                                let _ = view.update(cx, |view, cx| view.pointer_moved(event, false, cx));
                            }
                        });
                        geometry.set(Some(Geometry {
                            origin: bounds.origin + point(padding.left, padding.top),
                            width: renderer.cell_width,
                            height: renderer.cell_height,
                        }));
                        let mut term = state.lock();
                        let changed = size.apply(&mut term);
                        if changed && let Some(callback) = &resize_callback {
                            repair_grid(&mut term);
                            drop(term);
                            callback(size.columns(), size.screen_lines());
                            term = state.lock();
                        }
                        repair_grid(&mut term);
                        renderer.paint(bounds, padding, &term, window, cx);
                    },
                )
                .size_full(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, Dimensions, GpuiEventProxy, Scroll, TermDimensions, TermMode, TerminalEvent,
        TerminalState, WindowSize, focus_change, mouse, paste, query_reply};
    use crate::ColorPalette;
    use std::sync::mpsc;

    #[test]
    fn blur_finishes_drags_even_when_focus_reporting_is_disabled() {
        use alacritty_terminal::index::{Column, Line, Point};
        use gpui::MouseButton;

        let (tx, _rx) = mpsc::channel();
        let mut state = TerminalState::new(80, 24, GpuiEventProxy::new(tx));
        let mut mouse = mouse::MouseReports::default();
        let cell = Point::new(Line(1), Column(2));
        state.process_bytes(b"\x1b[?1002h\x1b[?1006h\x1b[?1004h");
        assert_eq!(focus_change(true, state.mode(), &mut mouse), b"\x1b[I");
        mouse.pressed(MouseButton::Left, cell);
        assert_eq!(focus_change(false, state.mode(), &mut mouse), b"\x1b[<0;3;2m\x1b[O");
        assert_eq!(mouse.release(MouseButton::Left, Some(cell), 0, state.mode()), None);

        state.process_bytes(b"\x1b[?1004l");
        assert!(focus_change(true, state.mode(), &mut mouse).is_empty());
        mouse.pressed(MouseButton::Right, cell);
        assert_eq!(focus_change(false, state.mode(), &mut mouse), b"\x1b[<2;3;2m");
        assert!(focus_change(false, state.mode(), &mut mouse).is_empty());
    }

    #[test]
    fn pixel_queries_handle_areas_wider_and_taller_than_u16() {
        let (tx, rx) = mpsc::channel();
        let mut state = TerminalState::new(80, 24, GpuiEventProxy::new(tx));
        state.process_bytes(b"\x1b[14t");
        let TerminalEvent::Request(request) = rx.try_recv().unwrap() else {
            panic!("missing pixel size request");
        };
        let size = WindowSize { num_lines: 512, num_cols: 1024, cell_width: 80, cell_height: 144 };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            query_reply(request, size, &ColorPalette::default())
        }));
        assert!(result.is_ok(), "pixel size reply overflowed");
        assert_eq!(result.unwrap().as_deref(), Some("\x1b[4;73728;81920t"));
    }

    #[test]
    fn queries_follow_canvas_resizes_and_palette_changes() {
        let (tx, rx) = mpsc::channel();
        let mut state = TerminalState::new(80, 24, GpuiEventProxy::new(tx));
        state.with_term_mut(|term| term.resize(TermDimensions::new(40, 10)));
        assert_eq!((state.cols(), state.rows()), (40, 10));
        let size = WindowSize { num_lines: 10, num_cols: 40, cell_width: 8, cell_height: 16 };
        let palette = ColorPalette::builder().foreground(1, 2, 3).build();
        state.process_bytes(b"abc\x1b[6n\x1b[c\x1b[14t\x1b[18t\x1b]10;?\x07");
        state.process_bytes(b"\x1b]4;2;#abcdef\x07\x1b]4;2;?\x07");
        let replies: Vec<_> = rx.try_iter().filter_map(|event| match event {
            TerminalEvent::Request(request) => query_reply(request, size, &palette),
            _ => None,
        }).collect();
        assert_eq!(replies, [
            "\x1b[1;4R", "\x1b[?6c", "\x1b[4;160;320t", "\x1b[8;10;40t",
            "\x1b]10;rgb:0101/0202/0303\x07", "\x1b]4;2;rgb:abab/cdcd/efef\x07",
        ]);
    }

    #[test]
    fn palette_queries_observe_stream_order_across_read_boundaries() {
        let bytes = concat!(
            "\x1b]4;2;#ff0000\x07\x1b]4;2;?\x07\x1b]4;2;#0000ff\x07",
            "\x1b[6n\x1b]4;2;?;2;#00ff00;2;?\x1b\\",
            "\x1b]10;?\x07\x1b]10;#112233\x07\x1b]10;?\x07\x1b]110\x07",
        ).as_bytes();
        let palette = ColorPalette::builder().foreground(1, 2, 3).build();
        let size = WindowSize { num_lines: 2, num_cols: 8, cell_width: 8, cell_height: 16 };
        for split in 0..=bytes.len() {
            let (tx, rx) = mpsc::channel();
            let mut state = TerminalState::new(8, 2, GpuiEventProxy::new(tx));
            let mut replies = Vec::new();
            for packet in [&bytes[..split], &bytes[split..]] {
                state.process_bytes(packet);
                for event in rx.try_iter() {
                    if let TerminalEvent::Request(request) = event {
                        replies.push(query_reply(request, size, &palette).unwrap());
                    }
                }
            }
            assert_eq!(replies, [
                "\x1b]4;2;rgb:ffff/0000/0000\x07", "\x1b[1;1R",
                "\x1b]4;2;rgb:0000/0000/ffff\x1b\\", "\x1b]4;2;rgb:0000/ffff/0000\x1b\\",
                "\x1b]10;rgb:0101/0202/0303\x07", "\x1b]10;rgb:1111/2222/3333\x07",
            ], "reply order for split at byte {split}");
        }
    }

    #[test]
    fn history_stops_at_configured_limit_on_a_narrow_grid() {
        let (tx, _) = mpsc::channel();
        let mut state = TerminalState::with_config(1, 2, GpuiEventProxy::new(tx),
            Config { scrolling_history: 2, ..Default::default() });
        assert_eq!(state.cols(), 2);
        state.process_bytes(b"1\r\n2\r\n3\r\n4\r\n5");
        state.with_term_mut(|term| {
            term.scroll_display(Scroll::Delta(10));
            assert_eq!(term.grid().history_size(), 2);
            assert_eq!(term.renderable_content().display_offset, 2);
            assert_eq!(term.renderable_content().display_iter.next().unwrap().c, '2');
        });
    }

    #[test]
    fn paste_respects_application_mode_and_cannot_close_a_bracket_early() {
        let text = "é\r\n東京\n";
        assert_eq!(paste(text, TermMode::empty()), "é\r東京\r".as_bytes());
        assert_eq!(paste(text, TermMode::BRACKETED_PASTE), "\x1b[200~é\n東京\n\x1b[201~".as_bytes());
        assert_eq!(paste("\x1b[201~", TermMode::BRACKETED_PASTE), b"\x1b[200~[201~\x1b[201~");
    }

    #[test]
    fn bracketed_paste_drops_all_control_characters_except_tab_lf_and_cr() {
        let mut all_controls = String::new();
        for cp in 0x00u32..=0x1f {
            all_controls.push(char::from_u32(cp).unwrap());
        }
        all_controls.push('\x7f');
        for cp in 0x80u32..=0x9f {
            all_controls.push(char::from_u32(cp).unwrap());
        }
        let encoded = paste(&all_controls, TermMode::BRACKETED_PASTE);
        assert_eq!(encoded, b"\x1b[200~\t\n\r\x1b[201~");

        // Ctrl+C / Ctrl+Z / Ctrl+\ must not escape bracketed paste.
        assert_eq!(
            paste("echo safe\x03\x1a\x1c\ntouch RAN", TermMode::BRACKETED_PASTE),
            b"\x1b[200~echo safe\ntouch RAN\x1b[201~",
        );
        assert_eq!(
            paste("é\r\n東京\t!\r", TermMode::BRACKETED_PASTE),
            "\x1b[200~é\n東京\t!\r\x1b[201~".as_bytes(),
        );
        // Ordinary paste keeps its newline-to-CR behavior.
        assert_eq!(paste("a\x03\nb", TermMode::empty()), b"a\x03\rb");
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod window_tests;
