//! Output from a program must never leave a terminal that panics when it is
//! painted, copied from or clicked. These tests replay program output,
//! resizes, wheel scrolls and mouse selections, then run every grid read the
//! view performs between packets.
//!
//! `GRID_FUZZ_CASES` sets the number of random sessions (default 2000).

use crate::colors::ColorPalette;
use crate::event::GpuiEventProxy;
use crate::render::{TerminalRenderer, display_cell};
use crate::terminal::TerminalState;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::{Config, Term};
use gpui::px;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::channel;

#[derive(Clone, Debug)]
enum Step {
    Output(&'static str),
    Wheel(i32),
    Resize(usize, usize),
    // A drag between two cells, given as offsets that wrap around the
    // viewport so the step stays valid after a resize or minimization.
    Select(u8, (u8, u8), (u8, u8), bool),
    Unselect,
}
use Step::*;

const TYPES: [SelectionType; 3] =
    [SelectionType::Simple, SelectionType::Semantic, SelectionType::Lines];

fn viewport_point(term: &Term<GpuiEventProxy>, at: (u8, u8)) -> Point {
    let row = at.0 as usize % term.screen_lines();
    let col = at.1 as usize % term.columns();
    Point::new(Line(row as i32 - term.grid().display_offset() as i32), Column(col))
}

/// Read every cell the renderer reads, in the same way.
fn paint_reads(term: &Term<GpuiEventProxy>, renderer: &TerminalRenderer) {
    let grid = term.grid();
    assert!(
        grid.display_offset() <= grid.history_size(),
        "scrolled {} lines into {} lines of history",
        grid.display_offset(),
        grid.history_size(),
    );
    let content = term.renderable_content();
    for row in 0..grid.screen_lines() {
        let line = Line(row as i32 - content.display_offset as i32);
        let cells: Vec<_> = (0..grid.columns())
            .map(|col| {
                let point = Point::new(line, Column(col));
                (col, display_cell(grid[point].clone(), point, &content, None))
            })
            .collect();
        let _ = renderer.layout_row(row, cells.into_iter(), content.colors);
    }
    let _ = &grid[content.cursor.point];
}

fn exercise(state: &TerminalState, renderer: &TerminalRenderer) {
    // The state as the program and the user left it.
    state.with_term(|term| {
        paint_reads(term, renderer);
        let _ = crate::clipboard::selection_text(term);
        for row in 0..term.screen_lines() {
            for col in 0..term.columns() {
                let _ = crate::link::at(term, Point::new(Line(row as i32), Column(col)));
            }
        }
    });
    // A click, a double click and a triple click on every visible cell.
    state.with_term_mut(|term| {
        let kept = term.selection.take();
        let offset = term.grid().display_offset() as i32;
        for row in 0..term.screen_lines() {
            for col in 0..term.columns() {
                let point = Point::new(Line(row as i32 - offset), Column(col));
                for ty in TYPES {
                    let mut selection = Selection::new(ty, point, Side::Left);
                    selection.update(point, Side::Right);
                    term.selection = Some(selection);
                    let _ = crate::clipboard::selection_text(term);
                    let _ = term.renderable_content().selection;
                }
            }
        }
        term.selection = kept;
    });
}

fn replay(cols: usize, rows: usize, steps: &[Step]) -> Result<(), String> {
    catch_unwind(AssertUnwindSafe(|| {
        let (tx, _rx) = channel();
        let mut state = TerminalState::with_config(cols, rows, GpuiEventProxy::new(tx),
            Config { scrolling_history: 8, ..Default::default() });
        let renderer = TerminalRenderer::new("x".into(), px(14.), 1.0, ColorPalette::default());
        for step in steps {
            match step {
                Output(text) => state.process_bytes(text.as_bytes()),
                Wheel(lines) => state.with_term_mut(|term| term.scroll_display(Scroll::Delta(*lines))),
                Resize(cols, rows) => state.resize(*cols, *rows),
                Select(ty, from, to, reverse) => state.with_term_mut(|term| {
                    let (a, b) = (viewport_point(term, *from), viewport_point(term, *to));
                    let (first, last) = if *reverse {
                        (Side::Right, Side::Left)
                    } else {
                        (Side::Left, Side::Right)
                    };
                    let mut selection = Selection::new(TYPES[*ty as usize % 3], a, first);
                    selection.update(b, last);
                    term.selection = Some(selection);
                }),
                Unselect => state.with_term_mut(|term| term.selection = None),
            }
            exercise(&state, &renderer);
        }
    }))
    .map_err(|panic| {
        let text = panic.downcast_ref::<String>().cloned();
        text.or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()
    })
}

// A passing run proves nothing unless the harness can see a crash: without
// the repairs, Alacritty 0.25.1 panics on this sequence.
#[test]
fn an_unrepaired_terminal_panics_in_the_harness() {
    use alacritty_terminal::vte::ansi::Processor;

    let renderer = TerminalRenderer::new("x".into(), px(14.), 1.0, ColorPalette::default());
    let result = catch_unwind(AssertUnwindSafe(|| {
        let (tx, _rx) = channel();
        let size = crate::terminal::TermDimensions::new(12, 4);
        let mut term = Term::new(Config::default(), &size, GpuiEventProxy::new(tx));
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, "水\r\x1b[P".as_bytes());
        // Without overflow checks the cursor column wraps to usize::MAX.
        // The failure then occurs when painting reads the cursor cell.
        paint_reads(&term, &renderer);
    }));
    assert!(result.is_err(), "the control did not panic, so the harness cannot see crashes");
}

#[test]
fn known_sequences_can_be_painted() {
    let cases = [
        // Deleting one cell of a wide character leaves its spacer in column 0.
        ("half a wide character", vec![Output("水\r\x1b[P")]),
        // Scrolling a region adds no history but still moves the scrolled view.
        ("deleted line while scrolled up", vec![
            Output("1\r\n2\r\n3\r\n4\r\n5\r\n6"), Wheel(100), Output("\x1b[2;1H\x1b[M"),
        ]),
    ];
    // The same steps with a whole character and without scrolling are fine.
    replay(12, 4, &[Output("水\r\x1b[2P")]).unwrap();
    replay(12, 4, &[Output("1\r\n2\r\n3\r\n4\r\n5\r\n6\x1b[2;1H\x1b[M")]).unwrap();

    let failures: Vec<_> = cases.iter()
        .filter_map(|(name, steps)| Some(format!("{name}: {}", replay(12, 4, steps).err()?)))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn random_sessions_survive_every_view_read() {
    const OUTPUT: &[&str] = &[
        "水", "水", "a", "ab", "e\u{301}", "\r", "\n", "\x08", "\t", "\x1b[H", "\x1b[P", "\x1b[3P",
        "\x1b[@", "\x1b[X", "\x1b[K", "\x1b[M", "\x1b[L", "\x1b[S", "\x1b[T", "\x1bM", "\x1b[2J",
        "\x1b[3J", "\x1b[2;4r", "\x1b[r", "\x1b[4h", "\x1b[4l", "\x1b[?7l", "\x1b[?7h",
        "\x1b[?1049h", "\x1b[?1049l", "\x1bc",
        // Styles the copy and link paths branch on, brackets for the
        // double-click bracket search, cursor moves and short link targets.
        "\x1b[8m", "\x1b[7m", "\x1b[0m", "(", ")", "[", "]", " ", ":", "/", "x.rs:1:2",
        "http://a", "\x1b[C", "\x1b[D", "\x1b[A", "\x1b[B", "\x1b[2;2H", "\x1b[?25l", "\x1b[?25h",
        "\x1b[1J", "\x1b[J", "\x1b[2K", "\x1b[1K", "\x1b[2 q", "\x1b[6 q",
    ];
    // A fixed seed replays the same sessions on every run.
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = |limit: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as usize
    };
    let cases: usize = std::env::var("GRID_FUZZ_CASES").ok().and_then(|n| n.parse().ok()).unwrap_or(2000);
    for case in 0..cases {
        let (cols, rows) = (2 + below(6), 1 + below(6));
        let mut steps: Vec<_> = (0..30).map(|_| match below(14) {
            0 | 1 => Resize(2 + below(7), 1 + below(6)),
            2 => Wheel(below(21) as i32 - 8),
            3 | 4 => Select(below(3) as u8, (below(6) as u8, below(8) as u8),
                (below(6) as u8, below(8) as u8), below(2) == 0),
            5 if below(3) == 0 => Unselect,
            _ => Output(OUTPUT[below(OUTPUT.len())]),
        }).collect();
        if replay(cols, rows, &steps).is_ok() {
            continue;
        }
        // Drop every step the failure does not need.
        let mut index = 0;
        while index < steps.len() {
            let mut shorter = steps.clone();
            shorter.remove(index);
            if replay(cols, rows, &shorter).is_err() {
                steps = shorter;
                index = 0;
            } else {
                index += 1;
            }
        }
        let error = replay(cols, rows, &steps).unwrap_err();
        panic!("case {case} on a {cols}x{rows} grid: {steps:?}\n{error}");
    }
}
