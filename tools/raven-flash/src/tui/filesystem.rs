// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Effective image filesystem browser with reversible staged deletions.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::Widget,
};
use ratatui_glamour::{
    border::Border,
    surface::centered_rect,
    table::{HEADER_ROW, Table},
};
use raven_flash_core::human_bytes;
use raven_overlay::ChangeKind;

use super::app::App;
use super::render::{draw_gradient_headline, draw_gradient_panel, put, wrap_result};

pub(super) fn render_modal(
    buf: &mut Buffer,
    canvas: Rect,
    app: &App,
    selected: usize,
    scroll: usize,
) {
    if canvas.width < 20 || canvas.height < 10 {
        return;
    }
    let width = canvas.width.saturating_sub(4).clamp(24, 112);
    let height = canvas.height.saturating_sub(2).clamp(10, 38);
    let panel = centered_rect(canvas, width, height);
    let inner = draw_gradient_panel(buf, panel, app);
    if inner.width < 16 || inner.height < 8 {
        return;
    }
    let theme = app.theme;
    let image_name = app
        .image_info()
        .and_then(|info| info.path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "no image".into());
    draw_gradient_headline(
        buf,
        inner,
        app,
        &format!("Image filesystem · {image_name}"),
        0,
    );
    let changes = app
        .draft
        .plan
        .as_ref()
        .map(|plan| plan.changes.as_slice())
        .unwrap_or(&[]);
    let table_y = inner.y + 2;
    let details_h = 5.min(inner.height / 3).max(3);
    let footer_y = inner.bottom().saturating_sub(2);
    let details_y = footer_y.saturating_sub(details_h);
    let list_area = Rect {
        x: inner.x + 2,
        y: table_y,
        width: inner.width.saturating_sub(4),
        height: details_y.saturating_sub(table_y).saturating_sub(1),
    };
    if list_area.height > 1 {
        let rows: Vec<Vec<String>> = changes
            .iter()
            .map(|change| {
                let status = match change.kind {
                    ChangeKind::Added => "Added",
                    ChangeKind::Replaced => "Replace",
                    ChangeKind::Deleted => "Delete",
                    ChangeKind::Conflicting => "Conflict",
                    ChangeKind::Invalid => "Invalid",
                    ChangeKind::Unchanged => "",
                };
                let mode = change
                    .before
                    .as_ref()
                    .map_or_else(|| "0644".into(), |before| format!("{:04o}", before.mode));
                let owner = change.before.as_ref().map_or_else(
                    || "root:wheel".into(),
                    |before| format!("{}:{}", before.uid, before.gid),
                );
                vec![
                    format!("{} {}", change.kind.marker(), change.path),
                    human_bytes(change.size),
                    mode,
                    owner,
                    status.to_owned(),
                ]
            })
            .collect();
        let header = Style::new()
            .fg(theme.success[2])
            .add_modifier(Modifier::BOLD);
        let selected_style = Style::new().fg(theme.fg).bg(theme.selected);
        let normal = Style::new().fg(theme.fg);
        let muted = Style::new().fg(theme.muted);
        let kinds: Vec<ChangeKind> = changes.iter().map(|change| change.kind).collect();
        let table = Table::new()
            .headers(["Name", "Size", "Mode", "Owner", "Status"])
            .rows(rows)
            .border(Border::empty())
            .border_top(false)
            .border_bottom(false)
            .border_left(false)
            .border_right(false)
            .border_header(false)
            .border_column(false)
            .wrap(false)
            .height(list_area.height)
            .y_offset(selected.saturating_sub(usize::from(list_area.height.saturating_sub(2))))
            .style_fn(move |row, column| {
                if row == HEADER_ROW {
                    header
                } else if row as usize == selected {
                    selected_style
                } else if kinds.get(row as usize) == Some(&ChangeKind::Deleted) && column == 4 {
                    Style::new().fg(theme.error[1])
                } else if column == 2 || column == 3 {
                    muted
                } else {
                    normal
                }
            });
        (&table).render(list_area, buf);
    }
    let details_area = Rect {
        x: inner.x + 2,
        y: details_y,
        width: inner.width.saturating_sub(4),
        height: footer_y.saturating_sub(details_y),
    };
    if details_area.height > 0 {
        let lines = if let Some(change) = changes.get(selected) {
            vec![
                format!("Selected entry: {}", change.path),
                format!(
                    "{} · {} · mode {} · {} bytes{}",
                    change.kind.label(),
                    change.entry.label(),
                    change.before.as_ref().map_or(0o644, |before| before.mode),
                    change.size,
                    change
                        .reason
                        .as_ref()
                        .map(|reason| format!(" · {reason}"))
                        .unwrap_or_default()
                ),
                format!("Staged deletions: {}", app.draft.deletions.len()),
            ]
        } else {
            vec![
                "No filesystem changes staged.".into(),
                "Add an overlay or stage a deletion with Del.".into(),
            ]
        };
        let wrapped = wrap_result(&lines, usize::from(details_area.width.max(1)));
        for (index, line) in wrapped
            .iter()
            .skip(scroll.min(wrapped.len().saturating_sub(1)))
            .take(usize::from(details_area.height))
            .enumerate()
        {
            put(
                buf,
                details_area.x,
                details_area.y + index as u16,
                details_area.width,
                line,
                Style::new().fg(theme.modal_fg).bg(theme.overlay),
            );
        }
    }
    put(
        buf,
        inner.x + 2,
        footer_y,
        inner.width.saturating_sub(4),
        &format!(
            "{} entries marked for deletion   Enter Inspect   Del Delete   u Undo   d Changes   e Export   Esc Back",
            app.draft.deletions.len()
        ),
        Style::new().fg(theme.muted).bg(theme.overlay),
    );
}
