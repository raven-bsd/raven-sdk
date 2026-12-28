// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Customise tab: source image, ordered overlays, summary and output.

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
use unicode_width::UnicodeWidthStr;

use super::app::{ActionId, App, ControlId};
use super::render::{
    compact_size, draw_plain_lines, fill_row, inset, path_tail, put, sanitize_controls,
    section_rule, shorten_suffix,
};

pub(super) fn render(buf: &mut Buffer, body: Rect, action: Option<Rect>, app: &App) {
    if body.width == 0 || body.height == 0 {
        return;
    }
    let source_h = 4.min(body.height);
    let output_h = 3.min(body.height.saturating_sub(source_h));
    let summary_h = 5.min(body.height.saturating_sub(source_h + output_h));
    let overlays_h = body.height.saturating_sub(source_h + output_h + summary_h);

    let source_area = Rect {
        height: source_h,
        ..body
    };
    render_customise_source(buf, source_area, app);

    let overlays_area = Rect {
        y: body.y + source_h,
        height: overlays_h,
        ..body
    };
    if overlays_h > 0 {
        render_customise_overlays(buf, overlays_area, app);
    }

    let summary_area = Rect {
        y: body.y + source_h + overlays_h,
        height: summary_h,
        ..body
    };
    if summary_h > 0 {
        render_customise_summary(buf, summary_area, app);
    }

    let output_area = Rect {
        y: body.y + source_h + overlays_h + summary_h,
        height: output_h,
        ..body
    };
    if output_h > 0 {
        render_customise_output(buf, output_area, app);
    }

    if let Some(action) = action {
        render_customise_action(buf, action, app);
    }
}

fn render_customise_source(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let content = inset(section_rule(buf, area, app, "Source image", ""));
    if content.width == 0 || content.height == 0 {
        return;
    }
    let browse = "[ Browse ]";
    let browse_width = browse.width() as u16;
    let browse_x = content.right().saturating_sub(browse_width).max(content.x);
    let focused = app.focus() == ControlId::BrowseImage;
    let row_style = if focused {
        Style::new().fg(theme.fg).bg(theme.selected)
    } else {
        Style::new().fg(theme.fg)
    };
    fill_row(buf, content, content.y, row_style);
    let (name, style) = if let Some(info) = app.image_info() {
        (
            info.path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| info.path.display().to_string()),
            row_style,
        )
    } else {
        (
            "No source image selected.".to_owned(),
            Style::new().fg(theme.muted),
        )
    };
    let available = content.width.saturating_sub(browse_width + 1);
    put(
        buf,
        content.x,
        content.y,
        available,
        &shorten_suffix(&name, usize::from(available)),
        style,
    );
    put(buf, browse_x, content.y, browse_width, browse, row_style);
    if content.height > 1 {
        let folder = app
            .image_info()
            .and_then(|info| {
                info.path
                    .parent()
                    .map(|parent| parent.display().to_string())
            })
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
    if content.height > 2
        && let Some(error) = &app.image_error
    {
        put(
            buf,
            content.x,
            content.y + 2,
            content.width,
            error,
            Style::new().fg(theme.error[1]),
        );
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
    let controls = [
        ("[ Add ]", ControlId::AddOverlay, true),
        (
            "[ Remove ]",
            ControlId::RemoveOverlay,
            !app.draft.overlays.is_empty(),
        ),
        (
            "[ Move up ]",
            ControlId::MoveOverlayUp,
            app.draft.selected_overlay > 0 && !app.draft.overlays.is_empty(),
        ),
        (
            "[ Move down ]",
            ControlId::MoveOverlayDown,
            app.draft.overlays.len() > app.draft.selected_overlay.saturating_add(1),
        ),
        ("[ Preview ]", ControlId::Preview, app.draft.plan.is_some()),
    ];
    let focus = app.focus();
    let selected_style = Style::new()
        .fg(theme.fg)
        .bg(theme.selected)
        .add_modifier(Modifier::BOLD);
    let enabled_style = Style::new().fg(theme.highlight);
    let disabled_style = Style::new().fg(theme.muted);
    let mut control_styles = Vec::new();
    for (_, control, enabled) in &controls {
        control_styles.push(if focus == *control {
            selected_style
        } else if *enabled {
            enabled_style
        } else {
            disabled_style
        });
    }
    let control_table = Table::new()
        .row(controls.iter().map(|(label, _, _)| (*label).to_owned()))
        .border(Border::empty())
        .border_top(false)
        .border_bottom(false)
        .border_left(false)
        .border_right(false)
        .border_header(false)
        .border_column(false)
        .wrap(false)
        .height(1)
        .style_fn(move |_, column| control_styles.get(column).copied().unwrap_or(enabled_style));
    let control_area = Rect {
        height: 1.min(content.height),
        ..content
    };
    (&control_table).render(control_area, buf);
    let list_area = Rect {
        y: content.y + control_area.height,
        height: content.height.saturating_sub(control_area.height),
        ..content
    };
    if list_area.height == 0 {
        return;
    }
    if app.draft.overlays.is_empty() {
        put(
            buf,
            list_area.x,
            list_area.y,
            list_area.width,
            "No overlay directories. Choose Add overlay to append one.",
            Style::new().fg(theme.muted),
        );
        return;
    }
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
                path_tail(&path, list_area.width.saturating_sub(18)),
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
    let selected_overlay = app.draft.selected_overlay;
    let focus_overlays = focus == ControlId::OverlayList;
    let header_style = Style::new()
        .fg(theme.highlight)
        .add_modifier(Modifier::BOLD);
    let selected_row = Style::new().fg(theme.fg).bg(theme.selected);
    let normal = Style::new().fg(theme.fg);
    let muted = Style::new().fg(theme.muted);
    let table = Table::new()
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
        .style_fn(move |row, column| {
            if row == HEADER_ROW {
                header_style
            } else if focus_overlays && row as usize == selected_overlay {
                selected_row
            } else if column == 0 || column == 2 || column == 3 {
                muted
            } else {
                normal
            }
        });
    (&table).render(list_area, buf);
}

fn render_customise_summary(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let content = inset(section_rule(buf, area, app, "Image filesystem", ""));
    if content.width == 0 || content.height == 0 {
        return;
    }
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
            if let Some(missing) = plan.missing_libraries.first() {
                lines.push((
                    format!("Missing library: {missing}"),
                    Style::new().fg(theme.warning[1]),
                ));
            } else if let Some(warning) = plan.warnings.first() {
                lines.push((
                    format!("Warning: {warning}"),
                    Style::new().fg(theme.warning[1]),
                ));
            }
        }
        None => {
            if let Some(error) = &app.draft.plan_error {
                lines.push((error.clone(), Style::new().fg(theme.error[1])));
            } else if app.draft.overlays.is_empty() {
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
    draw_plain_lines(buf, content, &lines, 0);
}

fn render_customise_output(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let content = inset(section_rule(buf, area, app, "Output image", ""));
    if content.width == 0 || content.height == 0 {
        return;
    }
    let focused = app.focus() == ControlId::Output;
    let style = if focused {
        Style::new().fg(theme.fg).bg(theme.selected)
    } else {
        Style::new().fg(theme.fg)
    };
    fill_row(buf, content, content.y, style);
    let change = "[ Change ]";
    let change_width = change.width() as u16;
    let x = content.right().saturating_sub(change_width).max(content.x);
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
    let available = content.width.saturating_sub(change_width + 1);
    put(
        buf,
        content.x,
        content.y,
        available,
        &shorten_suffix(&path, usize::from(available)),
        style,
    );
    put(buf, x, content.y, change_width, change, style);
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
    let button = "[ Save image ]";
    let button_width = button.width() as u16;
    let button_style = if enabled {
        Style::new()
            .fg(theme.fg)
            .bg(theme.success[0])
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(theme.muted).bg(theme.surface)
    };
    let button_x = area
        .right()
        .saturating_sub(button_width.saturating_add(1))
        .max(area.x);
    put(buf, button_x, area.y, button_width, button, button_style);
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
    put(
        buf,
        area.x.saturating_add(1),
        area.y,
        button_x.saturating_sub(area.x.saturating_add(1)),
        &status,
        status_style,
    );
}
