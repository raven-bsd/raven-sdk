// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Glamour popup browser for image, overlay and output selection.

use std::any::Any;

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};
use ratatui_glamour::{
    rule::dashed_title,
    surface::{centered_rect, render_gradient_rounded_panel},
    widgets::list::{Item, ItemDelegate, Model, RenderContext},
};
use raven_flash_core::human_bytes;

use super::app::{App, BrowserEntry, BrowserKind, BrowserPurpose};
use super::render::{
    path_tail, put, render_ascii_gradient_panel, sanitize_controls, shorten_suffix,
};

struct BrowserItem {
    name: String,
    detail: String,
    size: u64,
    kind: BrowserKind,
}

impl Item for BrowserItem {
    fn filter_value(&self) -> String {
        format!("{} {}", self.name, self.detail)
    }
}

struct BrowserDelegate {
    selected: Style,
    normal: Style,
    directory: Style,
    recent: Style,
    muted: Style,
    cursor: String,
}

impl ItemDelegate for BrowserDelegate {
    fn render(&self, item: &dyn Item, context: RenderContext<'_>) -> Vec<Line<'static>> {
        let Some(item) = (item as &dyn Any).downcast_ref::<BrowserItem>() else {
            return Vec::new();
        };
        let pointer = if context.selected {
            self.cursor.as_str()
        } else {
            " "
        };
        let row_style = if context.selected {
            self.selected
        } else {
            match item.kind {
                BrowserKind::Directory | BrowserKind::Parent | BrowserKind::UseDirectory => {
                    self.directory
                }
                BrowserKind::Recent => self.recent,
                BrowserKind::File => self.normal,
            }
        };
        let mut detail = item.detail.clone();
        if item.size > 0 && !matches!(item.kind, BrowserKind::Directory | BrowserKind::Parent) {
            if !detail.is_empty() {
                detail.push_str(" · ");
            }
            detail.push_str(&human_bytes(item.size));
        }
        let mut spans = vec![
            Span::styled(
                pointer.to_string(),
                if context.selected {
                    self.selected
                } else {
                    self.muted
                },
            ),
            Span::styled(" ", self.muted),
            Span::styled(item.name.clone(), row_style),
        ];
        if !detail.is_empty() {
            spans.push(Span::styled(format!("  {detail}"), self.muted));
        }
        vec![Line::from(spans)]
    }

    fn height(&self) -> usize {
        1
    }

    fn spacing(&self) -> usize {
        0
    }
}

fn item_from_entry(entry: &BrowserEntry) -> BrowserItem {
    BrowserItem {
        name: sanitize_controls(&entry.name),
        detail: sanitize_controls(&entry.detail),
        size: entry.size,
        kind: entry.kind,
    }
}

fn model_for(
    entries: &[&BrowserEntry],
    selected: Option<usize>,
    width: usize,
    height: usize,
    app: &App,
) -> Model<BrowserItem, BrowserDelegate> {
    let theme = app.theme;
    let items: Vec<BrowserItem> = entries.iter().map(|entry| item_from_entry(entry)).collect();
    let delegate = BrowserDelegate {
        selected: Style::new()
            .fg(theme.fg)
            .bg(theme.selected)
            .add_modifier(Modifier::BOLD),
        normal: Style::new().fg(theme.fg),
        directory: Style::new().fg(theme.success[1]),
        recent: Style::new().fg(theme.highlight),
        muted: Style::new().fg(theme.muted),
        cursor: if app.ascii { ">" } else { "▸" }.into(),
    };
    let mut model = Model::new(items, delegate, width, height);
    model.show_title = false;
    model.show_filter = false;
    model.show_status_bar = false;
    model.show_pagination = false;
    model.show_help = false;
    model.filtering_enabled = false;
    model.item_name_singular = "entry".into();
    model.item_name_plural = "entries".into();
    model.set_size(width, height);
    if let Some(selected) = selected {
        model.select(selected);
    }
    model
}

pub(super) fn render_popup(buf: &mut Buffer, canvas: Rect, app: &App) {
    let Some(browser) = &app.browser else {
        return;
    };
    let theme = app.theme;
    if canvas.width < 10 || canvas.height < 6 {
        return;
    }
    let width = canvas.width.saturating_sub(4).clamp(10, 100);
    let height = canvas.height.saturating_sub(2).clamp(6, 36);
    let panel = centered_rect(canvas, width, height);
    let fill = Style::new().fg(theme.modal_fg).bg(theme.overlay);
    let inner = if app.ascii {
        render_ascii_gradient_panel(buf, panel, fill, &theme.quit_frame);
        Rect::new(panel.x + 1, panel.y + 1, panel.width - 2, panel.height - 2)
    } else {
        render_gradient_rounded_panel(buf, panel, fill, &theme.quit_frame)
    };
    if inner.width < 8 || inner.height < 4 {
        return;
    }
    let title = match browser.purpose {
        BrowserPurpose::Image => "Open image",
        BrowserPurpose::Overlay => "Select overlay directory",
        BrowserPurpose::Output => "Choose output image",
        BrowserPurpose::Export => "Export removals",
    };
    let header = Rect {
        x: inner.x + 2,
        y: inner.y,
        width: inner.width.saturating_sub(4),
        height: 1,
    };
    dashed_title(
        header,
        buf,
        title,
        theme.modal_fg,
        theme.primary,
        theme.processing[0],
    );

    let footer_y = inner.bottom().saturating_sub(1);
    let meta_y = footer_y.saturating_sub(1);
    let path_active = browser.path_input.is_some();
    let path_y = if path_active {
        meta_y.saturating_sub(1)
    } else {
        meta_y
    };
    let body_top = inner.y.saturating_add(2);
    let body_bottom = if path_active {
        path_y.saturating_sub(1)
    } else {
        meta_y.saturating_sub(1)
    };
    if body_top < body_bottom {
        let recent_entries: Vec<(usize, &BrowserEntry)> = browser
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.kind == BrowserKind::Recent)
            .collect();
        let directory_entries: Vec<(usize, &BrowserEntry)> = browser
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.kind != BrowserKind::Recent)
            .collect();
        let total_height = usize::from(body_bottom - body_top);
        let recent_height = if !recent_entries.is_empty() && total_height >= 4 {
            let rows = (recent_entries.len().min(4) + 1)
                .min(total_height / 2)
                .max(2);
            recent_entries
                .iter()
                .map(|(_, entry)| Some(*entry))
                .collect::<Vec<_>>()
                .len()
                .min(rows)
        } else {
            0
        };
        let mut y = body_top;
        if !recent_entries.is_empty() && recent_height >= 2 {
            let rule = Rect {
                x: inner.x + 2,
                y,
                width: inner.width.saturating_sub(4),
                height: 1,
            };
            dashed_title(
                rule,
                buf,
                "Recent images",
                theme.highlight,
                theme.primary,
                theme.processing[0],
            );
            y += 1;
            let list_h = (recent_height as u16)
                .saturating_sub(1)
                .min(body_bottom.saturating_sub(y));
            let list_area = Rect {
                x: inner.x + 2,
                y,
                width: inner.width.saturating_sub(4),
                height: list_h,
            };
            let selected_local = recent_entries
                .iter()
                .position(|(index, _)| *index == browser.selected);
            let entries: Vec<&BrowserEntry> =
                recent_entries.iter().map(|(_, entry)| *entry).collect();
            let model = model_for(
                &entries,
                selected_local,
                usize::from(list_area.width),
                usize::from(list_area.height),
                app,
            );
            model.render(list_area, buf);
            y = y.saturating_add(list_h);
        }
        if y < body_bottom {
            let dir_label = shorten_suffix(
                &browser.current_dir.display().to_string(),
                usize::from(inner.width.saturating_sub(8)).max(4),
            );
            let rule = Rect {
                x: inner.x + 2,
                y,
                width: inner.width.saturating_sub(4),
                height: 1,
            };
            dashed_title(
                rule,
                buf,
                &dir_label,
                theme.highlight,
                theme.primary,
                theme.processing[0],
            );
            y += 1;
            let list_area = Rect {
                x: inner.x + 2,
                y,
                width: inner.width.saturating_sub(4),
                height: body_bottom.saturating_sub(y),
            };
            if list_area.height > 0 {
                let selected_local = directory_entries
                    .iter()
                    .position(|(index, _)| *index == browser.selected);
                let entries: Vec<&BrowserEntry> =
                    directory_entries.iter().map(|(_, entry)| *entry).collect();
                let model = model_for(
                    &entries,
                    selected_local,
                    usize::from(list_area.width),
                    usize::from(list_area.height),
                    app,
                );
                model.render(list_area, buf);
            }
        }
    }

    if let Some(input) = &browser.path_input {
        let style = Style::new().fg(theme.fg).bg(theme.selected);
        put(
            buf,
            inner.x + 2,
            path_y,
            inner.width.saturating_sub(4),
            &format!("Path: {input}{}", if app.ascii { "_" } else { "█" }),
            style,
        );
    }
    if let Some(error) = &browser.error {
        put(
            buf,
            inner.x + 2,
            meta_y,
            inner.width.saturating_sub(4),
            error,
            Style::new().fg(theme.error[1]).bg(theme.overlay),
        );
    } else if let Some(entry) = browser.entries.get(browser.selected) {
        let detail = if entry.detail.is_empty() {
            format!("{}  {}", entry.name, entry.path.display())
        } else {
            format!("{}  ·  {}", entry.detail, entry.path.display())
        };
        put(
            buf,
            inner.x + 2,
            meta_y,
            inner.width.saturating_sub(4),
            &path_tail(&detail, inner.width.saturating_sub(4)),
            Style::new().fg(theme.modal_fg).bg(theme.overlay),
        );
    }
    let hints = if path_active {
        "Enter apply   Esc cancel   Ctrl+U clear"
    } else {
        "Enter open/select   ← parent   p path   ~ home   Esc cancel"
    };
    put(
        buf,
        inner.x + 2,
        footer_y,
        inner.width.saturating_sub(4),
        hints,
        Style::new().fg(theme.muted).bg(theme.overlay),
    );
}
