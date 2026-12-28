// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Dedicated deployment completion and failure screen.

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

use super::app::{App, ResultChoice};
use super::progress::format_duration;
use super::render::{fill_row, glyph, inset, put, sanitize_controls, section_rule, wrap_result};

pub(super) fn render(buf: &mut Buffer, area: Rect, action: Option<Rect>, app: &App) {
    let Some(result) = app.result.as_ref() else {
        return;
    };
    let theme = app.theme;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let mut y = area.y;
    let deploy_rule = Rect {
        height: 1.min(area.height),
        ..area
    };
    let body = inset(section_rule(buf, deploy_rule, app, "Deployment", ""));
    y += 1;
    let status_text = if result.success {
        if result.flashed {
            format!(
                "{}  Image successfully written and verified",
                glyph(app.ascii, "✓", "OK")
            )
        } else {
            format!("{}  {}", glyph(app.ascii, "✓", "OK"), result.title)
        }
    } else {
        format!("{}  {}", glyph(app.ascii, "✗", "X"), result.title)
    };
    if y < area.bottom() {
        put(
            buf,
            body.x,
            y,
            body.width,
            &status_text,
            Style::new()
                .fg(if result.success {
                    theme.success[1]
                } else {
                    theme.error[1]
                })
                .add_modifier(Modifier::BOLD),
        );
        y += 2;
    }
    if y >= area.bottom() {
        return;
    }

    let summary_rule = Rect {
        y,
        height: 1,
        ..area
    };
    section_rule(buf, summary_rule, app, "Summary", "");
    y += 1;
    let mut rows = vec![vec![
        "Image".to_owned(),
        sanitize_controls(&result.image_name),
    ]];
    if let Some(destination) = &result.destination {
        rows.push(vec![
            "Destination".to_owned(),
            sanitize_controls(destination),
        ]);
    }
    if result.bytes > 0 {
        let label = if result.flashed { "Verified" } else { "Size" };
        rows.push(vec![
            label.to_owned(),
            format!("{} bytes ({})", result.bytes, human_bytes(result.bytes)),
        ]);
    }
    if result.elapsed_seconds > 0.0 && result.elapsed_seconds.is_finite() {
        rows.push(vec![
            "Total time".to_owned(),
            format_duration(result.elapsed_seconds),
        ]);
    }
    if result.bytes_per_second > 0.0 && result.bytes_per_second.is_finite() {
        rows.push(vec![
            "Throughput".to_owned(),
            format!("{:.1} MiB/s", result.bytes_per_second / 1_048_576.0),
        ]);
    }
    if result.overlay_operations > 0 {
        rows.push(vec![
            "Overlay operations".to_owned(),
            result.overlay_operations.to_string(),
        ]);
    }
    if result.flashed && !result.safe_removal {
        rows.push(vec![
            "Destination".to_owned(),
            "Incomplete or unverified".into(),
        ]);
    }
    let rows_count = rows.len().min(usize::from(area.bottom().saturating_sub(y)));
    let table_height = rows_count as u16;
    if table_height > 0 {
        let table_area = Rect {
            x: body.x,
            y,
            width: body.width,
            height: table_height,
        };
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
            .height(table_height)
            .style_fn(move |row, column| {
                if row == HEADER_ROW {
                    value_style
                } else if column == 0 {
                    label_style
                } else {
                    value_style
                }
            });
        (&table).render(table_area, buf);
        y += table_height;
    }
    y = y.saturating_add(1);

    if y < area.bottom()
        && (result.total_seconds > 0.0
            || result.writing_seconds > 0.0
            || result.verification_seconds > 0.0)
    {
        let stats_rule = Rect {
            y,
            height: 1,
            ..area
        };
        section_rule(buf, stats_rule, app, "Statistics", "");
        y += 1;
        let rate = |seconds: f64| {
            if seconds > 0.0 && result.verified_bytes > 0 {
                format!(
                    "{:.1} MiB/s",
                    (result.verified_bytes as f64 / seconds) / 1_048_576.0
                )
            } else {
                String::new()
            }
        };
        let writing_rate = rate(result.writing_seconds);
        let verification_rate = rate(result.verification_seconds);
        let lines = [
            format!(
                "Writing        {}  {}",
                format_duration(result.writing_seconds),
                writing_rate
            ),
            format!(
                "Verification   {}  {}",
                format_duration(result.verification_seconds),
                verification_rate
            ),
            format!("Total time     {}", format_duration(result.total_seconds)),
        ];
        for line in lines {
            if y >= area.bottom() {
                break;
            }
            put(buf, body.x, y, body.width, &line, Style::new().fg(theme.fg));
            y += 1;
        }
        y = y.saturating_add(1);
    }

    if result.success && result.flashed && y < area.bottom() {
        let integrity_rule = Rect {
            y,
            height: 1,
            ..area
        };
        section_rule(buf, integrity_rule, app, "Integrity", "");
        y += 1;
        let digest_lines = wrap_result(
            &[format!("SHA-256   {}", result.sha256)],
            usize::from(body.width.max(1)),
        );
        for line in digest_lines {
            if y >= area.bottom() {
                break;
            }
            put(buf, body.x, y, body.width, &line, Style::new().fg(theme.fg));
            y += 1;
        }
        if y < area.bottom() {
            put(
                buf,
                body.x,
                y,
                body.width,
                &format!(
                    "Read-back   {} Every byte matches",
                    glyph(app.ascii, "✓", "OK")
                ),
                Style::new().fg(theme.success[1]),
            );
            y += 2;
        }
    }

    if y < area.bottom() {
        let remaining = Rect {
            y,
            height: area.bottom().saturating_sub(y),
            ..area
        };
        let inner = inset(remaining);
        let wrapped = wrap_result(&result.lines, usize::from(inner.width.max(1)));
        let max_scroll = wrapped.len().saturating_sub(usize::from(inner.height));
        let scroll = app.result_scroll.min(max_scroll);
        for (index, line) in wrapped
            .iter()
            .skip(scroll)
            .take(usize::from(inner.height))
            .enumerate()
        {
            put(
                buf,
                inner.x,
                inner.y + index as u16,
                inner.width,
                line,
                Style::new().fg(if result.success {
                    theme.modal_fg
                } else {
                    theme.error[1]
                }),
            );
        }
    }

    if let Some(action) = action {
        render_action(buf, action, app);
    }
}

fn render_action(buf: &mut Buffer, area: Rect, app: &App) {
    let Some(result) = app.result.as_ref() else {
        return;
    };
    let theme = app.theme;
    if area.width == 0 || area.height == 0 {
        return;
    }
    fill_row(buf, area, area.y, Style::new().bg(theme.surface));
    let status = if !result.success {
        if result
            .lines
            .iter()
            .any(|line| line.contains("Cancelled before"))
        {
            "The card was not modified."
        } else if result.flashed {
            "Do not boot this card."
        } else {
            "Editing state preserved."
        }
    } else if result.safe_removal {
        "You may safely remove the card."
    } else if result.flashed {
        "Verification incomplete."
    } else {
        "Enter Done   Esc Back   q Quit"
    };
    put(
        buf,
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        status,
        Style::new().fg(if result.safe_removal {
            theme.success[1]
        } else {
            theme.muted
        }),
    );
    let choices: Vec<(&str, bool)> = if result.success && result.flashed {
        vec![
            (
                "[ Flash another ]",
                app.result_choice == ResultChoice::FlashAnother,
            ),
            ("[ Done ]", app.result_choice == ResultChoice::Done),
        ]
    } else {
        vec![("[ Done ]", true)]
    };
    let total_width: u16 = choices
        .iter()
        .map(|(label, _)| label.len() as u16 + 2)
        .sum();
    let selected_style = Style::new()
        .fg(theme.fg)
        .bg(theme.selected)
        .add_modifier(Modifier::BOLD);
    let normal_style = Style::new().fg(theme.fg);
    let labels: Vec<String> = choices
        .iter()
        .map(|(label, _)| (*label).to_owned())
        .collect();
    let selected: Vec<bool> = choices.iter().map(|(_, selected)| *selected).collect();
    let mut x = area
        .right()
        .saturating_sub(total_width.saturating_add(1))
        .max(area.x);
    for (label, is_selected) in labels.iter().zip(selected) {
        put(
            buf,
            x,
            area.y,
            total_width,
            label,
            if is_selected {
                selected_style
            } else {
                normal_style
            },
        );
        x = x.saturating_add(label.len() as u16 + 2);
    }
}
