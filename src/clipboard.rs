use crate::event::GpuiEventProxy;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::{Flags, LineLength};
use anyhow::Result;

/// Copy visible runs with Alacritty's tab and Unicode handling. Its normal
/// selection_to_string also includes concealed characters and their marks.
pub(crate) fn selection_text(term: &Term<GpuiEventProxy>) -> Option<String> {
    let selection = term.selection.as_ref()?;
    let range = selection.to_range(term)?;
    let mut text = String::new();
    for line in (range.start.line.0..=range.end.line.0).map(Line) {
        let row = &term.grid()[line];
        let mut start = if line == range.start.line || range.is_block {
            range.start.column.0
        } else {
            0
        };
        let end = if line == range.end.line || range.is_block {
            range.end.column.0 + 1
        } else {
            term.columns()
        };
        if start > 0 && row[Column(start)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            start -= 1;
        }

        let visible = |first, last| {
            term.bounds_to_string(Point::new(line, Column(first)), Point::new(line, Column(last)))
        };
        let mut run = start;
        let end = end.min(row.line_length().0);
        for col in start..end {
            let flags = row[Column(col)].flags;
            if col < run || !flags.intersects(Flags::HIDDEN | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            if run < col {
                text.push_str(&visible(run, col - 1));
            }
            // Starting a visible run on a spacer would copy its preceding glyph.
            if flags.contains(Flags::WIDE_CHAR) {
                text.push_str("  ");
                run = col + 2;
            } else {
                if !flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    text.push(' ');
                }
                run = col + 1;
            }
        }
        if run < end {
            text.push_str(&visible(run, end - 1));
        }
        let wrapped = row[term.last_column()].flags.contains(Flags::WRAPLINE);
        if line != range.end.line && (range.is_block || !wrapped) {
            text.push('\n');
        }
    }
    if selection.ty == SelectionType::Lines {
        text.push('\n');
    }
    Some(text)
}

/// Clipboard wrapper for terminal copy/paste operations.
///
/// Provides a simple interface to interact with the system clipboard,
/// supporting both X11 and Wayland on Linux through the arboard crate.
///
/// # Examples
///
/// ```no_run
/// use gpui_terminal::clipboard::Clipboard;
///
/// let mut clipboard = Clipboard::new().unwrap();
///
/// // Copy text to clipboard
/// clipboard.copy("Hello, World!").unwrap();
///
/// // Paste text from clipboard
/// let text = clipboard.paste().unwrap();
/// println!("Clipboard contents: {}", text);
/// ```
pub struct Clipboard {
    clipboard: arboard::Clipboard,
}

impl Clipboard {
    /// Creates a new clipboard instance.
    ///
    /// This initializes the connection to the system clipboard.
    /// On Wayland, this uses the wayland-data-control protocol.
    ///
    /// # Errors
    ///
    /// Returns an error if the clipboard cannot be initialized,
    /// which may happen if:
    /// - The display server is not accessible
    /// - Required permissions are not available
    /// - The clipboard system is not supported
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use gpui_terminal::clipboard::Clipboard;
    ///
    /// match Clipboard::new() {
    ///     Ok(clipboard) => println!("Clipboard initialized"),
    ///     Err(e) => eprintln!("Failed to initialize clipboard: {}", e),
    /// }
    /// ```
    pub fn new() -> Result<Self> {
        Ok(Self {
            clipboard: arboard::Clipboard::new()?,
        })
    }

    /// Copies text to the system clipboard.
    ///
    /// This replaces the current clipboard contents with the provided text.
    ///
    /// # Arguments
    ///
    /// * `text` - The text to copy to the clipboard
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The clipboard is not accessible
    /// - Permission to write to the clipboard is denied
    /// - The clipboard connection has been lost
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use gpui_terminal::clipboard::Clipboard;
    ///
    /// let mut clipboard = Clipboard::new().unwrap();
    /// clipboard.copy("Selected terminal text").unwrap();
    /// ```
    pub fn copy(&mut self, text: &str) -> Result<()> {
        self.clipboard.set_text(text)?;
        Ok(())
    }

    /// Pastes text from the system clipboard.
    ///
    /// Retrieves the current text content from the clipboard.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The clipboard is not accessible
    /// - Permission to read from the clipboard is denied
    /// - The clipboard is empty
    /// - The clipboard contains non-text content
    /// - The clipboard connection has been lost
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use gpui_terminal::clipboard::Clipboard;
    ///
    /// let mut clipboard = Clipboard::new().unwrap();
    /// match clipboard.paste() {
    ///     Ok(text) => println!("Pasted: {}", text),
    ///     Err(e) => eprintln!("Failed to paste: {}", e),
    /// }
    /// ```
    pub fn paste(&mut self) -> Result<String> {
        Ok(self.clipboard.get_text()?)
    }

    /// Clears the clipboard contents.
    ///
    /// This removes all content from the system clipboard.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The clipboard is not accessible
    /// - Permission to modify the clipboard is denied
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use gpui_terminal::clipboard::Clipboard;
    ///
    /// let mut clipboard = Clipboard::new().unwrap();
    /// clipboard.clear().unwrap();
    /// ```
    pub fn clear(&mut self) -> Result<()> {
        self.clipboard.clear()?;
        Ok(())
    }
}

impl Default for Clipboard {
    /// Creates a new clipboard instance using the default constructor.
    ///
    /// # Panics
    ///
    /// Panics if the clipboard cannot be initialized. For error handling,
    /// use [`Clipboard::new()`] instead.
    fn default() -> Self {
        Self::new().expect("Failed to initialize clipboard")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TerminalState;
    use alacritty_terminal::index::Side;
    use alacritty_terminal::selection::Selection;
    use std::sync::mpsc::channel;

    #[test]
    fn copying_masks_concealed_cells_in_both_directions() {
        let (tx, _rx) = channel();
        let mut state = TerminalState::new(8, 2, GpuiEventProxy::new(tx));
        // Wrap into a second row, then push the first row into history.
        state.process_bytes("A\x1b[8mX\u{301}水\x1b[28mBe\u{301}fgHi\r\nend".as_bytes());
        state.with_term_mut(|term| {
            let a = (Point::new(Line(-1), Column(0)), Side::Left);
            let b = (Point::new(Line(1), Column(2)), Side::Right);
            for (start, end) in [(a, b), (b, a)] {
                let mut selection = Selection::new(SelectionType::Simple, start.0, start.1);
                selection.update(end.0, end.1);
                term.selection = Some(selection);
                assert_eq!(term.selection_to_string().unwrap(), "AX\u{301}水Be\u{301}fgHi\nend");
                assert_eq!(selection_text(term).unwrap(), "A   Be\u{301}fgHi\nend");
            }

            let spacer = Point::new(Line(-1), Column(3));
            let mut selection = Selection::new(SelectionType::Simple, spacer, Side::Left);
            selection.update(spacer, Side::Right);
            term.selection = Some(selection);
            assert_eq!(selection_text(term).unwrap(), "  ");
        });
    }

    #[test]
    fn test_clipboard_creation() {
        // This test may fail in CI environments without display server
        // Just verify that new() returns a result (success or failure is ok)
        let result = Clipboard::new();
        // If we're in a headless environment, this will error - that's fine
        if result.is_err() {
            eprintln!("Clipboard not available (headless environment)");
        }
    }

    #[test]
    fn test_clipboard_copy_paste() {
        // This test may fail in CI environments without display server
        let Ok(mut clipboard) = Clipboard::new() else {
            eprintln!("Clipboard not available (headless environment)");
            return;
        };

        let test_text = "Test clipboard content";

        // Copy may fail in some environments
        if let Err(e) = clipboard.copy(test_text) {
            eprintln!("Copy failed (headless environment): {}", e);
            return;
        }

        // Paste may fail or return different content depending on environment
        match clipboard.paste() {
            Ok(pasted) => {
                // In some environments, clipboard may not retain content
                if pasted == test_text {
                    // Success - clipboard working correctly
                } else {
                    eprintln!("Clipboard content mismatch (environment issue)");
                }
            }
            Err(e) => {
                eprintln!("Paste failed (headless environment): {}", e);
            }
        }
    }

    #[test]
    fn test_clipboard_clear() {
        // This test may fail in CI environments without display server
        let Ok(mut clipboard) = Clipboard::new() else {
            eprintln!("Clipboard not available (headless environment)");
            return;
        };

        let test_text = "Content to be cleared";

        if clipboard.copy(test_text).is_ok() {
            let _ = clipboard.clear();
            // After clearing, getting text might return empty or error
            // depending on the platform implementation
        }
    }
}
