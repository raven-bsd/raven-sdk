// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Searchable, filtered filesystem changes popup.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::Widget,
};
use ratatui_glamour::{
    border::Border,
    surface::{centered_rect, render_classic_tabs_row},
    table::{HEADER_ROW, Table},
};
use raven_flash_core::human_bytes;
use raven_overlay::ChangeKind;
use unicode_width::UnicodeWidthStr;

use super::app::{App, ChangeFilter};
use super::render::{compact_size, draw_gradient_headline, draw_gradient_panel, put, wrap_result};

pub(super) fn render_popup(buf: &mut Buffer, canvas: Rect, app: &App) {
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
    let changes = app.filtered_preview_changes();
    draw_gradient_headline(
        buf,
        inner,
        app,
        &format!("Filesystem changes · {} shown", changes.len()),
        0,
    );
    let tabs_area = Rect {
        x: inner.x + 1,
        y: inner.y + 1,
        width: inner.width.saturating_sub(2),
        height: 3,
    };
    let active = match app.preview_filter {
        ChangeFilter::All => 0,
        ChangeFilter::Added => 1,
        ChangeFilter::Modified => 2,
        ChangeFilter::Deleted => 3,
        ChangeFilter::Conflicts => 4,
    };
    render_classic_tabs_row(
        buf,
        tabs_area,
        &["All", "Added", "Modified", "Deleted", "Conflicts"],
        active,
        Style::new().fg(theme.processing[2]).bg(theme.overlay),
        Style::new()
            .fg(theme.fg)
            .bg(theme.selected)
            .add_modifier(Modifier::BOLD),
        Style::new().fg(theme.muted).bg(theme.overlay),
    );
    let search_y = tabs_area.bottom().saturating_add(1);
    if app.preview_search_editing || !app.preview_search.is_empty() {
        let style = if app.preview_search_editing {
            Style::new().fg(theme.fg).bg(theme.selected)
        } else {
            Style::new().fg(theme.muted).bg(theme.overlay)
        };
        put(
            buf,
            inner.x + 2,
            search_y,
            inner.width.saturating_sub(4),
            &format!(
                "Search: {}{}",
                app.preview_search,
                if app.preview_search_editing { "_" } else { "" }
            ),
            style,
        );
    }
    let table_y = search_y.saturating_add(1);
    let details_height = 6.min(inner.height / 3).max(3);
    let footer_y = inner.bottom().saturating_sub(2);
    let details_y = footer_y.saturating_sub(details_height);
    let list_height = details_y.saturating_sub(table_y).saturating_sub(1);
    let list_area = Rect {
        x: inner.x + 2,
        y: table_y,
        width: inner.width.saturating_sub(4),
        height: list_height,
    };
    if list_area.height > 1 {
        let rows: Vec<Vec<String>> = changes
            .iter()
            .map(|change| {
                vec![
                    format!("{} {}", change.kind.marker(), change.kind.label()),
                    change.path.clone(),
                    change
                        .before
                        .as_ref()
                        .map_or_else(|| "—".into(), |before| size_label(before.size)),
                    if change.kind == ChangeKind::Deleted {
                        "—".into()
                    } else {
                        match change.entry {
                            raven_overlay::EntryKind::Directory => "—".into(),
                            _ => size_label(change.size),
                        }
                    },
                ]
            })
            .collect();
        let selected = app.preview_selected;
        let header_style = Style::new()
            .fg(theme.success[2])
            .add_modifier(Modifier::BOLD);
        let selected_style = Style::new().fg(theme.fg).bg(theme.selected);
        let normal = Style::new().fg(theme.fg);
        let deleted = Style::new().fg(theme.error[1]);
        let kinds: Vec<ChangeKind> = changes.iter().map(|change| change.kind).collect();
        let table = Table::new()
            .headers(["Action", "Path", "Before", "After"])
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
                    header_style
                } else if row as usize == selected {
                    selected_style
                } else if kinds.get(row as usize) == Some(&ChangeKind::Deleted) && column == 0 {
                    deleted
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
        let mut lines = Vec::new();
        if let Some(change) = changes.get(app.preview_selected) {
            lines.push(format!(
                "Details · {} · {}",
                change.path,
                change.kind.label()
            ));
            if let Some(root) = &change.overlay_root {
                lines.push(format!("Source: {}", root.display()));
            }
            if let Some(before) = &change.before {
                lines.push(format!(
                    "Before: {} · mode {:04o} · {}:{}",
                    human_bytes(before.size),
                    before.mode,
                    before.uid,
                    before.gid
                ));
            }
            if let Some(reason) = change.reason.clone().or_else(|| change.note.clone()) {
                lines.push(format!("Reason: {reason}"));
            }
        } else {
            lines.push("No changes match this filter.".into());
        }
        if let Some(plan) = &app.draft.plan {
            lines.push(format!(
                "Counts: {} added · {} modified · {} deleted · {} conflicts",
                plan.added_count(),
                plan.replaced_count(),
                plan.deleted_count(),
                plan.conflict_count() + plan.invalid_count()
            ));
            lines.push(format!(
                "Capacity: {} required · {} available · {}",
                compact_size(plan.space.required_bytes),
                compact_size(plan.space.available_bytes),
                plan.target_arch
                    .map(|arch| format!("Target ELF architecture: {}", arch.label()))
                    .unwrap_or_else(|| "Target ELF architecture: unknown".into())
            ));
        }
        let wrapped = wrap_result(&lines, usize::from(details_area.width.max(1)));
        for (index, line) in wrapped
            .iter()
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
    let footer = if app.preview_search_editing {
        "Type to search   Enter apply   Esc cancel"
    } else {
        "←→ Filter   ↑↓ Select   Enter Inspect   / Search   Esc Close"
    };
    put(
        buf,
        inner.x + 2,
        footer_y,
        inner.width.saturating_sub(4),
        footer,
        Style::new().fg(theme.muted).bg(theme.overlay),
    );
    let _ = UnicodeWidthStr::width("");
}

fn size_label(size: u64) -> String {
    human_bytes(size)
}
