# gpui-terminal

> [!NOTE]
> This fork is vibecoded. I direct an AI agent to implement changes,
> write tests and update the docs. I recommend using and contributing to the
> [original gpui-terminal project](https://github.com/zortax/gpui-terminal).

![Crates.io Version](https://img.shields.io/crates/v/gpui-terminal?logo=rust)

This checkout targets GPUI 0.3.0 and uses Alacritty for terminal emulation.
It includes a standalone Linux demo and the widget used by gpui-ide's
optional Terminal panel.

<img width="1763" alt="Image" src="https://github.com/user-attachments/assets/713ed2b3-e08d-4ff5-8aeb-2d02660ecf7d" />

## Features

- ANSI and VT escape sequence handling
- 16 ANSI colors, 256-color mode, and 24-bit true color
- Bold, italic, and underline text styles
- Keyboard input with application cursor mode (vim/tmux compatible)
- Optional clipboard write callbacks for OSC 52
- Dynamic configuration (font size, colors)
- Push-based async I/O
- Accepts any `Read`/`Write` streams (not tied to a specific PTY library)

## Usage

Run the demo on X11 or Wayland from this checkout.

```sh
cargo run --locked --bin gpui-terminal
```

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

See `src/main.rs` for a complete example using `portable-pty`.

## Configuration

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

## Current Limitations

- Mouse text selection not yet implemented
- No scrollback navigation

## License

MIT OR Apache-2.0

## Resources

- [GPUI 0.3.0](https://docs.rs/gpui/0.3.0/gpui/)
- [Alacritty terminal state](https://docs.rs/alacritty_terminal/0.25.1/alacritty_terminal/term/)
- [PTY interfaces](https://docs.rs/portable-pty/0.9.0/portable_pty/)
