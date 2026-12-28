// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Flash tab: image summary, eligible destination table and the single action.
//!
//! Lists and key/value details are rendered with `ratatui-glamour` table and
//! rule primitives. Only thin action-bar text uses the shared shell helpers.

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
use raven_flash_core::human_bytes;
use unicode_width::UnicodeWidthStr;

use super::app::{ActionId, App, ControlId};
use super::render::{
    decimal_gb, fill_row, glyph, inset, path_tail, put, sanitize_controls, section_rule,
    shorten_suffix,
};

pub(super) fn render(buf: &mut Buffer, area: Rect, action: Option<Rect>, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let compact = area.width < 60 || area.height < 17;
    let image_height = if compact {
        4.min(area.height)
    } else {
        5.min(area.height)
    };
    let image_area = Rect {
        height: image_height,
        ..area
    };
    render_image(buf, image_area, app);

    let rest = Rect {
        y: area.y.saturating_add(image_height),
        height: area.height.saturating_sub(image_height),
        ..area
    };
    if rest.height > 0 {
        let max_dest = usize::from(rest.height).max(1);
        let desired_dest = app.devices.len().saturating_add(2).clamp(1, max_dest) as u16;
        let dest_height = if compact {
            desired_dest.min(rest.height)
        } else {
            desired_dest
                .max((rest.height * 3 / 5).min(8))
                .min(rest.height)
        };
        let dest_area = Rect {
            height: dest_height,
            ..rest
        };
        render_destinations(buf, dest_area, app);
        if rest.height > dest_height {
            let media_area = Rect {
                y: rest.y.saturating_add(dest_height),
                height: rest.height - dest_height,
                ..rest
            };
            render_media(buf, media_area, app);
        }
    }
    if let Some(action) = action {
        render_action(buf, action, app);
    }
}

fn render_image(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let content = inset(section_rule(buf, area, app, "Image", ""));
    if content.width == 0 || content.height == 0 {
        return;
    }
    let width = content.width;
    let y = content.y;
    let browse = "[ Browse ]";
    let browse_width = browse.width() as u16;
    let browse_style = if app.focus() == ControlId::BrowseImage {
        Style::new()
            .fg(theme.fg)
            .bg(theme.selected)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(theme.highlight)
    };
    let browse_x = content.right().saturating_sub(browse_width).max(content.x);
    if let Some(path) = app.pending_image_path() {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let name = shorten_suffix(&name, usize::from(width.saturating_sub(browse_width + 2)));
        let text = format!("Verifying {name}...");
        put(
            buf,
            content.x,
            y,
            width.saturating_sub(browse_width + 1),
            &text,
            Style::new()
                .fg(theme.highlight)
                .add_modifier(Modifier::BOLD),
        );
        put(buf, browse_x, y, browse_width, browse, browse_style);
        if y + 1 < content.bottom() {
            put(
                buf,
                content.x,
                y + 1,
                width,
                "Checking structure, checksum and sidecars.",
                Style::new().fg(theme.muted),
            );
        }
        return;
    }
    if let Some(info) = app.image_info() {
        let name = info
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| info.path.display().to_string());
        let name = shorten_suffix(&name, usize::from(width.saturating_sub(browse_width + 2)));
        let row_style = if app.focus() == ControlId::BrowseImage {
            Style::new().fg(theme.fg).bg(theme.selected)
        } else {
            Style::new().fg(theme.fg)
        };
        fill_row(buf, content, y, row_style);
        put(
            buf,
            content.x,
            y,
            width.saturating_sub(browse_width + 1),
            &name,
            row_style,
        );
        put(buf, browse_x, y, browse_width, browse, browse_style);
        if y + 1 < content.bottom() {
            let folder = info
                .path
                .parent()
                .map(|parent| parent.display().to_string())
                .unwrap_or_default();
            let folder = path_tail(&folder, width);
            put(
                buf,
                content.x,
                y + 1,
                width,
                &folder,
                Style::new().fg(theme.muted),
            );
        }
        if y + 2 < content.bottom() {
            let arch = info.architecture.clone().unwrap_or_else(|| {
                app.draft
                    .plan
                    .as_ref()
                    .and_then(|plan| plan.target_arch.map(|arch| arch.label().to_owned()))
                    .unwrap_or_else(|| "Unknown".into())
            });
            let kind = if info.verification.developer_modified {
                "Customised · Flash as-is"
            } else if info.verification.official_metadata {
                "Official"
            } else {
                info.verification.classification()
            };
            let verified = if info.verification.deployable() {
                glyph(app.ascii, "✓ Verified", "OK verified")
            } else {
                glyph(app.ascii, "✗ Blocked", "Blocked")
            };
            let mut parts = vec![format!(
                "RavenBSD {}",
                info.os_version.as_deref().unwrap_or("?")
            )];
            if width >= 110 {
                if let Some(profile) = info.profile.as_deref() {
                    parts.push(profile.to_owned());
                }
                if let Some(platform) = info.platform.as_deref() {
                    parts.push(platform.to_owned());
                }
            }
            if let Some(arch) = info.architecture.as_deref() {
                parts.push(arch.to_owned());
            } else if !arch.is_empty() && arch != "Unknown" {
                parts.push(arch);
            }
            parts.push(human_bytes(info.size));
            parts.push(kind.to_owned());
            parts.push(verified.to_owned());
            let meta = parts.join(" · ");
            let color = if info.verification.deployable() {
                theme.success[1]
            } else {
                theme.error[1]
            };
            put(buf, content.x, y + 2, width, &meta, Style::new().fg(color));
        }
        if y + 3 < content.bottom() && !info.verification.deployable() {
            let reason = info
                .verification
                .deployment_blocker()
                .unwrap_or_else(|| "image is not deployable".into());
            put(
                buf,
                content.x,
                y + 3,
                width,
                &reason,
                Style::new().fg(theme.error[1]),
            );
        }
    } else {
        let (title, style) = if let Some(error) = &app.image_error {
            (
                shorten_suffix(error, usize::from(width.saturating_sub(browse_width + 2))),
                Style::new().fg(theme.error[1]),
            )
        } else if let Some((path, _)) = &app.saved_copy {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            (
                shorten_suffix(&name, usize::from(width.saturating_sub(browse_width + 2))),
                Style::new().fg(theme.highlight),
            )
        } else {
            ("No image loaded.".to_owned(), Style::new().fg(theme.muted))
        };
        put(
            buf,
            content.x,
            y,
            width.saturating_sub(browse_width + 1),
            &title,
            style,
        );
        put(buf, browse_x, y, browse_width, browse, browse_style);
        if y + 1 < content.bottom() {
            let hint = if let Some((path, _)) = &app.saved_copy {
                path.parent()
                    .map(|parent| parent.display().to_string())
                    .unwrap_or_default()
            } else {
                "Open an original or customised RavenBSD image.".into()
            };
            put(
                buf,
                content.x,
                y + 1,
                width,
                &path_tail(&hint, width),
                Style::new().fg(theme.muted),
            );
        }
        if y + 2 < content.bottom() && app.saved_copy.is_some() {
            put(
                buf,
                content.x,
                y + 2,
                width,
                "Press Enter to browse. s: verify and open latest saved copy.",
                Style::new().fg(theme.muted),
            );
        }
    }
}

fn render_destinations(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let detail = if app.devices.is_empty() {
        "none eligible".to_owned()
    } else {
        format!("{} eligible", app.devices.len())
    };
    let body = inset(section_rule(buf, area, app, "Destination", &detail));
    if body.width == 0 || body.height == 0 {
        return;
    }
    if app.devices.is_empty() {
        let hint = "Insert an SD card or USB flash drive.";
        put(
            buf,
            body.x,
            body.y,
            body.width,
            hint,
            Style::new().fg(theme.muted),
        );
        if let Some(note) = &app.devices_note
            && body.height > 1
        {
            let lines: Vec<&str> = note.lines().collect();
            for (index, line) in lines
                .iter()
                .take(usize::from(body.height.saturating_sub(1)))
                .enumerate()
            {
                put(
                    buf,
                    body.x,
                    body.y + 1 + index as u16,
                    body.width,
                    line,
                    Style::new().fg(theme.muted),
                );
            }
        }
        return;
    }
    let image_size = app.image_info().map(|info| info.size);
    let mut rows = Vec::new();
    let mut selected_row = None;
    for (index, device) in app.devices.iter().enumerate() {
        let selected = app
            .selected_device
            .as_ref()
            .is_some_and(|chosen| chosen.path == device.path && chosen.same_snapshot(device));
        if selected {
            selected_row = Some(index);
        }
        let marker = if selected {
            glyph(app.ascii, "●", "*")
        } else if app.focus() == ControlId::DeviceList && index == app.device_highlight {
            glyph(app.ascii, "▸", ">")
        } else {
            " "
        };
        let contents = {
            let signatures: Vec<&str> = device
                .partitions
                .iter()
                .map(|part| part.signature.as_str())
                .filter(|sig| !sig.is_empty() && *sig != "none")
                .collect();
            if signatures.is_empty() {
                "Unknown".to_owned()
            } else {
                signatures.join(", ")
            }
        };
        let status = if image_size.is_some_and(|size| device.capacity < size) {
            "Too small"
        } else {
            "Ready"
        };
        rows.push(vec![
            sanitize_controls(&format!("{marker} {}", device.path)),
            sanitize_controls(&device.display_name()),
            decimal_gb(device.capacity),
            sanitize_controls(&contents),
            status.to_owned(),
        ]);
    }
    let focus_device = app.focus() == ControlId::DeviceList;
    let highlight = app.device_highlight;
    let header_style = Style::new()
        .fg(theme.highlight)
        .add_modifier(Modifier::BOLD);
    let selected_style = Style::new().fg(theme.fg).bg(theme.selected);
    let explicit_style = Style::new().fg(theme.success[1]);
    let normal_style = Style::new().fg(theme.fg);
    let muted_style = Style::new().fg(theme.muted);
    let table = Table::new()
        .headers([
            "Device",
            "Manufacturer / model",
            "Capacity",
            "Contents",
            "Status",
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
        .height(body.height)
        .y_offset(if body.height > 2 {
            highlight.saturating_sub(usize::from(body.height.saturating_sub(2)))
        } else {
            0
        })
        .style_fn(move |row, column| {
            if row == HEADER_ROW {
                header_style
            } else if focus_device && row as usize == highlight {
                selected_style
            } else if selected_row == Some(row as usize) {
                if column == 0 {
                    explicit_style
                } else {
                    normal_style
                }
            } else if column == 4 {
                muted_style
            } else {
                normal_style
            }
        });
    (&table).render(body, buf);
}

fn render_media(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let body = inset(section_rule(buf, area, app, "Media information", ""));
    if body.width == 0 || body.height == 0 {
        return;
    }
    let Some(device) = app.devices.get(app.device_highlight) else {
        put(
            buf,
            body.x,
            body.y,
            body.width,
            "Highlight a destination to preview its media information.",
            Style::new().fg(theme.muted),
        );
        return;
    };
    let media_type = if device.name.starts_with("mmcblk") {
        "SD card"
    } else {
        "Removable flash media"
    };
    let signatures: Vec<String> = device
        .partitions
        .iter()
        .filter(|part| !part.signature.is_empty())
        .map(|part| format!("{} ({})", part.path, part.signature))
        .collect();
    let partitions = if signatures.is_empty() {
        "Unknown".to_owned()
    } else {
        signatures.join(", ")
    };
    let mounts = if device.mounted.is_empty() {
        "Not mounted".to_owned()
    } else {
        device.mounted.join(", ")
    };
    let rows = vec![
        vec!["Type".to_owned(), media_type.to_owned()],
        vec!["Transport".to_owned(), device.transport.clone()],
        vec![
            "Capacity".to_owned(),
            format!(
                "{} · {} bytes",
                decimal_gb(device.capacity),
                device.capacity
            ),
        ],
        vec!["Mount".to_owned(), mounts],
        vec!["Partitions".to_owned(), partitions],
    ];
    let header_style = Style::new()
        .fg(theme.highlight)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::new().fg(theme.muted);
    let value_style = Style::new().fg(theme.fg);
    let table = Table::new()
        .rows(rows)
        .border(Border::empty())
        .border_top(false)
        .border_bottom(false)
        .border_left(false)
        .border_right(false)
        .border_header(false)
        .border_column(false)
        .wrap(false)
        .height(body.height)
        .style_fn(move |row, column| {
            if row == HEADER_ROW {
                header_style
            } else if column == 0 {
                label_style
            } else {
                value_style
            }
        });
    (&table).render(body, buf);
}

fn render_action(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill_row(buf, area, area.y, Style::new().bg(theme.surface));
    let flash = app
        .actions()
        .into_iter()
        .find(|action| action.id == ActionId::Flash);
    let enabled = flash.as_ref().is_some_and(|action| action.enabled);
    let selected_path = app
        .selected_device
        .as_ref()
        .map(|device| device.path.as_str());
    let button = selected_path
        .map(|path| format!("[ Flash to {path} ]"))
        .unwrap_or_else(|| "[ Flash ]".into());
    let button_width = button.width() as u16;
    let button_style = if enabled {
        Style::new()
            .fg(theme.fg)
            .bg(theme.error[0])
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(theme.muted).bg(theme.surface)
    };
    let button_x = area
        .right()
        .saturating_sub(button_width.saturating_add(1))
        .max(area.x);
    put(buf, button_x, area.y, button_width, &button, button_style);
    let warning = if enabled {
        if let Some(path) = selected_path {
            format!("Writing will erase the installation on {path}.")
        } else {
            "Select a destination card.".into()
        }
    } else {
        flash
            .map(|action| action.hint)
            .unwrap_or_else(|| "Flash is unavailable.".into())
    };
    let warning_style = if enabled {
        Style::new().fg(theme.warning[1]).bg(theme.surface)
    } else {
        Style::new().fg(theme.muted).bg(theme.surface)
    };
    let warning_width = button_x.saturating_sub(area.x.saturating_add(1));
    put(
        buf,
        area.x.saturating_add(1),
        area.y,
        warning_width,
        &warning,
        warning_style,
    );
}
