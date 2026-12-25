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
    /// The view joins relative paths to the OSC 7 directory reported for
    /// the clicked text, if available. Validate the resulting path before use.
    File {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
}

/// A host's own link recognizer, set with
/// [`TerminalView::with_link_matcher`](crate::TerminalView::with_link_matcher).
///
/// It receives the clicked line as displayed and the byte offset of the
/// clicked character in it. Soft-wrapped rows are joined, concealed cells and
/// tabs are spaces, and a very long line is cut a few thousand cells to
/// either side of the click. Return `None` to let the widget's parser decide.
pub type LinkMatcher = Box<dyn Fn(&str, usize) -> Option<TerminalLink>>;

fn boundary(c: char) -> bool {
    c.is_whitespace()
        || matches!(c, '<' | '>' | '"' | '\'' | '`')
        || crate::box_drawing::is_box_drawing_char(c)
}

// Don't let a single click scan an entire scrollback of wrapped output.
const MAX_CELLS: usize = 4096;
const MAX_BYTES: usize = MAX_CELLS * 4;

// Stands for a concealed character. NUL itself never reaches the grid.
const CONCEALED: char = '\0';

/// The displayed line around a clicked cell.
pub(crate) struct Clicked {
    // The actual text cell, including the scroll offset and wide glyphs.
    pub hit: Point,
    // A concealed character is CONCEALED, or a space where it would have
    // ended a token anyway.
    text: String,
    offset: usize,
    // The line continues beyond the collected window on that side.
    cut_start: bool,
    cut_end: bool,
}

pub(crate) fn clicked(term: &Term<GpuiEventProxy>, mut hit: Point) -> Option<Clicked> {
    let grid = term.grid();
    hit.line.0 -= grid.display_offset() as i32;
    if grid[hit].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        return None;
    }
    if grid[hit].flags.contains(Flags::WIDE_CHAR_SPACER) {
        hit = hit.sub(term, Boundary::Grid, 1);
    }
    let mut point = hit;
    let mut cut_start = true;
    for _ in 0..MAX_CELLS {
        let prev = point.sub(term, Boundary::Grid, 1);
        if prev == point || (prev.line != point.line && !grid[prev].flags.contains(Flags::WRAPLINE)) {
            cut_start = false;
            break;
        }
        point = prev;
    }

    let mut text = String::new();
    let mut offset = None;
    let mut after = 0;
    let mut cut_end = false;
    loop {
        let cell = &grid[point];
        if !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            if point == hit {
                offset = Some(text.len());
            }
            let c = if cell.c == '\t' { ' ' } else { cell.c };
            // Never use concealed characters or a different OSC 8 destination.
            if !cell.flags.contains(Flags::HIDDEN) {
                text.push(c);
                text.extend(cell.zerowidth().into_iter().flatten());
            } else if boundary(c) {
                text.push(' ');
            } else {
                text.push(CONCEALED);
            }
        }
        let next = point.add(term, Boundary::Grid, 1);
        if next == point || (next.line != point.line && !cell.flags.contains(Flags::WRAPLINE)) {
            break;
        }
        after += usize::from(offset.is_some());
        if after >= MAX_CELLS || text.len() > 2 * MAX_BYTES {
            cut_end = true;
            break;
        }
        point = next;
    }
    let offset = offset?;
    text.truncate(text.trim_end().len());
    (offset < text.len()).then_some(Clicked { hit, text, offset, cut_start, cut_end })
}

impl Clicked {
    /// The matcher's answer, or the built-in parser's when it has none.
    pub(crate) fn resolve(&self, matcher: Option<&LinkMatcher>) -> Option<TerminalLink> {
        matcher
            .and_then(|matcher| matcher(&self.text.replace(CONCEALED, " "), self.offset))
            .or_else(|| self.link())
    }

    fn link(&self) -> Option<TerminalLink> {
        if let Some(frame) = self.python_frame() {
            return Some(frame);
        }
        let (before, rest) = self.text.split_at(self.offset);
        let start = before
            .char_indices()
            .rfind(|&(_, c)| boundary(c))
            .map_or(0, |(at, c)| at + c.len_utf8());
        let end = rest.find(boundary).map_or(self.text.len(), |at| self.offset + at);
        // Part of the token may lie outside the window.
        if (start == 0 && self.cut_start) || (end == self.text.len() && self.cut_end) {
            return None;
        }
        parse(&self.text[start..end], self.offset - start)
    }

    // `File "path", line N` as Python tracebacks print it. The path can
    // contain spaces, so the quotes delimit it.
    fn python_frame(&self) -> Option<TerminalLink> {
        let (before, rest) = self.text.split_at(self.offset);
        let open = before.rfind('"')?;
        let close = rest.find('"').filter(|&at| at > 0)?;
        let path = &self.text[open + 1..self.offset + close];
        let line = rest[close..].strip_prefix("\", line ")?;
        let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if !before[..open].ends_with("File ") || path.starts_with("//") || !plain(path) {
            return None;
        }
        Some(TerminalLink::File {
            path: path.into(),
            line: Some(coordinate(&line[..digits])?),
            column: None,
        })
    }
}

#[cfg(test)]
pub(crate) fn at(term: &Term<GpuiEventProxy>, hit: Point) -> Option<TerminalLink> {
    clicked(term, hit)?.link()
}

// No concealed character, Windows separator, zero-width character or
// direction override: each can make a target differ from what is displayed.
fn plain(text: &str) -> bool {
    !text.contains(['\\', CONCEALED, '\u{200b}', '\u{feff}'])
        && !text.chars().any(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

fn coordinate(text: &str) -> Option<u32> {
    text.parse::<std::num::NonZeroU32>().ok().map(|n| n.get())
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
    if !(start..start + token.len()).contains(&clicked) || !plain(token) {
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

    // `path(line)` and `path(line,column)` as TypeScript and MSBuild print
    // them, and MSBuild's four-number range.
    if let Some((path, numbers)) = token.rsplit_once('(')
        && let Some(numbers) = numbers.strip_suffix(')')
        && !path.is_empty()
        && !path.starts_with("//")
        && !path.contains(':')
    {
        let numbers: Vec<_> = numbers.split(',').map(coordinate).collect();
        if matches!(numbers.len(), 1 | 2 | 4) && numbers.iter().all(Option::is_some) {
            return Some(TerminalLink::File {
                path: path.into(),
                line: numbers[0],
                column: numbers.get(1).copied().flatten(),
            });
        }
    }

    let mut parts = token.split(':');
    let path = parts.next()?;
    if path.is_empty() || path.starts_with("//") {
        return None;
    }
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

    fn terminal(cols: usize, rows: usize, output: &str) -> TerminalState {
        let (tx, _rx) = mpsc::channel();
        let mut state = TerminalState::new(cols, rows, GpuiEventProxy::new(tx));
        state.process_bytes(output.as_bytes());
        state
    }

    #[test]
    fn diagnostic_formats_give_path_line_and_column() {
        let file = |path: &str, line, column| Some(TerminalLink::File { path: path.into(), line, column });
        // One printed line, the text to click in it, and the expected target.
        let cases = [
            ("  --> src/main.rs:3:5", "main.rs", file("src/main.rs", Some(3), Some(5))),
            ("src/x.c:12:5: error: expected ';'", "x.c", file("src/x.c", Some(12), Some(5))),
            ("    /home/u/main.go:12 +0x1d", "main.go", file("/home/u/main.go", Some(12), None)),
            ("    at run (/srv/app/index.js:10:5)", "index.js", file("/srv/app/index.js", Some(10), Some(5))),
            ("tests/test_a.py:12: AssertionError", "test_a.py", file("tests/test_a.py", Some(12), None)),
            ("src/app.ts(12,5): error TS1005: ';' expected.", "app.ts", file("src/app.ts", Some(12), Some(5))),
            ("src/app.ts(12,5): error TS1005: ';' expected.", "12,5", file("src/app.ts", Some(12), Some(5))),
            ("Program.cs(7): warning CS0168", "Program", file("Program.cs", Some(7), None)),
            ("Program.cs(12,5,12,9): error CS1002", "Program", file("Program.cs", Some(12), Some(5))),
            ("  File \"/app/my code/x.py\", line 12, in main", "x.py", file("/app/my code/x.py", Some(12), None)),
            ("  File \"/app/my code/x.py\", line 12, in main", "my", file("/app/my code/x.py", Some(12), None)),
            // Not a Python frame: no line number, no `File`, a concealed or reversed path.
            ("  File \"/app/x.py\", line 0, in main", "x.py", file("/app/x.py", None, None)),
            ("  Found \"/app/x.py\", line 12", "x.py", file("/app/x.py", None, None)),
            ("  File \"/app/\x1b[8mx\x1b[28m.py\", line 12", "/app", None),
            ("  File \"/app/\u{202e}x.py\", line 12", "/app", None),
            ("  File \"/app/x.py\", line 12", "File", file("File", None, None)),
            ("  File \"//host/x.py\", line 12", "host", None),
            // A concealed blank still ends a name, as a visible one does.
            ("src/a.rs\x1b[8m \x1b[28msrc/b.rs", "a.rs", file("src/a.rs", None, None)),
            // A Java frame names a class, not a path. Hosts match it themselves.
            ("    at com.foo.Bar.method(Bar.java:42)", "Bar.java", None),
        ];
        for (output, target, expected) in cases {
            let state = terminal(80, 2, output);
            state.with_term(|term| {
                let shown = term.bounds_to_string(Point::new(Line(0), Column(0)), Point::new(Line(0), Column(79)));
                let column = shown.find(target).unwrap();
                assert!(shown[..column].is_ascii(), "{output}");
                assert_eq!(at(term, Point::new(Line(0), Column(column + 1))), expected, "{target} in {output}");
            });
        }
        // The quotes around a Python path are not part of it.
        let state = terminal(80, 2, "  File \"/app/x.py\", line 12");
        state.with_term(|term| {
            for column in [7, 17] {
                assert_eq!(term.grid()[Point::new(Line(0), Column(column))].c, '"');
                assert_eq!(at(term, Point::new(Line(0), Column(column))), None);
            }
        });
        // Parentheses that hold no location stay part of the name.
        for text in ["main()", "f(0)", "f(1,2,3)", "f(x)", "f(1,x)"] {
            assert_eq!(parse(text, 0), file(text, None, None), "{text}");
        }
        assert_eq!(parse("a:1(2)", 0), None);
        assert_eq!(parse("//host/x(2)", 2), None);
    }

    #[test]
    fn a_host_matcher_runs_first_and_sees_the_line_as_displayed() {
        use std::cell::RefCell;
        use std::rc::Rc;

        // A Java frame that wraps over three rows and has one concealed
        // letter, then a line the built-in parser understands.
        let state = terminal(16, 4, "\tat com.foo.Bar.me\x1b[8mt\x1b[28mhod(Bar.java:42)\r\nsee src/lib.rs:7");
        let shown = "        at com.foo.Bar.me hod(Bar.java:42)";
        let calls = Rc::new(RefCell::new(Vec::new()));
        let log = calls.clone();
        let java: LinkMatcher = Box::new(move |line, offset| {
            log.borrow_mut().push((line.to_string(), offset));
            let open = line[..offset].rfind('(')?;
            let (file, number) = line[open + 1..].split_once(')')?.0.split_once(':')?;
            file.ends_with(".java").then(|| TerminalLink::File {
                path: format!("src/{file}").into(),
                line: number.parse().ok(),
                column: None,
            })
        });
        let anything: LinkMatcher = Box::new(|_, _| Some(TerminalLink::Url("https://example.org".parse().unwrap())));
        state.with_term(|term| {
            let frame = shown.find("Bar.java").unwrap();
            let click = |index: usize, row: usize| clicked(term, Point::new(Line(row as i32), Column(index % 16))).unwrap();
            assert_eq!(click(frame, frame / 16).resolve(None), None);
            assert_eq!(click(frame, frame / 16).resolve(Some(&java)), Some(TerminalLink::File {
                path: "src/Bar.java".into(), line: Some(42), column: None,
            }));
            // Declined by the matcher: the built-in parser still answers.
            let lib = Some(TerminalLink::File { path: "src/lib.rs".into(), line: Some(7), column: None });
            assert_eq!(click(6, 3).resolve(Some(&java)), lib);
            assert_eq!(click(6, 3).resolve(None), lib);
            assert_eq!(*calls.borrow(), [(shown.to_string(), frame), ("see src/lib.rs:7".to_string(), 6)]);
            // The matcher's answer wins over the built-in one.
            assert!(matches!(click(6, 3).resolve(Some(&anything)), Some(TerminalLink::Url(_))));
        });
    }

    #[test]
    fn long_lines_keep_tokens_whole_or_give_no_link() {
        let url = "https://example.org/x";
        let text = format!("{} {url} {}", "a".repeat(5000), "b".repeat(5000));
        let state = terminal(80, 4, &text);
        state.with_term(|term| {
            let rows = text.len().div_ceil(80) as i32;
            let cell = |index: usize| Point::new(Line(4 - rows + (index / 80) as i32), Column(index % 80));
            let start = text.find(url).unwrap();
            assert_eq!(term.grid()[cell(start)].c, 'h');
            assert_eq!(term.grid()[cell(start - 2)].c, 'a');
            // The window is cut on both sides, but the address lies inside it.
            assert_eq!(at(term, cell(start + 3)), Some(TerminalLink::Url(url.parse().unwrap())));
            // These names begin or end beyond the window.
            assert_eq!(at(term, cell(start - 10)), None);
            assert_eq!(at(term, cell(100)), None);
            assert_eq!(at(term, cell(start + url.len() + 10)), None);
        });
    }
}
