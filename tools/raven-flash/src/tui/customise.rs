// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Customise pane: ordered overlays, summary and output.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::Widget,
};
use ratatui_glamour::{
    border::Border,
    table::{HEADER_ROW, Table},
};
use raven_overlay::ChangeKind;
use std::path::Path;
use unicode_width::UnicodeWidthStr;

use super::app::{ActionId, App, ControlId};
use super::render::{
    button_width, compact_size, draw_button, draw_plain_lines, draw_right_buttons, fill_row, inset,
    path_tail, put, sanitize_controls, section_rule, shorten_suffix, truncate_text, wrap_words,
};

fn overlay_control_height(app: &App, width: u16) -> u16 {
    if app.overlay_moving {
        return 1;
    }
    if width == 0 {
        return 0;
    }
    let gap = 2u16;
    let mut x = 0u16;
    let mut rows = 1u16;
    for label in ["Add", "Preview"] {
        let button = button_width(label).min(width);
        if x > 0 && x.saturating_add(button) > width {
            rows = rows.saturating_add(1);
            x = 0;
        }
        x = x.saturating_add(button).saturating_add(gap);
    }
    rows
}

fn customise_summary_lines(app: &App) -> Vec<(String, Style)> {
    let theme = app.theme;
    let mut lines: Vec<(String, Style)> = Vec::new();
    match &app.draft.plan {
        Some(plan) => {
            lines.push((
                format!(
                    "{} additions · {} replacements · {} unchanged · {} conflicts",
                    plan.count(ChangeKind::Added),
                    plan.count(ChangeKind::Replaced),
                    plan.count(ChangeKind::Unchanged),
                    plan.count(ChangeKind::Conflicting) + plan.count(ChangeKind::Invalid)
                ),
                Style::new().fg(if plan.has_blocking_issues() {
                    theme.error[1]
                } else {
                    theme.fg
                }),
            ));
            if plan.space.sufficient {
                lines.push((
                    format!(
                        "{} required · {} available",
                        compact_size(plan.space.required_bytes),
                        compact_size(plan.space.available_bytes)
                    ),
                    Style::new().fg(theme.success[1]),
                ));
            } else {
                lines.push((
                    format!(
                        "Insufficient space: {} required · {} available · {} short · inodes short {}",
                        compact_size(plan.space.required_bytes),
                        compact_size(plan.space.available_bytes),
                        compact_size(plan.space.shortage_bytes()),
                        plan.space.shortage_inodes()
                    ),
                    Style::new().fg(theme.error[1]),
                ));
            }
            lines.push((
                format!(
                    "Inodes: {} required · {} free",
                    plan.space.required_inodes, plan.space.free_inodes
                ),
                Style::new().fg(if plan.space.sufficient {
                    theme.fg
                } else {
                    theme.error[1]
                }),
            ));
            lines.push((
                format!(
                    "{} warnings · {} missing libraries",
                    plan.warnings.len(),
                    plan.missing_libraries.len()
                ),
                Style::new().fg(
                    if plan.warnings.is_empty() && plan.missing_libraries.is_empty() {
                        theme.success[1]
                    } else {
                        theme.warning[1]
                    },
                ),
            ));
            for missing in &plan.missing_libraries {
                lines.push((
                    format!("Missing library: {missing}"),
                    Style::new().fg(theme.warning[1]),
                ));
            }
            for warning in &plan.warnings {
                lines.push((
                    format!("Warning: {warning}"),
                    Style::new().fg(theme.warning[1]),
                ));
            }
        }
        None => {
            if let Some(error) = &app.draft.plan_error {
                lines.push((error.clone(), Style::new().fg(theme.error[1])));
            } else if app.plan_recalculation_pending() {
                lines.push((
                    "Recalculating overlay plan...".into(),
                    Style::new().fg(theme.muted),
                ));
            } else if app.draft.overlays.is_empty() && app.draft.deletions.is_empty() {
                lines.push((
                    "Add an overlay directory to stage changes.".into(),
                    Style::new().fg(theme.muted),
                ));
            } else {
                lines.push((
                    "No plan available. Select a verified source image.".into(),
                    Style::new().fg(theme.muted),
                ));
            }
        }
    }
    lines
}

fn wrapped_summary_lines(app: &App, width: usize) -> Vec<(String, Style)> {
    let mut wrapped = Vec::new();
    for (text, style) in customise_summary_lines(app) {
        for line in wrap_words(&[text], width) {
            wrapped.push((line, style));
        }
    }
    wrapped
}

pub(super) fn render(buf: &mut Buffer, body: Rect, action: Option<Rect>, app: &App) {
    if body.width == 0 || body.height == 0 {
        return;
    }
    let mut remaining = body.height;
    if let Some(action) = action
        && action.y < body.bottom()
    {
        remaining = action.y.saturating_sub(body.y);
    }
    if remaining == 0 {
        if let Some(action) = action {
            render_customise_action(buf, action, app);
        }
        return;
    }
    let content_width = body.width.saturating_sub(2).max(1);
    let content_width_usize = usize::from(content_width);
    let output_needed = 3u16.min(remaining);
    let summary_needed = (1u16
        .saturating_add(wrapped_summary_lines(app, content_width_usize).len() as u16))
    .min(remaining);
    let controls_rows = overlay_control_height(app, content_width);
    let overlay_body = controls_rows.saturating_add(if app.draft.overlays.is_empty() {
        1
    } else {
        1u16.saturating_add(app.draft.overlays.len() as u16)
    });
    let overlays_needed = 1u16.saturating_add(overlay_body);

    let mut overlays_h = overlays_needed.min(remaining.saturating_sub(output_needed));
    let mut summary_h = summary_needed.min(
        remaining
            .saturating_sub(output_needed)
            .saturating_sub(overlays_h),
    );
    if summary_h < summary_needed {
        let min_overlays = 1u16
            .saturating_add(controls_rows)
            .saturating_add(1)
            .min(overlays_h);
        let deficit = summary_needed.saturating_sub(summary_h);
        let give = deficit.min(overlays_h.saturating_sub(min_overlays));
        overlays_h = overlays_h.saturating_sub(give);
        summary_h = summary_h.saturating_add(give);
    }
    let output_h = output_needed.min(
        remaining
            .saturating_sub(overlays_h)
            .saturating_sub(summary_h),
    );
    let mut y = body.y;

    if overlays_h > 0 {
        render_customise_overlays(
            buf,
            Rect {
                x: body.x,
                y,
                width: body.width,
                height: overlays_h,
            },
            app,
        );
        y = y.saturating_add(overlays_h);
    }

    if summary_h > 0 {
        render_customise_summary(
            buf,
            Rect {
                x: body.x,
                y,
                width: body.width,
                height: summary_h,
            },
            app,
        );
        y = y.saturating_add(summary_h);
    }

    if output_h > 0 {
        render_customise_output(
            buf,
            Rect {
                x: body.x,
                y,
                width: body.width,
                height: output_h,
            },
            app,
        );
    }

    if let Some(action) = action {
        render_customise_action(buf, action, app);
    }
}

fn render_customise_overlays(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let detail = format!(
        "{} director{}",
        app.draft.overlays.len(),
        if app.draft.overlays.len() == 1 {
            "y"
        } else {
            "ies"
        }
    );
    let content = inset(section_rule(buf, area, app, "Overlays", &detail));
    if content.width == 0 || content.height == 0 {
        return;
    }
    let focus = app.focus();
    let controls_bottom = if app.overlay_moving {
        let hint = if app.ascii {
            "Arrows move  Esc accept  Del delete"
        } else {
            "↑↓ move  Esc confirm  Del delete"
        };
        put(
            buf,
            content.x,
            content.y,
            content.width,
            &shorten_suffix(hint, usize::from(content.width)),
            Style::new()
                .fg(theme.warning[1])
                .add_modifier(Modifier::BOLD),
        );
        content.y.saturating_add(1)
    } else {
        let controls = [
            ("Add", ControlId::AddOverlay, true),
            ("Preview", ControlId::Preview, app.draft.plan.is_some()),
        ];
        let gap = 2u16;
        let mut x = content.x;
        let mut row_y = content.y;
        let mut placed = Vec::new();
        for (label, control, enabled) in controls {
            let width = button_width(label).min(content.width);
            if x > content.x && x.saturating_add(width) > content.right() {
                x = content.x;
                row_y = row_y.saturating_add(1);
            }
            if row_y >= content.bottom() {
                break;
            }
            placed.push((label, control, enabled, x, row_y, width));
            x = x.saturating_add(width).saturating_add(gap);
        }
        let bottom = placed
            .last()
            .map(|(_, _, _, _, y, _)| y.saturating_add(1))
            .unwrap_or(content.y);
        for (label, control, enabled, x, y, width) in placed {
            draw_button(
                buf,
                Rect::new(x, y, width, 1),
                label,
                focus == control,
                enabled,
                theme,
            );
        }
        bottom
    };
    let list_area = Rect {
        y: controls_bottom,
        height: content.bottom().saturating_sub(controls_bottom),
        ..content
    };
    if list_area.height == 0 || list_area.y >= list_area.bottom() {
        return;
    }
    if app.draft.overlays.is_empty() {
        put(
            buf,
            list_area.x,
            list_area.y,
            list_area.width,
            "No overlay directories. Choose Add to append one.",
            Style::new().fg(theme.muted),
        );
        return;
    }
    let selected_overlay = app.draft.selected_overlay;
    let focus_overlays = focus == ControlId::OverlayList;
    let moving = app.overlay_moving && focus_overlays;
    let header_style = Style::new()
        .fg(theme.success[2])
        .add_modifier(Modifier::BOLD);
    let selected_row = Style::new().fg(theme.fg).bg(theme.selected);
    let bright_row = Style::new()
        .fg(theme.button_fg)
        .bg(theme.button_selected_bg)
        .add_modifier(Modifier::BOLD);
    let normal = Style::new().fg(theme.fg);
    let muted = Style::new().fg(theme.muted);
    let selected_style = if moving { bright_row } else { selected_row };
    let y_offset = selected_overlay
        .saturating_add(2)
        .saturating_sub(usize::from(list_area.height));
    let compact = list_area.width < 90;
    let table = if compact {
        let total = usize::from(list_area.width.max(1));
        let max_changes = app
            .draft
            .overlays
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let changes = app.draft.plan.as_ref().map_or(0, |plan| {
                    plan.changes
                        .iter()
                        .filter(|change| change.overlay_index == Some(index + 1))
                        .count()
                });
                let size: u64 = app.draft.plan.as_ref().map_or(0, |plan| {
                    plan.changes
                        .iter()
                        .filter(|change| change.overlay_index == Some(index + 1))
                        .map(|change| change.size)
                        .sum()
                });
                if changes > 0 {
                    format!("{} · {}", changes, compact_size(size)).width()
                } else {
                    1
                }
            })
            .max()
            .unwrap_or(1)
            .max("Changes".len());
        let changes_width = max_changes
            .saturating_add(1)
            .min(total.saturating_sub(9))
            .max(5);
        let directory_width = total.saturating_sub(changes_width).clamp(4, 34);
        let rows: Vec<Vec<String>> = app
            .draft
            .overlays
            .iter()
            .enumerate()
            .map(|(index, overlay)| {
                let changes = app.draft.plan.as_ref().map_or(0, |plan| {
                    plan.changes
                        .iter()
                        .filter(|change| change.overlay_index == Some(index + 1))
                        .count()
                });
                let size: u64 = app.draft.plan.as_ref().map_or(0, |plan| {
                    plan.changes
                        .iter()
                        .filter(|change| change.overlay_index == Some(index + 1))
                        .map(|change| change.size)
                        .sum()
                });
                let path = sanitize_controls(&overlay.display().to_string());
                vec![
                    compact_overlay_path(&path, directory_width as u16),
                    format!(
                        " {}",
                        truncate_text(
                            &if changes > 0 {
                                format!("{} · {}", changes, compact_size(size))
                            } else {
                                "0".into()
                            },
                            changes_width.saturating_sub(1),
                        )
                    ),
                ]
            })
            .collect();
        Table::new()
            .headers([
                truncate_text("Directory", directory_width),
                format!(
                    " {}",
                    truncate_text("Changes", changes_width.saturating_sub(1))
                ),
            ])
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
            .y_offset(y_offset)
            .style_fn(move |row, column| {
                if row == HEADER_ROW {
                    header_style
                } else if focus_overlays && row as usize == selected_overlay {
                    selected_style
                } else if column == 1 {
                    muted
                } else {
                    normal
                }
            })
    } else {
        let rows: Vec<Vec<String>> = app
            .draft
            .overlays
            .iter()
            .enumerate()
            .map(|(index, overlay)| {
                let changes = app.draft.plan.as_ref().map_or(0, |plan| {
                    plan.changes
                        .iter()
                        .filter(|change| change.overlay_index == Some(index + 1))
                        .count()
                });
                let size: u64 = app.draft.plan.as_ref().map_or(0, |plan| {
                    plan.changes
                        .iter()
                        .filter(|change| change.overlay_index == Some(index + 1))
                        .map(|change| change.size)
                        .sum()
                });
                let path = sanitize_controls(&overlay.display().to_string());
                vec![
                    (index + 1).to_string(),
                    compact_overlay_path(&path, list_area.width.saturating_sub(18)),
                    if changes > 0 {
                        changes.to_string()
                    } else {
                        "—".into()
                    },
                    if changes > 0 {
                        compact_size(size)
                    } else {
                        "—".into()
                    },
                ]
            })
            .collect();
        Table::new()
            .headers(["Priority", "Directory", "Files", "Size"])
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
            .y_offset(y_offset)
            .style_fn(move |row, column| {
                if row == HEADER_ROW {
                    header_style
                } else if focus_overlays && row as usize == selected_overlay {
                    selected_style
                } else if column == 0 || column == 2 || column == 3 {
                    muted
                } else {
                    normal
                }
            })
    };
    (&table).render(list_area, buf);
}

fn compact_overlay_path(path: &str, width: u16) -> String {
    let width = usize::from(width.max(1));
    let candidate = Path::new(path);
    if let Some(name) = candidate.file_name() {
        let compact = format!(".../{}", name.to_string_lossy());
        if compact.width() <= width {
            return compact;
        }
    }
    path_tail(path, width as u16)
}

fn render_customise_summary(buf: &mut Buffer, area: Rect, app: &App) {
    let content = inset(section_rule(buf, area, app, "Image filesystem", ""));
    if content.width == 0 || content.height == 0 {
        return;
    }
    let lines = wrapped_summary_lines(app, usize::from(content.width.max(1)));
    draw_plain_lines(buf, content, &lines, 0);
}

fn render_customise_output(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let content = inset(section_rule(buf, area, app, "Output image", ""));
    if content.width == 0 || content.height == 0 {
        return;
    }
    let row = Rect {
        x: content.x,
        y: content.y,
        width: content.width,
        height: 1,
    };
    let change_x = draw_right_buttons(
        buf,
        row,
        app,
        &[("Change", app.focus() == ControlId::Output, true)],
    );
    let available = change_x.saturating_sub(content.x).saturating_sub(1);
    let path = app
        .draft
        .output
        .as_ref()
        .map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        })
        .unwrap_or_else(|| "Not set".into());
    put(
        buf,
        content.x,
        content.y,
        available,
        &shorten_suffix(&path, usize::from(available)),
        Style::new().fg(if app.draft.output.is_some() {
            theme.fg
        } else {
            theme.muted
        }),
    );
    if content.height > 1 {
        let folder = app
            .draft
            .output
            .as_ref()
            .and_then(|path| path.parent().map(|parent| parent.display().to_string()))
            .unwrap_or_default();
        put(
            buf,
            content.x,
            content.y + 1,
            content.width,
            &path_tail(&folder, content.width),
            Style::new().fg(theme.muted),
        );
    }
}

fn render_customise_action(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill_row(buf, area, area.y, Style::new().bg(theme.surface));
    let save = app
        .actions()
        .into_iter()
        .find(|action| action.id == ActionId::Save);
    let enabled = save.as_ref().is_some_and(|action| action.enabled);
    let content = inset(area);
    if content.width == 0 {
        return;
    }
    let button_y = area.bottom().saturating_sub(1);
    draw_right_buttons(
        buf,
        Rect {
            x: content.x,
            y: button_y,
            width: content.width,
            height: 1,
        },
        app,
        &[("Save image", app.focus() == ControlId::Save, enabled)],
    );
    let status = if enabled {
        "Ready to compose.".to_owned()
    } else {
        save.map(|action| action.hint)
            .unwrap_or_else(|| "Save is unavailable.".into())
    };
    let status_style = if enabled {
        Style::new().fg(theme.success[1]).bg(theme.surface)
    } else {
        Style::new().fg(theme.muted).bg(theme.surface)
    };
    let lines = wrap_words(&[status], usize::from(content.width.max(1)));
    for (index, line) in lines
        .iter()
        .take(usize::from(area.height.saturating_sub(1)))
        .enumerate()
    {
        put(
            buf,
            content.x,
            area.y.saturating_add(index as u16),
            content.width,
            line,
            status_style,
        );
    }
}
