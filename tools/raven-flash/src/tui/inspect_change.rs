// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Bounded change inspection using Glamour's unified diff model.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use ratatui_glamour::{
    surface::centered_rect,
    widgets::diff::{Layout, Model as DiffModel},
};
use raven_image::BaseEntry;
use raven_overlay::{ChangeKind, EntryKind};
use sha2::{Digest, Sha256};
use unicode_width::UnicodeWidthStr;

use super::app::App;
use super::render::{draw_gradient_headline, draw_gradient_panel, put, wrap_result};

const MAX_TEXT_BYTES: u64 = 64 * 1024;
const MAX_LINES: usize = 4000;

pub(super) enum Inspection {
    Text { before: String, after: String },
    Binary { lines: Vec<String> },
}

fn safe_text(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) || bytes.len() as u64 > MAX_TEXT_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text.lines().count() > MAX_LINES {
        return None;
    }
    Some(
        text.chars()
            .map(|ch| match ch {
                '\n' | '\t' => ch,
                ch if ch.is_control() => ' ',
                ch => ch,
            })
            .collect(),
    )
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn old_bytes(app: &App, path: &str, kind: ChangeKind) -> Result<Option<Vec<u8>>, String> {
    if kind == ChangeKind::Added {
        return Ok(None);
    }
    let Some(base) = &app.loaded_image else {
        return Ok(None);
    };
    let mut fs = raven_image::BaseFs::open(
        &base.info.path,
        base.info.root.start_byte,
        base.info.root.size_bytes,
    )?;
    match fs.lstat(path)? {
        BaseEntry::Missing => Ok(None),
        BaseEntry::Present(attr) => {
            if attr.size > MAX_TEXT_BYTES {
                return Err(format!(
                    "old file is too large for bounded preview: {} bytes",
                    attr.size
                ));
            }
            match fs.read_file(path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(_) => Ok(None),
            }
        }
    }
}

fn new_bytes(path: &str, change: &raven_overlay::Change) -> Option<Vec<u8>> {
    if change.kind == ChangeKind::Deleted || change.entry != EntryKind::File {
        return None;
    }
    let root = change.overlay_root.as_ref()?;
    let host = root.join(path.trim_start_matches('/'));
    let metadata = std::fs::symlink_metadata(&host).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_TEXT_BYTES {
        return None;
    }
    std::fs::read(host).ok()
}

pub(super) fn build(app: &App, path: &str) -> Inspection {
    let Some(change) = app
        .draft
        .plan
        .as_ref()
        .and_then(|plan| plan.changes.iter().find(|change| change.path == path))
    else {
        return Inspection::Binary {
            lines: vec![format!("No planned change found for {path}")],
        };
    };
    let old = old_bytes(app, path, change.kind);
    let new = new_bytes(path, change);
    if change.entry == EntryKind::File
        && let Ok(Some(before)) = &old
        && let Some(after) = &new
        && let (Some(before), Some(after)) = (safe_text(before), safe_text(after))
    {
        return Inspection::Text { before, after };
    }
    if change.kind == ChangeKind::Added
        && let Some(after) = &new
        && let Some(text) = safe_text(after)
    {
        return Inspection::Text {
            before: String::new(),
            after: text,
        };
    }
    if change.kind == ChangeKind::Deleted
        && let Ok(Some(before)) = &old
        && let Some(text) = safe_text(before)
    {
        return Inspection::Text {
            before: text,
            after: String::new(),
        };
    }
    let mut lines = vec![
        format!("Path       {path}"),
        format!(
            "Action     {} ({})",
            change.kind.label(),
            change.kind.marker()
        ),
        format!("Type       {}", change.entry.label()),
    ];
    if let Some(before) = &change.before {
        lines.push(format!(
            "Before     mode {:04o} · {}:{} · {} bytes",
            before.mode, before.uid, before.gid, before.size
        ));
    } else {
        lines.push("Before     absent".into());
    }
    if change.kind == ChangeKind::Deleted {
        lines.push("After      absent".into());
    } else {
        lines.push(format!(
            "After      {} bytes · mode {:04o}",
            change.size,
            change.before.as_ref().map_or(0o644, |before| before.mode)
        ));
    }
    if let Some(root) = &change.overlay_root {
        lines.push(format!("Source     {}", root.display()));
    }
    if let Some(reason) = &change.reason {
        lines.push(format!("Reason     {reason}"));
    }
    if let Some(note) = &change.note {
        lines.push(format!("Note       {note}"));
    }
    let before_bytes = match &old {
        Ok(value) => value.as_ref(),
        Err(error) => {
            lines.push(format!("Old data   unavailable: {error}"));
            None
        }
    };
    for (label, bytes) in [
        ("Before SHA-256", before_bytes),
        ("After SHA-256", new.as_ref()),
    ] {
        if let Some(bytes) = bytes {
            lines.push(format!("{label:<12} {}", sha256(bytes)));
            if raven_overlay::is_elf(bytes) {
                match raven_overlay::analyze_elf(bytes) {
                    Ok(analysis) => {
                        lines.push(format!("ELF arch   {}", analysis.arch.label()));
                        if let Some(interp) = analysis.interpreter {
                            lines.push(format!("Interpreter {interp}"));
                        }
                        if !analysis.needed.is_empty() {
                            lines.push(format!("Needed     {}", analysis.needed.join(", ")));
                        }
                        if let Some(warning) = analysis.warning {
                            lines.push(format!("ELF note   {warning}"));
                        }
                    }
                    Err(error) => lines.push(format!("ELF error  {error}")),
                }
            }
        }
    }
    if change.entry == EntryKind::Symlink {
        lines.push("Link       symbolic link inspection is metadata-only".into());
    }
    if change.entry == EntryKind::Directory {
        lines.push("Directory  contents are not read for bounded inspection".into());
    }
    Inspection::Binary { lines }
}

pub(super) fn render_modal(buf: &mut Buffer, canvas: Rect, app: &App, path: &str, scroll: usize) {
    let width = canvas.width.saturating_sub(4).clamp(24, 110);
    let height = canvas.height.saturating_sub(2).clamp(8, 36);
    let panel = centered_rect(canvas, width, height);
    let inner = draw_gradient_panel(buf, panel, app);
    if inner.width < 12 || inner.height < 6 {
        return;
    }
    draw_gradient_headline(buf, inner, app, &format!("Inspect {path}"), 0);
    let content = Rect {
        x: inner.x + 2,
        y: inner.y + 2,
        width: inner.width.saturating_sub(4),
        height: inner.height.saturating_sub(5),
    };
    match build(app, path) {
        Inspection::Text { before, after } => {
            let diff = DiffModel::from_contents(before, after)
                .file_name(path)
                .width(usize::from(content.width))
                .layout(Layout::Unified);
            let lines = diff.view();
            let visible = usize::from(content.height);
            let start = scroll.min(lines.len().saturating_sub(visible));
            for (index, line) in lines.iter().skip(start).take(visible).enumerate() {
                buf.set_line(content.x, content.y + index as u16, line, content.width);
            }
            let _ = UnicodeWidthStr::width(path);
        }
        Inspection::Binary { lines } => {
            let wrapped = wrap_result(&lines, usize::from(content.width.max(1)));
            let visible = usize::from(content.height);
            let start = scroll.min(wrapped.len().saturating_sub(visible));
            for (index, line) in wrapped.iter().skip(start).take(visible).enumerate() {
                put(
                    buf,
                    content.x,
                    content.y + index as u16,
                    content.width,
                    line,
                    Style::new()
                        .fg(app.theme.modal_fg)
                        .bg(app.theme.overlay)
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
    }
    put(
        buf,
        inner.x + 2,
        inner.bottom().saturating_sub(2),
        inner.width.saturating_sub(4),
        "Enter / Esc Back   ↑↓ Scroll",
        Style::new().fg(app.theme.muted).bg(app.theme.overlay),
    );
}
