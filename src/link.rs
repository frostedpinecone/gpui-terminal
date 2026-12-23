//! Resolve the visible text at a cell only on a deliberate click.

use crate::GpuiEventProxy;
use alacritty_terminal::index::{Boundary, Point};
use alacritty_terminal::term::{Term, cell::Flags};
use std::path::PathBuf;

/// A Ctrl+click on text in a terminal. Subscribe to this event on the view.
/// The widget never opens a destination. Hosts must resolve untrusted paths
/// against a known directory and decide which files they allow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalLink {
    /// An HTTP or HTTPS address from the displayed text.
    Url(url::Url),
    /// A file name with optional one-based diagnostic coordinates.
    File {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
}

fn boundary(c: char) -> bool {
    c.is_whitespace()
        || matches!(c, '<' | '>' | '"' | '\'' | '`')
        || crate::box_drawing::is_box_drawing_char(c)
}

// Don't let a single click scan an entire scrollback of wrapped output.
const MAX_CELLS: usize = 4096;
const MAX_BYTES: usize = MAX_CELLS * 4;

pub(crate) fn at(term: &Term<GpuiEventProxy>, mut hit: Point) -> Option<TerminalLink> {
    let grid = term.grid();
    hit.line.0 -= grid.display_offset() as i32;
    if grid[hit].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        return None;
    }
    if grid[hit].flags.contains(Flags::WIDE_CHAR_SPACER) {
        hit = hit.sub(term, Boundary::Grid, 1);
    }
    let mut point = hit;
    for _ in 0..MAX_CELLS {
        let prev = point.sub(term, Boundary::Grid, 1);
        let cell = &grid[prev];
        if prev == point || (prev.line != point.line && !cell.flags.contains(Flags::WRAPLINE)) {
            break;
        }
        if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            && boundary(cell.c)
        {
            break;
        }
        point = prev;
    }

    let mut text = String::new();
    let mut clicked = None;
    for _ in 0..MAX_CELLS {
        let cell = &grid[point];
        if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            if boundary(cell.c) {
                return parse(&text, clicked?);
            }
            // Never use concealed characters or a different OSC 8 destination.
            if cell.flags.contains(Flags::HIDDEN) {
                return None;
            }
            if point == hit {
                clicked = Some(text.len());
            }
            text.push(cell.c);
            if let Some(marks) = cell.zerowidth() {
                for mark in marks {
                    if text.len() >= MAX_BYTES {
                        return None;
                    }
                    text.push(*mark);
                }
            }
            if text.len() > MAX_BYTES {
                return None;
            }
        }
        let next = point.add(term, Boundary::Grid, 1);
        if next == point || (next.line != point.line && !cell.flags.contains(Flags::WRAPLINE)) {
            return parse(&text, clicked?);
        }
        point = next;
    }
    None
}

fn parse(text: &str, clicked: usize) -> Option<TerminalLink> {
    let token = text.trim_start_matches(['(', '[', '{']);
    let start = text.len() - token.len();
    let mut token = token;
    loop {
        let before = token;
        token = token.trim_end_matches([',', ';', '.', ':', '!', '?']);
        // Preserve balanced parentheses in URLs and brackets in IPv6 hosts.
        for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
            if token.ends_with(close) && token.matches(close).count() > token.matches(open).count() {
                token = token.strip_suffix(close)?;
            }
        }
        if token == before {
            break;
        }
    }
    if !(start..start + token.len()).contains(&clicked)
        || token.contains(['\\', '\u{200b}', '\u{feff}'])
        || token.chars().any(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return None;
    }

    if let Some((scheme, rest)) = token.split_once("://") {
        if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            || rest.starts_with('/')
        {
            return None;
        }
        let url = url::Url::parse(token).ok()?;
        if !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        return Some(TerminalLink::Url(url));
    }

    let mut parts = token.split(':');
    let path = parts.next()?;
    if path.is_empty() || path.starts_with("//") {
        return None;
    }
    let coordinate = |n: &str| n.parse::<std::num::NonZeroU32>().ok().map(|n| n.get());
    let is_numeric = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let mut end = path.len();
    let mut line = None;
    let mut column = None;
    if let Some(first) = parts.next() {
        line = Some(coordinate(first)?);
        end += 1 + first.len();
        if let Some(second) = parts.next() {
            if let Some(col) = coordinate(second) {
                column = Some(col);
                end += 1 + second.len();
                if let Some(third) = parts.next()
                    && (third.is_empty() || is_numeric(third))
                {
                    return None;
                }
            } else if is_numeric(second) {
                return None;
            }
        }
    }
    if !(start..start + end).contains(&clicked) {
        return None;
    }
    Some(TerminalLink::File { path: path.into(), line, column })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TerminalState;
    use alacritty_terminal::grid::Scroll;
    use alacritty_terminal::index::{Column, Line};
    use std::sync::mpsc;

    #[test]
    fn links_follow_soft_wraps_into_history_and_keep_unicode_cells() {
        let (tx, _rx) = mpsc::channel();
        let mut state = TerminalState::new(12, 3, GpuiEventProxy::new(tx));
        state.process_bytes("→ (https://example.org/a_(b)?x=1).\r\n".as_bytes());
        state.process_bytes("src/水e\u{301}.rs:12:3\r\nmore\r\n".as_bytes());
        state.with_term_mut(|term| {
            term.scroll_display(Scroll::Top);
            let url = TerminalLink::Url("https://example.org/a_(b)?x=1".parse().unwrap());
            for (row, col) in [(0, 3), (1, 0), (2, 1)] {
                assert_eq!(at(term, Point::new(Line(row), Column(col))), Some(url.clone()));
            }
            assert_eq!(at(term, Point::new(Line(0), Column(2))), None);
            term.scroll_display(Scroll::Delta(-3));
            for col in [4, 5, 6] {
                assert_eq!(at(term, Point::new(Line(0), Column(col))), Some(TerminalLink::File {
                    path: "src/水e\u{301}.rs".into(), line: Some(12), column: Some(3),
                }));
            }
        });
    }

    #[test]
    fn only_visible_supported_targets_are_clickable() {
        let (tx, _rx) = mpsc::channel();
        let mut state = TerminalState::new(40, 4, GpuiEventProxy::new(tx));
        state.process_bytes(b"src/lib.rs:7: error\r\nhttps://exa\x1b[8mm\x1b[0mple.org\r\n");
        state.process_bytes(b"\x1b]8;;https://other.invalid\x07http://[::1]:8080/x\x1b]8;;\x07");
        state.with_term(|term| {
            let click = |row, col| at(term, Point::new(Line(row), Column(col)));
            assert_eq!(click(0, 11), Some(TerminalLink::File {
                path: "src/lib.rs".into(), line: Some(7), column: None,
            }));
            assert_eq!(click(0, 12), None);
            assert_eq!(click(1, 1), None);
            assert_eq!(click(2, 2), Some(TerminalLink::Url("http://[::1]:8080/x".parse().unwrap())));
        });
        for text in ["file:///etc/hosts", "ftp://host", "mailto:a@b", "javascript:alert(1)",
                     "https:///empty", "https://a@b", "a:0", "a:1:0", "a:4294967296",
                     "a:1:2:3", "https://a/\u{202e}b"] {
            assert_eq!(parse(text, 0), None, "{text}");
        }
        assert_eq!(parse("./Cargo.toml", 2), Some(TerminalLink::File {
            path: "./Cargo.toml".into(), line: None, column: None,
        }));
    }

    #[test]
    fn grep_results_box_drawing_and_nested_brackets() {
        let (tx, _rx) = mpsc::channel();
        let mut state = TerminalState::new(40, 4, GpuiEventProxy::new(tx));
        state.process_bytes(
            "src/main.rs:61:fn main() {\r\nsrc/main.rs:61:    let app\r\n│src/main.rs:61│\r\n│src/main.rs│".as_bytes(),
        );
        state.with_term(|term| {
            let click = |row, col| at(term, Point::new(Line(row), Column(col)));
            let line61 = Some(TerminalLink::File {
                path: "src/main.rs".into(),
                line: Some(61),
                column: None,
            });
            // Grep match with no space after colon: clickable on path/line, not on code text.
            assert_eq!(click(0, 0), line61);
            assert_eq!(click(0, 13), line61);
            assert_eq!(click(0, 14), None);
            assert_eq!(click(0, 15), None);
            // Indented grep match.
            assert_eq!(click(1, 4), line61);
            // Paths bounded by box-drawing bars.
            assert_eq!(click(2, 0), None);
            assert_eq!(click(2, 1), line61);
            assert_eq!(click(2, 15), None);
            assert_eq!(click(3, 0), None);
            assert_eq!(click(3, 1), Some(TerminalLink::File {
                path: "src/main.rs".into(),
                line: None,
                column: None,
            }));
            assert_eq!(click(3, 12), None);
        });

        assert_eq!(
            parse("src/main.rs:61:4:fn", 0),
            Some(TerminalLink::File {
                path: "src/main.rs".into(),
                line: Some(61),
                column: Some(4),
            }),
        );
        assert_eq!(parse("src/main.rs:61:4:fn", 17), None);
        assert_eq!(parse("a:1:2:3", 0), None);
        assert_eq!(parse("a:0:text", 0), None);
        assert_eq!(parse("a:4294967296:text", 0), None);

        let url = Some(TerminalLink::Url("https://example.org".parse().unwrap()));
        assert_eq!(parse("[(https://example.org)]", 2), url);
        assert_eq!(parse("((https://example.org))", 2), url);
        assert_eq!(parse("(https://example.org,)", 1), url);
    }
}
