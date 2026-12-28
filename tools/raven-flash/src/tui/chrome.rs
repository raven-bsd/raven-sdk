// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Shared Glamour window chrome and responsive regions.
//!
//! Pinned `ratatui-glamour` 0.9.0 supplies the tab strip through
//! `surface::render_classic_tabs_row`; there is no stateful Tabs model, so the
//! application owns the active-tab state and Glamour renders the tabs.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use ratatui_glamour::surface::render_classic_tabs_row;

use super::app::{App, Tab};

/// Calculated regions of the dashboard window in cell coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowLayout {
    /// Outer title row.
    pub header: Rect,
    /// Persistent Glamour tab row, when the screen has tabs.
    pub tabs: Option<Rect>,
    /// Main useful content region.
    pub content: Rect,
    /// Reserved action/warning row, when available.
    pub action: Option<Rect>,
    /// Reserved transient notice row, when a notice is present.
    pub notice: Option<Rect>,
    /// Contextual shortcut footer.
    pub footer: Rect,
}

impl WindowLayout {
    /// Partition the canvas and its inner body without underflow at any size.
    pub fn new(
        canvas: Rect,
        body: Rect,
        show_tabs: bool,
        show_action: bool,
        show_notice: bool,
    ) -> Self {
        let header = Rect {
            height: canvas.height.min(1),
            ..canvas
        };
        let mut y = body.y;
        let mut remaining = body.height;

        let tabs = if show_tabs && remaining > 0 {
            let height = remaining.min(3);
            let row = Rect {
                x: body.x,
                y,
                width: body.width,
                height,
            };
            y = y.saturating_add(height);
            remaining -= height;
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

        let notice = if show_notice && remaining > 0 {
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
            notice,
            footer,
        }
    }
}

/// Render the persistent tabs with Glamour's classic tabs row.
pub fn render_tab_strip(buf: &mut Buffer, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let labels = ["Flash", "Customise"];
    let active = match app.tab {
        Tab::Flash => 0,
        Tab::Customise => 1,
    };
    let border_style = Style::new().fg(theme.processing[2]).bg(theme.surface);
    let active_label_style = Style::new()
        .fg(theme.fg)
        .bg(theme.selected)
        .add_modifier(Modifier::BOLD);
    let inactive_label_style = Style::new().fg(theme.muted).bg(theme.surface);
    render_classic_tabs_row(
        buf,
        area,
        &labels,
        active,
        border_style,
        active_label_style,
        inactive_label_style,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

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
                let layout = WindowLayout::new(canvas, inner, true, true, true);
                assert!(layout.content.x >= inner.x);
                assert!(layout.content.y >= inner.y);
                assert!(layout.content.bottom() <= inner.bottom());
                assert!(layout.footer.y <= inner.bottom());
            }
        }
    }
}
