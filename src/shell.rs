//! Shell reports are hints from the program, never permission to open a path.

use crate::{GpuiEventProxy, TerminalEvent};
use alacritty_terminal::index::Line;
use alacritty_terminal::term::cell::{Cell, CellExtra, Flags};
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::Handler;
use percent_encoding::percent_decode_str;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use unicode_width::UnicodeWidthChar;

/// A shell integration boundary reported with OSC 133.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellMarker {
    /// A — start of a prompt.
    Prompt,
    /// B — start of the command being entered.
    Command,
    /// C — start of command output.
    Output,
    /// D — end of the command.
    End,
}

impl ShellMarker {
    fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

fn local_directory(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let (host, encoded) = rest.split_at(slash);
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost")
        && !host.eq_ignore_ascii_case(gethostname::gethostname().to_str()?)
    {
        return None;
    }
    // URL parsers can silently normalize malformed escapes or dot segments.
    // Preserve the reported path for the host's own filesystem checks.
    if encoded.contains(['?', '#', ' ', '\\'])
        || encoded.split('%').skip(1).any(|s| !s.as_bytes().get(..2)
            .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit)))
    {
        return None;
    }
    let path = percent_decode_str(encoded).decode_utf8().ok()?;
    if path.len() > 4096 || path.starts_with("//") || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return None;
    }
    let path = path.as_ref();
    #[cfg(windows)]
    let path = path.strip_prefix('/')?;
    let path = PathBuf::from(path);
    path.is_absolute().then_some(path)
}

#[derive(Clone, Default)]
struct Context {
    directory: Option<Arc<Path>>,
    markers: u8,
}

// Alacritty copies the cursor template's Arc into each printed cell. Keep a
// weak reference to that allocation, so tags follow the cells through scroll,
// partial-region edits and resize reflow without copying the grid or changing
// its text, attributes or OSC 8 links. A weak reference prevents address reuse.
#[derive(Default)]
pub(crate) struct Shell {
    directory: Option<Arc<Path>>,
    template: Option<Weak<CellExtra>>,
    tags: HashMap<usize, (Weak<CellExtra>, Context)>,
    sweep_at: usize,
}

impl Shell {
    pub fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }

    fn context(&self, cell: &Cell) -> Option<&Context> {
        let key = Arc::as_ptr(cell.extra.as_ref()?) as usize;
        self.tags.get(&key).map(|(_, context)| context)
    }

    pub fn directory_at(&self, cell: &Cell) -> Option<&Path> {
        self.context(cell)?.directory.as_deref()
    }

    fn tag(&mut self, cell: &mut Cell, context: Context) -> Weak<CellExtra> {
        if self.tags.len() >= self.sweep_at {
            self.tags.retain(|_, (weak, _)| weak.strong_count() != 0);
            self.sweep_at = (self.tags.len() * 2).max(256);
        }
        let extra = cell.extra.get_or_insert_default();
        // Give this run its own identity without altering other styled cells.
        Arc::make_mut(extra);
        let weak = Arc::downgrade(extra);
        self.tags.insert(weak.as_ptr() as usize, (weak.clone(), context));
        weak
    }

    pub fn report(&mut self, report: &str, term: &mut Term<GpuiEventProxy>, events: &GpuiEventProxy) {
        if let Some(uri) = report.strip_prefix('7') {
            if let Some(path) = local_directory(uri) {
                if self.directory() != Some(&path) {
                    self.directory = Some(Arc::from(path.as_path()));
                    self.template = None;
                }
                events.send(TerminalEvent::CurrentDirectory(path));
            }
            return;
        }
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        let marker = match report {
            "133A" => ShellMarker::Prompt,
            "133B" => ShellMarker::Command,
            "133C" => ShellMarker::Output,
            "133D" => ShellMarker::End,
            _ => return,
        };
        let point = term.grid().cursor.point;
        let cell = &mut term.grid_mut()[point];
        let mut context = self.context(cell).cloned().unwrap_or_default();
        context.markers |= marker.bit();
        self.tag(cell, context);
    }

    pub fn input(&mut self, term: &mut Term<GpuiEventProxy>, c: char) {
        if self.tags.is_empty() && self.directory.is_none() {
            term.input(c);
            return;
        }
        let cursor = &term.grid().cursor;
        let mut point = cursor.point;
        if c.width() == Some(0) {
            // Combining text makes a private copy of the preceding cell's
            // extra attributes. Carry its original directory across the copy.
            if !cursor.input_needs_wrap {
                point.column.0 = point.column.0.saturating_sub(1);
            }
            if term.grid()[point].flags.contains(Flags::WIDE_CHAR_SPACER) {
                point.column.0 = point.column.0.saturating_sub(1);
            }
            let context = self.context(&term.grid()[point]).cloned();
            term.input(c);
            if let Some(context) = context {
                self.tag(&mut term.grid_mut()[point], context);
            }
            return;
        }

        let markers = if cursor.input_needs_wrap {
            0
        } else {
            self.context(&term.grid()[point]).map_or(0, |tag| tag.markers)
        };
        let template = &mut term.grid_mut().cursor.template;
        if markers != 0 {
            // A marker normally arrives just before its first character.
            let saved = template.extra.clone();
            self.tag(template, Context { directory: self.directory.clone(), markers });
            term.input(c);
            term.grid_mut().cursor.template.extra = saved;
            return;
        }
        if self.directory.is_some() && !matches!((&self.template, &template.extra),
            (Some(tag), Some(extra)) if tag.as_ptr() == Arc::as_ptr(extra))
        {
            self.template = Some(self.tag(template, Context {
                directory: self.directory.clone(),
                markers: 0,
            }));
        }
        term.input(c);
    }

    pub fn rows(
        &self,
        term: &Term<GpuiEventProxy>,
        marker: ShellMarker,
        range: std::ops::Range<i32>,
    ) -> impl DoubleEndedIterator<Item = i32> {
        let visible = !self.tags.is_empty() && !term.mode().contains(TermMode::ALT_SCREEN);
        let range = if visible { range } else { 0..0 };
        range.filter(move |&line| term.grid()[Line(line)][..].iter().any(|cell| {
            self.context(cell).is_some_and(|tag| tag.markers & marker.bit() != 0)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TerminalState;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::index::Column;
    use alacritty_terminal::term::Config;
    use std::sync::mpsc::channel;

    #[test]
    fn reports_follow_synchronized_text_at_every_split() {
        let packet = b"\x1b[?2026h\x1b]7;file://LOCALHOST/a%20b/%CE%BB\x1b\\\x1b]133;A;aid=1\x07$\x1b]133;B\x1b\\x\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07";
        for split in 0..=packet.len() {
            let (tx, rx) = channel();
            let mut state = TerminalState::new(8, 4, GpuiEventProxy::new(tx));
            state.process_bytes(&packet[..split]);
            state.process_bytes(&packet[split..]);
            assert!(state.sync_deadline().is_some());
            assert!(state.shell.directory().is_none());
            assert!(rx.try_recv().is_err(), "early event at split {split}");
            if split % 2 == 0 {
                state.process_bytes(b"\x1b[?2026l");
            } else {
                state.finish_sync();
            }
            assert!(matches!(rx.try_recv(), Ok(TerminalEvent::CurrentDirectory(path))
                if path == Path::new("/a b/λ")), "split {split}");
            assert_eq!(state.shell.directory(), Some(Path::new("/a b/λ")));
            state.with_term(|term| {
                assert_eq!(term.grid()[Line(0)][Column(0)].c, '$');
                for (marker, row) in [(ShellMarker::Prompt, 0), (ShellMarker::Command, 0),
                    (ShellMarker::Output, 1), (ShellMarker::End, 2)] {
                    assert_eq!(state.shell.rows(term, marker, 0..4).collect::<Vec<_>>(), [row],
                        "{marker:?} at split {split}");
                }
            });
        }
    }

    #[test]
    fn only_complete_local_reports_change_directory() {
        let (tx, rx) = channel();
        let mut state = TerminalState::new(16, 3, GpuiEventProxy::new(tx));
        let host = gethostname::gethostname();
        let local = format!("\x1b]7;file://{}/a;b%25\x1b", host.to_str().unwrap());
        for byte in local.as_bytes() {
            state.process_bytes(&[*byte]);
        }
        assert!(state.shell.directory().is_none(), "partial ST");
        state.process_bytes(b"\\");
        assert!(matches!(rx.try_recv(), Ok(TerminalEvent::CurrentDirectory(path))
            if path == Path::new("/a;b%")));
        for uri in [
            "https://localhost/a", "file://elsewhere.invalid/a", "file://user@localhost/a",
            "file://localhost:23/a", "file://", "file:relative", "file:////remote/path",
            "file:///%", "file:///%0", "file:///%ZZ", "file:///%FF", "file:///a%00b",
            "file:///a b", "file:///a?b", "file:///a#b", "file:///a\nb",
        ] {
            state.process_bytes(format!("\x1b]7;{uri}\x07").as_bytes());
        }
        state.process_bytes(b"\x1b]7;file:///bad\x18\x1b]7;file:///bad\x1b[0m");
        state.process_bytes(b"\x1b]8;id=gpui-terminal-\x00shell;7file:///bad\x07x\x1b]8;;\x07");
        state.process_bytes(b"\x1b]133;AA\x07\x1b]2;done\x07");
        assert!(matches!(rx.try_recv(), Ok(TerminalEvent::Title(s)) if s == "done"));
        assert_eq!(state.shell.directory(), Some(Path::new("/a;b%")));
        state.with_term(|term| {
            assert_eq!(term.grid()[Line(0)][Column(0)].c, 'x');
            let link = term.grid()[Line(0)][Column(0)].hyperlink().unwrap();
            assert_eq!(link.id(), "gpui-terminal-shell");
            assert_eq!(link.uri(), "7file:///bad");
            assert_eq!(state.shell.rows(term, ShellMarker::Prompt, 0..3).next(), None);
        });
        state.process_bytes(b"\x1bc");
        assert!(state.shell.directory().is_none());
    }

    #[test]
    fn directory_and_markers_follow_reflow_then_expire_with_their_cells() {
        let (tx, _rx) = channel();
        let config = Config { scrolling_history: 3, ..Default::default() };
        let mut state = TerminalState::with_config(16, 2, GpuiEventProxy::new(tx), config);
        state.process_bytes(b"\x1b]7;file:///first\x07\x1b]133;A\x07abcde");
        state.process_bytes("\u{301}\x1b[4mfg\x1b[0mhij\x1b]7;file:///second\x07k".as_bytes());
        state.resize(6, 2);
        state.with_term(|term| {
            let first = term.topmost_line();
            assert_eq!(state.shell.rows(term, ShellMarker::Prompt, first.0..2).next(), Some(first.0));
            for n in 0..11 {
                let cell = &term.grid()[first + (n / 6) as i32][Column(n % 6)];
                assert_eq!(cell.c, (b'a' + n as u8) as char);
                let path = if n < 10 { "/first" } else { "/second" };
                assert_eq!(state.shell.directory_at(cell), Some(Path::new(path)), "cell {n}");
            }
        });
        state.process_bytes(b"\x1b[?1049h\x1b]133;A\x07alt\x1b[?1049l");
        state.with_term(|term| assert_eq!(state.shell.rows(term, ShellMarker::Prompt, term.topmost_line().0..2).count(), 1));
        // Alacritty allocates and rotates up to 1000 spare rows even at
        // this history limit. Run through that storage several times.
        for _ in 0..8192 {
            state.process_bytes(b"\r\n\x1b]133;C\x07new");
        }
        state.with_term(|term| {
            assert_eq!(term.history_size(), 3);
            assert_eq!(state.shell.rows(term, ShellMarker::Output, -3..2).count(), 5);
            assert_eq!(state.shell.rows(term, ShellMarker::Prompt, -3..2).count(), 0);
            assert!(state.shell.tags.len() < 2048, "discarded tags not reclaimed");
        });
    }
}
