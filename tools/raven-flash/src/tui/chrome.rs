// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Shared Glamour window chrome and responsive regions.

use ratatui::layout::Rect;

/// Calculated regions of the dashboard window in cell coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowLayout {
    /// Outer title row.
    pub header: Rect,
    /// Main useful content region.
    pub content: Rect,
    /// Reserved full-screen action/warning row, when available.
    pub action: Option<Rect>,
    /// Reserved transient notice row, when a notice is present.
    pub notice: Option<Rect>,
    /// Contextual shortcut footer.
    pub footer: Rect,
}

impl WindowLayout {
    /// Partition the canvas and its inner body without underflow at any size.
    pub fn new(canvas: Rect, body: Rect, show_action: bool, show_notice: bool) -> Self {
        let header = Rect {
            height: canvas.height.min(1),
            ..canvas
        };
        let y = body.y;
        let mut remaining = body.height;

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
            content,
            action,
            notice,
            footer,
        }
    }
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
                let layout = WindowLayout::new(canvas, inner, true, true);
                assert!(layout.content.x >= inner.x);
                assert!(layout.content.y >= inner.y);
                assert!(layout.content.bottom() <= inner.bottom());
                assert!(layout.footer.y <= inner.bottom());
            }
        }
    }
}
