// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors
//
// Presentation adapted from RavenBSD addons/rtop/src/ui.rs so raven-flash uses
// the same rounded glamour shell, titles, gradients, section rules, meters and
// Yes/No modal buttons as rtop and Raven Setup.

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Widget},
};
use ratatui_glamour::{
    border::Border,
    color::{blend_1d, indexed_to_rgb, sample_gradient},
    surface::{centered_rect, render_gradient_rounded_panel},
};
use raven_flash_core::{Stage, human_bytes};
use raven_overlay::ChangeKind;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{
    ActionItem, App, BrowserKind, BrowserPurpose, ControlId, Modal, ProgressState, Screen, YesNo,
};
use super::chrome;
use super::theme::{DashboardTheme, gradient};

fn glyph<'a>(ascii: bool, unicode: &'a str, ascii_glyph: &'a str) -> &'a str {
    if ascii { ascii_glyph } else { unicode }
}

/// Render the complete application.
pub fn render(frame: &mut Frame<'_>, app: &App) {
    let canvas = frame.area();
    if canvas.is_empty() {
        return;
    }
    let theme = app.theme;
    let buf = frame.buffer_mut();
    let border = if app.ascii {
        Border::ascii()
    } else {
        Border::rounded()
    };
    let block = Block::new()
        .borders(Borders::ALL)
        .border_set(border.into_border_set())
        .border_style(Style::new().fg(theme.processing[2]))
        .style(Style::new().fg(theme.fg).bg(theme.surface));
    let body = block.inner(canvas);
    block.render(canvas, buf);
    render_title(buf, canvas, app);
    if body.width < 18 || body.height < 3 {
        return;
    }
    let is_main = matches!(app.screen, Screen::Main);
    let layout = chrome::WindowLayout::new(canvas, body, is_main, is_main);
    if let Some(tabs) = layout.tabs {
        chrome::render_tab_strip(buf, tabs, app);
    }
    let hints = match app.screen {
        Screen::Main if app.saved_copy.is_some() && !app.direct_custom() => {
            " s use saved image  Tab focus  ←→ tabs  Enter activate  r refresh/unmount  v details  q quit "
                .to_owned()
        }
        Screen::Main => {
            " q quit  Tab focus  ←→ tabs  ↑↓ select  Enter activate  F1 help  v details ".to_owned()
        }
        Screen::Browser => {
            " Enter open/select  ← parent  p path  r refresh  Esc back  F1 help ".to_owned()
        }
        Screen::Preview => " ↑↓ browse  Esc back  F1 help  v diagnostics ".to_owned(),
        Screen::Progress => " Esc cancel before writing  F1 help  v diagnostics ".to_owned(),
    };
    put(
        buf,
        layout.footer.x,
        layout.footer.y,
        layout.footer.width,
        &hints,
        Style::new().fg(theme.muted),
    );
    let _ = layout.action;
    let body = layout.content;
    if body.height < 1 {
        return;
    }
    match app.screen {
        Screen::Main => render_main(buf, body, app),
        Screen::Browser => render_browser(buf, body, app),
        Screen::Preview => render_preview(buf, body, app),
        Screen::Progress => render_progress(buf, body, app),
    }
    if let Some(modal) = &app.modal {
        render_modal(buf, canvas, app, modal);
    }
}

fn render_main(buf: &mut Buffer, body: Rect, app: &App) {
    let theme = app.theme;
    if body.width < 40 || body.height < 8 {
        render_compact_main(buf, body, app);
        return;
    }
    // Image section.
    let image_height = 4.min(body.height);
    let image_area = Rect {
        height: image_height,
        ..body
    };
    let content = inset(section_rule(buf, image_area, app, "Image", ""));
    let info = app.image_info();
    let mut lines: Vec<(String, Style)> = Vec::new();
    match info {
        Some(info) => {
            let path_style = if app.focus() == ControlId::BrowseImage {
                Style::new().fg(theme.fg).bg(theme.selected)
            } else {
                Style::new().fg(theme.success[1])
            };
            let label = if app.direct_custom() {
                "Custom image"
            } else {
                "Base image  "
            };
            lines.push((
                format!(
                    "{label} {}",
                    path_tail(
                        &info.path.display().to_string(),
                        content.width.saturating_sub(13)
                    )
                ),
                path_style,
            ));
            let arch = info
                .architecture
                .clone()
                .or_else(|| {
                    app.draft
                        .plan
                        .as_ref()
                        .and_then(|plan| plan.target_arch.map(|arch| arch.label()))
                })
                .unwrap_or_else(|| "architecture unknown".into());
            let platform = info.platform.as_deref().unwrap_or("platform unknown");
            let profile = info.profile.as_deref().unwrap_or("profile unknown");
            if app.direct_custom() {
                lines.push((
                    if let Some(device) = app.selected_device.as_ref() {
                        format!(
                            "Flash as-is  {} selected. Choose Flash to confirm the exact path.",
                            device.path
                        )
                    } else {
                        "Flash as-is  Overlays included. Select a card, then choose Flash.".into()
                    },
                    Style::new().fg(theme.success[1]),
                ));
            } else {
                lines.push((
                    format!(
                        "Identity     {} {}  ·  {}  ·  {} / {}  ·  kernel {}",
                        info.os_name,
                        info.os_version.as_deref().unwrap_or("?"),
                        profile,
                        platform,
                        arch,
                        info.kernel_revision.as_deref().unwrap_or("unknown")
                    ),
                    Style::new().fg(theme.fg),
                ));
            }
            let status = if info.verification.deployable() {
                format!(
                    "structural valid  ·  {}  ·  checksum {}  ·  {} bytes  ·  sha256 {}",
                    info.verification.classification(),
                    info.verification.checksum.label(),
                    info.size,
                    &info.sha256[..info.sha256.len().min(12)]
                )
            } else {
                format!(
                    "structural valid  ·  {}  ·  checksum {}  ·  {}",
                    info.verification.classification(),
                    info.verification.checksum.label(),
                    info.verification
                        .deployment_blocker()
                        .unwrap_or_else(|| "not deployable".into())
                )
            };
            let color = if info.verification.deployable() {
                theme.success[1]
            } else {
                theme.warning[1]
            };
            lines.push((format!("Verification {status}"), Style::new().fg(color)));
        }
        None => {
            if let Some(error) = &app.image_error {
                lines.push((error.clone(), Style::new().fg(theme.error[1])));
            } else if let Some((path, _)) = &app.saved_copy {
                let folder = path.parent().unwrap_or(path).display().to_string();
                lines.push((
                    format!(
                        "Saved image  {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                    Style::new().fg(theme.highlight),
                ));
                lines.push((
                    format!(
                        "Folder       {}",
                        path_tail(&folder, content.width.saturating_sub(13))
                    ),
                    Style::new().fg(theme.fg),
                ));
                lines.push((
                    "s: verify and open as-is   v: full path   No overlays needed.".into(),
                    Style::new().fg(theme.fg),
                ));
            } else {
                lines.push((
                    "Open an original or saved .img file. Look for [Custom] in the browser.".into(),
                    Style::new().fg(theme.fg),
                ));
            }
        }
    }
    draw_plain_lines(buf, content, &lines, 0);

    let rest = Rect {
        y: body.y + image_height,
        height: body.height - image_height,
        ..body
    };
    if rest.height == 0 {
        return;
    }
    let actions = app.actions();
    let actions_height = (actions.len() as u16 + 1)
        .min(rest.height.saturating_sub(4).max(5))
        .min(rest.height);
    let upper_height = rest.height - actions_height;
    let upper = Rect {
        height: upper_height,
        ..rest
    };
    let actions_area = Rect {
        y: rest.y + upper_height,
        height: actions_height,
        ..rest
    };
    if upper.height >= 3 {
        let left_width = (upper.width * 52 / 100)
            .max(24)
            .min(upper.width.saturating_sub(24));
        let left = Rect {
            width: left_width,
            ..upper
        };
        let right = Rect {
            x: upper.x + left_width,
            width: upper.width - left_width,
            ..upper
        };
        render_left_column(buf, left, app, &actions);
        let devices_h = (upper.height * 3 / 5).max(2).min(upper.height);
        let devices_area = Rect {
            height: devices_h,
            ..right
        };
        render_devices(buf, devices_area, app);
        if upper.height > devices_h {
            let changes_area = Rect {
                y: right.y + devices_h,
                height: upper.height - devices_h,
                ..right
            };
            render_changes_summary(buf, changes_area, app);
        }
    }
    render_actions(buf, actions_area, app);
}

fn render_compact_main(buf: &mut Buffer, body: Rect, app: &App) {
    let theme = app.theme;
    let mut lines = Vec::new();
    lines.push((
        match &app.loaded_image {
            Some(opened) => format!(
                "Image: {}",
                path_tail(
                    &opened.info.path.display().to_string(),
                    body.width.saturating_sub(7)
                )
            ),
            None => "Image: (none) — Enter to choose".into(),
        },
        Style::new().fg(theme.fg),
    ));
    let output = if app.direct_custom() {
        "Custom: flash as-is".into()
    } else {
        format!(
            "Overlays: {}  Output: {}",
            app.draft.overlays.len(),
            app.draft
                .output
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "(flash only)".into())
        )
    };
    lines.push((output, Style::new().fg(theme.muted)));
    lines.push((
        format!(
            "Devices: {}  Plan: {}",
            app.devices.len(),
            app.draft
                .plan
                .as_ref()
                .map(|plan| format!("{} paths", plan.changes.len()))
                .unwrap_or_else(|| "none".into())
        ),
        Style::new().fg(theme.muted),
    ));
    for action in app.actions().iter() {
        let selected = action
            .id
            .control()
            .is_some_and(|control| app.focus() == control);
        let style = if selected {
            Style::new().fg(theme.fg).bg(theme.selected)
        } else if action.enabled {
            Style::new().fg(theme.fg)
        } else {
            Style::new().fg(theme.muted)
        };
        lines.push((
            format!("{}{}", if selected { "▸ " } else { "  " }, action.label),
            style,
        ));
    }
    draw_plain_lines(buf, body, &lines, 0);
}

fn render_left_column(buf: &mut Buffer, area: Rect, app: &App, _actions: &[ActionItem]) {
    let theme = app.theme;
    let overlays_h = area.height.saturating_sub(2).max(2).min(area.height);
    let overlays_area = Rect {
        height: overlays_h,
        ..area
    };
    let detail = format!(
        "{} director{}",
        app.draft.overlays.len(),
        if app.draft.overlays.len() == 1 {
            "y"
        } else {
            "ies"
        }
    );
    let content = inset(section_rule(buf, overlays_area, app, "Overlays", &detail));
    if app.draft.overlays.is_empty() {
        draw_plain_lines(
            buf,
            content,
            &[(
                if app.direct_custom() {
                    "Already included in the saved image.".into()
                } else {
                    "Optional: add a directory to customise an image.".into()
                },
                Style::new().fg(theme.muted),
            )],
            0,
        );
    } else {
        let visible = usize::from(content.height);
        let start = if visible == 0 {
            0
        } else {
            app.draft
                .selected_overlay
                .saturating_sub(visible.saturating_sub(1))
        };
        for (y, (index, overlay)) in (content.y..).zip(
            app.draft
                .overlays
                .iter()
                .enumerate()
                .skip(start)
                .take(visible),
        ) {
            let selected = index == app.draft.selected_overlay;
            let focused = app.focus() == ControlId::OverlayList && selected;
            let style = if focused {
                Style::new().fg(theme.fg).bg(theme.selected)
            } else if selected {
                Style::new().fg(theme.highlight)
            } else {
                Style::new().fg(theme.fg)
            };
            fill_row(buf, content, y, style);
            let text = format!(
                "{}{}. {}",
                if selected { "▸ " } else { "  " },
                index + 1,
                overlay.display()
            );
            put(buf, content.x, y, content.width, &text, style);
        }
    }
    let output_area = Rect {
        y: overlays_area.bottom(),
        height: area.height.saturating_sub(overlays_h).clamp(1, 2),
        ..area
    };
    let content = inset(section_rule(buf, output_area, app, "Output", ""));
    let style = if app.focus() == ControlId::Output {
        Style::new().fg(theme.fg).bg(theme.selected)
    } else {
        Style::new().fg(theme.fg)
    };
    fill_row(buf, content, content.y, style);
    let text = if app.loaded_image.is_none() {
        "No output needed to flash an existing image.".into()
    } else if app.direct_custom() {
        "Direct flash · no new image required".to_owned()
    } else {
        let path = app
            .draft
            .output
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "(flash-only: compose temporary image)".into());
        format!(
            "Output image  {}",
            path_tail(&path, content.width.saturating_sub(14))
        )
    };
    put(buf, content.x, content.y, content.width, &text, style);
}

fn render_changes_summary(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let detail = match &app.draft.plan {
        Some(plan) => format!("{} paths", plan.changes.len()),
        None => "no overlay".into(),
    };
    let content = inset(section_rule(buf, area, app, "Changes", &detail));
    let mut lines: Vec<(String, Style)> = Vec::new();
    match &app.draft.plan {
        Some(plan) => {
            lines.push((
                format!(
                    "+{} added  ~{} replaced  ={} unchanged  !{} conflict  x{} invalid",
                    plan.count(ChangeKind::Added),
                    plan.count(ChangeKind::Replaced),
                    plan.count(ChangeKind::Unchanged),
                    plan.count(ChangeKind::Conflicting),
                    plan.count(ChangeKind::Invalid)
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
                        "capacity {}  ·  available {}  ·  required {}  ·  remaining {}",
                        compact_size(plan.space.capacity_bytes),
                        compact_size(plan.space.available_bytes),
                        compact_size(plan.space.required_bytes),
                        compact_size(plan.space.available_bytes - plan.space.required_bytes)
                    ),
                    Style::new().fg(theme.success[1]),
                ));
            } else {
                lines.push((
                    format!(
                        "INSUFFICIENT SPACE: required {}  ·  available {}  ·  shortage {}",
                        compact_size(plan.space.required_bytes),
                        compact_size(plan.space.available_bytes),
                        compact_size(plan.space.shortage_bytes())
                    ),
                    Style::new().fg(theme.error[1]),
                ));
            }
            let arch = plan
                .target_arch
                .map(|arch| arch.label())
                .unwrap_or_else(|| "unknown".into());
            lines.push((
                format!(
                    "ELF target {arch}  ·  {} warnings  ·  {} missing libs",
                    plan.warnings.len(),
                    plan.missing_libraries.len()
                ),
                Style::new().fg(theme.muted),
            ));
        }
        None => {
            if let Some(error) = &app.draft.plan_error {
                lines.push((error.clone(), Style::new().fg(theme.error[1])));
            } else {
                lines.push((
                    if app.direct_custom() {
                        "Flash the verified copy without reapplying overlays.".into()
                    } else {
                        "Overlays are optional for a saved image.".into()
                    },
                    Style::new().fg(theme.muted),
                ));
            }
        }
    }
    draw_plain_lines(buf, content, &lines, 0);
}

fn render_devices(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let detail = if app.devices.is_empty() && app.devices_note.is_some() {
        "access issue".to_owned()
    } else if app.devices.is_empty() {
        "none eligible".to_owned()
    } else {
        format!("{} eligible", app.devices.len())
    };
    let content = inset(section_rule(buf, area, app, "Destinations", &detail));
    if app.devices.is_empty() {
        let mut lines: Vec<_> = app
            .devices_note
            .as_deref()
            .unwrap_or("No eligible removable SD cards.")
            .lines()
            .map(|line| (line.to_owned(), Style::new().fg(theme.muted)))
            .collect();
        lines.push((
            "r: refresh and unmount SD card | v: details".into(),
            Style::new().fg(theme.muted),
        ));
        draw_plain_lines(buf, content, &lines, 0);
        return;
    }
    let mut y = content.y;
    let bottom = content.bottom();
    for (index, device) in app.devices.iter().enumerate() {
        if y + 2 > bottom {
            break;
        }
        let highlighted = app.focus() == ControlId::DeviceList && index == app.device_highlight;
        let selected = app
            .selected_device
            .as_ref()
            .is_some_and(|chosen| chosen.path == device.path && chosen.same_snapshot(device));
        let style = if highlighted {
            Style::new().fg(theme.fg).bg(theme.selected)
        } else {
            Style::new().fg(theme.fg)
        };
        fill_row(buf, content, y, style);
        let marker = if selected {
            glyph(app.ascii, "●", "*")
        } else if highlighted {
            glyph(app.ascii, "▸", ">")
        } else {
            " "
        };
        put(
            buf,
            content.x,
            y,
            content.width,
            &format!(
                "{marker} {}  {}  {}",
                device.path,
                device.display_name(),
                decimal_gb(device.capacity)
            ),
            style,
        );
        if y + 1 < bottom {
            fill_row(buf, content, y + 1, style);
            let mount = if device.mounted.is_empty() {
                "not mounted".to_owned()
            } else {
                format!("mounted: {}", device.mounted.join(", "))
            };
            let extra = if selected { "  [selected]" } else { "" };
            put(
                buf,
                content.x,
                y + 1,
                content.width,
                &format!("    {}  ·  {mount}{extra}", device.transport),
                Style::new()
                    .fg(theme.muted)
                    .bg(style.bg.unwrap_or(theme.surface)),
            );
        }
        y += 2;
    }
    if let Some(note) = &app.devices_note {
        for line in note.lines().take(usize::from(bottom.saturating_sub(y))) {
            put(
                buf,
                content.x,
                y,
                content.width,
                line,
                Style::new().fg(theme.muted),
            );
            y += 1;
        }
    }
}

fn render_actions(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let actions = app.actions();
    let detail = format!(
        "{} available",
        actions.iter().filter(|action| action.enabled).count()
    );
    let content = inset(section_rule(buf, area, app, "Actions", &detail));
    let visible = usize::from(content.height);
    if visible == 0 {
        return;
    }
    let focus = app.focus();
    let focused_index = actions
        .iter()
        .position(|action| action.id.control() == Some(focus));
    let start = focused_index
        .map(|index| index.saturating_sub(visible.saturating_sub(1)))
        .unwrap_or(0);
    for (y, action) in (content.y..).zip(actions.iter().skip(start).take(visible)) {
        let selected = action.id.control() == Some(focus);
        let style = if selected {
            Style::new().fg(theme.fg).bg(theme.selected)
        } else if action.enabled {
            Style::new().fg(theme.fg)
        } else {
            Style::new().fg(theme.muted)
        };
        fill_row(buf, content, y, style);
        let prefix = if selected {
            glyph(app.ascii, "▸ ", "> ")
        } else {
            "  "
        };
        let suffix = if selected {
            format!("  {}", action.hint)
        } else {
            String::new()
        };
        put(
            buf,
            content.x,
            y,
            content.width,
            &format!("{prefix}{}{suffix}", action.label),
            style,
        );
    }
}

fn render_browser(buf: &mut Buffer, body: Rect, app: &App) {
    let theme = app.theme;
    let Some(browser) = app.browser.as_ref() else {
        return;
    };
    let purpose = match browser.purpose {
        BrowserPurpose::Image => "open original or customised image",
        BrowserPurpose::Overlay => "select overlay directory",
    };
    let header = Rect {
        height: 1.min(body.height),
        ..body
    };
    let content = inset(section_rule(
        buf,
        header,
        app,
        "Browse",
        &format!("{purpose}  ·  {}", browser.current_dir.display()),
    ));
    let _ = content;
    let list_area = Rect {
        y: body.y + header.height,
        height: body.height.saturating_sub(header.height + 3),
        ..body
    };
    let list = inset(list_area);
    let visible = usize::from(list.height);
    let start = if visible == 0 {
        0
    } else {
        browser.selected.saturating_sub(visible.saturating_sub(1))
    };
    for (y, (index, entry)) in
        (list.y..).zip(browser.entries.iter().enumerate().skip(start).take(visible))
    {
        let selected = index == browser.selected;
        let style = if selected {
            Style::new().fg(theme.fg).bg(theme.selected)
        } else if entry.kind == BrowserKind::File {
            Style::new().fg(theme.fg)
        } else {
            Style::new().fg(theme.success[1])
        };
        fill_row(buf, list, y, style);
        let prefix = match entry.kind {
            BrowserKind::Parent => glyph(app.ascii, "↑ ", "^ "),
            BrowserKind::UseDirectory => glyph(app.ascii, "● ", "* "),
            BrowserKind::Directory => glyph(app.ascii, "▸ ", "> "),
            BrowserKind::File => "  ",
        };
        let suffix = if entry.kind == BrowserKind::File {
            format!("  {}", human_bytes(entry.size))
        } else {
            String::new()
        };
        put(
            buf,
            list.x,
            y,
            list.width,
            &format!("{prefix}{}{suffix}", entry.name),
            style,
        );
    }
    let footer_y = body.bottom().saturating_sub(2);
    if let Some(input) = &browser.path_input {
        let style = Style::new().fg(theme.fg).bg(theme.selected);
        fill_row(
            buf,
            Rect {
                x: body.x + 1,
                width: body.width.saturating_sub(2),
                ..body
            },
            footer_y,
            style,
        );
        put(
            buf,
            body.x + 1,
            footer_y,
            body.width.saturating_sub(2),
            &format!("Path: {input}{}", glyph(app.ascii, "█", "_")),
            style,
        );
    } else if body.height >= 2 {
        put(
            buf,
            body.x + 1,
            footer_y,
            body.width.saturating_sub(2),
            &format!(
                "{} entries  ·  {}",
                browser.entries.len(),
                if browser.purpose == BrowserPurpose::Image {
                    "Enter selects an image, directories navigate"
                } else {
                    "Enter enters a directory; use [ Use this directory ] to select it"
                }
            ),
            Style::new().fg(theme.muted),
        );
    }
    if let Some(error) = &browser.error {
        let y = body.bottom().saturating_sub(1);
        put(
            buf,
            body.x + 1,
            y,
            body.width.saturating_sub(2),
            &format!("Error: {error}"),
            Style::new().fg(theme.error[1]),
        );
    }
}

fn render_preview(buf: &mut Buffer, body: Rect, app: &App) {
    let theme = app.theme;
    let Some(plan) = app.draft.plan.as_ref() else {
        draw_plain_lines(
            buf,
            inset(body),
            &[(
                app.draft
                    .plan_error
                    .clone()
                    .unwrap_or_else(|| "No overlay plan available".into()),
                Style::new().fg(theme.warning[1]),
            )],
            0,
        );
        return;
    };
    let header = Rect {
        height: 1.min(body.height),
        ..body
    };
    section_rule(
        buf,
        header,
        app,
        "Changes",
        &format!(
            "{} added · {} replaced · {} unchanged · {} conflicting · {} invalid",
            plan.count(ChangeKind::Added),
            plan.count(ChangeKind::Replaced),
            plan.count(ChangeKind::Unchanged),
            plan.count(ChangeKind::Conflicting),
            plan.count(ChangeKind::Invalid)
        ),
    );
    let summary_height = 4.min(body.height.saturating_sub(header.height + 1));
    let list_area = Rect {
        y: body.y + header.height,
        height: body.height.saturating_sub(header.height + summary_height),
        ..body
    };
    let list = inset(list_area);
    let visible = usize::from(list.height).max(1);
    let start = if app.preview_selected >= visible {
        app.preview_selected + 1 - visible
    } else {
        0
    };
    for (y, (index, change)) in
        (list.y..).zip(plan.changes.iter().enumerate().skip(start).take(visible))
    {
        let selected = index == app.preview_selected;
        let style = if selected {
            Style::new().fg(theme.fg).bg(theme.selected)
        } else {
            Style::new().fg(theme.fg)
        };
        fill_row(buf, list, y, style);
        let marker_style = if selected {
            style
        } else {
            Style::new().fg(change_color(change.kind, app.theme))
        };
        put(
            buf,
            list.x,
            y,
            1,
            &change.kind.marker().to_string(),
            marker_style,
        );
        let size = match change.entry {
            raven_overlay::EntryKind::Directory => "-".to_owned(),
            _ => compact_size(change.size),
        };
        let mut line = format!(
            " {:<42} {:>10}  {:<12}",
            change.path,
            size,
            change.kind.label()
        );
        if let Some(reason) = &change.reason {
            line.push_str(&format!("  {reason}"));
        } else if let Some(note) = &change.note {
            line.push_str(&format!("  ({note})"));
        }
        put(
            buf,
            list.x + 1,
            y,
            list.width.saturating_sub(1),
            &line,
            style,
        );
    }
    let summary_y = body.y + body.height.saturating_sub(summary_height) + 1;
    let mut lines = Vec::new();
    if let Some(selected) = plan.changes.get(app.preview_selected) {
        let detail = selected
            .reason
            .clone()
            .or_else(|| selected.note.clone())
            .unwrap_or_else(|| match selected.kind {
                ChangeKind::Added => "new entry".into(),
                ChangeKind::Replaced => "replaces existing entry".into(),
                ChangeKind::Unchanged => "already identical in base image".into(),
                ChangeKind::Conflicting => "conflict blocks composition".into(),
                ChangeKind::Invalid => "invalid entry blocks composition".into(),
            });
        lines.push((
            format!(
                "Selected: {} ({}) — {detail}",
                selected.path,
                selected.kind.label()
            ),
            Style::new().fg(theme.fg),
        ));
    }
    let space_color = if plan.space.sufficient {
        theme.success[1]
    } else {
        theme.error[1]
    };
    lines.push((
        format!(
            "Capacity {}  ·  available {}  ·  additional required {}  ·  {}",
            compact_size(plan.space.capacity_bytes),
            compact_size(plan.space.available_bytes),
            compact_size(plan.space.required_bytes),
            if plan.space.sufficient {
                format!(
                    "remaining {}",
                    compact_size(plan.space.available_bytes - plan.space.required_bytes)
                )
            } else {
                format!(
                    "INSUFFICIENT by {}",
                    compact_size(plan.space.shortage_bytes())
                )
            }
        ),
        Style::new().fg(space_color),
    ));
    let warning = if let Some(arch) = plan.target_arch {
        format!(
            "Target ELF architecture: {arch}  ·  {} warnings  ·  {} missing libraries",
            plan.warnings.len(),
            plan.missing_libraries.len()
        )
    } else {
        format!(
            "Target ELF architecture unknown (validation skipped)  ·  {} warnings  ·  {} missing libraries",
            plan.warnings.len(),
            plan.missing_libraries.len()
        )
    };
    lines.push((
        warning,
        Style::new().fg(if plan.has_blocking_issues() {
            theme.error[1]
        } else {
            theme.muted
        }),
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
    lines.truncate(usize::from(summary_height));
    draw_plain_lines(
        buf,
        Rect {
            x: body.x + 1,
            y: summary_y,
            width: body.width.saturating_sub(2),
            height: body.bottom().saturating_sub(summary_y),
        },
        &lines,
        0,
    );
}

fn render_progress(buf: &mut Buffer, body: Rect, app: &App) {
    let theme = app.theme;
    let Some(progress) = app.progress.as_ref() else {
        return;
    };
    let header = Rect {
        height: 1.min(body.height),
        ..body
    };
    section_rule(
        buf,
        header,
        app,
        "Deploy",
        &format!(
            "{}  ·  {}",
            progress.stage.label(),
            progress.request.image.display()
        ),
    );
    let content = inset(Rect {
        y: body.y + header.height,
        height: body.height.saturating_sub(header.height),
        ..body
    });
    let stages = Stage::all();
    let current_index = stages
        .iter()
        .position(|stage| *stage == progress.stage)
        .unwrap_or(0);
    let mut y = content.y;
    for (index, stage) in stages.iter().enumerate() {
        if y >= content.bottom() {
            break;
        }
        let skipped = stage == &Stage::ApplyingOverlay && progress.request.overlays.is_empty();
        let (symbol, color) = if index < current_index || progress.stage == Stage::Complete {
            (glyph(app.ascii, "●", "*"), theme.success[1])
        } else if index == current_index {
            (glyph(app.ascii, "▶", ">"), theme.primary)
        } else {
            (glyph(app.ascii, "○", " "), theme.muted)
        };
        let label = if skipped {
            format!("{} (not required)", stage.label())
        } else {
            stage.label().to_owned()
        };
        let style = if index == current_index {
            Style::new().fg(theme.fg).bg(theme.selected)
        } else {
            Style::new().fg(if index < current_index {
                theme.fg
            } else {
                theme.muted
            })
        };
        fill_row(buf, content, y, style);
        put(
            buf,
            content.x,
            y,
            content.width,
            &format!("{symbol} {label}"),
            if index == current_index {
                Style::new().fg(color).bg(theme.selected)
            } else {
                Style::new().fg(color)
            },
        );
        y += 1;
    }
    y = y.saturating_add(1);
    if y < content.bottom() {
        let message = if progress.cancel_requested {
            "Cancellation requested — cleaning up...".to_owned()
        } else if !progress.message.is_empty() {
            progress.message.clone()
        } else {
            progress.stage.label().to_owned()
        };
        put(
            buf,
            content.x,
            y,
            content.width,
            &message,
            Style::new().fg(theme.fg),
        );
        y += 1;
    }
    if y < content.bottom() {
        if let Some(percent) = percent_of(progress) {
            draw_meter(buf, content, y, app, percent as f32, progress.stage.label());
            y += 1;
            let transferred = if progress.total > 0 {
                format!(
                    "{} / {}",
                    human_bytes(progress.done),
                    human_bytes(progress.total)
                )
            } else {
                human_bytes(progress.done)
            };
            let speed = if progress.bytes_per_second > 0.0 {
                format!("  ·  {:.1} MiB/s", progress.bytes_per_second / 1_048_576.0)
            } else {
                String::new()
            };
            let eta = if progress.eta_seconds > 0.0 && progress.bytes_per_second > 0.0 {
                format!("  ·  ETA {:.0}s", progress.eta_seconds)
            } else {
                String::new()
            };
            if y < content.bottom() {
                put(
                    buf,
                    content.x,
                    y,
                    content.width,
                    &format!("{transferred}{speed}{eta}"),
                    Style::new().fg(theme.muted),
                );
            }
        } else {
            put(
                buf,
                content.x,
                y,
                content.width,
                &format!("Stage: {}", progress.stage.label()),
                Style::new().fg(theme.muted),
            );
        }
    }
    if let Some(notice) = &app.notice
        && content.height > 8
    {
        put(
            buf,
            content.x,
            content.bottom().saturating_sub(1),
            content.width,
            notice,
            Style::new().fg(theme.warning[1]),
        );
    }
}

fn percent_of(progress: &ProgressState) -> Option<u8> {
    if progress.total == 0 {
        return None;
    }
    Some(((progress.done.min(progress.total) * 100) / progress.total) as u8)
}

fn draw_meter(buf: &mut Buffer, area: Rect, y: u16, app: &App, pct: f32, label: &str) {
    let theme = app.theme;
    let x = area.x
        + put(
            buf,
            area.x,
            y,
            area.width,
            label,
            Style::new().fg(theme.success[1]),
        );
    if area.right().saturating_sub(x) < 10 {
        return;
    }
    let value = format!("{pct:>3.0}%");
    let width = area.right() - x - 7;
    let bands = [
        theme.processing[2],
        theme.processing[4],
        theme.warning[1],
        theme.error[0],
        theme.error[2],
    ];
    let color = bands[((pct.max(0.0) / 20.0) as usize).min(4)];
    let filled = (f32::from(width) * pct.clamp(0.0, 100.0) / 100.0).round() as u16;
    for index in 0..width {
        put(
            buf,
            x + 1 + index,
            y,
            1,
            glyph(app.ascii, "■", "#"),
            Style::new().fg(if index < filled { color } else { theme.divider }),
        );
    }
    put(
        buf,
        area.right() - 5,
        y,
        5,
        &value,
        Style::new().fg(theme.fg),
    );
}

fn render_modal(buf: &mut Buffer, canvas: Rect, app: &App, modal: &Modal) {
    match modal {
        Modal::Quit { choice } => render_quit_modal(buf, canvas, app, *choice),
        Modal::Help { scroll } => {
            let mut lines = vec![
                "Global".into(),
                "  Tab / Shift-Tab   move focus between sections".into(),
                "  Arrow keys        navigate lists and cards".into(),
                "  Enter             activate selection / open".into(),
                "  Esc               back, cancel or dismiss".into(),
                "  F1                this help".into(),
                "  v                 detailed diagnostics".into(),
                "  s                 use the last saved copy without reapplying overlays".into(),
                "  r                 refresh and unmount selected/sole SD card; in browser: reload directory".into(),
                "  q                 quit when no write is active".into(),
                String::new(),
                "Main screen".into(),
                "  Image / Overlays / Output / Devices / Actions are reached with Tab.".into(),
                "  Press Enter on Devices to select a card; choose Flash to confirm it.".into(),
                "  Overlays apply in list order; later overlays override earlier ones.".into(),
                "  Removal and reordering are available from the Actions list.".into(),
                String::new(),
                "Filesystem browser".into(),
                "  Enter opens a directory or selects a file / [ Use this directory ].".into(),
                "  Left or Backspace goes to the parent; p enters a direct path.".into(),
                "  r re-reads only the opened directory; nothing is scanned automatically.".into(),
                String::new(),
                "Preview".into(),
                "  + added   ~ replaced   = unchanged   ! conflicting   x invalid".into(),
                "  Up/Down browse entries; the selected entry's reason is shown below.".into(),
                String::new(),
                "Deployment".into(),
                "  Type the exact device path shown, then press Enter; empty Enter cancels.".into(),
                "  Esc cancels before writing starts; writes and read-back cannot be interrupted."
                    .into(),
                "  Cancellation of composition removes the temporary output.".into(),
            ];
            if !app.draft.overlays.is_empty() {
                lines.push(String::new());
                lines.push("Output".into());
                lines.push(
                    "  Empty output path composes a temporary image for flashing only.".into(),
                );
            }
            render_scrolling_modal(
                buf,
                app,
                ScrollingModal {
                    canvas,
                    scroll: *scroll,
                    title: "Help",
                    lines: &lines,
                    button: "Close",
                    desired_width: 78,
                    desired_height: 22,
                },
            );
        }
        Modal::Diagnostics { scroll } => {
            let width = canvas.width.saturating_sub(4).clamp(20, 88);
            let lines = wrap_result(&app.diagnostics_lines(), usize::from(width - 6));
            render_scrolling_modal(
                buf,
                app,
                ScrollingModal {
                    canvas,
                    scroll: *scroll,
                    title: "Diagnostics",
                    lines: &lines,
                    button: "Close",
                    desired_width: 88,
                    desired_height: 30,
                },
            );
        }
        Modal::InputText { value } => {
            let width = 66.min(canvas.width.saturating_sub(4)).max(24);
            let height = 9.min(canvas.height.saturating_sub(2)).max(6);
            let panel = centered_rect(canvas, width, height);
            let inner = draw_gradient_panel(buf, panel, app);
            draw_gradient_headline(buf, inner, app, "Output image location", 0);
            let input_style = Style::new().fg(app.theme.fg).bg(app.theme.selected);
            let input_area = Rect {
                x: inner.x + 2,
                y: inner.y + 2,
                width: inner.width.saturating_sub(4),
                height: 1,
            };
            fill_row(buf, input_area, input_area.y, input_style);
            put(
                buf,
                input_area.x,
                input_area.y,
                input_area.width,
                &format!("{value}{}", glyph(app.ascii, "█", "_")),
                input_style,
            );
            put(
                buf,
                inner.x + 2,
                inner.y + 3,
                inner.width.saturating_sub(4),
                "Enter applies · Esc cancels · empty path = flash-only",
                Style::new().fg(app.theme.muted).bg(app.theme.overlay),
            );
            let buttons_y = inner.bottom().saturating_sub(2);
            draw_modal_buttons(
                buf,
                inner,
                buttons_y,
                app,
                &[("Apply", true), ("Cancel", false)],
            );
        }
        Modal::ConfirmDevice {
            device,
            input,
            error,
        } => {
            let width = 72.min(canvas.width.saturating_sub(4)).max(24);
            let height = 12.min(canvas.height.saturating_sub(2)).max(7);
            let panel = centered_rect(canvas, width, height);
            let inner = draw_gradient_panel(buf, panel, app);
            draw_gradient_headline(buf, inner, app, "Confirm destination", 0);
            let summary = format!(
                "{}  {}  {}",
                device.path,
                device.display_name(),
                decimal_gb(device.capacity)
            );
            put(
                buf,
                inner.x + 2,
                inner.y + 2,
                inner.width.saturating_sub(4),
                &summary,
                Style::new().fg(app.theme.fg).bg(app.theme.overlay),
            );
            put(
                buf,
                inner.x + 2,
                inner.y + 3,
                inner.width.saturating_sub(4),
                "Writing will erase the selected card.",
                Style::new().fg(app.theme.warning[1]).bg(app.theme.overlay),
            );
            put(
                buf,
                inner.x + 2,
                inner.y + 4,
                inner.width.saturating_sub(4),
                "Type the exact device path, or Enter to cancel:",
                Style::new().fg(app.theme.modal_fg).bg(app.theme.overlay),
            );
            let input_style = Style::new().fg(app.theme.fg).bg(app.theme.selected);
            let input_area = Rect {
                x: inner.x + 2,
                y: inner.y + 5,
                width: inner.width.saturating_sub(4),
                height: 1,
            };
            fill_row(buf, input_area, input_area.y, input_style);
            put(
                buf,
                input_area.x,
                input_area.y,
                input_area.width,
                &format!("{input}{}", glyph(app.ascii, "█", "_")),
                input_style,
            );
            if let Some(error) = error {
                put(
                    buf,
                    inner.x + 2,
                    inner.y + 6,
                    inner.width.saturating_sub(4),
                    error,
                    Style::new().fg(app.theme.error[1]).bg(app.theme.overlay),
                );
            } else {
                put(
                    buf,
                    inner.x + 2,
                    inner.y + 6,
                    inner.width.saturating_sub(4),
                    &format!("Eligible: {}  ·  {}", device.path, mounts_label(device)),
                    Style::new().fg(app.theme.muted).bg(app.theme.overlay),
                );
            }
            let exact = input == &device.path;
            draw_modal_buttons(
                buf,
                inner,
                inner.bottom().saturating_sub(2),
                app,
                &[("Confirm", exact), ("Cancel", !exact)],
            );
        }
        Modal::Result {
            success,
            title,
            lines,
        } => {
            let width = 100.min(canvas.width.saturating_sub(4)).max(18);
            let wrapped = wrap_result(lines, usize::from(width.saturating_sub(6)));
            let height = (wrapped.len().saturating_add(7).min(u16::MAX as usize) as u16)
                .min(canvas.height.saturating_sub(2))
                .max(7);
            let panel = centered_rect(canvas, width, height);
            let inner = draw_gradient_panel(buf, panel, app);
            let color = if *success {
                app.theme.success[1]
            } else {
                app.theme.error[1]
            };
            draw_gradient_headline_colored(buf, inner, app, title, 0, color);
            let visible = usize::from(inner.height.saturating_sub(4));
            let scroll = app.result_scroll.min(wrapped.len().saturating_sub(visible));
            for (y, line) in (inner.y + 2..).zip(wrapped.iter().skip(scroll)) {
                if y + 2 >= inner.bottom() {
                    break;
                }
                put(
                    buf,
                    inner.x + 2,
                    y,
                    inner.width.saturating_sub(4),
                    line,
                    Style::new()
                        .fg(if *success {
                            app.theme.modal_fg
                        } else {
                            app.theme.error[1]
                        })
                        .bg(app.theme.overlay),
                );
            }
            let saved = *success && app.progress.as_ref().is_some_and(|p| !p.request.flash);
            let button = if saved {
                "Use saved image"
            } else {
                "Enter / Esc: close"
            };
            if wrapped.len() > visible && inner.width > 35 {
                put(
                    buf,
                    inner.x + 1,
                    inner.y + 1,
                    inner.width - 2,
                    "Up/Down: scroll",
                    Style::new().fg(app.theme.muted),
                );
            }
            draw_modal_buttons(
                buf,
                inner,
                inner.bottom().saturating_sub(2),
                app,
                &[(button, true)],
            );
        }
    }
}

fn mounts_label(device: &raven_flash_core::Device) -> String {
    if device.mounted.is_empty() {
        "not mounted".into()
    } else {
        format!("unmounts {}", device.mounted.join(", "))
    }
}

struct ScrollingModal<'a> {
    canvas: Rect,
    scroll: usize,
    title: &'a str,
    lines: &'a [String],
    button: &'a str,
    desired_width: u16,
    desired_height: u16,
}

fn render_scrolling_modal(buf: &mut Buffer, app: &App, spec: ScrollingModal<'_>) {
    let width = spec
        .desired_width
        .min(spec.canvas.width.saturating_sub(4))
        .max(20);
    let height = spec
        .desired_height
        .min(spec.canvas.height.saturating_sub(2))
        .max(7);
    let panel = centered_rect(spec.canvas, width, height);
    let inner = draw_gradient_panel(buf, panel, app);
    draw_gradient_headline(buf, inner, app, spec.title, 0);
    let visible = usize::from(inner.height.saturating_sub(5));
    let start = spec.scroll.min(spec.lines.len().saturating_sub(visible));
    for (y, line) in (inner.y + 2..).zip(spec.lines.iter().skip(start).take(visible)) {
        if y + 2 >= inner.bottom() {
            break;
        }
        put(
            buf,
            inner.x + 2,
            y,
            inner.width.saturating_sub(4),
            line,
            Style::new().fg(app.theme.modal_fg).bg(app.theme.overlay),
        );
    }
    if spec.lines.len() > visible {
        let status = format!(
            "lines {}-{} of {}",
            start + 1,
            (start + visible).min(spec.lines.len()),
            spec.lines.len()
        );
        put(
            buf,
            inner.x + 2,
            inner.bottom().saturating_sub(2),
            inner.width.saturating_sub(4),
            &status,
            Style::new().fg(app.theme.muted).bg(app.theme.overlay),
        );
    }
    draw_modal_buttons(
        buf,
        inner,
        inner.bottom().saturating_sub(2),
        app,
        &[(spec.button, true)],
    );
}

fn render_quit_modal(buf: &mut Buffer, canvas: Rect, app: &App, choice: YesNo) {
    let theme = app.theme;
    let modal = centered_rect(
        canvas,
        52.min(canvas.width.saturating_sub(2)).max(20),
        6.min(canvas.height.saturating_sub(2)).max(5),
    );
    if modal.width < 4 || modal.height < 4 {
        return;
    }
    let fill = Style::new().bg(theme.overlay).fg(theme.modal_fg);
    let inner = if app.ascii {
        render_ascii_gradient_panel(buf, modal, fill, &theme.quit_frame);
        Rect::new(modal.x + 1, modal.y + 1, modal.width - 2, modal.height - 2)
    } else {
        render_gradient_rounded_panel(buf, modal, fill, &theme.quit_frame)
    };
    if inner.width < 12 || inner.height < 2 {
        return;
    }
    let headline = "Are you sure you want to quit?";
    let colors = blend_1d(headline.chars().count(), &theme.quit_message);
    let headline_y = inner.y + u16::from(inner.height >= 4);
    let headline_x = inner.x + inner.width.saturating_sub(headline.width() as u16) / 2;
    for (idx, (ch, color)) in headline.chars().zip(colors).enumerate() {
        let x = headline_x + idx as u16;
        if x >= inner.right() {
            break;
        }
        put(
            buf,
            x,
            headline_y,
            1,
            ch.encode_utf8(&mut [0; 4]),
            Style::new().fg(color).bg(theme.overlay),
        );
    }
    let yes_w = 9u16;
    let no_w = 9u16;
    let gap = 2u16;
    let buttons_w = yes_w + gap + no_w;
    let buttons_x = inner.x + inner.width.saturating_sub(buttons_w) / 2;
    let buttons_y = inner.y + if inner.height >= 4 { 3 } else { 1 };
    draw_modal_button(
        buf,
        Rect::new(buttons_x, buttons_y, yes_w, 1),
        "Yes",
        choice == YesNo::Yes,
        theme,
    );
    draw_modal_button(
        buf,
        Rect::new(buttons_x + yes_w + gap, buttons_y, no_w, 1),
        "No",
        choice == YesNo::No,
        theme,
    );
}

fn draw_gradient_panel(buf: &mut Buffer, panel: Rect, app: &App) -> Rect {
    let fill = Style::new().bg(app.theme.overlay).fg(app.theme.modal_fg);
    if app.ascii {
        render_ascii_gradient_panel(buf, panel, fill, &app.theme.quit_frame);
        Rect::new(panel.x + 1, panel.y + 1, panel.width - 2, panel.height - 2)
    } else {
        render_gradient_rounded_panel(buf, panel, fill, &app.theme.quit_frame)
    }
}

fn draw_gradient_headline(buf: &mut Buffer, inner: Rect, app: &App, text: &str, y_offset: u16) {
    draw_gradient_headline_colored(buf, inner, app, text, y_offset, app.theme.modal_fg);
}

fn draw_gradient_headline_colored(
    buf: &mut Buffer,
    inner: Rect,
    app: &App,
    text: &str,
    y_offset: u16,
    base: Color,
) {
    let stops = [base; 5];
    let colors = blend_1d(text.chars().count(), &stops);
    let y = inner.y + y_offset;
    let mut x = inner.x + 2;
    for (ch, color) in text.chars().zip(colors) {
        if x >= inner.right().saturating_sub(2) {
            break;
        }
        let width = put(
            buf,
            x,
            y,
            1,
            ch.encode_utf8(&mut [0; 4]),
            Style::new().fg(color).bg(app.theme.overlay),
        );
        x += width.max(1);
    }
}

fn draw_modal_buttons(buf: &mut Buffer, inner: Rect, y: u16, app: &App, buttons: &[(&str, bool)]) {
    let width = buttons
        .iter()
        .map(|(label, _)| label.width() as u16 + 2)
        .max()
        .unwrap_or(11)
        .max(11)
        .min(inner.width);
    let gap = 2u16;
    let total = buttons.len() as u16 * width + gap * (buttons.len().saturating_sub(1) as u16);
    let mut x = inner.x + inner.width.saturating_sub(total) / 2;
    for (label, selected) in buttons {
        draw_modal_button(buf, Rect::new(x, y, width, 1), label, *selected, app.theme);
        x += width + gap;
    }
}

fn render_ascii_gradient_panel(buf: &mut Buffer, area: Rect, fill: Style, stops: &[Color]) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            put(buf, x, y, 1, " ", fill);
        }
    }
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    if width < 2 || height < 2 {
        return;
    }
    let perimeter = 2 * (width + height) - 4;
    let mut index = 0usize;
    let mut draw = |x: u16, y: u16, symbol: char| {
        let t = if perimeter > 1 {
            index as f32 / (perimeter - 1) as f32
        } else {
            0.0
        };
        index += 1;
        let color = sample_gradient(stops, t);
        let mut encoded = [0u8; 4];
        put(
            buf,
            x,
            y,
            1,
            symbol.encode_utf8(&mut encoded),
            Style::new().fg(color).bg(fill.bg.unwrap_or(Color::Reset)),
        );
    };
    for x in 0..width {
        let symbol = if x == 0 || x + 1 == width { '+' } else { '-' };
        draw(area.x + x as u16, area.y, symbol);
    }
    for y in 1..height {
        let symbol = if y + 1 == height { '+' } else { '|' };
        draw(area.right() - 1, area.y + y as u16, symbol);
    }
    for x in (0..width - 1).rev() {
        let symbol = if x == 0 { '+' } else { '-' };
        draw(area.x + x as u16, area.bottom() - 1, symbol);
    }
    for y in (1..height - 1).rev() {
        draw(area.x, area.y + y as u16, '|');
    }
}

fn draw_modal_button(
    buf: &mut Buffer,
    area: Rect,
    label: &str,
    selected: bool,
    theme: DashboardTheme,
) {
    let bg = if selected {
        theme.button_selected_bg
    } else {
        theme.button_unselected_bg
    };
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            put(buf, x, y, 1, " ", Style::new().bg(bg));
        }
    }
    let x = area.x + area.width.saturating_sub(label.width() as u16) / 2;
    let mut style = Style::new().fg(theme.button_fg).bg(bg);
    if selected {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    put(buf, x, area.y, area.width, label, style);
}

fn section_rule(buf: &mut Buffer, area: Rect, app: &App, label: &str, detail: &str) -> Rect {
    let (_, body) = split_top(area, 1);
    if area.is_empty() {
        return body;
    }
    let theme = app.theme;
    let end = area.right().saturating_sub(1);
    let mut x = area.x + 1;
    x += put(
        buf,
        x,
        area.y,
        end.saturating_sub(x),
        &format!(" {label} "),
        Style::new().fg(theme.highlight),
    );
    x += put(
        buf,
        x,
        area.y,
        end.saturating_sub(x).saturating_sub(4),
        detail,
        Style::new().fg(theme.fg),
    );
    let length = end.saturating_sub(x).max(1) as f32;
    for (index, x) in (x..end).enumerate() {
        let color = gradient(theme.primary, theme.processing[0], index as f32 / length);
        put(buf, x, area.y, 1, "/", Style::new().fg(color));
    }
    body
}

fn render_title(buf: &mut Buffer, area: Rect, app: &App) {
    if area.width < 3 {
        return;
    }
    let theme = app.theme;
    let first = theme.processing[2];
    let context = match app.screen {
        Screen::Main => match &app.loaded_image {
            Some(opened) => opened
                .info
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "image".into()),
            None => "no image".into(),
        },
        Screen::Browser => "browse".into(),
        Screen::Preview => "preview".into(),
        Screen::Progress => "deploy".into(),
    };
    let context = shorten_suffix(&context, usize::from(area.width.saturating_sub(16)).max(4));
    let mut segments = vec![
        (" Raven Flash ".to_owned(), first, theme.fg),
        (
            format!(" {context} "),
            theme.processing[3],
            theme.success[2],
        ),
    ];
    if let Some(info) = app.image_info() {
        if app.direct_custom() {
            segments.push((" Custom · flash as-is ".into(), theme.success[0], theme.fg));
        } else if let Some(arch) = info.architecture.as_deref() {
            segments.push((format!(" {arch} "), theme.processing[4], theme.fg));
        }
    }
    if !app.draft.overlays.is_empty() {
        segments.push((
            format!(
                " {} overlay{} ",
                app.draft.overlays.len(),
                if app.draft.overlays.len() == 1 {
                    ""
                } else {
                    "s"
                }
            ),
            theme.success[0],
            theme.fg,
        ));
    }
    let y = area.y;
    let end = area.right() - 1;
    let mut x = area.x + 1;
    x += put(
        buf,
        x,
        y,
        end.saturating_sub(x),
        glyph(app.ascii, "\u{e0b2}", "<"),
        Style::new().fg(first),
    );
    let mut previous = first;
    for (idx, (text, bg, fg)) in segments.into_iter().enumerate() {
        if idx > 0 {
            x += put(
                buf,
                x,
                y,
                end.saturating_sub(x),
                glyph(app.ascii, "\u{e0b0}", ">"),
                Style::new().fg(previous).bg(bg),
            );
        }
        x += put(
            buf,
            x,
            y,
            end.saturating_sub(x),
            &text,
            Style::new().fg(fg).bg(bg),
        );
        previous = bg;
    }
    x += put(
        buf,
        x,
        y,
        end.saturating_sub(x),
        glyph(app.ascii, "\u{e0b0}", ">"),
        Style::new().fg(previous),
    );
    let stops = end.saturating_sub(x).div_ceil(3).min(4);
    for (offset, x) in (x..end).enumerate() {
        let t = if stops > 1 {
            (offset / 3).min(usize::from(stops - 1)) as f32 / f32::from(stops - 1)
        } else {
            1.0
        };
        put(
            buf,
            x,
            y,
            1,
            glyph(app.ascii, "─", "-"),
            Style::new().fg(title_gradient(previous, first, t)),
        );
    }
}

fn title_gradient(from: Color, to: Color, t: f32) -> Color {
    if t == 0.0 {
        return from;
    }
    if t == 1.0 {
        return to;
    }
    let mixed = gradient(from, to, t);
    let (Color::Indexed(_), Color::Indexed(_), Color::Rgb(r, g, b)) = (from, to, mixed) else {
        return mixed;
    };
    let target = (i32::from(r), i32::from(g), i32::from(b));
    let best = (16u8..=255)
        .min_by_key(|&index| {
            let (r, g, b) = indexed_to_rgb(index);
            (i32::from(r) - target.0).pow(2)
                + (i32::from(g) - target.1).pow(2)
                + (i32::from(b) - target.2).pow(2)
        })
        .unwrap_or(16);
    Color::Indexed(best)
}

fn split_top(area: Rect, height: u16) -> (Rect, Rect) {
    let height = height.min(area.height);
    (
        Rect { height, ..area },
        Rect {
            y: area.y + height,
            height: area.height - height,
            ..area
        },
    )
}

fn inset(area: Rect) -> Rect {
    Rect::new(
        area.x + 1,
        area.y,
        area.width.saturating_sub(2),
        area.height,
    )
}

fn shorten_suffix(text: &str, width: usize) -> String {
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

fn path_tail(path: &str, width: u16) -> String {
    let width = usize::from(width);
    if path.width() <= width {
        return path.to_owned();
    }
    let mut remaining = width.saturating_sub(3);
    let mut start = path.len();
    for (index, ch) in path.char_indices().rev() {
        let Some(left) = remaining.checked_sub(ch.width().unwrap_or(0)) else {
            break;
        };
        start = index;
        remaining = left;
    }
    format!("...{}", &path[start..])
}

fn wrap_result(lines: &[String], width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in lines {
        let mut start = 0;
        let mut used = 0;
        for (index, ch) in line.char_indices() {
            let cells = ch.width().unwrap_or(0);
            if used + cells > width && index > start {
                rows.push(line[start..index].to_owned());
                used = 0;
                start = index;
            }
            used += cells;
        }
        rows.push(line[start..].to_owned());
    }
    rows
}

fn put(buf: &mut Buffer, x: u16, y: u16, width: u16, value: &str, style: Style) -> u16 {
    if width == 0 || !buf.area.contains(Position::new(x, y)) {
        return 0;
    }
    let (end, _) = buf.set_stringn(x, y, value, usize::from(width), style);
    end - x
}

fn fill_row(buf: &mut Buffer, area: Rect, y: u16, style: Style) {
    if y >= area.bottom() || area.width == 0 {
        return;
    }
    for x in area.x..area.right() {
        put(buf, x, y, 1, " ", style);
    }
}

fn draw_plain_lines(buf: &mut Buffer, area: Rect, lines: &[(String, Style)], scroll: usize) {
    for (y, (text, style)) in (area.y..).zip(lines.iter().skip(scroll)) {
        if y >= area.bottom() {
            break;
        }
        put(buf, area.x, y, area.width, text, *style);
    }
}

fn change_color(kind: ChangeKind, theme: DashboardTheme) -> Color {
    match kind {
        ChangeKind::Added => theme.success[1],
        ChangeKind::Replaced => theme.warning[1],
        ChangeKind::Unchanged => theme.muted,
        ChangeKind::Conflicting | ChangeKind::Invalid => theme.error[1],
    }
}

fn decimal_gb(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KB", "MB", "GB", "TB"] {
        if value < 1000.0 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    format!("{value:.2} {unit}")
}

fn compact_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {unit}")
    } else {
        format!("{value:.1} {unit}")
    }
}

#[cfg(test)]
#[path = "render_ut.rs"]
mod tests;
