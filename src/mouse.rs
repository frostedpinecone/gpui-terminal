//! Mouse event handling for the terminal emulator.
//!
//! This module provides utilities for mouse interaction with the terminal:
//!
//! - [`pixel_to_cell`]: Convert pixel coordinates to grid coordinates
//! - [`mouse_button_report`]: Generate legacy, UTF-8 or SGR mouse reports
//! - [`scroll_report`]: Handle scroll wheel events
//! - [`Selection`]: Text selection data structure
//!
//! # Mouse Reporting (SGR 1006)
//!
//! When mouse tracking is enabled, the terminal sends escape sequences to
//! the application. Applications that enable mode 1006 receive SGR reports.
//!
//! ```text
//! ESC [ < button ; column ; row M   (button press)
//! ESC [ < button ; column ; row m   (button release)
//! ```
//!
//! ## Button Encoding
//!
//! | Button | Code | With Modifiers |
//! |--------|------|----------------|
//! | Left | 0 | + modifier bits |
//! | Middle | 1 | + modifier bits |
//! | Right | 2 | + modifier bits |
//! | Wheel Up | 64 | + modifier bits |
//! | Wheel Down | 65 | + modifier bits |
//!
//! ## Modifier Bits
//!
//! | Modifier | Bit | Value |
//! |----------|-----|-------|
//! | Shift | 2 | 4 |
//! | Alt/Meta | 3 | 8 |
//! | Control | 4 | 16 |
//!
//! # Terminal Modes
//!
//! Mouse reporting depends on terminal mode flags:
//!
//! | Mode | Description |
//! |------|-------------|
//! | `MOUSE_REPORT_CLICK` | Report button press/release |
//! | `MOUSE_MOTION` | Report motion while buttons held |
//! | `MOUSE_DRAG` | Report motion during drag |
//! | `ALT_SCREEN` | Alternate screen (vim, less, etc.) |
//! | `ALTERNATE_SCROLL` | Convert wheel input to arrows on the alternate screen |
//!
//! # Scroll Behavior
//!
//! Scroll handling depends on the terminal mode:
//!
//! 1. **Mouse mode enabled**: Send wheel events (codes 64/65)
//! 2. **Alternate screen, no mouse**: Send arrows only when mode 1007 is enabled
//! 3. **Normal screen, no mouse**: Return None (handle as scrollback)
//!
//! # Example
//!
//! ```
//! use gpui::{point, px, MouseButton};
//! use alacritty_terminal::term::TermMode;
//! use alacritty_terminal::index::{Point, Line, Column};
//! use gpui_terminal::mouse::{pixel_to_cell, mouse_button_report};
//!
//! // Convert pixel position to cell
//! let position = point(px(100.0), px(50.0));
//! let origin = point(px(10.0), px(10.0));
//! let cell = pixel_to_cell(position, origin, px(10.0), px(20.0));
//!
//! // Generate mouse report for left click
//! let point = Point::new(Line(5), Column(10));
//! let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
//! let bytes = mouse_button_report(MouseButton::Left, true, point, 0, mode);
//! ```

use alacritty_terminal::index::{Column, Line, Point as AlacPoint};
use alacritty_terminal::term::TermMode;
use gpui::{MouseButton, Pixels, Point};

/// Type of text selection in the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionType {
    /// Character-by-character selection (single click).
    Simple,
    /// Word-based selection (double click).
    Word,
    /// Line-based selection (triple click).
    Line,
}

/// Represents a text selection in the terminal.
///
/// A selection has a start and end point in the terminal grid.
/// The selection is inclusive of both endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// The starting point of the selection.
    pub start: AlacPoint,
    /// The ending point of the selection.
    pub end: AlacPoint,
    /// The type of selection (character, word, or line).
    pub selection_type: SelectionType,
}

impl Selection {
    /// Create a new selection.
    ///
    /// # Arguments
    ///
    /// * `start` - The starting point of the selection
    /// * `end` - The ending point of the selection
    /// * `selection_type` - The type of selection
    ///
    /// # Returns
    ///
    /// A new `Selection` instance.
    pub fn new(start: AlacPoint, end: AlacPoint, selection_type: SelectionType) -> Self {
        Self {
            start,
            end,
            selection_type,
        }
    }

    /// Check if a point is within the selection.
    ///
    /// # Arguments
    ///
    /// * `point` - The point to check
    ///
    /// # Returns
    ///
    /// `true` if the point is within the selection, `false` otherwise.
    pub fn contains(&self, point: AlacPoint) -> bool {
        let (start, end) = if self.start < self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        };

        point >= start && point <= end
    }
}

/// Convert pixel position to terminal grid coordinates.
///
/// This function transforms a pixel coordinate (e.g., from a mouse event) into
/// the corresponding cell position in the terminal grid.
///
/// # Arguments
///
/// * `position` - The pixel position to convert
/// * `origin` - The top-left origin of the terminal grid in pixels
/// * `cell_width` - The width of a single character cell in pixels
/// * `cell_height` - The height of a single character cell in pixels
///
/// # Returns
///
/// The terminal grid coordinates corresponding to the pixel position.
///
/// # Examples
///
/// ```
/// use gpui::{Point, Pixels, point, px};
/// use gpui_terminal::mouse::pixel_to_cell;
///
/// let position = point(px(100.0), px(50.0));
/// let origin = point(px(10.0), px(10.0));
/// let cell_width = px(10.0);
/// let cell_height = px(20.0);
///
/// let point = pixel_to_cell(position, origin, cell_width, cell_height);
/// // Point will be at column 9, line 2
/// ```
pub fn pixel_to_cell(
    position: Point<Pixels>,
    origin: Point<Pixels>,
    cell_width: Pixels,
    cell_height: Pixels,
) -> AlacPoint {
    // Calculate the column (x-coordinate)
    let col = ((position.x - origin.x) / cell_width).floor();
    let col = col.max(0.0) as usize;

    // Calculate the row (y-coordinate)
    let row = ((position.y - origin.y) / cell_height).floor();
    let row = row.max(0.0) as i32;

    AlacPoint::new(Line(row), Column(col))
}

/// Determine the selection type based on the number of clicks.
///
/// # Arguments
///
/// * `click_count` - The number of consecutive clicks
///
/// # Returns
///
/// The corresponding `SelectionType`:
/// - 1 click: `SelectionType::Simple`
/// - 2 clicks: `SelectionType::Word`
/// - 3 or more clicks: `SelectionType::Line`
///
/// # Examples
///
/// ```
/// use gpui_terminal::mouse::{selection_type_from_clicks, SelectionType};
///
/// assert_eq!(selection_type_from_clicks(1), SelectionType::Simple);
/// assert_eq!(selection_type_from_clicks(2), SelectionType::Word);
/// assert_eq!(selection_type_from_clicks(3), SelectionType::Line);
/// assert_eq!(selection_type_from_clicks(4), SelectionType::Line);
/// ```
pub fn selection_type_from_clicks(click_count: usize) -> SelectionType {
    match click_count {
        1 => SelectionType::Simple,
        2 => SelectionType::Word,
        _ => SelectionType::Line,
    }
}

/// Generate a mouse button report using the application's active encoding.
///
/// This function generates the escape sequence that should be sent to the
/// terminal application when mouse reporting is enabled. Without SGR or
/// UTF-8 mode, coordinates must fit the legacy byte encoding.
///
/// # Arguments
///
/// * `button` - The mouse button that was pressed/released
/// * `pressed` - `true` if the button was pressed, `false` if released
/// * `point` - The terminal grid coordinates where the event occurred
/// * `modifiers` - Modifier keys held during the event (shift, alt, ctrl)
/// * `mode` - The current terminal mode flags
///
/// # Returns
///
/// An optional vector of bytes representing the mouse report escape sequence.
/// Returns `None` if mouse reporting is not enabled in the terminal mode.
///
/// # Mouse Report Format
///
/// The SGR format is: `ESC [ < button ; col ; row M` (pressed) or `m` (released)
/// where:
/// - button is a number encoding the button and modifiers
/// - col is the column number (1-based)
/// - row is the row number (1-based)
///
/// # Examples
///
/// ```
/// use gpui::MouseButton;
/// use alacritty_terminal::term::TermMode;
/// use alacritty_terminal::index::{Point, Line, Column};
/// use gpui_terminal::mouse::mouse_button_report;
///
/// let point = Point::new(Line(5), Column(10));
/// let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
///
/// let bytes = mouse_button_report(MouseButton::Left, true, point, 0, mode);
/// assert!(bytes.is_some());
/// ```
pub fn mouse_button_report(
    button: MouseButton,
    pressed: bool,
    point: AlacPoint,
    modifiers: u8,
    mode: TermMode,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let code = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        _ => return None,
    };
    report(code | modifiers, pressed, point, mode)
}

/// Only a press accepted by this view's input queue starts a PTY drag.
#[derive(Default)]
pub(crate) struct MouseReports {
    pressed: std::collections::HashSet<MouseButton>,
    last_cell: Option<AlacPoint>,
}

impl MouseReports {
    pub fn pressed(&mut self, button: MouseButton, point: AlacPoint) {
        self.pressed.insert(button);
        self.last_cell = Some(point);
    }

    /// Whether this view reported the press of a button that is still down.
    pub fn holds(&self, button: MouseButton) -> bool {
        self.pressed.contains(&button)
    }

    pub fn held_count(&self) -> usize {
        self.pressed.len()
    }

    pub fn release(
        &mut self,
        button: MouseButton,
        point: Option<AlacPoint>,
        modifiers: u8,
        mode: TermMode,
    ) -> Option<Vec<u8>> {
        // The pane can collapse after the press and before mouse-up.
        let mut point = point.or(self.last_cell)?;
        if !self.pressed.remove(&button) {
            return None;
        }
        // A drag can end beyond the last coordinate the encoding can
        // represent. Still release the button at the nearest valid cell.
        if !mode.contains(TermMode::SGR_MOUSE) {
            let max = if mode.contains(TermMode::UTF8_MOUSE) { 2014 } else { 222 };
            point.column.0 = point.column.0.min(max);
            point.line.0 = point.line.0.min(max as i32);
        }
        mouse_button_report(button, false, point, modifiers, mode)
    }

    // A hidden view might never see the corresponding mouse-up event.
    pub fn finish_drags(&mut self, mode: TermMode) -> Vec<u8> {
        let mut bytes = Vec::new();
        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            if let Some(release) = self.release(button, None, 0, mode) {
                bytes.extend(release);
            }
        }
        self.last_cell = None;
        bytes
    }

    pub fn motion(
        &mut self,
        button: Option<MouseButton>,
        point: AlacPoint,
        modifiers: u8,
        mode: TermMode,
    ) -> Option<Vec<u8>> {
        if self.last_cell.replace(point) == Some(point) {
            return None;
        }
        // All-motion mode still reports the pointer moving over the view.
        motion_report(button.filter(|b| self.pressed.contains(b)), point, modifiers, mode)
    }
}

fn motion_report(
    button: Option<MouseButton>,
    point: AlacPoint,
    modifiers: u8,
    mode: TermMode,
) -> Option<Vec<u8>> {
    if mode.contains(TermMode::MOUSE_MOTION)
        || (button.is_some() && mode.contains(TermMode::MOUSE_DRAG))
    {
        match button {
            Some(button) => mouse_button_report(button, true, point, modifiers | 32, mode),
            None => report(35 | modifiers, true, point, mode),
        }
    } else {
        None
    }
}

fn report(code: u8, pressed: bool, point: AlacPoint, mode: TermMode) -> Option<Vec<u8>> {
    let col = point.column.0 + 1;
    let row = usize::try_from(point.line.0).ok()? + 1;
    if mode.contains(TermMode::SGR_MOUSE) {
        let action = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{code};{col};{row}{action}").into_bytes());
    }
    // X10 encodes a release as button 3 and offsets each value by 32.
    let mut bytes = b"\x1b[M".to_vec();
    bytes.push(32 + if pressed { code } else { code | 3 });
    for value in [col, row] {
        if mode.contains(TermMode::UTF8_MOUSE) && value <= 2015 {
            let ch = char::from_u32((value + 32) as u32)?;
            bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            bytes.push(u8::try_from(value + 32).ok()?);
        }
    }
    Some(bytes)
}

/// Generate scroll wheel report escape sequence.
///
/// This function generates the escape sequence for scroll wheel events.
/// The behavior depends on the terminal mode:
/// - In mouse mode: sends a mouse wheel report
/// - In alternate screen without mouse mode: sends up to five arrows when mode 1007 is enabled
/// - In normal screen: returns None (let the terminal handle scrollback)
///
/// # Arguments
///
/// * `delta` - The scroll delta (positive = up, negative = down)
/// * `point` - The terminal grid coordinates where the scroll occurred
/// * `modifiers` - Modifier keys held during the scroll
/// * `mode` - The current terminal mode flags
///
/// # Returns
///
/// An optional vector of bytes representing the scroll report.
/// Returns `None` for local scrollback or disabled alternate scrolling.
///
/// # Examples
///
/// ```
/// use alacritty_terminal::term::TermMode;
/// use alacritty_terminal::index::{Point, Line, Column};
/// use gpui_terminal::mouse::scroll_report;
///
/// let point = Point::new(Line(5), Column(10));
/// let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
///
/// let bytes = scroll_report(3, point, 0, mode);
/// assert!(bytes.is_some());
/// ```
pub fn scroll_report(
    delta: i32,
    point: AlacPoint,
    modifiers: u8,
    mode: TermMode,
) -> Option<Vec<u8>> {
    if mode.intersects(TermMode::MOUSE_MODE) {
        let button = if delta > 0 { 64 } else { 65 };
        return report(button | modifiers, true, point, mode);
    }

    if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        return Some(scroll_to_arrow_keys(delta, mode));
    }

    None
}

/// Convert scroll delta to arrow key sequences.
///
/// This is used when an application is in alternate screen mode (like vim or less)
/// but doesn't have mouse reporting enabled. The scroll wheel is translated to
/// arrow key presses to allow navigation.
///
/// # Arguments
///
/// * `delta` - The scroll delta (positive = up, negative = down)
/// * `mode` - The current terminal mode (affects arrow key format)
///
/// # Returns
///
/// A byte sequence containing the appropriate arrow key escape sequences.
fn scroll_to_arrow_keys(delta: i32, mode: TermMode) -> Vec<u8> {
    let count = delta.unsigned_abs().min(5) as usize;

    // Determine arrow key sequence based on mode
    let arrow_seq = if delta > 0 {
        // Scroll up = arrow up
        if mode.contains(TermMode::APP_CURSOR) {
            b"\x1bOA"
        } else {
            b"\x1b[A"
        }
    } else {
        // Scroll down = arrow down
        if mode.contains(TermMode::APP_CURSOR) {
            b"\x1bOB"
        } else {
            b"\x1b[B"
        }
    };

    arrow_seq.repeat(count)
}

/// Encode modifier keys as a bitmask for mouse reporting.
///
/// # Arguments
///
/// * `shift` - Whether Shift is pressed
/// * `alt` - Whether Alt is pressed
/// * `control` - Whether Control is pressed
///
/// # Returns
///
/// A bitmask encoding the modifiers:
/// - Bit 2 (4): Shift
/// - Bit 3 (8): Alt/Meta
/// - Bit 4 (16): Control
///
/// # Examples
///
/// ```
/// use gpui_terminal::mouse::encode_modifiers;
///
/// assert_eq!(encode_modifiers(false, false, false), 0);
/// assert_eq!(encode_modifiers(true, false, false), 4);
/// assert_eq!(encode_modifiers(false, true, false), 8);
/// assert_eq!(encode_modifiers(false, false, true), 16);
/// assert_eq!(encode_modifiers(true, true, true), 28);
/// ```
pub fn encode_modifiers(shift: bool, alt: bool, control: bool) -> u8 {
    let mut modifiers = 0;
    if shift {
        modifiers |= 4;
    }
    if alt {
        modifiers |= 8;
    }
    if control {
        modifiers |= 16;
    }
    modifiers
}

/// Calculate the number of lines to scroll based on pixel delta.
///
/// This converts a pixel-based scroll delta (from a scroll wheel or trackpad)
/// into a number of terminal lines to scroll.
///
/// # Arguments
///
/// * `pixel_delta` - The scroll delta in pixels (positive = up)
/// * `cell_height` - The height of a character cell in pixels
///
/// # Returns
///
/// The number of lines to scroll (positive = up, negative = down).
/// The result is clamped to a reasonable range.
///
/// # Examples
///
/// ```
/// use gpui::px;
/// use gpui_terminal::mouse::pixels_to_scroll_lines;
///
/// let cell_height = px(20.0);
/// assert_eq!(pixels_to_scroll_lines(px(60.0), cell_height), 3);
/// assert_eq!(pixels_to_scroll_lines(px(-40.0), cell_height), -2);
/// ```
pub fn pixels_to_scroll_lines(pixel_delta: Pixels, cell_height: Pixels) -> i32 {
    let lines = (pixel_delta / cell_height).round();
    // Clamp to reasonable range (-10 to 10 lines per scroll event)
    lines.clamp(-10.0, 10.0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px};

    #[test]
    fn test_pixel_to_cell() {
        let position = point(px(100.0), px(50.0));
        let origin = point(px(10.0), px(10.0));
        let cell_width = px(10.0);
        let cell_height = px(20.0);

        let point = pixel_to_cell(position, origin, cell_width, cell_height);
        assert_eq!(point.column.0, 9);
        assert_eq!(point.line.0, 2);
    }

    #[test]
    fn test_pixel_to_cell_at_origin() {
        let position = point(px(10.0), px(10.0));
        let origin = point(px(10.0), px(10.0));
        let cell_width = px(10.0);
        let cell_height = px(20.0);

        let point = pixel_to_cell(position, origin, cell_width, cell_height);
        assert_eq!(point.column.0, 0);
        assert_eq!(point.line.0, 0);
    }

    #[test]
    fn test_pixel_to_cell_negative_coordinates() {
        // Coordinates before origin should clamp to 0
        let position = point(px(5.0), px(5.0));
        let origin = point(px(10.0), px(10.0));
        let cell_width = px(10.0);
        let cell_height = px(20.0);

        let point = pixel_to_cell(position, origin, cell_width, cell_height);
        assert_eq!(point.column.0, 0);
        assert_eq!(point.line.0, 0);
    }

    #[test]
    fn test_selection_type_from_clicks() {
        assert_eq!(selection_type_from_clicks(1), SelectionType::Simple);
        assert_eq!(selection_type_from_clicks(2), SelectionType::Word);
        assert_eq!(selection_type_from_clicks(3), SelectionType::Line);
        assert_eq!(selection_type_from_clicks(4), SelectionType::Line);
        assert_eq!(selection_type_from_clicks(10), SelectionType::Line);
    }

    #[test]
    fn test_selection_contains() {
        let selection = Selection::new(
            AlacPoint::new(Line(5), Column(10)),
            AlacPoint::new(Line(7), Column(20)),
            SelectionType::Simple,
        );

        // Point within selection
        assert!(selection.contains(AlacPoint::new(Line(6), Column(15))));

        // Start and end points
        assert!(selection.contains(AlacPoint::new(Line(5), Column(10))));
        assert!(selection.contains(AlacPoint::new(Line(7), Column(20))));

        // Points outside selection
        assert!(!selection.contains(AlacPoint::new(Line(4), Column(15))));
        assert!(!selection.contains(AlacPoint::new(Line(8), Column(15))));
    }

    #[test]
    fn test_selection_contains_reverse() {
        // Test with end < start (reversed selection)
        let selection = Selection::new(
            AlacPoint::new(Line(7), Column(20)),
            AlacPoint::new(Line(5), Column(10)),
            SelectionType::Simple,
        );

        // Should still work correctly
        assert!(selection.contains(AlacPoint::new(Line(6), Column(15))));
        assert!(selection.contains(AlacPoint::new(Line(5), Column(10))));
        assert!(selection.contains(AlacPoint::new(Line(7), Column(20))));
    }

    #[test]
    fn drags_belong_to_the_view_that_reported_the_press() {
        let mut reports = MouseReports::default();
        let left = MouseButton::Left;
        let cell = |col| AlacPoint::new(Line(1), Column(col));
        let mode = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        reports.pressed(left, cell(1));
        assert_eq!(reports.motion(Some(left), cell(2), 0, mode), Some(b"\x1b[<32;3;2M".to_vec()));
        assert_eq!(reports.release(left, Some(cell(0)), 0, mode), Some(b"\x1b[<0;1;2m".to_vec()));
        assert_eq!(reports.motion(Some(left), cell(3), 0, mode), None);
        assert_eq!(reports.release(left, Some(cell(4)), 0, mode), None);
        let all = TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE;
        assert_eq!(reports.motion(Some(left), cell(5), 0, all), Some(b"\x1b[<35;6;2M".to_vec()));

        reports.pressed(left, cell(1));
        assert_eq!(reports.release(left, Some(cell(300)), 0, TermMode::MOUSE_DRAG),
            Some(b"\x1b[M#\xff\x22".to_vec()));
    }

    #[test]
    fn motion_and_release_follow_the_requested_encoding() {
        let point = AlacPoint::new(Line(1), Column(2));
        let mode = TermMode::MOUSE_DRAG;
        assert_eq!(mouse_button_report(MouseButton::Left, false, point, 0, mode),
            Some(b"\x1b[M##\"".to_vec()));
        assert_eq!(motion_report(None, point, 0, mode), None);
        assert_eq!(motion_report(Some(MouseButton::Right), point, 8, mode | TermMode::SGR_MOUSE),
            Some(b"\x1b[<42;3;2M".to_vec()));
        assert_eq!(motion_report(None, point, 0, TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE),
            Some(b"\x1b[<35;3;2M".to_vec()));
    }

    #[test]
    fn test_mouse_button_report_left_click() {
        let point = AlacPoint::new(Line(5), Column(10));
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;

        let bytes = mouse_button_report(MouseButton::Left, true, point, 0, mode);
        assert!(bytes.is_some());

        let sequence = String::from_utf8(bytes.unwrap()).unwrap();
        // SGR format: ESC[<button;col;row M
        // Line 5 (0-indexed) = row 6 (1-indexed)
        // Column 10 (0-indexed) = col 11 (1-indexed)
        assert_eq!(sequence, "\x1b[<0;11;6M");
    }

    #[test]
    fn test_mouse_button_report_right_release() {
        let point = AlacPoint::new(Line(0), Column(0));
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;

        let bytes = mouse_button_report(MouseButton::Right, false, point, 0, mode);
        assert!(bytes.is_some());

        let sequence = String::from_utf8(bytes.unwrap()).unwrap();
        // Right button = 2, released = 'm'
        assert_eq!(sequence, "\x1b[<2;1;1m");
    }

    #[test]
    fn test_mouse_button_report_with_modifiers() {
        let point = AlacPoint::new(Line(0), Column(0));
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        let modifiers = encode_modifiers(true, true, true); // Shift + Alt + Ctrl = 28

        let bytes = mouse_button_report(MouseButton::Left, true, point, modifiers, mode);
        assert!(bytes.is_some());

        let sequence = String::from_utf8(bytes.unwrap()).unwrap();
        // Button 0 + modifiers 28 = 28
        assert_eq!(sequence, "\x1b[<28;1;1M");
    }

    #[test]
    fn test_mouse_button_report_disabled() {
        let point = AlacPoint::new(Line(0), Column(0));
        let mode = TermMode::empty();

        let bytes = mouse_button_report(MouseButton::Left, true, point, 0, mode);
        assert!(bytes.is_none());
    }

    #[test]
    fn test_scroll_report_mouse_mode() {
        let point = AlacPoint::new(Line(5), Column(10));
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;

        // Scroll up
        let bytes = scroll_report(3, point, 0, mode);
        assert!(bytes.is_some());
        let sequence = String::from_utf8(bytes.unwrap()).unwrap();
        // Wheel up = button 64
        assert_eq!(sequence, "\x1b[<64;11;6M");

        // Scroll down
        let bytes = scroll_report(-2, point, 0, mode);
        assert!(bytes.is_some());
        let sequence = String::from_utf8(bytes.unwrap()).unwrap();
        // Wheel down = button 65
        assert_eq!(sequence, "\x1b[<65;11;6M");
    }

    #[test]
    fn alternate_scroll_can_be_disabled_without_disabling_mouse_reports() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut state = crate::TerminalState::new(80, 24, crate::GpuiEventProxy::new(tx));
        let point = AlacPoint::new(Line(0), Column(0));
        let wheel = |mode| scroll_report(1, point, 0, mode);
        assert_eq!(wheel(state.mode()), None);
        state.process_bytes(b"\x1b[?1049h");
        assert_eq!(wheel(state.mode()), Some(b"\x1b[A".to_vec()));
        state.process_bytes(b"\x1b[?1007l");
        assert_eq!(wheel(state.mode()), None);
        state.process_bytes(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(wheel(state.mode()), Some(b"\x1b[<64;1;1M".to_vec()));
        state.process_bytes(b"\x1b[?1000l\x1b[?1007h\x1b[?1h");
        assert_eq!(wheel(state.mode()), Some(b"\x1bOA".to_vec()));
        state.process_bytes(b"\x1b[?1049l");
        assert_eq!(wheel(state.mode()), None);
    }

    #[test]
    fn test_scroll_report_alternate_screen() {
        let point = AlacPoint::new(Line(0), Column(0));
        let mode = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL;

        // Scroll up in alternate screen = arrow up keys
        let bytes = scroll_report(3, point, 0, mode);
        assert!(bytes.is_some());
        let sequence = bytes.unwrap();
        // Should be 3 arrow up sequences
        assert_eq!(sequence, b"\x1b[A\x1b[A\x1b[A");
    }

    #[test]
    fn test_scroll_report_alternate_screen_app_cursor() {
        let point = AlacPoint::new(Line(0), Column(0));
        let mode = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL | TermMode::APP_CURSOR;

        // Scroll down with app cursor mode
        let bytes = scroll_report(-2, point, 0, mode);
        assert!(bytes.is_some());
        let sequence = bytes.unwrap();
        // Should be 2 arrow down sequences in app cursor format
        assert_eq!(sequence, b"\x1bOB\x1bOB");
    }

    #[test]
    fn test_scroll_report_normal_screen() {
        let point = AlacPoint::new(Line(0), Column(0));
        let mode = TermMode::empty();

        // In normal screen mode, scrolling should be handled locally
        let bytes = scroll_report(3, point, 0, mode);
        assert!(bytes.is_none());
    }

    #[test]
    fn test_encode_modifiers() {
        assert_eq!(encode_modifiers(false, false, false), 0);
        assert_eq!(encode_modifiers(true, false, false), 4);
        assert_eq!(encode_modifiers(false, true, false), 8);
        assert_eq!(encode_modifiers(false, false, true), 16);
        assert_eq!(encode_modifiers(true, true, false), 12);
        assert_eq!(encode_modifiers(true, false, true), 20);
        assert_eq!(encode_modifiers(false, true, true), 24);
        assert_eq!(encode_modifiers(true, true, true), 28);
    }

    #[test]
    fn test_pixels_to_scroll_lines() {
        let cell_height = px(20.0);

        assert_eq!(pixels_to_scroll_lines(px(60.0), cell_height), 3);
        assert_eq!(pixels_to_scroll_lines(px(-40.0), cell_height), -2);
        assert_eq!(pixels_to_scroll_lines(px(10.0), cell_height), 1);
        assert_eq!(pixels_to_scroll_lines(px(-10.0), cell_height), -1);

        // Test clamping
        assert_eq!(pixels_to_scroll_lines(px(300.0), cell_height), 10);
        assert_eq!(pixels_to_scroll_lines(px(-300.0), cell_height), -10);
    }

    #[test]
    fn test_scroll_to_arrow_keys_limit() {
        let point = AlacPoint::new(Line(0), Column(0));
        let mode = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL;
        for (mode, up, down) in [
            (mode, b"\x1b[A", b"\x1b[B"),
            (mode | TermMode::APP_CURSOR, b"\x1bOA", b"\x1bOB"),
        ] {
            for delta in [100, i32::MAX] {
                assert_eq!(scroll_report(delta, point, 0, mode), Some(up.repeat(5)));
            }
            for delta in [-100, i32::MIN] {
                assert_eq!(scroll_report(delta, point, 0, mode), Some(down.repeat(5)));
            }
        }
    }
}
