//! Terminal rendering module.
//!
//! This module provides [`TerminalRenderer`], which handles efficient rendering of
//! terminal content using GPUI's text and drawing systems.
//!
//! # Rendering Pipeline
//!
//! The renderer processes the terminal grid in several stages:
//!
//! ```text
//! Terminal Grid → Layout Phase → Paint Phase
//!                      │              │
//!                      ├─ Collect backgrounds
//!                      ├─ Batch text runs
//!                      │              │
//!                      │              ├─ Paint default background
//!                      │              ├─ Paint non-default backgrounds
//!                      │              ├─ Paint text characters
//!                      │              └─ Paint cursor
//! ```
//!
//! # Optimizations
//!
//! The renderer includes several optimizations to minimize draw calls:
//!
//! 1. **Background Merging**: Adjacent cells with the same background color are
//!    merged into single rectangles, reducing the number of quads to paint.
//!
//! 2. **ASCII Run Batching**: On monospace fonts, adjacent ASCII cells with
//!    identical foreground color and text style (bold, italic, underline) are
//!    grouped into [`BatchedTextRun`]s and shaped with a single `shape_line`
//!    call using `cell_width` as `force_width`. Wide characters, combining
//!    marks, non-ASCII glyphs and non-monospace fonts are shaped per cell, and
//!    box-drawing characters are drawn as paths.
//!
//! 3. **Default Background Skip**: Cells with the default background color don't
//!    generate separate background rectangles.
//!
//! 4. **Cached Cell Measurement**: Font metrics are measured using the '│'
//!    (BOX DRAWINGS LIGHT VERTICAL) character and cached until font family,
//!    size or line height changes.
//!
//! # Cell Dimensions
//!
//! Cell size is calculated from actual font metrics using the '│' character,
//! which spans the full cell height in properly designed terminal fonts:
//!
//! - **Width**: Measured from shaped '│' character
//! - **Height**: `(ascent + descent) × line_height_multiplier`
//!
//! The `line_height_multiplier` (default 1.0) can be adjusted to add extra
//! vertical space if needed for specific fonts.
//!
//! # Example
//!
//! ```ignore
//! use gpui::px;
//! use gpui_terminal::{ColorPalette, TerminalRenderer};
//!
//! let renderer = TerminalRenderer::new(
//!     "JetBrains Mono".to_string(),
//!     px(14.0),
//!     1.0,  // line height multiplier
//!     ColorPalette::default(),
//! );
//! ```

use crate::box_drawing;
use crate::colors::ColorPalette;
use crate::event::GpuiEventProxy;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point as AlacPoint};
use alacritty_terminal::term::{RenderableContent, Term};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use gpui::{
    App, Bounds, Edges, Font, FontFeatures, FontStyle, FontWeight, Hsla, Pixels, Point,
    SharedString, Size, TextRun, UnderlineStyle, Window, px, quad, transparent_black,
};

/// A batched run of text with consistent styling.
///
/// This struct groups adjacent terminal cells with identical visual attributes
/// to reduce the number of text rendering calls.
#[derive(Debug, Clone)]
pub struct BatchedTextRun {
    /// The text content to render
    pub text: String,

    /// Starting column position
    pub start_col: usize,

    /// Row position
    pub row: usize,

    /// Foreground color
    pub fg_color: Hsla,

    /// Background color
    pub bg_color: Hsla,

    /// Bold flag
    pub bold: bool,

    /// Italic flag
    pub italic: bool,

    /// Underline flag
    pub underline: bool,
}

/// Background rectangle to paint.
///
/// Represents a rectangular region with a solid color background.
#[derive(Debug, Clone)]
pub struct BackgroundRect {
    /// Starting column position
    pub start_col: usize,

    /// Ending column position (exclusive)
    pub end_col: usize,

    /// Row position
    pub row: usize,

    /// Background color
    pub color: Hsla,
}

impl BackgroundRect {
    /// Check if this rectangle can be merged with another.
    ///
    /// Two rectangles can be merged if they:
    /// - Are on the same row
    /// - Have the same color
    /// - Are horizontally adjacent
    #[cfg(test)]
    fn can_merge_with(&self, other: &Self) -> bool {
        self.row == other.row && self.color == other.color && self.end_col == other.start_col
    }
}

pub(crate) fn font_metrics(font_size: Pixels, multiplier: f32) -> (Pixels, f32) {
    let size = f32::from(font_size);
    let size = if size.is_finite() { size.clamp(6., 256.) } else { 14. };
    let multiplier = if (0.5..=8.).contains(&multiplier) { multiplier } else { 1. };
    (px(size), multiplier)
}

pub(crate) fn valid_padding(padding: Edges<Pixels>) -> Edges<Pixels> {
    padding.map(|edge| {
        let value = f32::from(*edge);
        if value.is_finite() && value >= 0. { *edge } else { px(0.) }
    })
}

// Both hit testing and terminal size replies need nonzero cell dimensions.
fn valid_cell_metric(value: Pixels) -> bool {
    (1.0..=f32::from(u16::MAX)).contains(&f32::from(value))
}

/// Terminal renderer with font settings and cell dimensions.
///
/// This struct manages the rendering of terminal content, including text,
/// backgrounds, and cursor. It maintains font metrics and provides the
/// [`paint`](Self::paint) method for drawing the terminal grid.
///
/// # Font Metrics
///
/// Cell dimensions are calculated from actual font measurements via
/// [`measure_cell`](Self::measure_cell). This ensures accurate character
/// positioning regardless of the font used.
///
/// # Usage
///
/// The renderer is typically used internally by [`TerminalView`](crate::TerminalView),
/// but can also be used directly for custom rendering:
///
/// ```ignore
/// // Measure cell dimensions (call once per font change)
/// renderer.measure_cell(window);
///
/// // Paint the terminal grid
/// renderer.paint(bounds, padding, &term, window, cx);
/// ```
///
/// # Performance
///
/// For optimal performance:
/// - Call `measure_cell` only when font settings change
/// - The `paint` method is designed to be called every frame
/// - Background and text batching minimize GPU draw calls
#[derive(Clone)]
pub struct TerminalRenderer {
    /// Font family name (e.g., "Fira Code", "Menlo")
    pub font_family: String,

    /// Font size in pixels
    pub font_size: Pixels,

    /// Width of a single character cell
    pub cell_width: Pixels,

    /// Height of a single character cell (line height)
    pub cell_height: Pixels,

    /// Multiplier for line height to accommodate tall glyphs
    pub line_height_multiplier: f32,

    /// Color palette for resolving terminal colors
    pub palette: ColorPalette,

    /// Font settings last measured by [`measure_cell`](Self::measure_cell)
    measured_key: Option<(String, Pixels, u32)>,

    /// Whether the measured font has uniform ASCII advance widths across styles
    is_monospace: bool,
}

impl TerminalRenderer {
    /// Creates a new terminal renderer with the given font settings and color palette.
    ///
    /// # Arguments
    ///
    /// * `font_family` - The name of the font family to use
    /// * `font_size` - The font size in pixels
    /// * `line_height_multiplier` - Multiplier for line height (e.g., 1.2 for 20% extra)
    /// * `palette` - The color palette to use for terminal colors
    ///
    /// # Returns
    ///
    /// Font sizes are limited to 6–256 px, with 14 px for nonfinite values.
    /// Multipliers outside 0.5–8.0 use 1.0.
    ///
    /// # Examples
    ///
    /// ```
    /// use gpui::px;
    /// use gpui_terminal::render::TerminalRenderer;
    /// use gpui_terminal::ColorPalette;
    ///
    /// let renderer = TerminalRenderer::new("Fira Code".to_string(), px(14.0), 1.0, ColorPalette::default());
    /// ```
    pub fn new(
        font_family: String,
        font_size: Pixels,
        line_height_multiplier: f32,
        palette: ColorPalette,
    ) -> Self {
        let (font_size, line_height_multiplier) = font_metrics(font_size, line_height_multiplier);
        // Approximate metrics until the first paint.
        let cell_width = font_size * 0.6;
        let cell_height = font_size * 1.4 * line_height_multiplier;

        Self {
            font_family,
            font_size,
            cell_width,
            cell_height,
            line_height_multiplier,
            palette,
            measured_key: None,
            is_monospace: false,
        }
    }

    /// Measure cell dimensions based on actual font metrics.
    ///
    /// Results are cached until `font_family`, `font_size` or
    /// `line_height_multiplier` changes. This method uses the '│'
    /// (BOX DRAWINGS LIGHT VERTICAL) character for cell dimensions and checks
    /// ASCII widths across styles to determine whether run batching is safe.
    ///
    /// # Arguments
    ///
    /// * `window` - The GPUI window for text system access
    pub fn measure_cell(&mut self, window: &mut Window) {
        // The font settings and measured dimensions are public fields.
        (self.font_size, self.line_height_multiplier) =
            font_metrics(self.font_size, self.line_height_multiplier);
        let mult_bits = self.line_height_multiplier.to_bits();
        if self.measured_key.as_ref().is_some_and(|(family, size, bits)| {
            family == &self.font_family && *size == self.font_size && *bits == mult_bits
        }) && valid_cell_metric(self.cell_width) && valid_cell_metric(self.cell_height) {
            return;
        }

        let family: SharedString = self.font_family.clone().into();
        let measure = |text: &'static str, weight: FontWeight, style: FontStyle| {
            let text_run = TextRun {
                len: text.len(),
                font: Font {
                    family: family.clone(),
                    features: FontFeatures::disable_ligatures(),
                    fallbacks: None,
                    weight,
                    style,
                },
                color: gpui::black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window
                .text_system()
                .shape_line(text.into(), self.font_size, &[text_run], None)
        };

        // Measure using '│' (U+2502, BOX DRAWINGS LIGHT VERTICAL), which spans
        // the full cell height in terminal fonts.
        let shaped = measure("│", FontWeight::NORMAL, FontStyle::Normal);

        // Derive fallbacks from the current font, never the previous measurement.
        self.cell_width = if valid_cell_metric(shaped.width) {
            shaped.width
        } else {
            self.font_size * 0.6
        };
        let height = (shaped.ascent + shaped.descent).ceil() * self.line_height_multiplier;
        self.cell_height = if valid_cell_metric(height) {
            height
        } else {
            self.font_size * 1.4 * self.line_height_multiplier
        };

        // Verify ASCII advances match cell_width across styles before batching
        // runs; proportional fallback fonts otherwise drift out of their cells.
        let is_mono_style = |weight, style| {
            let narrow = measure("i", weight, style).width;
            let wide = measure("m", weight, style).width;
            (narrow - self.cell_width).abs() <= px(0.5)
                && (wide - self.cell_width).abs() <= px(0.5)
                && (narrow - wide).abs() <= px(0.05)
        };
        self.is_monospace = valid_cell_metric(shaped.width)
            && is_mono_style(FontWeight::NORMAL, FontStyle::Normal)
            && is_mono_style(FontWeight::BOLD, FontStyle::Normal)
            && is_mono_style(FontWeight::NORMAL, FontStyle::Italic)
            && is_mono_style(FontWeight::BOLD, FontStyle::Italic);
        self.measured_key = Some((self.font_family.clone(), self.font_size, mult_bits));
    }

    /// Layout cells into batched text runs and background rects for a single row.
    ///
    /// Groups adjacent printable ASCII cells with matching foreground color and
    /// style into [`BatchedTextRun`]s when the measured font is monospace, and
    /// emits single-cell runs for wide characters, combining marks, non-ASCII
    /// glyphs or non-monospace fonts. Box-drawing characters and empty cells
    /// are omitted from text runs.
    ///
    /// # Arguments
    ///
    /// * `row` - The row number
    /// * `cells` - Iterator over (column, Cell) pairs
    /// * `colors` - Terminal color configuration
    ///
    /// # Returns
    ///
    /// A tuple of `(backgrounds, text_runs)` where:
    /// - `backgrounds` is a vector of merged background rectangles
    /// - `text_runs` is a vector of text runs to shape and paint
    pub fn layout_row(
        &self,
        row: usize,
        cells: impl Iterator<Item = (usize, Cell)>,
        colors: &Colors,
    ) -> (Vec<BackgroundRect>, Vec<BatchedTextRun>) {
        self.layout_row_cells(row, cells, colors, None, self.is_monospace)
    }

    fn layout_row_cells(
        &self,
        row: usize,
        cells: impl Iterator<Item = (usize, Cell)>,
        colors: &Colors,
        skip_bg: Option<Hsla>,
        batch_ascii: bool,
    ) -> (Vec<BackgroundRect>, Vec<BatchedTextRun>) {
        let mut backgrounds: Vec<BackgroundRect> = Vec::new();
        let mut text_runs: Vec<BatchedTextRun> = Vec::new();

        let mut current_run: Option<BatchedTextRun> = None;
        let mut run_end_col = 0usize;
        let mut pending_spaces = 0usize;
        // Neighbouring cells mostly share one color pair: (text, background, result).
        let mut readable: Option<(Hsla, Hsla, Hsla)> = None;
        let contrast = self.palette.minimum_contrast() > 1.0;

        for (col, cell) in cells {
            let bg_color = self.palette.resolve(cell.bg, colors);
            if skip_bg != Some(bg_color) {
                if let Some(bg_rect) = backgrounds.last_mut()
                    && bg_rect.color == bg_color
                    && bg_rect.end_col == col
                {
                    bg_rect.end_col = col + 1;
                } else {
                    backgrounds.push(BackgroundRect {
                        start_col: col,
                        end_col: col + 1,
                        row,
                        color: bg_color,
                    });
                }
            }

            let flags = cell.flags;
            if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                if let Some(run) = current_run.take() {
                    text_runs.push(run);
                }
                pending_spaces = 0;
                continue;
            }

            let ch = cell.c;
            if box_drawing::is_box_drawing_char(ch) {
                if let Some(run) = current_run.take() {
                    text_runs.push(run);
                }
                pending_spaces = 0;
                continue;
            }

            if ch == ' ' || ch == '\0' {
                if batch_ascii
                    && let Some(ref run) = current_run
                    && !run.underline
                    && run_end_col == col
                {
                    pending_spaces += 1;
                    run_end_col = col + 1;
                } else {
                    if let Some(run) = current_run.take() {
                        text_runs.push(run);
                    }
                    pending_spaces = 0;
                }
                continue;
            }

            let mut fg_color = self.palette.resolve(cell.fg, colors);
            // Block elements and Powerline separators act as graphics. They
            // keep their exact color, which has to match their neighbours.
            if contrast && !matches!(ch as u32, 0x2580..=0x259F | 0xE0B0..=0xE0D4) {
                fg_color = match readable {
                    Some((text, background, color)) if text == fg_color && background == bg_color => color,
                    _ => {
                        let color = self.palette.readable(fg_color, bg_color);
                        readable = Some((fg_color, bg_color, color));
                        color
                    }
                };
            }
            let bold = flags.contains(Flags::BOLD);
            let italic = flags.contains(Flags::ITALIC);
            let underline = flags.contains(Flags::UNDERLINE);

            let can_batch = batch_ascii
                && ch.is_ascii_graphic()
                && !flags.contains(Flags::WIDE_CHAR)
                && cell.zerowidth().is_none();

            if can_batch {
                if let Some(ref mut run) = current_run
                    && run_end_col == col
                    && run.fg_color == fg_color
                    && run.bold == bold
                    && run.italic == italic
                    && run.underline == underline
                {
                    for _ in 0..pending_spaces {
                        run.text.push(' ');
                    }
                    pending_spaces = 0;
                    run.text.push(ch);
                    run_end_col = col + 1;
                } else {
                    if let Some(run) = current_run.take() {
                        text_runs.push(run);
                    }
                    pending_spaces = 0;
                    current_run = Some(BatchedTextRun {
                        text: ch.to_string(),
                        start_col: col,
                        row,
                        fg_color,
                        bg_color,
                        bold,
                        italic,
                        underline,
                    });
                    run_end_col = col + 1;
                }
            } else {
                if let Some(run) = current_run.take() {
                    text_runs.push(run);
                }
                pending_spaces = 0;
                let mut text = ch.to_string();
                if let Some(marks) = cell.zerowidth() {
                    text.extend(marks);
                }
                text_runs.push(BatchedTextRun {
                    text,
                    start_col: col,
                    row,
                    fg_color,
                    bg_color,
                    bold,
                    italic,
                    underline,
                });
            }
        }

        if let Some(run) = current_run {
            text_runs.push(run);
        }

        (backgrounds, text_runs)
    }

    /// Merge adjacent background rects with same color.
    ///
    /// This optimization reduces the number of rectangles to paint by
    /// combining horizontally adjacent rectangles that share the same color.
    ///
    /// # Arguments
    ///
    /// * `rects` - Vector of background rectangles to merge
    ///
    /// # Returns
    ///
    /// A new vector with merged rectangles
    #[cfg(test)]
    fn merge_backgrounds(&self, mut rects: Vec<BackgroundRect>) -> Vec<BackgroundRect> {
        if rects.is_empty() {
            return rects;
        }

        let mut merged = Vec::new();
        let mut current = rects.remove(0);

        for rect in rects {
            if current.can_merge_with(&rect) {
                current.end_col = rect.end_col;
            } else {
                merged.push(current);
                current = rect;
            }
        }

        merged.push(current);
        merged
    }

    /// Paint terminal content to the window.
    ///
    /// This is the main rendering method that draws the terminal grid,
    /// including backgrounds, text, and cursor.
    ///
    /// # Arguments
    ///
    /// * `bounds` - The bounding box to render within
    /// * `padding` - Padding around the terminal content
    /// * `term` - The terminal state
    /// * `window` - The GPUI window
    /// * `cx` - The application context
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        padding: Edges<Pixels>,
        term: &Term<GpuiEventProxy>,
        window: &mut Window,
        _cx: &mut App,
    ) {
        if !valid_cell_metric(self.cell_width) || !valid_cell_metric(self.cell_height) {
            return;
        }
        let padding = valid_padding(padding);
        // Get terminal dimensions
        let grid = term.grid();
        let num_lines = grid.screen_lines();
        let num_cols = grid.columns();
        let content = term.renderable_content();
        let colors = content.colors;
        let cursor = content.cursor;

        // Calculate default background color
        let default_bg = self.palette.resolve(
            Color::Named(alacritty_terminal::vte::ansi::NamedColor::Background),
            colors,
        );

        // Paint default background (covers full bounds including padding)
        window.paint_quad(quad(
            bounds,
            px(0.0),
            default_bg,
            Edges::<Pixels>::default(),
            transparent_black(),
            Default::default(),
        ));

        // Calculate origin offset (content starts after padding)
        let origin = Point {
            x: bounds.origin.x + padding.left,
            y: bounds.origin.y + padding.top,
        };

        let family: SharedString = self.font_family.clone().into();
        let batch_features = FontFeatures::disable_ligatures();

        let selection = self.palette.selection_colors();
        let mut cells: Vec<(usize, Cell)> = Vec::with_capacity(num_cols);
        let mut processed_horizontal: Vec<bool> = Vec::new();

        // Iterate over visible lines
        for line_idx in 0..num_lines {
            let line = Line(line_idx as i32 - content.display_offset as i32);

            cells.clear();
            let mut has_box_drawing = false;
            for col_idx in 0..num_cols {
                let col = Column(col_idx);
                let point = AlacPoint::new(line, col);
                let cell = display_cell(grid[point].clone(), point, &content, selection);
                if box_drawing::is_box_drawing_char(cell.c) {
                    has_box_drawing = true;
                }
                cells.push((col_idx, cell));
            }

            // Layout merged non-default backgrounds and text runs in one pass.
            let (backgrounds, text_runs) = self.layout_row_cells(
                line_idx,
                cells.iter().cloned(),
                colors,
                Some(default_bg),
                self.is_monospace,
            );

            // Paint backgrounds
            for bg_rect in backgrounds {
                let x = origin.x + self.cell_width * (bg_rect.start_col as f32);
                let y = origin.y + self.cell_height * (bg_rect.row as f32);
                let width = self.cell_width * ((bg_rect.end_col - bg_rect.start_col) as f32);
                let height = self.cell_height;

                let rect_bounds = Bounds {
                    origin: Point { x, y },
                    size: Size { width, height },
                };

                window.paint_quad(quad(
                    rect_bounds,
                    px(0.0),
                    bg_rect.color,
                    Edges::<Pixels>::default(),
                    transparent_black(),
                    Default::default(),
                ));
            }

            let y_base = origin.y + self.cell_height * (line_idx as f32);

            if has_box_drawing {
                let cy = y_base + self.cell_height / 2.0;
                processed_horizontal.clear();
                processed_horizontal.resize(num_cols, false);

                // First pass: draw horizontal spans of box-drawing characters
                let mut i = 0;
                while i < cells.len() {
                    let (col_idx, ref cell) = cells[i];
                    let ch = cell.c;

                    if let Some(weight) = box_drawing::get_horizontal_weight(ch) {
                        let fg_color = self.palette.resolve(cell.fg, colors);
                        let start_col = col_idx;
                        let mut end_col = col_idx;

                        let mut j = i + 1;
                        while j < cells.len() {
                            let (next_col, ref next_cell) = cells[j];
                            if next_col != end_col + 1 {
                                break;
                            }
                            let next_fg = self.palette.resolve(next_cell.fg, colors);
                            if box_drawing::get_horizontal_weight(next_cell.c) == Some(weight)
                                && next_fg == fg_color
                            {
                                end_col = next_col;
                                j += 1;
                            } else {
                                break;
                            }
                        }

                        let start_x = origin.x + self.cell_width * (start_col as f32);
                        let end_x = origin.x + self.cell_width * ((end_col + 1) as f32);

                        box_drawing::draw_horizontal_span(
                            start_x,
                            end_x,
                            cy,
                            weight,
                            self.cell_width,
                            fg_color,
                            window,
                        );

                        for flag in &mut processed_horizontal[start_col..=end_col] {
                            *flag = true;
                        }

                        i = j;
                        continue;
                    }
                    i += 1;
                }

                // Second pass: draw vertical components and non-horizontal box chars
                for (col_idx, cell) in &cells {
                    let ch = cell.c;
                    if !box_drawing::is_box_drawing_char(ch) {
                        continue;
                    }

                    let x = origin.x + self.cell_width * (*col_idx as f32);
                    let fg_color = self.palette.resolve(cell.fg, colors);
                    let cell_bounds = Bounds {
                        origin: Point { x, y: y_base },
                        size: Size {
                            width: self.cell_width,
                            height: self.cell_height,
                        },
                    };

                    if processed_horizontal[*col_idx] {
                        box_drawing::draw_vertical_components(
                            ch,
                            cell_bounds,
                            fg_color,
                            self.cell_width,
                            window,
                        );
                    } else {
                        box_drawing::draw_box_character(
                            ch,
                            cell_bounds,
                            fg_color,
                            self.cell_width,
                            window,
                        );
                    }
                }
            }

            // Third pass: paint batched ASCII runs and individual complex glyphs
            for run in text_runs {
                let x = origin.x + self.cell_width * (run.start_col as f32);
                let batched_ascii = self.is_monospace && run.text.len() > 1 && run.text.is_ascii();
                let font = Font {
                    family: family.clone(),
                    features: if batched_ascii {
                        batch_features.clone()
                    } else {
                        FontFeatures::default()
                    },
                    fallbacks: None,
                    weight: if run.bold {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    },
                    style: if run.italic {
                        FontStyle::Italic
                    } else {
                        FontStyle::Normal
                    },
                };

                let text_run = TextRun {
                    len: run.text.len(),
                    font,
                    color: run.fg_color,
                    background_color: None,
                    underline: if run.underline {
                        Some(UnderlineStyle {
                            thickness: px(1.0),
                            color: Some(run.fg_color),
                            wavy: false,
                        })
                    } else {
                        None
                    },
                    strikethrough: None,
                };

                let text: SharedString = run.text.into();
                let shaped_line = window.text_system().shape_line(
                    text,
                    self.font_size,
                    &[text_run],
                    batched_ascii.then_some(self.cell_width),
                );

                // GPUI centers the baseline and underline in the supplied height.
                let _ = shaped_line.paint(
                    Point { x, y: y_base },
                    self.cell_height,
                    gpui::TextAlign::Left,
                    None,
                    window,
                    _cx,
                );
            }
        }

        // A block is part of the background so the glyph remains readable.
        let row = cursor.point.line.0 + content.display_offset as i32;
        if row < 0 || row >= num_lines as i32 {
            return;
        }
        let x = origin.x + self.cell_width * cursor.point.column.0 as f32;
        let y = origin.y + self.cell_height * row as f32;
        let width = if grid[cursor.point].flags.contains(Flags::WIDE_CHAR) {
            self.cell_width * 2.
        } else {
            self.cell_width
        };
        let color = self.palette.resolve(Color::Named(NamedColor::Cursor), colors);
        let mut bounds = Bounds::new(Point { x, y }, Size { width, height: self.cell_height });
        let mut border = px(0.);
        match cursor.shape {
            CursorShape::Hidden | CursorShape::Block => return,
            CursorShape::Beam => bounds.size.width = px(2.),
            CursorShape::Underline => {
                bounds.origin.y += self.cell_height - px(2.);
                bounds.size.height = px(2.);
            }
            CursorShape::HollowBlock => border = px(1.),
        }
        window.paint_quad(quad(
            bounds,
            px(0.),
            if border > px(0.) { transparent_black() } else { color },
            Edges::all(border),
            color,
            Default::default(),
        ));
    }
}

pub(crate) fn display_cell(
    mut cell: Cell,
    point: AlacPoint,
    content: &RenderableContent<'_>,
    selection: Option<(Color, Option<Color>)>,
) -> Cell {
    let cursor = content.cursor;
    // A wide glyph occupies two cells, but either half can be a drag endpoint.
    let selected = content.selection.is_some_and(|range| {
        range.contains(point)
            || (cell.flags.contains(Flags::WIDE_CHAR)
                && range.contains(AlacPoint::new(point.line, point.column + 1)))
            || (cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                && point.column.0 > 0
                && range.contains(AlacPoint::new(point.line, point.column - 1)))
    });
    if cell.flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut cell.fg, &mut cell.bg);
    }
    if selected {
        match selection {
            // The host's selection background, under the cell's own text
            // color unless a selection text color is set as well.
            Some((background, foreground)) => {
                cell.bg = background;
                cell.fg = foreground.unwrap_or(cell.fg);
            }
            None => std::mem::swap(&mut cell.fg, &mut cell.bg),
        }
    }
    if cell.flags.contains(Flags::HIDDEN) {
        cell.c = ' ';
        cell.extra = None;
    }
    if cursor.shape == CursorShape::Block && point.line == cursor.point.line
        && (point == cursor.point
            || (cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                && point.column == cursor.point.column + 1))
    {
        cell.fg = Color::Named(NamedColor::Background);
        cell.bg = Color::Named(NamedColor::Cursor);
    }
    cell
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selecting_either_half_highlights_and_copies_one_wide_glyph() {
        use crate::TerminalState;
        use alacritty_terminal::index::Side;
        use alacritty_terminal::selection::{Selection, SelectionType};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut state = TerminalState::new(8, 2, GpuiEventProxy::new(tx));
        state.process_bytes("水Z".as_bytes());
        state.with_term_mut(|term| {
            let point = |col| AlacPoint::new(Line(0), Column(col));
            for col in [0, 1] {
                let mut selection = Selection::new(SelectionType::Simple, point(col), Side::Left);
                selection.update(point(col), Side::Right);
                term.selection = Some(selection);
                assert_eq!(crate::clipboard::selection_text(term).unwrap(), "水");
                let mut content = term.renderable_content();
                let paint = |col, content: &RenderableContent<'_>| {
                    display_cell(term.grid()[point(col)].clone(), point(col), content, None)
                };
                for half in [0, 1] {
                    assert_eq!(paint(half, &content).bg, Color::Named(NamedColor::Foreground),
                        "selecting column {col} should highlight column {half}");
                }
                assert_eq!(paint(2, &content).bg, Color::Named(NamedColor::Background));
                content.cursor.point = point(0);
                for half in [0, 1] {
                    let cell = paint(half, &content);
                    assert_eq!(cell.bg, Color::Named(NamedColor::Cursor));
                    assert_eq!(cell.fg, Color::Named(NamedColor::Background));
                }
            }
        });
    }

    #[test]
    fn selection_uses_the_configured_colors_and_swaps_without_them() {
        use crate::TerminalState;
        use alacritty_terminal::index::Side;
        use alacritty_terminal::selection::{Selection, SelectionType};
        use alacritty_terminal::vte::ansi::Rgb;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut state = TerminalState::new(8, 2, GpuiEventProxy::new(tx));
        // Red text, red inverse text and a default cell outside the selection.
        state.process_bytes(b"\x1b[31mR\x1b[7mI\x1b[0mx");
        let red = Color::Named(NamedColor::Red);
        let (text, page) = (Color::Named(NamedColor::Foreground), Color::Named(NamedColor::Background));
        let blue = Color::Spec(Rgb { r: 0x1d, g: 0x74, b: 0xa5 });
        let white = Color::Spec(Rgb { r: 0xff, g: 0xff, b: 0xff });
        state.with_term_mut(|term| {
            let point = |col| AlacPoint::new(Line(0), Column(col));
            let mut selection = Selection::new(SelectionType::Simple, point(0), Side::Left);
            selection.update(point(1), Side::Right);
            term.selection = Some(selection);
            let mut content = term.renderable_content();
            let colors = |col, selection, content: &RenderableContent<'_>| {
                let cell = display_cell(term.grid()[point(col)].clone(), point(col), content, selection);
                (cell.fg, cell.bg)
            };
            // Without selection colors each cell swaps its own pair.
            assert_eq!(colors(0, None, &content), (page, red));
            assert_eq!(colors(1, None, &content), (red, page));
            assert_eq!(colors(2, None, &content), (text, page));

            // A selection background keeps the text color the cell showed.
            assert_eq!(colors(0, Some((blue, None)), &content), (red, blue));
            assert_eq!(colors(1, Some((blue, None)), &content), (page, blue));
            assert_eq!(colors(0, Some((blue, Some(white))), &content), (white, blue));
            assert_eq!(colors(1, Some((blue, Some(white))), &content), (white, blue));
            assert_eq!(colors(2, Some((blue, Some(white))), &content), (text, page));

            // The block cursor still wins over the selection.
            content.cursor.point = point(0);
            assert_eq!(colors(0, Some((blue, Some(white))), &content), (page, Color::Named(NamedColor::Cursor)));
        });

        let builder = ColorPalette::builder().selection_foreground(0xff, 0xff, 0xff);
        assert_eq!(builder.clone().build().selection_colors(), None);
        assert_eq!(
            builder.selection_background(0x1d, 0x74, 0xa5).build().selection_colors(),
            Some((blue, Some(white))),
        );
    }

    #[test]
    fn minimum_contrast_recolors_text_but_not_block_or_separator_glyphs() {
        use crate::TerminalState;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut state = TerminalState::new(16, 2, GpuiEventProxy::new(tx));
        // Red text, dark blue text, the same blue on a blue background, then
        // a full block and a Powerline separator in that blue.
        state.process_bytes("\x1b[31mxy\x1b[34mab\x1b[44mcd\x1b[49m\u{2588}\u{e0b0}".as_bytes());
        let [red, blue] = [1, 4].map(|index| ColorPalette::default().ansi_colors()[index]);
        let layout = |palette: ColorPalette| {
            let mut renderer = TerminalRenderer::new("x".to_string(), px(14.0), 1.0, palette);
            renderer.is_monospace = true;
            state.with_term(|term| {
                let content = term.renderable_content();
                let cells = (0..term.columns()).map(|col| {
                    let point = AlacPoint::new(Line(0), Column(col));
                    (col, display_cell(term.grid()[point].clone(), point, &content, None))
                });
                renderer.layout_row(0, cells, content.colors).1
            })
        };
        let texts = |runs: &[BatchedTextRun]| -> Vec<(usize, String)> {
            runs.iter().map(|run| (run.start_col, run.text.clone())).collect()
        };
        let run = |col, text: &str| (col, text.to_string());

        // Off by default: one blue run across both backgrounds, exact colors.
        let plain = layout(ColorPalette::default());
        assert_eq!(texts(&plain), [run(0, "xy"), run(2, "abcd"), run(6, "\u{2588}"), run(7, "\u{e0b0}")]);
        assert_eq!(plain[0].fg_color, red);
        assert!(plain[1..].iter().all(|run| run.fg_color == blue));

        let readable = layout(ColorPalette::builder().minimum_contrast(4.5).build());
        assert_eq!(
            texts(&readable),
            [run(0, "xy"), run(2, "ab"), run(4, "cd"), run(6, "\u{2588}"), run(7, "\u{e0b0}")],
        );
        // Text keeps its hue and gets lighter, further on the blue background.
        assert_eq!(readable[0].fg_color.h, red.h);
        assert!(readable[0].fg_color.l > red.l);
        assert_eq!(readable[1].fg_color.h, blue.h);
        assert!(readable[1].fg_color.l > blue.l);
        assert!(readable[2].fg_color.l > readable[1].fg_color.l);
        // Graphics keep the color the program chose.
        assert_eq!(readable[3].fg_color, blue);
        assert_eq!(readable[4].fg_color, blue);
    }

    #[test]
    fn test_renderer_creation() {
        let renderer = TerminalRenderer::new(
            "Fira Code".to_string(),
            px(14.0),
            1.0,
            ColorPalette::default(),
        );
        assert_eq!(renderer.font_family, "Fira Code");
        assert_eq!(renderer.font_size, px(14.0));
        assert_eq!(renderer.line_height_multiplier, 1.0);
    }

    #[test]
    fn test_background_rect_merge() {
        let black = Hsla::black();

        let rect1 = BackgroundRect {
            start_col: 0,
            end_col: 5,
            row: 0,
            color: black,
        };

        let rect2 = BackgroundRect {
            start_col: 5,
            end_col: 10,
            row: 0,
            color: black,
        };

        assert!(rect1.can_merge_with(&rect2));

        let rect3 = BackgroundRect {
            start_col: 5,
            end_col: 10,
            row: 1,
            color: black,
        };

        assert!(!rect1.can_merge_with(&rect3));
    }

    #[test]
    fn test_merge_backgrounds() {
        let renderer = TerminalRenderer::new(
            "monospace".to_string(),
            px(14.0),
            1.0,
            ColorPalette::default(),
        );
        let black = Hsla::black();

        let rects = vec![
            BackgroundRect {
                start_col: 0,
                end_col: 5,
                row: 0,
                color: black,
            },
            BackgroundRect {
                start_col: 5,
                end_col: 10,
                row: 0,
                color: black,
            },
        ];

        let merged = renderer.merge_backgrounds(rects);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].start_col, 0);
        assert_eq!(merged[0].end_col, 10);
    }

    #[test]
    fn layout_row_batches_ascii_and_isolates_complex_or_non_monospace_cells() {
        use crate::TerminalState;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut state = TerminalState::new(32, 2, GpuiEventProxy::new(tx));
        state.process_bytes("ab cd \x1b[4mef gh\x1b[0m 水e\u{301}│x".as_bytes());
        let mut renderer = TerminalRenderer::new(
            "JetBrains Mono".to_string(),
            px(14.0),
            1.0,
            ColorPalette::default(),
        );
        state.with_term(|term| {
            let content = term.renderable_content();
            let row_cells = || {
                (0..term.columns()).map(|col| {
                    let point = AlacPoint::new(Line(0), Column(col));
                    (col, display_cell(term.grid()[point].clone(), point, &content, None))
                })
            };

            // Non-monospace fallback shapes every cell individually.
            let (_, mono_off) = renderer.layout_row(0, row_cells(), content.colors);
            let off_texts: Vec<_> = mono_off.iter().map(|r| (r.start_col, r.text.as_str())).collect();
            assert_eq!(
                off_texts,
                [
                    (0, "a"), (1, "b"), (3, "c"), (4, "d"),
                    (6, "e"), (7, "f"), (9, "g"), (10, "h"),
                    (12, "水"), (14, "e\u{301}"), (16, "x"),
                ],
            );

            // Monospace batches plain ASCII across spaces, breaks underlined
            // runs at spaces, keeps wide chars and combining marks isolated,
            // and omits box-drawing characters.
            renderer.is_monospace = true;
            let (_, mono_on) = renderer.layout_row(0, row_cells(), content.colors);
            let on_texts: Vec<_> = mono_on.iter().map(|r| (r.start_col, r.text.as_str())).collect();
            assert_eq!(
                on_texts,
                [
                    (0, "ab cd"),
                    (6, "ef"),
                    (9, "gh"),
                    (12, "水"),
                    (14, "e\u{301}"),
                    (16, "x"),
                ],
            );
        });
    }
}
