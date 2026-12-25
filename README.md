# gpui-terminal
*Last updated: 2026-12-25*

> [!NOTE]
> This fork is vibecoded. I direct an AI agent to implement changes,
> write tests and update the docs. I recommend using and contributing to the
> [original gpui-terminal project](https://github.com/zortax/gpui-terminal).

![Crates.io Version](https://img.shields.io/crates/v/gpui-terminal?logo=rust)

This checkout targets GPUI 0.3.0 and uses Alacritty for terminal emulation.
It includes a standalone Linux demo and the widget used by gpui-ide's
Terminal panel.

**Keywords/tags:** Rust, GPUI, Linux, terminal emulation, PTY, Alacritty

**Status:** beta. The demo manages its shell, and embedders manage their own child processes and streams.

<img width="1763" alt="Image" src="https://github.com/user-attachments/assets/713ed2b3-e08d-4ff5-8aeb-2d02660ecf7d" />

## Features

- ANSI and VT escape sequence handling
- 16 ANSI colors, 256-color mode, and 24-bit true color
- Bold, italic, and underline text styles
- Keyboard input with application cursor mode and modified navigation and function keys
- Focus notifications when requested by the application (mode 1004)
- Mouse selection, scrollback and application mouse reporting, with Shift to
  select while a program tracks the mouse
- Ctrl+click events for visible project paths, compiler locations and HTTP(S) links
- Shell directory reports (OSC 7) and prompt navigation (OSC 133)
- Optional minimum contrast for program colours, and host selection colours
- Ctrl+Shift+C to copy and Ctrl+Shift+V to paste, including bracketed paste
- Optional clipboard write callbacks for OSC 52
- Methods for a host's menus: input, paste, selection, clear, reset and scrolling
- Dynamic configuration (font size, colors)
- Bounded input and output queues with background I/O workers
- Accepts any `Read`/`Write` streams (not tied to a specific PTY library)

## Usage

Run the demo on X11 or Wayland from this checkout.

```sh
cargo run --locked --bin gpui-terminal
```

In gpui-ide, the default build includes the terminal. Press **Alt+F12**
to start a shell in the project directory. Hiding the panel keeps it alive.

To embed the widget in another GPUI 0.3 application, pass the host's PTY
streams and configuration to the view inside a window creation callback.

```rust
use gpui_terminal::{TerminalConfig, TerminalView, ColorPalette};

// Create terminal with PTY reader/writer
let terminal = cx.new(|cx| {
    TerminalView::new(pty_writer, pty_reader, config, cx)
        .with_resize_callback(|cols, rows| {
            // Notify PTY of size change
        })
        .with_exit_callback(|_window, cx| {
            cx.quit();
        })
});
```

The [standalone demo](src/main.rs) shows a warning when the input queue
refuses a message. The next accepted keystroke or paste clears it.
Stream failures and unconfirmed writes leave the warning visible until
you close the window. The warning never includes your input. Detailed
diagnostics go to standard error.

The demo quits on clean output closure or window close. Its
[session](src/session.rs) stops and reaps the shell on shutdown.
If the shell or window fails to start, the demo reports the error and
exits with a nonzero status.

`TerminalEvent::Exit` means the output stream ended, including after a
read error. An embedding host must track and reap its child separately.
Subscribe to `TerminalEvent` for errors and events while the view is hidden.
Bell, title, clipboard and exit callbacks run on the next render.
Multiple bells coalesce. The view retains only the latest title and
clipboard request for the callbacks.

On Unix, `portable-pty` 0.9.0's `take_writer()` can send a newline and
EOF on drop, submitting a draft to a still-running shell. The demo
duplicates the master descriptor instead. Its writer only closes on
drop and both streams are nonblocking.

A host's menus, toolbars and key bindings can drive the view. `write_bytes`
and `paste_text` send input through the same bounded queue as the keyboard.
`selected_text`, `copy_selection`, `select_all` and `clear_selection` work
on the selection. Right and middle clicks reach the host unless the
program tracks the mouse.

`scroll_display` moves through history and `scroll_state` reports the
position. Positive `TerminalScroll::Lines` values move toward older
output and negative values return toward the live screen. Even the
largest steps stop at the ends of the available history.

For shells that emit OSC 133, pass `TerminalScroll::PreviousPrompt` or
`TerminalScroll::NextPrompt` to `scroll_display`. The view aligns the
nearest prompt before or after the top row with the top of the viewport,
stopping at the live screen. The host chooses the key bindings.
`marker_rows` lists retained rows for each [`ShellMarker`](src/shell.rs).
A marks a prompt, B starts the command, C starts its output and D ends
the command. Row zero is the first row of the live screen. Negative rows
are in history. The alternate screen has no prompt navigation.

On the primary screen, `clear` drops history and moves the cursor's line
and the rows below it to the top. It preserves the cursor column, any
pending wrap at the right edge and the program's scroll margins.
On the alternate screen it only clears the selection.

`reset` clears both screens and history, returns to the primary screen,
and restores the configured colors and default terminal modes. It drops
partial escape sequences, unfinished synchronized output and fractional
wheel movement. The host receives an empty title even while hidden. The
next render delivers the latest title to the window callback. Reset
keeps the grid size and host settings, leaves the PTY's line settings
to the host and never reopens a closed stream.

While a program such as Vim or tmux tracks the mouse, it receives the
mouse. Holding Shift on the press keeps it for the view and the host: a
Shift+drag selects text, which Ctrl+Shift+C copies, and none of that drag
is reported to the program. On the alternate screen with mouse reporting
off and alternate scrolling enabled, a wheel event sends up to five Up
or Down arrow keys.

A drag that leaves the view goes on at the nearest cell, so a selection
reaches the first and last column. Holding a selection drag above or below
the view scrolls through the history, faster the further the pointer is.
Clearing or replacing the selection ends the drag and stops scrolling.
When the program tracks the mouse, losing focus releases its held buttons
before the optional focus-out report.

Subscribe to [`TerminalLink`](src/link.rs) on the view to handle Ctrl+click.
The widget reads the visible text across soft wraps. It ignores OSC 8
hyperlink destinations. The built-in matcher rejects tokens containing
concealed characters. A custom matcher receives spaces in their place.
Programs that request mouse reporting keep their own Ctrl+click behavior.

When a shell reports its directory with OSC 7, the view emits
`TerminalEvent::CurrentDirectory` and exposes the latest report through
`current_directory()` until reset. It accepts absolute UTF-8 `file://`
paths with an empty host, `localhost` or the machine's hostname. For
example, `file:///work/my%20project` reports `/work/my project`.
Malformed or remote reports leave the previous directory unchanged.

The view joins a relative file link to the directory reported when the
clicked text was printed, even in scrollback. Without a report, the link
stays relative for the host to resolve. Any program can print a directory
report. Check every file against the project's allowed roots before
opening it. Locations such as
`src/main.rs:12:3` use one-based lines and columns. The widget also reads
`src/app.ts(12,5)` and Python's `File "x.py", line 12`.

For other formats, such as Java stack frames or issue numbers, pass
`with_link_matcher` a function. It receives the clicked line as displayed
and the byte offset of the clicked character, and runs before the built-in
formats. They still apply when it returns `None`.

The view does not accept text from input methods such as IBus or Fcitx.
It uses [legacy key sequences](src/input.rs) and does not implement the
Kitty keyboard protocol (`CSI u`). Enter and Shift+Enter both send a
carriage return.

## Configuration

The [grid](src/terminal.rs) accepts 2–2048 columns and 1–1024 rows,
up to 1,048,576 visible cells. Creation raises smaller dimensions to
the minimum and uses 80×24 for oversized requests. A resize outside
these limits, including a panel too small after padding, leaves the grid,
history and PTY size unchanged.

The [view](src/view.rs) clamps font sizes to 6–256 px and uses 14 px
for nonfinite sizes. Line-height multipliers outside 0.5–8.0 become
1.0. Negative or nonfinite padding becomes zero on that edge.
Name a monospace font that is installed. On Linux, GPUI 0.3.0 draws the
generic name `monospace`, which is also the default, and missing fonts
with a proportional font.

Set the initial dimensions, history limit, font and colours together.

```rust
let colors = ColorPalette::builder()
    .background(0x16, 0x16, 0x17)
    .foreground(0xC9, 0xC7, 0xCD)
    .cursor(0xC9, 0xC7, 0xCD)
    .black(0x10, 0x10, 0x10)
    // ... other colors
    .build();

let config = TerminalConfig {
    font_family: "Mononoki Nerd Font".into(),
    font_size: px(14.0),
    cols: 80,
    rows: 24,
    scrollback: 10000,
    line_height_multiplier: 1.0,
    padding: Edges::all(px(8.0)),
    colors,
};
```

Add `.minimum_contrast(4.5)` to the palette builder to keep program
colours readable on your background. Text below that ratio is drawn
lighter or darker with its hue kept. Box-drawing, block and Powerline
separator characters keep their exact colours. The default of 1.0 changes
nothing.

A selection swaps each cell's own colours by default. Set
`.selection_background(r, g, b)`, and `.selection_foreground(r, g, b)` if
selected text should also change colour, to use the host's selection
colours instead.

## Stream handling

The output queue holds 32 chunks of up to 4 KiB each. The parser accepts
up to 1 MiB per OSC command between the introducer and terminator,
including the selector, separators and encoded clipboard data. Longer
commands are discarded in full. OSC 7 and 133 reports have a smaller
16 KiB limit and decoded directories can be up to 4096 bytes.
An unfinished command still consumes
subsequent text until its terminator arrives.

Input allows 256 waiting messages. The 1 MiB byte limit includes the
message being written until it is flushed. Each mouse press accepted
for the program reserves one slot and 21 bytes for its release and
possible focus-out. If both cannot fit, the view refuses the press.
Reset and disconnection clear the reservations.

`write_bytes` and `paste_text` return `true` when queued. Like typing,
accepted input clears the selection and scrolls to the bottom.
Refused input preserves the selection and scroll position. A full queue
or a failed writer returns `false` and emits `TerminalEvent::IoError`.
Calls after `Exit` return `false` silently.

Subscribe to [`TerminalIoStatus`](src/view.rs) on the view for warning
changes. `InputRefused` lasts until a successful `write_bytes` (including
keys and pastes) emits `Ready`. Protocol replies do not clear a warning.
`Failed` persists for the rest of the session.

If output closes with input still queued, partially written or awaiting
flush, the view emits one `IoError` for that input before `Exit`. An
earlier write error counts as that report. A read error is separate.
The view cancels remaining input without waiting for a blocked writer.
Some bytes may have reached the program, so retrying can duplicate input.

Nonblocking streams let the workers stop when the view is dropped.
They retry `WouldBlock` after 8 ms. A blocked system call on a generic
stream needs the host or peer to unblock it.

The widget leaves OSC 52 clipboard writes to the host. Clipboard and
primary-selection requests arrive as the same `ClipboardStore` event.
An opted-in window callback can receive a stale request when a hidden
view is shown again.

## Window tests

The default suite also runs the view in GPUI's headless test platform, so
it needs no display. The [window tests](src/view_tests.rs) feed the view
program output from memory and send it keys, mouse events and focus
changes. Run only these tests.

```sh
cargo test --locked --lib window_tests
```

On Linux with DejaVu Sans Mono and a headless GPU adapter, compare glyph
and underline positions in two in-memory captures at 1.0× and 1.5× line
height.

```sh
cargo test --locked --lib line_spacing_centers_glyphs_and_underlines -- --ignored
```

The default [recovery checks](tests/view_recovery.rs) cover Clear with
scroll margins, erasing through the cursor (`CSI 1 J`), Reset during an
interrupted escape sequence, refused paste, partial writes, blocked
writes and flushes, and errors racing output closure.
Run just these checks without a display or desktop clipboard.

```sh
cargo test --locked --test view_recovery
```

On Linux x86-64, run the opt-in check for the writer's drop behavior
on a fresh PTY without starting a shell.

```sh
cargo test --locked --test view_recovery -- --ignored
```

## Demo check

On Linux, run the [session tests](src/session_tests.rs) with a disposable
PTY, `/bin/sh`, `/proc` and GPUI test windows. They check the warning
after an oversized paste, the next line received by the shell and a
failed write. They also run by default.

```sh
cargo test --locked --bin gpui-terminal
```

Check the [built demo's lifecycle](scripts/check-demo-session.py) on
private X11 displays. This covers natural exit, window close with a
child that ignores hangup, a missing shell and a window creation error.
The last case hides Vulkan and EGL drivers from the demo process using
the Linux Vulkan loader and GLVND environment variables. The check
requires Python 3 with python-xlib, Xvfb, `xvfb-run` with `-d` support,
xauth, xdotool and timeout.

```sh
cargo build --locked --bin gpui-terminal && \
python3 -B scripts/check-demo-session.py target/debug/gpui-terminal
```

Run the two program outputs that once crashed the widget in the standalone
demo on a private X11 display. The [check](scripts/demo-live-check.sh)
needs Xvfb, xrandr, xdotool and ImageMagick. Its output folder must be new
or empty and receives the demo's log and captures for each run.
Success means a window appeared and the demo stayed alive through the
shell's completion marker. Inspect `scrolled/scrolled.png` for `line 1`
to confirm the scroll actually happened.

```sh
out="$HOME/Projects/_agent-output/gpui-terminal/$(date +%F-%H%M)-demo" && \
cargo build --locked --bin gpui-terminal && \
scripts/demo-live-check.sh "$out" && \
echo OK;
```

## Clipboard tests

The default test suite leaves the desktop clipboard alone. On Linux, run
the [clipboard check](tests/clipboard_x11.rs) on a private X11 display
with Xvfb, `xvfb-run` with `-d` support, `xauth`, `timeout` and `xclip`.
It covers the exported `Clipboard` type. The view's copy and paste keys
use GPUI's clipboard instead.

```sh
cargo test --locked --test clipboard_x11 -- --ignored
```

The check requires one passing test. A missing display or reader leaves
clipboard behavior untested and makes the command fail.

## Mutation checks

The lists in [scripts/mutants](scripts/mutants) hold small source changes
that a named test must catch. Check that every list still matches the
sources and test names. This needs Python 3 and applies no change.

```sh
python3 -B scripts/check-mutants.py
```

Apply one list in a disposable copy under `bin/` and report which tests
catch each change. This rebuilds the crate once per entry, so it is slow.
The runner starts from `HEAD` and can miss staged edits, additions and
deletions. Run one copy at a time. A new run removes the previous
working directory, including logs saved with `--keep`.

```sh
python3 -B scripts/run-mutants.py scripts/mutants/links.json
```

## License

MIT OR Apache-2.0

## Resources

- [GPUI 0.3.0](https://docs.rs/gpui/0.3.0/gpui/)
- [Alacritty terminal state](https://docs.rs/alacritty_terminal/0.25.1/alacritty_terminal/term/)
- [PTY interfaces](https://docs.rs/portable-pty/0.9.0/portable_pty/)
