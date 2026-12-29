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
    surface::{centered_rect, render_classic_tabs_row, render_gradient_rounded_panel},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{App, MediaTab, Modal, Screen, YesNo};
use super::chrome;
use super::theme::{DashboardTheme, gradient};

pub(super) fn glyph<'a>(ascii: bool, unicode: &'a str, ascii_glyph: &'a str) -> &'a str {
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
    let show_action = matches!(app.screen, Screen::Result);
    let show_notice = matches!(app.screen, Screen::Main | Screen::Browser | Screen::Preview)
        && app.notice.is_some();
    let layout = chrome::WindowLayout::new(canvas, body, show_action, show_notice);
    let hints = match app.screen {
        Screen::Main if app.saved_copy.is_some() && !app.direct_custom() => {
            " s use saved copy  Tab focus  ↑↓ select  Enter activate  i details  F1 help  q quit "
                .to_owned()
        }
        Screen::Main => {
            " Tab focus  ↑↓ select  Enter activate  i details  F1 help  q quit ".to_owned()
        }
        Screen::Browser => {
            " Enter open/select  ← parent  ~ home  p path  Esc cancel  F1 help ".to_owned()
        }
        Screen::Preview => " ←→ filter  ↑↓ select  Enter inspect  / search  Esc close ".to_owned(),
        Screen::Progress => {
            let cancellable = app.progress.as_ref().is_some_and(|progress| {
                matches!(
                    progress.stage,
                    raven_flash_core::Stage::PreparingImage
                        | raven_flash_core::Stage::ApplyingOverlay
                        | raven_flash_core::Stage::VerifyingImage
                        | raven_flash_core::Stage::Unmounting
                        | raven_flash_core::Stage::Revalidating
                )
            });
            if cancellable {
                " Esc cancel before writing  F1 help  v diagnostics ".to_owned()
            } else {
                " Writing and verification cannot be cancelled  F1 help  v diagnostics ".to_owned()
            }
        }
        Screen::Result => match app.result_choice {
            super::app::ResultChoice::FlashAnother => {
                " ↑↓ scroll  ←→ choose  Enter Flash another  Esc Done  q quit ".to_owned()
            }
            super::app::ResultChoice::Done => {
                " ↑↓ scroll  ←→ choose  Enter Done  Esc Back  q quit ".to_owned()
            }
        },
    };
    put(
        buf,
        layout.footer.x,
        layout.footer.y,
        layout.footer.width,
        &hints,
        Style::new().fg(theme.muted),
    );
    if let Some(notice_row) = layout.notice
        && let Some(notice) = &app.notice
    {
        put(
            buf,
            notice_row.x,
            notice_row.y,
            notice_row.width,
            &format!(" ! {}", sanitize_controls(notice)),
            Style::new().fg(theme.warning[1]),
        );
    }
    let action = layout.action;
    let body = layout.content;
    if body.height < 1 {
        return;
    }
    match app.screen {
        Screen::Main => render_main(buf, body, app),
        Screen::Browser => {
            render_main(buf, body, app);
            super::browser::render_popup(buf, canvas, app);
        }
        Screen::Preview => {
            render_main(buf, body, app);
            super::changes::render_popup(buf, canvas, app);
        }
        Screen::Progress => super::progress::render(buf, body, app),
        Screen::Result => super::result::render(buf, body, action, app),
    }
    if let Some(modal) = &app.modal {
        render_modal(buf, canvas, app, modal);
    }
}

fn render_main(buf: &mut Buffer, body: Rect, app: &App) {
    const SIDE_BY_SIDE_MIN_WIDTH: u16 = 76;
    if body.width == 0 || body.height == 0 {
        return;
    }
    if body.width >= SIDE_BY_SIDE_MIN_WIDTH {
        let gap = 1u16;
        let usable = body.width.saturating_sub(gap);
        let left_width = usable / 2;
        let right_width = usable.saturating_sub(left_width);
        let left = Rect {
            x: body.x,
            y: body.y,
            width: left_width,
            height: body.height,
        };
        let right = Rect {
            x: body.x.saturating_add(left_width).saturating_add(gap),
            y: body.y,
            width: right_width,
            height: body.height,
        };
        let divider_x = body.x.saturating_add(left_width);
        for y in body.y..body.bottom() {
            put(
                buf,
                divider_x,
                y,
                1,
                glyph(app.ascii, "│", "|"),
                Style::new().fg(app.theme.divider).bg(app.theme.surface),
            );
        }
        render_pane(buf, left, app, true);
        render_pane(buf, right, app, false);
    } else {
        let gap = u16::from(body.height > 6);
        let usable = body.height.saturating_sub(gap);
        let top_height = usable / 2;
        let bottom_height = usable.saturating_sub(top_height);
        let top = Rect {
            x: body.x,
            y: body.y,
            width: body.width,
            height: top_height,
        };
        let bottom = Rect {
            x: body.x,
            y: body.y.saturating_add(top_height).saturating_add(gap),
            width: body.width,
            height: bottom_height,
        };
        if gap == 1 {
            for x in body.x..body.right() {
                put(
                    buf,
                    x,
                    body.y.saturating_add(top_height),
                    1,
                    glyph(app.ascii, "─", "-"),
                    Style::new().fg(app.theme.divider).bg(app.theme.surface),
                );
            }
        }
        render_pane(buf, top, app, true);
        render_pane(buf, bottom, app, false);
    }
}

fn render_pane(buf: &mut Buffer, area: Rect, app: &App, flash: bool) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let action_height = if area.height >= 4 {
        3
    } else if area.height >= 2 {
        1
    } else {
        0
    };
    let content_height = area.height.saturating_sub(action_height);
    let content = Rect {
        height: content_height,
        ..area
    };
    let action = (action_height > 0).then_some(Rect {
        x: area.x,
        y: area.y.saturating_add(content_height),
        width: area.width,
        height: action_height,
    });
    if flash {
        super::flash_tab::render(buf, content, action, app);
    } else {
        super::customise::render(buf, content, action, app);
    }
}

fn render_modal(buf: &mut Buffer, canvas: Rect, app: &App, modal: &Modal) {
    match modal {
        Modal::Quit { choice } => render_quit_modal(buf, canvas, app, *choice),
        Modal::Help { scroll } => {
            let mut lines = vec![
                "Global".into(),
                "  Tab / Shift-Tab  move focus across the Flash and Customise panes".into(),
                "  Arrow keys       navigate lists, cards and scrollable details".into(),
                "  Enter            activate the focused control or confirm".into(),
                "  Esc              back, cancel, dismiss or Done".into(),
                "  F1               this contextual help".into(),
                "  i                image or focused card details".into(),
                "  v                detailed diagnostics".into(),
                "  s                verify and open the latest saved copy as-is".into(),
                "  q                quit when no write is active".into(),
                String::new(),
            ];
            match app.screen {
                Screen::Browser => {
                    lines.push("Browser popup".into());
                    lines
                        .push("  Enter opens a directory or selects an image/output entry.".into());
                    lines.push("  Left or Backspace goes to the parent; ~ opens home.".into());
                    lines.push("  p edits a direct path; Ctrl+U clears it; Esc cancels.".into());
                    lines.push(
                        "  Browsing is read-only and never authorizes or scans devices.".into(),
                    );
                }
                Screen::Preview => {
                    lines.push("Filesystem changes".into());
                    lines.push(
                        "  + added   ~ replaced   = unchanged   ! conflicting   x invalid".into(),
                    );
                    lines.push("  Up/Down browse entries; Esc returns to Customise.".into());
                }
                Screen::Progress => {
                    lines.push("Deployment".into());
                    lines.push(
                        "  Shows measured synchronized bytes, rate, ETA and elapsed time.".into(),
                    );
                    lines.push("  Esc cancels only before writing starts.".into());
                    lines.push("  Writing, flushing and read-back cannot be interrupted.".into());
                }
                Screen::Result => {
                    lines.push("Result".into());
                    lines.push("  Left/Right choose Flash another or Done where available.".into());
                    lines.push("  Enter activates the choice; Esc chooses Done; q quits.".into());
                    lines.push(
                        "  Safe removal appears only after verified read-back and release.".into(),
                    );
                }
                Screen::Main => {
                    lines.push("Dashboard".into());
                    lines.push(
                        "  Left pane: Image, Destination, Media information and Flash action."
                            .into(),
                    );
                    lines.push(
                        "  Right pane: Overlays, Image filesystem summary and Output image.".into(),
                    );
                    lines.push(
                        "  Enter on Destination explicitly selects one card and moves to Flash."
                            .into(),
                    );
                    lines.push("  Highlighting alone never selects or flashes a card.".into());
                    lines.push(
                        "  Flash uses the verified loaded image as-is; unsaved edits stay separate."
                            .into(),
                    );
                    lines.push(
                        "  Overlays: Up/Down selects, Enter grabs to reorder, Esc accepts, Del removes; Preview opens the diff."
                            .into(),
                    );
                    lines.push(
                        "  Save composes and verifies a new non-colliding output copy.".into(),
                    );
                }
            }
            lines.push(String::new());
            lines.push("Confirmation".into());
            lines.push(
                "  The privileged helper observes the displayed Flash Enter directly.".into(),
            );
            lines.push(
                "  Selection or navigation never activates; Escape cancels before writing.".into(),
            );
            lines.push(
                "  The destination is rechecked before writing; read-back verifies every byte."
                    .into(),
            );
            render_scrolling_modal(
                buf,
                app,
                ScrollingModal {
                    canvas,
                    scroll: *scroll,
                    title: "Help",
                    lines: &lines,
                    button: "Close",
                    desired_width: 80,
                    desired_height: 24,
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
        Modal::ImageInfo { scroll } => {
            let width = canvas.width.saturating_sub(4).clamp(20, 100);
            let lines = wrap_result(&app.image_details_lines(), usize::from(width - 6));
            render_scrolling_modal(
                buf,
                app,
                ScrollingModal {
                    canvas,
                    scroll: *scroll,
                    title: "Image information",
                    lines: &lines,
                    button: "Close",
                    desired_width: 100,
                    desired_height: 34,
                },
            );
        }
        Modal::MediaInfo { tab, scroll } => {
            render_media_info_modal(buf, canvas, app, *tab, *scroll);
        }
        Modal::Filesystem { selected, scroll } => {
            super::filesystem::render_modal(buf, canvas, app, *selected, *scroll);
        }
        Modal::ChangeInspect { path, scroll } => {
            super::inspect_change::render_modal(buf, canvas, app, path, *scroll);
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
            let button = "Close";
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

fn render_media_info_modal(
    buf: &mut Buffer,
    canvas: Rect,
    app: &App,
    tab: MediaTab,
    scroll: usize,
) {
    let width = canvas.width.saturating_sub(4).clamp(24, 92);
    let height = canvas.height.saturating_sub(2).clamp(8, 34);
    let panel = centered_rect(canvas, width, height);
    let inner = draw_gradient_panel(buf, panel, app);
    if inner.width < 12 || inner.height < 8 {
        return;
    }
    draw_gradient_headline(buf, inner, app, "Media information", 0);
    let tabs_area = Rect {
        x: inner.x + 1,
        y: inner.y + 1,
        width: inner.width.saturating_sub(2),
        height: 3.min(inner.height.saturating_sub(2)),
    };
    let theme = app.theme;
    let active = match tab {
        MediaTab::Overview => 0,
        MediaTab::Partitions => 1,
        MediaTab::Files => 2,
    };
    render_classic_tabs_row(
        buf,
        tabs_area,
        &["Overview", "Partitions", "Files"],
        active,
        Style::new().fg(theme.processing[2]).bg(theme.overlay),
        Style::new()
            .fg(theme.fg)
            .bg(theme.selected)
            .add_modifier(Modifier::BOLD),
        Style::new().fg(theme.muted).bg(theme.overlay),
    );
    let content_y = tabs_area.bottom().saturating_add(1);
    let content = Rect {
        x: inner.x + 2,
        y: content_y,
        width: inner.width.saturating_sub(4),
        height: inner.bottom().saturating_sub(content_y).saturating_sub(3),
    };
    if content.height > 0 && content.width > 0 {
        let lines = wrap_result(&app.media_info_lines(tab), usize::from(content.width));
        let visible = usize::from(content.height);
        let start = scroll.min(lines.len().saturating_sub(visible));
        for (y, line) in (content.y..).zip(lines.iter().skip(start).take(visible)) {
            put(
                buf,
                content.x,
                y,
                content.width,
                line,
                Style::new().fg(theme.modal_fg).bg(theme.overlay),
            );
        }
    }
    let footer = if tab == MediaTab::Files {
        "←→ Tabs   ↑↓ Select   Enter Open   Backspace Back   Esc Close"
    } else {
        "←→ Tabs   ↑↓ Navigate   Esc Close"
    };
    put(
        buf,
        inner.x + 2,
        inner.bottom().saturating_sub(2),
        inner.width.saturating_sub(4),
        footer,
        Style::new().fg(theme.muted).bg(theme.overlay),
    );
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

pub(super) fn draw_gradient_panel(buf: &mut Buffer, panel: Rect, app: &App) -> Rect {
    let fill = Style::new().bg(app.theme.overlay).fg(app.theme.modal_fg);
    if app.ascii {
        render_ascii_gradient_panel(buf, panel, fill, &app.theme.quit_frame);
        Rect::new(panel.x + 1, panel.y + 1, panel.width - 2, panel.height - 2)
    } else {
        render_gradient_rounded_panel(buf, panel, fill, &app.theme.quit_frame)
    }
}

pub(super) fn draw_gradient_headline(
    buf: &mut Buffer,
    inner: Rect,
    app: &App,
    text: &str,
    y_offset: u16,
) {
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

pub(super) fn button_width(label: &str) -> u16 {
    (label.width() as u16).saturating_add(4).max(9)
}

pub(super) fn draw_button(
    buf: &mut Buffer,
    area: Rect,
    label: &str,
    selected: bool,
    enabled: bool,
    theme: DashboardTheme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (bg, fg) = if selected {
        (theme.button_selected_bg, theme.button_fg)
    } else if enabled {
        (theme.button_unselected_bg, theme.button_fg)
    } else {
        (theme.divider, theme.muted)
    };
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            put(buf, x, y, 1, " ", Style::new().bg(bg));
        }
    }
    let label_width = label.width() as u16;
    let x = if label_width >= area.width {
        area.x
    } else {
        area.x + area.width.saturating_sub(label_width) / 2
    };
    let mut style = Style::new().fg(fg).bg(bg);
    if selected {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    put(buf, x, area.y, area.width, label, style);
}

pub(super) fn draw_right_buttons(
    buf: &mut Buffer,
    area: Rect,
    app: &App,
    buttons: &[(&str, bool, bool)],
) -> u16 {
    let gap = 2u16;
    let widths: Vec<u16> = buttons
        .iter()
        .map(|(label, _, _)| button_width(label))
        .collect();
    let total =
        widths.iter().sum::<u16>() + gap.saturating_mul(buttons.len().saturating_sub(1) as u16);
    let start = area.right().saturating_sub(total).max(area.x);
    let mut x = start;
    for ((label, selected, enabled), width) in buttons.iter().zip(widths) {
        let available = area.right().saturating_sub(x);
        let width = width.min(available);
        if width == 0 {
            break;
        }
        draw_button(
            buf,
            Rect::new(x, area.y, width, 1),
            label,
            *selected,
            *enabled,
            app.theme,
        );
        x = x.saturating_add(width).saturating_add(gap);
    }
    start
}

pub(super) fn draw_modal_buttons(
    buf: &mut Buffer,
    inner: Rect,
    y: u16,
    app: &App,
    buttons: &[(&str, bool)],
) {
    let gap = 2u16;
    let widths: Vec<u16> = buttons
        .iter()
        .map(|(label, _)| button_width(label))
        .collect();
    let total =
        widths.iter().sum::<u16>() + gap.saturating_mul(buttons.len().saturating_sub(1) as u16);
    let mut x = inner.x + inner.width.saturating_sub(total) / 2;
    for ((label, selected), width) in buttons.iter().zip(widths) {
        draw_button(
            buf,
            Rect::new(x, y, width, 1),
            label,
            *selected,
            true,
            app.theme,
        );
        x = x.saturating_add(width).saturating_add(gap);
    }
}

fn draw_modal_button(
    buf: &mut Buffer,
    area: Rect,
    label: &str,
    selected: bool,
    theme: DashboardTheme,
) {
    draw_button(buf, area, label, selected, true, theme);
}

pub(super) fn render_ascii_gradient_panel(
    buf: &mut Buffer,
    area: Rect,
    fill: Style,
    stops: &[Color],
) {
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

pub(super) fn section_rule(
    buf: &mut Buffer,
    area: Rect,
    app: &App,
    label: &str,
    detail: &str,
) -> Rect {
    let (_, body) = split_top(area, 1);
    if area.is_empty() {
        return body;
    }
    let theme = app.theme;
    let end = area.right().saturating_sub(1);
    let mut x = area.x;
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
        Screen::Result => "complete".into(),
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

pub(super) fn inset(area: Rect) -> Rect {
    Rect::new(
        area.x + 1,
        area.y,
        area.width.saturating_sub(2),
        area.height,
    )
}

pub(super) fn shorten_suffix(text: &str, width: usize) -> String {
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

pub(super) fn truncate_text(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let cells = ch.width().unwrap_or(0);
        if used + cells > width {
            break;
        }
        out.push(ch);
        used += cells;
    }
    out
}

pub(super) fn path_tail(path: &str, width: u16) -> String {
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

pub(super) fn wrap_result(lines: &[String], width: usize) -> Vec<String> {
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

pub(super) fn wrap_words(lines: &[String], width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in lines {
        let mut current = String::new();
        let mut used = 0usize;
        for word in line.split_whitespace() {
            let word_width = word.width();
            if used > 0 && used + 1 + word_width > width {
                out.push(std::mem::take(&mut current));
                used = 0;
            }
            if word_width > width {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
                let mut chunks = wrap_result(&[word.to_owned()], width);
                let last = chunks.pop().unwrap_or_default();
                out.extend(chunks);
                used = last.width();
                current = last;
                continue;
            }
            if used > 0 {
                current.push(' ');
                used += 1;
            }
            current.push_str(word);
            used += word_width;
        }
        if !current.is_empty() || line.is_empty() {
            out.push(current);
        }
    }
    out
}

pub(super) fn sanitize_controls(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

pub(super) fn put(buf: &mut Buffer, x: u16, y: u16, width: u16, value: &str, style: Style) -> u16 {
    if width == 0 || !buf.area.contains(Position::new(x, y)) {
        return 0;
    }
    let clean = sanitize_controls(value);
    let (end, _) = buf.set_stringn(x, y, &clean, usize::from(width), style);
    end - x
}

pub(super) fn fill_row(buf: &mut Buffer, area: Rect, y: u16, style: Style) {
    if y >= area.bottom() || area.width == 0 {
        return;
    }
    for x in area.x..area.right() {
        put(buf, x, y, 1, " ", style);
    }
}

pub(super) fn draw_plain_lines(
    buf: &mut Buffer,
    area: Rect,
    lines: &[(String, Style)],
    scroll: usize,
) {
    for (y, (text, style)) in (area.y..).zip(lines.iter().skip(scroll)) {
        if y >= area.bottom() {
            break;
        }
        put(buf, area.x, y, area.width, text, *style);
    }
}

pub(super) fn decimal_gb(bytes: u64) -> String {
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

pub(super) fn compact_size(bytes: u64) -> String {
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
