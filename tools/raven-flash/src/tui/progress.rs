// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Deployment progress screen using Glamour gradient sampling.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use ratatui_glamour::color::sample_gradient;
use raven_flash_core::{Stage, human_bytes};

use super::app::{App, ProgressState};
use super::render::{decimal_gb, fill_row, glyph, inset, path_tail, put, section_rule};

pub(super) fn render(buf: &mut Buffer, area: Rect, app: &App) {
    let theme = app.theme;
    let Some(progress) = app.progress.as_ref() else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    let header_h = 4.min(area.height);
    let header = inset(section_rule(
        buf,
        Rect {
            height: 1.min(area.height),
            ..area
        },
        app,
        "Deployment",
        "",
    ));
    let _ = header;
    let mut y = area.y.saturating_add(1);
    if y < area.bottom() {
        let image_name = progress
            .request
            .image
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| progress.request.image.display().to_string());
        put(
            buf,
            area.x.saturating_add(1),
            y,
            area.width.saturating_sub(2),
            &format!("Image          {image_name}"),
            Style::new().fg(theme.fg),
        );
        y += 1;
    }
    if y < area.bottom() {
        let destination = progress
            .request
            .device
            .as_ref()
            .map(|device| {
                format!(
                    "{} · {} · {}",
                    device.path,
                    device.display_name(),
                    decimal_gb(device.capacity)
                )
            })
            .unwrap_or_else(|| "Saved copy".into());
        put(
            buf,
            area.x.saturating_add(1),
            y,
            area.width.saturating_sub(2),
            &format!("Destination    {destination}"),
            Style::new().fg(theme.fg),
        );
        y += 1;
    }
    if area.height > header_h + 1 {
        y = y.saturating_add(1);
    }

    let stage_title = stage_heading(progress.stage);
    if y < area.bottom() {
        let body = inset(section_rule(
            buf,
            Rect {
                y,
                height: area.bottom().saturating_sub(y),
                ..area
            },
            app,
            stage_title,
            "",
        ));
        y = y.saturating_add(1);
        if body.height > 0 {
            let label = progress.stage.label();
            if progress.total > 0 {
                let percent = progress_percent(progress);
                let meter_area = Rect {
                    x: body.x,
                    y: body.y,
                    width: body.width,
                    height: 1,
                };
                draw_meter(buf, meter_area, app, percent as f32, label);
                y += 1;
                if y < area.bottom() {
                    let transferred = format!(
                        "{} / {}",
                        human_bytes(progress.done),
                        human_bytes(progress.total)
                    );
                    let rate = if progress.bytes_per_second > 0.0
                        && progress.bytes_per_second.is_finite()
                    {
                        format!("{:.1} MiB/s", progress.bytes_per_second / 1_048_576.0)
                    } else {
                        String::new()
                    };
                    let eta = if progress.eta_seconds > 0.0
                        && progress.eta_seconds.is_finite()
                        && progress.bytes_per_second > 0.0
                    {
                        format!("ETA {}", format_duration(progress.eta_seconds))
                    } else {
                        String::new()
                    };
                    let elapsed = format!("Elapsed {}", format_duration(progress.elapsed_seconds));
                    let mut parts = vec![transferred];
                    if !rate.is_empty() {
                        parts.push(rate);
                    }
                    if !eta.is_empty() {
                        parts.push(eta);
                    }
                    parts.push(elapsed);
                    put(
                        buf,
                        body.x,
                        y,
                        body.width,
                        &parts.join("  ·  "),
                        Style::new().fg(theme.muted),
                    );
                    y += 2;
                }
            } else if y < area.bottom() {
                put(
                    buf,
                    body.x,
                    y,
                    body.width,
                    &format!("{label} · {}", progress.message),
                    Style::new().fg(theme.fg),
                );
                y += 2;
            }
        }
    }

    if y < area.bottom() && area.height >= 12 {
        let ops = operations(progress);
        let operations_area = Rect {
            y,
            height: area.bottom().saturating_sub(y),
            ..area
        };
        let content = inset(section_rule(buf, operations_area, app, "Operations", ""));
        let current_index = ops
            .iter()
            .position(|stage| *stage == progress.stage)
            .or_else(|| (progress.stage == Stage::Complete).then_some(ops.len()));
        for (index, stage) in ops.iter().enumerate() {
            if content.y + index as u16 >= content.bottom() {
                break;
            }
            let (symbol, color) = match current_index {
                Some(current) if index < current => (glyph(app.ascii, "✓", "*"), theme.success[1]),
                Some(current) if index == current && progress.stage != Stage::Complete => {
                    (glyph(app.ascii, "●", ">"), theme.highlight)
                }
                _ => (glyph(app.ascii, "○", " "), theme.muted),
            };
            let style = if progress.stage == *stage && progress.stage != Stage::Complete {
                Style::new().fg(theme.fg).bg(theme.selected)
            } else if current_index.is_some_and(|current| index < current) {
                Style::new().fg(theme.fg)
            } else {
                Style::new().fg(theme.muted)
            };
            fill_row(buf, content, content.y + index as u16, style);
            put(
                buf,
                content.x,
                content.y + index as u16,
                content.width,
                &format!("{symbol}  {}", stage.label()),
                if progress.stage == *stage && progress.stage != Stage::Complete {
                    Style::new().fg(color).bg(theme.selected)
                } else {
                    Style::new().fg(color)
                },
            );
        }
    }

    if let Some(notice) = &app.notice
        && area.height > 3
    {
        put(
            buf,
            area.x.saturating_add(1),
            area.bottom().saturating_sub(1),
            area.width.saturating_sub(2),
            &path_tail(notice, area.width.saturating_sub(2)),
            Style::new().fg(theme.warning[1]),
        );
    }
}

fn stage_heading(stage: Stage) -> &'static str {
    match stage {
        Stage::PreparingImage => "Preparing image",
        Stage::ApplyingOverlay => "Composing image",
        Stage::VerifyingImage => "Verifying image",
        Stage::Unmounting | Stage::Revalidating => "Preparing destination",
        Stage::Writing => "Writing image",
        Stage::Flushing => "Flushing media",
        Stage::ReadingBack => "Verifying written data",
        Stage::Complete => "Complete",
    }
}

fn operations(progress: &ProgressState) -> Vec<Stage> {
    let mut ops = vec![Stage::PreparingImage];
    if !progress.request.overlays.is_empty() {
        ops.push(Stage::ApplyingOverlay);
    }
    ops.push(Stage::VerifyingImage);
    if progress.request.flash {
        ops.extend([
            Stage::Unmounting,
            Stage::Revalidating,
            Stage::Writing,
            Stage::Flushing,
            Stage::ReadingBack,
        ]);
    }
    ops
}

fn progress_percent(progress: &ProgressState) -> u8 {
    if progress.total == 0 {
        return 0;
    }
    ((progress.done.min(progress.total) * 100) / progress.total) as u8
}

fn draw_meter(buf: &mut Buffer, area: Rect, app: &App, pct: f32, label: &str) {
    let theme = app.theme;
    let x = area.x
        + put(
            buf,
            area.x,
            area.y,
            area.width,
            label,
            Style::new().fg(theme.success[1]),
        );
    if area.right().saturating_sub(x) < 10 {
        return;
    }
    let value = format!("{pct:>3.0}%");
    let width = area.right() - x - 7;
    let stops = [
        theme.error[0],
        theme.flame[0],
        theme.flame[1],
        theme.flame[2],
        theme.flame[3],
        theme.flame[4],
        theme.flame[5],
    ];
    let filled = (f32::from(width) * pct.clamp(0.0, 100.0) / 100.0).round() as u16;
    for index in 0..width {
        let (symbol, color) = if index < filled {
            let color = if filled <= 1 {
                sample_gradient(&stops, 1.0)
            } else {
                sample_gradient(&stops, index as f32 / f32::from(filled - 1))
            };
            (glyph(app.ascii, "■", "#"), color)
        } else {
            (glyph(app.ascii, "□", "."), theme.divider)
        };
        put(
            buf,
            x + 1 + index,
            area.y,
            1,
            symbol,
            Style::new().fg(color),
        );
    }
    put(
        buf,
        area.right() - 5,
        area.y,
        5,
        &value,
        Style::new().fg(theme.fg).add_modifier(Modifier::BOLD),
    );
}

pub(super) fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".into();
    }
    let total = seconds.round() as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_bounded_and_finite() {
        assert_eq!(format_duration(0.0), "00:00");
        assert_eq!(format_duration(65.0), "01:05");
        assert_eq!(format_duration(f64::NAN), "--:--");
        assert_eq!(format_duration(f64::INFINITY), "--:--");
    }
}
