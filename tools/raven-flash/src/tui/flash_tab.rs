// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Flash pane: image summary, eligible destination table and the single action.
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

use super::app::{ActionId, App, ControlId};
use super::render::{
    decimal_gb, draw_right_buttons, fill_row, glyph, inset, path_tail, put, sanitize_controls,
    section_rule, shorten_suffix, truncate_text, wrap_words,
};

pub(super) fn render(buf: &mut Buffer, area: Rect, action: Option<Rect>, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let compact = area.width < 52 || area.height < 17;
    let image_height = 5.min(area.height);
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
        let minimum_dest = if app.devices.is_empty() {
            let width = usize::from(rest.width.saturating_sub(2).max(1));
            let hint =
                wrap_words(&["Insert an SD card or USB flash drive.".to_owned()], width).len();
            let note = app.devices_note.as_deref().map_or(0, |note| {
                let raw: Vec<String> = note.lines().map(str::to_owned).collect();
                wrap_words(&raw, width).len()
            });
            1usize.saturating_add(hint).saturating_add(note)
        } else {
            0
        };
        let desired_dest = app
            .devices
            .len()
            .saturating_add(2)
            .max(minimum_dest)
            .clamp(1, max_dest) as u16;
        let dest_height = if compact {
            desired_dest.min(rest.height)
        } else {
            desired_dest.max(4).min(rest.height)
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
    if let Some(path) = app.pending_image_path() {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let browse_row = Rect {
            x: content.x,
            y,
            width,
            height: 1,
        };
        let browse_x = draw_right_buttons(
            buf,
            browse_row,
            app,
            &[("Browse", app.focus() == ControlId::BrowseImage, true)],
        );
        let available = browse_x.saturating_sub(content.x).saturating_sub(1);
        let name = shorten_suffix(&name, usize::from(available));
        let text = format!("Verifying {name}...");
        put(
            buf,
            content.x,
            y,
            available,
            &text,
            Style::new()
                .fg(theme.highlight)
                .add_modifier(Modifier::BOLD),
        );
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
        let browse_row = Rect {
            x: content.x,
            y,
            width,
            height: 1,
        };
        let browse_x = draw_right_buttons(
            buf,
            browse_row,
            app,
            &[("Browse", app.focus() == ControlId::BrowseImage, true)],
        );
        let available = browse_x.saturating_sub(content.x).saturating_sub(1);
        let name = shorten_suffix(&name, usize::from(available));
        put(
            buf,
            content.x,
            y,
            available,
            &name,
            Style::new().fg(theme.fg),
        );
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
            let mut parts = vec![format!(
                "RavenBSD {}",
                info.os_version.as_deref().unwrap_or("?")
            )];
            if width >= 70 {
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
            let meta = parts.join(" · ");
            put(
                buf,
                content.x,
                y + 2,
                width,
                &meta,
                Style::new().fg(theme.fg),
            );
        }
        if y + 3 < content.bottom() {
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
            let status = format!("{kind} · {verified}");
            let color = if info.verification.deployable() {
                theme.success[1]
            } else {
                theme.error[1]
            };
            put(
                buf,
                content.x,
                y + 3,
                width,
                &status,
                Style::new().fg(color),
            );
        }
    } else {
        let browse_row = Rect {
            x: content.x,
            y,
            width,
            height: 1,
        };
        let browse_x = draw_right_buttons(
            buf,
            browse_row,
            app,
            &[("Browse", app.focus() == ControlId::BrowseImage, true)],
        );
        let available = browse_x.saturating_sub(content.x).saturating_sub(1);
        let (title, style) = if let Some(error) = &app.image_error {
            (
                shorten_suffix(error, usize::from(available)),
                Style::new().fg(theme.error[1]),
            )
        } else if let Some((path, _)) = &app.saved_copy {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            (
                shorten_suffix(&name, usize::from(available)),
                Style::new().fg(theme.highlight),
            )
        } else {
            ("No image loaded.".to_owned(), Style::new().fg(theme.muted))
        };
        put(buf, content.x, y, available, &title, style);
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
                "Enter: browse. s: open latest saved copy.",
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
        let hint_lines = wrap_words(&[hint.to_owned()], usize::from(body.width.max(1)));
        for (index, line) in hint_lines.iter().take(usize::from(body.height)).enumerate() {
            put(
                buf,
                body.x,
                body.y.saturating_add(index as u16),
                body.width,
                line,
                Style::new().fg(theme.muted),
            );
        }
        if let Some(note) = &app.devices_note
            && body.height > hint_lines.len().min(usize::from(body.height)) as u16
        {
            let note_y = body
                .y
                .saturating_add(hint_lines.len().min(usize::from(body.height)) as u16);
            let raw: Vec<String> = note.lines().map(str::to_owned).collect();
            let lines = wrap_words(&raw, usize::from(body.width.max(1)));
            for (index, line) in lines
                .iter()
                .take(usize::from(body.bottom().saturating_sub(note_y)))
                .enumerate()
            {
                put(
                    buf,
                    body.x,
                    note_y.saturating_add(index as u16),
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
        .fg(theme.success[2])
        .add_modifier(Modifier::BOLD);
    let selected_style = Style::new().fg(theme.fg).bg(theme.selected);
    let explicit_style = Style::new().fg(theme.success[1]);
    let normal_style = Style::new().fg(theme.fg);
    let muted_style = Style::new().fg(theme.muted);
    let compact = body.width < 90;
    let table = if compact {
        let total = usize::from(body.width.max(1));
        let device_width = (total / 2).saturating_sub(1).clamp(8, 16);
        let detail_width = total.saturating_sub(device_width).saturating_sub(1).max(4);
        let rows: Vec<Vec<String>> = app
            .devices
            .iter()
            .enumerate()
            .map(|(index, device)| {
                let selected = app.selected_device.as_ref().is_some_and(|chosen| {
                    chosen.path == device.path && chosen.same_snapshot(device)
                });
                let marker = if selected {
                    glyph(app.ascii, "●", "*")
                } else if focus_device && index == highlight {
                    glyph(app.ascii, "▸", ">")
                } else {
                    " "
                };
                let status = if image_size.is_some_and(|size| device.capacity < size) {
                    "Too small"
                } else {
                    "Ready"
                };
                vec![
                    truncate_text(
                        &sanitize_controls(&format!("{marker} {}", device.path)),
                        device_width,
                    ),
                    truncate_text(
                        &sanitize_controls(&format!(
                            "{} · {} · {}",
                            device.display_name(),
                            decimal_gb(device.capacity),
                            status
                        )),
                        detail_width,
                    ),
                ]
            })
            .collect();
        Table::new()
            .headers([
                truncate_text("Device", device_width),
                truncate_text("Model / capacity", detail_width),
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
                } else if column == 1 {
                    muted_style
                } else {
                    normal_style
                }
            })
    } else {
        Table::new()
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
            })
    };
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
            "Highlight a destination for details.",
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
        .fg(theme.success[2])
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
    let content = inset(area);
    if content.width == 0 {
        return;
    }
    let button = selected_path
        .map(|path| format!("Flash to {path}"))
        .unwrap_or_else(|| "Flash".into());
    let selected = app.focus() == ControlId::Flash;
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
        &[(&button, selected, enabled)],
    );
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
    let lines = wrap_words(&[warning], usize::from(content.width.max(1)));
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
            warning_style,
        );
    }
}
