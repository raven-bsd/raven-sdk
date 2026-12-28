// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Shared Glamour window chrome: responsive regions and the persistent tab strip.
//!
//! Pinned `ratatui-glamour` 0.9.0 has no stateful Tabs widget (its surface
//! module only supplies a fixed classic three-row box helper), so this module
//! composes the one-line Raven powerline strip from Glamour colour sampling
//! and the same palette roles used by the rest of the shell. No upstream
//! checkout is modified.

use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style},
};
use ratatui_glamour::color::blend_1d;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{App, Tab};

/// Calculated regions of the dashboard window in cell coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowLayout {
    /// Outer title row.
    pub header: Rect,
    /// Persistent tab row, when the screen has tabs.
    pub tabs: Option<Rect>,
    /// Main useful content region.
    pub content: Rect,
    /// Reserved action/warning row, when available.
    pub action: Option<Rect>,
    /// Contextual shortcut footer.
    pub footer: Rect,
}

impl WindowLayout {
    /// Partition the canvas and its inner body without underflow at any size.
    pub fn new(canvas: Rect, body: Rect, show_tabs: bool, show_action: bool) -> Self {
        let header = Rect {
            height: canvas.height.min(1),
            ..canvas
        };
        let mut y = body.y;
        let mut remaining = body.height;

        let tabs = if show_tabs && remaining > 0 {
            let row = Rect {
                x: body.x,
                y,
                width: body.width,
                height: 1,
            };
            y = y.saturating_add(1);
            remaining -= 1;
            Some(row)
        } else {
            None
        };

        let footer = if remaining > 0 {
            let row = Rect {
                x: body.x,
                y: body.bottom().saturating_sub(1),
                width: body.width,
                height: 1,
            };
            remaining -= 1;
            row
        } else {
            Rect {
                x: body.x,
                y: body.bottom(),
                width: body.width,
                height: 0,
            }
        };

        let action = if show_action && remaining > 0 {
            let row = Rect {
                x: body.x,
                y: y.saturating_add(remaining).saturating_sub(1),
                width: body.width,
                height: 1,
            };
            remaining -= 1;
            Some(row)
        } else {
            None
        };

        let content = Rect {
            x: body.x,
            y,
            width: body.width,
            height: remaining,
        };
        Self {
            header,
            tabs,
            content,
            action,
            footer,
        }
    }
}

/// Render the persistent Flash / Customise tab strip.
pub fn render_tab_strip(buf: &mut Buffer, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    fill_row(buf, area, Style::new().fg(theme.muted).bg(theme.surface));
    if area.width < 8 {
        return;
    }
    let y = area.y;
    let mut x = area.x.saturating_add(1);
    let tabs = [(Tab::Flash, "Flash"), (Tab::Customise, "Customise")];
    for (index, (tab, label)) in tabs.into_iter().enumerate() {
        if x >= area.right().saturating_sub(1) {
            break;
        }
        let active = app.tab == tab;
        let (fill, text_fg) = if active {
            (theme.selected, theme.fg)
        } else {
            (theme.surface, theme.muted)
        };
        let left_glyph = glyph(app.ascii, "\u{e0b2}", "<");
        let right_glyph = glyph(app.ascii, "\u{e0b0}", ">");
        let previous = if index == 0 {
            theme.surface
        } else {
            theme.processing[2]
        };
        x += put(
            buf,
            x,
            y,
            area.right().saturating_sub(x),
            left_glyph,
            Style::new()
                .fg(if active { previous } else { theme.surface })
                .bg(theme.surface),
        );
        let text = format!(" {label} ");
        let stops = [theme.primary, theme.processing[2]];
        let colors = blend_1d(text.chars().count(), &stops);
        for (ch, color) in text.chars().zip(colors) {
            let width = ch.width().unwrap_or(0).max(1) as u16;
            if x + width > area.right() {
                break;
            }
            let mut style = Style::new()
                .bg(fill)
                .fg(if active { color } else { text_fg });
            if active {
                style = style.add_modifier(Modifier::BOLD);
            }
            x += put(buf, x, y, width, ch.encode_utf8(&mut [0; 4]), style);
        }
        x += put(
            buf,
            x,
            y,
            area.right().saturating_sub(x),
            right_glyph,
            Style::new().fg(theme.surface).bg(if active {
                theme.selected
            } else {
                theme.surface
            }),
        );
        // Keep the active powerline block continuous when followed by another tab.
        if active && index + 1 < tabs.len() {
            x += put(
                buf,
                x,
                y,
                area.right().saturating_sub(x),
                glyph(app.ascii, "\u{e0b0}", ">"),
                Style::new().fg(theme.selected).bg(theme.surface),
            );
        }
    }
}

/// Display a transient notice or a neutral state line in the action row.
pub fn render_action_hint(buf: &mut Buffer, area: Rect, app: &App, fallback: &str) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let text = app.notice.as_deref().unwrap_or(fallback);
    let style = if app.notice.is_some() {
        Style::new().fg(app.theme.warning[1]).bg(app.theme.surface)
    } else {
        Style::new().fg(app.theme.muted).bg(app.theme.surface)
    };
    fill_row(buf, area, style);
    put(
        buf,
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        text,
        style,
    );
}

/// Preserve the filename suffix when shortening a long display name.
pub fn shorten_suffix(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width <= 3 {
        return ".".repeat(width);
    }
    let mut remaining = width - 3;
    let mut start = text.len();
    for (index, ch) in text.char_indices().rev() {
        let Some(left) = remaining.checked_sub(ch.width().unwrap_or(0)) else {
            break;
        };
        start = index;
        remaining = left;
    }
    format!("...{}", &text[start..])
}

fn glyph<'a>(ascii: bool, unicode: &'a str, ascii_glyph: &'a str) -> &'a str {
    if ascii { ascii_glyph } else { unicode }
}

fn put(buf: &mut Buffer, x: u16, y: u16, width: u16, value: &str, style: Style) -> u16 {
    if width == 0 || !buf.area.contains(Position::new(x, y)) {
        return 0;
    }
    let (end, _) = buf.set_stringn(x, y, value, usize::from(width), style);
    end - x
}

fn fill_row(buf: &mut Buffer, area: Rect, style: Style) {
    for x in area.x..area.right() {
        put(buf, x, area.y, 1, " ", style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffix_is_preserved_when_shortening() {
        assert_eq!(shorten_suffix("short.img", 20), "short.img");
        assert_eq!(
            shorten_suffix("ravenbsd-rpi4-release-custom.img", 16),
            "...se-custom.img"
        );
        assert_eq!(shorten_suffix("abc", 2), "..");
    }

    #[test]
    fn layout_never_underflows() {
        for width in 0..=120 {
            for height in 0..=40 {
                let canvas = Rect::new(0, 0, width, height);
                let inner = Rect::new(
                    1.min(width),
                    1.min(height),
                    width.saturating_sub(2),
                    height.saturating_sub(2),
                );
                let layout = WindowLayout::new(canvas, inner, true, true);
                assert!(layout.content.x >= inner.x);
                assert!(layout.content.y >= inner.y);
                assert!(layout.content.bottom() <= inner.bottom());
                assert!(layout.footer.y <= inner.bottom());
            }
        }
    }
}
