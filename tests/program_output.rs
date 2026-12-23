//! Output from a program must never leave a terminal that panics when painted.

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use gpui_terminal::{GpuiEventProxy, TerminalState};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::channel;

#[derive(Clone, Debug)]
enum Step {
    Output(&'static str),
    Wheel(i32),
    Resize(usize, usize),
}
use Step::*;

/// Read every cell the renderer reads, in the same way.
fn visit_visible_cells(state: &TerminalState) {
    state.with_term(|term| {
        let grid = term.grid();
        assert!(
            grid.display_offset() <= grid.history_size(),
            "scrolled {} lines into {} lines of history",
            grid.display_offset(),
            grid.history_size(),
        );
        let content = term.renderable_content();
        for row in 0..grid.screen_lines() as i32 {
            for column in 0..grid.columns() {
                let _ = &grid[Point::new(Line(row - content.display_offset as i32), Column(column))];
            }
        }
        let _ = &grid[content.cursor.point];
    });
}

fn replay(cols: usize, rows: usize, steps: &[Step]) -> Result<(), String> {
    catch_unwind(AssertUnwindSafe(|| {
        let (tx, _rx) = channel();
        let mut state = TerminalState::new(cols, rows, GpuiEventProxy::new(tx));
        for step in steps {
            match step {
                Output(text) => state.process_bytes(text.as_bytes()),
                Wheel(lines) => state.with_term_mut(|term| term.scroll_display(Scroll::Delta(*lines))),
                Resize(cols, rows) => state.resize(*cols, *rows),
            }
            visit_visible_cells(&state);
        }
    }))
    .map_err(|panic| {
        let text = panic.downcast_ref::<String>().cloned();
        text.or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()
    })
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
fn random_sequences_can_be_painted() {
    const OUTPUT: &[&str] = &[
        "水", "水", "a", "ab", "e\u{301}", "\r", "\n", "\x08", "\t", "\x1b[H", "\x1b[P", "\x1b[3P",
        "\x1b[@", "\x1b[X", "\x1b[K", "\x1b[M", "\x1b[L", "\x1b[S", "\x1b[T", "\x1bM", "\x1b[2J",
        "\x1b[3J", "\x1b[2;4r", "\x1b[r", "\x1b[4h", "\x1b[4l", "\x1b[?7l", "\x1b[?7h",
        "\x1b[?1049h", "\x1b[?1049l", "\x1bc",
    ];
    // A fixed seed replays the same sequences on every run.
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = |limit: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as usize
    };
    for case in 0..5000 {
        let (cols, rows) = (2 + below(6), 1 + below(6));
        let mut steps: Vec<_> = (0..30).map(|_| match below(10) {
            0 | 1 => Resize(2 + below(7), 1 + below(6)),
            2 => Wheel(below(21) as i32 - 8),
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
