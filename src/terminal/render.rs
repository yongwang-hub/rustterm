use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

use crate::model::{TerminalLine, TerminalSegment, TerminalSize, TerminalSnapshot};

const DEFAULT_FOREGROUND: u32 = 0xd8dee9;
const DEFAULT_BACKGROUND: u32 = 0x101418;
const CURSOR_BACKGROUND: u32 = 0x88c0d0;

#[derive(Clone, PartialEq, Eq)]
struct SegmentStyle {
    foreground: u32,
    background: u32,
    bold: bool,
    italic: bool,
    underline: bool,
}

pub fn snapshot<T: EventListener>(
    term: &Term<T>,
    size: TerminalSize,
    fallback_title: &str,
) -> TerminalSnapshot {
    let content = term.renderable_content();
    let default_background =
        color_rgb(Color::Named(NamedColor::Background), &content.colors, false);
    let cursor = &content.cursor;
    let cursor_row = cursor.point.line.0;
    let cursor_column = cursor.point.column.0.max(0) as u16;
    let cursor_visible = cursor.shape != alacritty_terminal::vte::ansi::CursorShape::Hidden
        && term.grid().display_offset() == 0;
    let cursor_style = match cursor.shape {
        alacritty_terminal::vte::ansi::CursorShape::Block => 0,
        alacritty_terminal::vte::ansi::CursorShape::Underline => 1,
        alacritty_terminal::vte::ansi::CursorShape::Beam => 2,
        _ => 0,
    };

    let mut lines = Vec::with_capacity(term.screen_lines());
    let mut current_row = -1_i32;
    let mut segments: Vec<TerminalSegment> = Vec::new();

    for indexed in content.display_iter {
        let row = indexed.point.line.0 + term.grid().display_offset() as i32;
        if row != current_row {
            flush_line(&mut lines, current_row, &mut segments);
            current_row = row;
        }

        if row < 0 || row >= i32::from(size.rows) {
            continue;
        }

        let cell: &Cell = &indexed.cell;
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }

        let column = indexed.point.column.0.max(0) as u16;
        let style = cell_style(cell, &content.colors);
        let character = if cell.c == ' ' || cell.c == '\0' {
            ' '
        } else {
            cell.c
        };
        let width = if cell.flags.contains(Flags::WIDE_CHAR) {
            2
        } else {
            1
        };

        if let Some(last) = segments.last_mut() {
            if last.column + last.columns == column
                && last.foreground == style.foreground
                && last.background == style.background
                && last.bold == style.bold
                && last.italic == style.italic
                && last.underline == style.underline
            {
                last.text.push(character);
                last.columns += width;
                continue;
            }
        }

        segments.push(TerminalSegment {
            column,
            columns: width,
            text: character.to_string(),
            foreground: style.foreground,
            background: style.background,
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
        });
    }
    flush_line(&mut lines, current_row, &mut segments);

    for line in &mut lines {
        trim_trailing_blank_segments(&mut line.segments, default_background);
    }
    lines.retain(|line| line.row < size.rows);
    lines.sort_by_key(|line| line.row);

    TerminalSnapshot {
        lines,
        cursor_row: cursor_row.max(0) as u16,
        cursor_column,
        cursor_visible: cursor_visible && cursor_row >= 0,
        cursor_style,
        application_cursor: term
            .mode()
            .contains(alacritty_terminal::term::TermMode::APP_CURSOR),
        bracketed_paste: term
            .mode()
            .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE),
        columns: size.columns,
        rows: size.rows,
        scroll_offset: term.grid().display_offset(),
        history_len: term.history_size(),
        title: fallback_title.to_owned(),
    }
}

fn trim_trailing_blank_segments(segments: &mut Vec<TerminalSegment>, default_background: u32) {
    while let Some(last) = segments.last_mut() {
        let is_default_background = last.background == default_background;
        if !is_default_background {
            break;
        }
        let trailing_spaces = last
            .text
            .chars()
            .rev()
            .take_while(|character| *character == ' ' || *character == '\0')
            .count();
        if trailing_spaces == 0 {
            break;
        }
        let keep = last.text.chars().count().saturating_sub(trailing_spaces);
        if keep == 0 {
            segments.pop();
        } else {
            let removed_columns = last.text.chars().skip(keep).map(|_| 1).sum::<u16>();
            last.text = last.text.chars().take(keep).collect();
            last.columns = last.columns.saturating_sub(removed_columns);
            break;
        }
    }
}

fn flush_line(lines: &mut Vec<TerminalLine>, row: i32, segments: &mut Vec<TerminalSegment>) {
    if row >= 0 {
        lines.push(TerminalLine {
            row: row as u16,
            segments: std::mem::take(segments),
        });
    } else {
        segments.clear();
    }
}

fn cell_style(cell: &Cell, colors: &Colors) -> SegmentStyle {
    let mut foreground = color_rgb(cell.fg, colors, true);
    let mut background = color_rgb(cell.bg, colors, false);

    if cell.flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut foreground, &mut background);
    }
    if cell.flags.contains(Flags::HIDDEN) {
        foreground = background;
    }
    if cell.flags.contains(Flags::DIM) {
        foreground = dim(foreground);
    }

    SegmentStyle {
        foreground,
        background,
        bold: cell.flags.contains(Flags::BOLD),
        italic: cell.flags.contains(Flags::ITALIC),
        underline: cell.flags.intersects(
            Flags::UNDERLINE
                | Flags::DOUBLE_UNDERLINE
                | Flags::UNDERCURL
                | Flags::DOTTED_UNDERLINE
                | Flags::DASHED_UNDERLINE,
        ),
    }
}

fn color_rgb(color: Color, colors: &Colors, foreground: bool) -> u32 {
    let rgb = match color {
        Color::Spec(rgb) => rgb,
        Color::Indexed(index) => indexed_rgb(index),
        Color::Named(named) => {
            let adjusted = if foreground && matches!(named, NamedColor::Foreground) {
                NamedColor::Foreground
            } else {
                named
            };
            colors[adjusted].unwrap_or_else(|| named_rgb(adjusted))
        }
    };
    let _ = CURSOR_BACKGROUND;
    rgb_to_u32(rgb)
}

fn rgb_to_u32(rgb: Rgb) -> u32 {
    (0xff00_0000) | ((u32::from(rgb.r)) << 16) | ((u32::from(rgb.g)) << 8) | u32::from(rgb.b)
}

fn dim(color: u32) -> u32 {
    let r = ((color >> 16) & 0xff) / 2;
    let g = ((color >> 8) & 0xff) / 2;
    let b = (color & 0xff) / 2;
    0xff00_0000 | (r << 16) | (g << 8) | b
}

fn indexed_rgb(index: u8) -> Rgb {
    match index {
        0 => Rgb {
            r: 0x2e,
            g: 0x34,
            b: 0x36,
        },
        1 => Rgb {
            r: 0xcc,
            g: 0x00,
            b: 0x00,
        },
        2 => Rgb {
            r: 0x4e,
            g: 0x9a,
            b: 0x06,
        },
        3 => Rgb {
            r: 0xc4,
            g: 0xa0,
            b: 0x00,
        },
        4 => Rgb {
            r: 0x34,
            g: 0x65,
            b: 0xa4,
        },
        5 => Rgb {
            r: 0x75,
            g: 0x50,
            b: 0x7b,
        },
        6 => Rgb {
            r: 0x06,
            g: 0x98,
            b: 0x9a,
        },
        7 => Rgb {
            r: 0xd3,
            g: 0xd7,
            b: 0xcf,
        },
        8 => Rgb {
            r: 0x55,
            g: 0x57,
            b: 0x53,
        },
        9 => Rgb {
            r: 0xef,
            g: 0x29,
            b: 0x29,
        },
        10 => Rgb {
            r: 0x8a,
            g: 0xe2,
            b: 0x34,
        },
        11 => Rgb {
            r: 0xfc,
            g: 0xe9,
            b: 0x4f,
        },
        12 => Rgb {
            r: 0x72,
            g: 0x9f,
            b: 0xcf,
        },
        13 => Rgb {
            r: 0xad,
            g: 0x7f,
            b: 0xa8,
        },
        14 => Rgb {
            r: 0x34,
            g: 0xe2,
            b: 0xe2,
        },
        15 => Rgb {
            r: 0xee,
            g: 0xee,
            b: 0xec,
        },
        16..=231 => {
            let value = index - 16;
            let r = value / 36;
            let g = (value % 36) / 6;
            let b = value % 6;
            Rgb {
                r: cube(r),
                g: cube(g),
                b: cube(b),
            }
        }
        232..=255 => {
            let level = 8 + (index - 232) * 10;
            Rgb {
                r: level,
                g: level,
                b: level,
            }
        }
    }
}

fn cube(level: u8) -> u8 {
    if level == 0 { 0 } else { 55 + level * 40 }
}

fn named_rgb(named: NamedColor) -> Rgb {
    let index = match named {
        NamedColor::Black => 0,
        NamedColor::Red => 1,
        NamedColor::Green => 2,
        NamedColor::Yellow => 3,
        NamedColor::Blue => 4,
        NamedColor::Magenta => 5,
        NamedColor::Cyan => 6,
        NamedColor::White => 7,
        NamedColor::BrightBlack => 8,
        NamedColor::BrightRed => 9,
        NamedColor::BrightGreen => 10,
        NamedColor::BrightYellow => 11,
        NamedColor::BrightBlue => 12,
        NamedColor::BrightMagenta => 13,
        NamedColor::BrightCyan => 14,
        NamedColor::BrightWhite => 15,
        NamedColor::DimBlack => 0,
        NamedColor::DimRed => 1,
        NamedColor::DimGreen => 2,
        NamedColor::DimYellow => 3,
        NamedColor::DimBlue => 4,
        NamedColor::DimMagenta => 5,
        NamedColor::DimCyan => 6,
        NamedColor::DimWhite => 7,
        NamedColor::Foreground => return rgb_from_u32(DEFAULT_FOREGROUND),
        NamedColor::Background => return rgb_from_u32(DEFAULT_BACKGROUND),
        NamedColor::Cursor => return rgb_from_u32(CURSOR_BACKGROUND),
        NamedColor::BrightForeground => 15,
        NamedColor::DimForeground => return rgb_from_u32(dim(DEFAULT_FOREGROUND)),
    };
    indexed_rgb(index)
}

fn rgb_from_u32(color: u32) -> Rgb {
    Rgb {
        r: ((color >> 16) & 0xff) as u8,
        g: ((color >> 8) & 0xff) as u8,
        b: (color & 0xff) as u8,
    }
}
