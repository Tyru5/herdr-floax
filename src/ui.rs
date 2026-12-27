//! View geometry and rendering. Split mode, and popup mode while resizing,
//! draw a centered rounded box over a backdrop, with the resize button in the
//! top-left of its border and the fullscreen button in the top-right. A popup
//! otherwise has Herdr's own border, so it gets a one-row toolbar with the
//! same buttons above the shell. The embedded vt100 screen fills the rest.

use ratatui::layout::Position;
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Clear};

/// Top-left button: resize the box.
pub const RESIZE_ICON: &str = "⤡";
/// Top-right button while windowed: fill the area.
pub const FULLSCREEN_ICON: &str = "⛶";
/// Top-right button while fullscreen: back to the windowed size.
pub const RESTORE_ICON: &str = "❐";

/// The floating box (border included), centered in `area` at `(width,
/// height)` percent. Width/height are clamped so tiny panes still get a
/// usable box.
pub fn box_rect(area: Rect, (w_pct, h_pct): (u16, u16)) -> Rect {
    let w = ((u32::from(area.width) * u32::from(w_pct)) / 100) as u16;
    let h = ((u32::from(area.height) * u32::from(h_pct)) / 100) as u16;
    let w = w.clamp(20.min(area.width), area.width);
    let h = h.clamp(5.min(area.height), area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

/// The percentages whose centered box has its top-left corner at `(x, y)`,
/// the inverse of `box_rect` for dragging that corner.
pub fn size_for_corner(area: Rect, x: u16, y: u16) -> (u16, u16) {
    let pct = |extent: u16, offset: u16| {
        let cells = u32::from(extent.saturating_sub(offset.saturating_mul(2)));
        let extent = u32::from(extent.max(1));
        crate::config::clamp_pct(((cells * 100).div_ceil(extent)) as u16)
    };
    (
        pct(area.width, x.saturating_sub(area.x)),
        pct(area.height, y.saturating_sub(area.y)),
    )
}

/// Where everything goes in one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The box, border included, or the toolbar row.
    pub frame: Rect,
    /// The embedded terminal: what the shell believes its size is.
    pub shell: Rect,
    pub resize_button: Rect,
    pub fullscreen_button: Rect,
    /// A drawn box rather than a toolbar.
    pub boxed: bool,
}

impl Layout {
    /// A box of `size` percent centered in `area`.
    pub fn boxed(area: Rect, size: (u16, u16)) -> Self {
        let frame = box_rect(area, size);
        let shell = Rect::new(
            frame.x + 1,
            frame.y + 1,
            frame.width.saturating_sub(2).max(1),
            frame.height.saturating_sub(2).max(1),
        );
        Self {
            frame,
            shell,
            // Inside the corners, so the border still reads as rounded.
            resize_button: Rect::new(frame.x + 1, frame.y, 3.min(frame.width), 1),
            fullscreen_button: Rect::new(frame.right().saturating_sub(4), frame.y, 3, 1),
            boxed: true,
        }
    }

    /// A toolbar row across the top of `area`, the shell below it.
    pub fn toolbar(area: Rect) -> Self {
        let frame = Rect::new(area.x, area.y, area.width, 1.min(area.height));
        let shell = Rect::new(
            area.x,
            area.y + 1,
            area.width.max(1),
            area.height.saturating_sub(1).max(1),
        );
        Self {
            frame,
            shell,
            resize_button: Rect::new(area.x, area.y, 3.min(area.width), 1),
            fullscreen_button: Rect::new(area.right().saturating_sub(3), area.y, 3, 1),
            boxed: false,
        }
    }
}

/// What the frame shows besides the geometry.
pub struct Chrome<'a> {
    pub layout: Layout,
    pub fullscreen: bool,
    /// Resize mode, with the box size in percent.
    pub resizing: Option<(u16, u16)>,
    /// Bottom-border text when not resizing; empty for none.
    pub hint: &'a str,
    /// What a preset's view runs, for the box's title; empty for the shell.
    pub name: &'a str,
    pub backdrop: Option<(u8, u8, u8)>,
}

fn button(icon: &str, active: bool) -> Span<'_> {
    let style = Style::default()
        .fg(Color::Magenta)
        .add_modifier(Modifier::BOLD);
    let style = if active {
        style.add_modifier(Modifier::REVERSED)
    } else {
        style
    };
    Span::styled(format!(" {icon} "), style)
}

/// Draw one frame: backdrop, chrome, embedded screen, cursor.
pub fn draw(f: &mut Frame, chrome: &Chrome, screen: &vt100::Screen) {
    let area = f.area();
    let layout = chrome.layout;
    let accent = if chrome.resizing.is_some() {
        Color::Yellow
    } else {
        Color::Magenta
    };
    let full_icon = if chrome.fullscreen {
        RESTORE_ICON
    } else {
        FULLSCREEN_ICON
    };
    let scrolled = screen.scrollback() > 0;

    if layout.boxed {
        // Backdrop. The app cannot composite live herdr panes behind the box
        // (herdr owns those PTYs), so it fills the area with the terminal
        // background. `Color::Reset` preserves the pane's default background,
        // which herdr keeps synchronized with the host terminal. Config may
        // explicitly override it.
        let backdrop = chrome
            .backdrop
            .map_or(Color::Reset, |(r, g, b)| Color::Rgb(r, g, b));
        f.render_widget(
            Block::default().style(Style::default().bg(backdrop).fg(Color::DarkGray)),
            area,
        );
        f.render_widget(Clear, layout.frame);
        let name = if chrome.name.is_empty() {
            "⌂ floax".to_string()
        } else {
            format!("⌂ floax · {}", chrome.name)
        };
        let title = match chrome.resizing {
            Some((w, h)) => format!(" {name} · {w}% × {h}% "),
            None if scrolled => format!(" {name} · scrolled back "),
            None => format!(" {name} "),
        };
        let hint = match chrome.resizing {
            Some(_) => " drag ⤡ or ←↑↓→ · Enter or ⤡ applies · r resets · Esc cancels ".to_string(),
            None if chrome.hint.is_empty() => String::new(),
            None => format!(" {} ", chrome.hint),
        };
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(accent))
            .title(Line::from(title).centered());
        if !hint.is_empty() {
            block = block.title_bottom(
                Line::from(hint)
                    .centered()
                    .style(Style::default().fg(Color::DarkGray)),
            );
        }
        f.render_widget(block, layout.frame);
    } else {
        // Toolbar: the buttons at either end of a dim rule.
        let rule = "─".repeat(usize::from(layout.frame.width));
        f.render_widget(
            Line::from(rule).style(Style::default().fg(Color::DarkGray)),
            layout.frame,
        );
        if scrolled {
            f.render_widget(
                Line::from(" scrolled back ")
                    .centered()
                    .style(Style::default().fg(Color::DarkGray)),
                layout.frame,
            );
        }
    }
    f.render_widget(
        button(RESIZE_ICON, chrome.resizing.is_some()),
        layout.resize_button,
    );
    f.render_widget(button(full_icon, false), layout.fullscreen_button);

    let inner = layout.shell;
    render_screen(f.buffer_mut(), inner, screen);

    if !screen.hide_cursor() && !scrolled {
        let (r, c) = screen.cursor_position();
        if r < inner.height && c < inner.width {
            f.set_cursor_position(Position::new(inner.x + c, inner.y + r));
        }
    }
}

/// Paint the vt100 screen's cells into the buffer at `area`'s offset.
fn render_screen(buf: &mut Buffer, area: Rect, screen: &vt100::Screen) {
    let (rows, cols) = screen.size();
    for r in 0..rows.min(area.height) {
        let mut skip_next = false; // second half of a wide (CJK/emoji) cell
        for c in 0..cols.min(area.width) {
            if skip_next {
                skip_next = false;
                continue;
            }
            let Some(cell) = screen.cell(r, c) else {
                continue;
            };
            let Some(target) = buf.cell_mut(Position::new(area.x + c, area.y + r)) else {
                continue;
            };
            let contents = cell.contents();
            target.set_symbol(if contents.is_empty() { " " } else { contents });
            let mut style = Style::default()
                .fg(conv_color(cell.fgcolor()))
                .bg(conv_color(cell.bgcolor()));
            if cell.bold() {
                style = style.add_modifier(Modifier::BOLD);
            }
            if cell.dim() {
                style = style.add_modifier(Modifier::DIM);
            }
            if cell.italic() {
                style = style.add_modifier(Modifier::ITALIC);
            }
            if cell.underline() {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            if cell.inverse() {
                style = style.add_modifier(Modifier::REVERSED);
            }
            target.set_style(style);
            skip_next = cell.is_wide();
        }
    }
}

fn conv_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_is_centered_at_80pct() {
        let r = box_rect(Rect::new(0, 0, 100, 50), (80, 80));
        assert_eq!(r, Rect::new(10, 5, 80, 40));
    }

    #[test]
    fn box_respects_area_offset() {
        let r = box_rect(Rect::new(7, 3, 100, 50), (80, 80));
        assert_eq!(r, Rect::new(17, 8, 80, 40));
    }

    #[test]
    fn box_clamps_to_minimums_on_tiny_areas() {
        let r = box_rect(Rect::new(0, 0, 30, 6), (20, 20));
        assert!(r.width >= 20 && r.height >= 5);
        // ... and never exceeds the area even when the area is below minimums.
        let r = box_rect(Rect::new(0, 0, 12, 3), (80, 80));
        assert!(r.width <= 12 && r.height <= 3);
    }

    #[test]
    fn full_size_at_100pct() {
        let area = Rect::new(0, 0, 100, 50);
        assert_eq!(box_rect(area, (100, 100)), area);
    }

    #[test]
    fn boxed_shell_is_border_inset_and_never_zero() {
        let layout = Layout::boxed(Rect::new(0, 0, 100, 50), (80, 80));
        assert_eq!(layout.shell, Rect::new(11, 6, 78, 38));
        assert_eq!(layout.resize_button, Rect::new(11, 5, 3, 1));
        assert_eq!(layout.fullscreen_button, Rect::new(86, 5, 3, 1));
        let tiny = Layout::boxed(Rect::new(0, 0, 2, 2), (20, 20));
        assert!(tiny.shell.width >= 1 && tiny.shell.height >= 1);
    }

    #[test]
    fn toolbar_puts_buttons_in_the_top_corners_above_the_shell() {
        let layout = Layout::toolbar(Rect::new(0, 0, 60, 20));
        assert_eq!(layout.shell, Rect::new(0, 1, 60, 19));
        assert_eq!(layout.resize_button, Rect::new(0, 0, 3, 1));
        assert_eq!(layout.fullscreen_button, Rect::new(57, 0, 3, 1));
    }

    #[test]
    fn dragging_the_corner_inverts_box_rect() {
        let area = Rect::new(0, 0, 100, 50);
        assert_eq!(size_for_corner(area, 10, 5), (80, 80));
        assert_eq!(size_for_corner(area, 25, 0), (50, 100));
        // Past the center and outside the area clamp to the allowed range.
        assert_eq!(size_for_corner(area, 70, 40), (20, 20));
        assert_eq!(size_for_corner(Rect::new(5, 5, 100, 50), 0, 0), (100, 100));
        // The corner lands where it was dragged.
        for (w, h) in [(37, 61), (80, 80), (99, 21)] {
            let r = box_rect(area, (w, h));
            let dragged = box_rect(area, size_for_corner(area, r.x, r.y));
            assert_eq!((dragged.x, dragged.y), (r.x, r.y));
        }
    }
}
