// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use crate::tui::app::ProgressState;
use crate::tui::app::{BrowserPurpose, ControlId};
use crate::tui::theme::DashboardTheme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use raven_flash_core::{DeployRequest, DeployResult, Device, Stage};
use raven_sdk_e2e::{build_image, write_official_sidecars, write_overlay_file};
use std::fs;
use std::path::PathBuf;
use unicode_width::UnicodeWidthChar;

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let area = buffer.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if let Some(cell) = buffer.cell((x, y)) {
                out.push_str(cell.symbol());
            }
        }
        out.push('\n');
    }
    out
}

fn complete_image_request(app: &mut App) {
    let Some(request) = app.take_image_request() else {
        return;
    };
    let result = raven_image::open_image(&request.path).map_err(|error| format!("{error:#}"));
    app.apply_image_result(request, result);
}

fn complete_plan_request(app: &mut App) {
    let Some(request) = app.take_plan_request() else {
        return;
    };
    let result = raven_overlay::plan_image_with_deletions(
        &request.base,
        &request.overlays,
        &request.deletions,
    )
    .map_err(|error| error.to_string());
    app.apply_plan_result(request, result);
}

fn render_terminal(app: &App, width: u16, height: u16) -> Terminal<TestBackend> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| render(frame, app)).unwrap();
    terminal
}

fn render_app(app: &App, width: u16, height: u16) -> String {
    buffer_text(&render_terminal(app, width, height))
}

fn label_cell_style(terminal: &Terminal<TestBackend>, label: &str) -> ratatui::style::Style {
    let buffer = terminal.backend().buffer();
    for row in buffer.area.top()..buffer.area.bottom() {
        for x in buffer.area.left()..buffer.area.right() {
            let mut found = String::new();
            for dx in 0..label.len() as u16 {
                let Some(cell) = buffer.cell((x + dx, row)) else {
                    break;
                };
                found.push_str(cell.symbol());
            }
            if found == label {
                return buffer.cell((x, row)).unwrap().style();
            }
        }
    }
    panic!("label {label} not found");
}

#[test]
fn blocked_card_is_visible_but_cannot_be_selected() {
    let mut app = App::new(false, DashboardTheme::default());
    app.set_devices(
        vec![],
        Some("/dev/sdc: card authorization required for explicit device access".into()),
    );
    let text = render_app(&app, 120, 40);
    assert!(text.contains("/dev/sdc: card authorization"));
    assert!(text.contains("explicit"));
    assert!(text.contains("device access"));
    assert!(!text.contains("No eligible removable SD cards"));
    assert!(
        app.diagnostics_lines()
            .iter()
            .any(|line| line.contains("/dev/sdc"))
    );
    assert!(app.selected_device.is_none());
}

fn app_with_plan(sidecars: bool) -> (tempfile::TempDir, tempfile::TempDir, App) {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    if sidecars {
        write_official_sidecars(&fixture);
    }
    let overlay_dir = tempfile::tempdir().unwrap();
    let overlay = overlay_dir.path().join("overlay");
    write_overlay_file(
        &overlay,
        "usr/bin/raven-demo",
        b"#!/usr/bin/sh\necho hi\n",
        0o755,
    );
    write_overlay_file(&overlay, "etc/raven-demo.conf", b"x=1\n", 0o644);
    let mut app = App::new(false, DashboardTheme::default());
    app.select_image(fixture.image.clone());
    app.add_overlay(overlay);
    // The fixture directory owns the image and must outlive the app,
    // so leak its guard into a TempDir wrapper by keeping the path directory.
    let keep = tempfile::tempdir().unwrap();
    // Re-home the image into the returned directory so the fixture stays alive.
    let image = keep.path().join("ravenbsd-test.img");
    fs::copy(&fixture.image, &image).unwrap();
    if sidecars {
        let name = fixture.image.file_name().unwrap().to_str().unwrap();
        fs::copy(
            fixture.image.with_file_name(format!("{name}.sha256")),
            keep.path().join("ravenbsd-test.img.sha256"),
        )
        .unwrap();
        fs::copy(
            fixture.image.with_extension("manifest.json"),
            keep.path().join("ravenbsd-test.manifest.json"),
        )
        .unwrap();
    }
    app.select_image(image);
    complete_plan_request(&mut app);
    (keep, overlay_dir, app)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn save_dialog_shows_long_location_and_direct_flash_guidance() {
    let (image_dir, _overlay_dir, mut app) = app_with_plan(true);
    let root = image_dir.path().join("nested-path-".repeat(8));
    fs::create_dir(&root).unwrap();
    let dir = root.join("examples");
    fs::create_dir(&dir).unwrap();
    let saved = dir.join("ravenbsd-rpi4-0.1-release-custom.img");
    app.draft.output = Some(saved.clone());
    app.set_focus(ControlId::Save);
    app.on_key(key(KeyCode::Enter));
    let request = app.take_worker_request().unwrap();
    assert!(!request.flash);
    let result = raven_flash_core::run_deploy(
        &request,
        &std::sync::atomic::AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    app.finish_deploy(Ok(result));
    let mut startup = App::new(false, app.theme);
    startup.saved_copy = super::super::app::latest_copy(&root);
    let dashboard = render_app(&startup, 119, 48);
    assert!(dashboard.contains("ravenbsd-rpi4-0.1-release-custom.img"));
    assert!(dashboard.contains("/examples"));
    assert!(dashboard.contains("s: open latest saved copy"));
    let text = render_app(&app, 80, 24);
    assert!(text.contains("Done"));
    assert!(!text.contains("[ Done ]"));
    assert!(text.contains("No card was written"));
    assert!(text.contains("ravenbsd-rpi4-0.1-release-custom.img"));
    assert!(!text.contains("Remove the card"));
    assert_eq!(
        wrap_result(&[saved.display().to_string()], 70).concat(),
        saved.display().to_string()
    );
    app.on_key(key(KeyCode::Enter));
    complete_image_request(&mut app);
    let text = render_app(&app, 100, 34);
    assert!(text.contains("Customised"));
    assert!(text.contains("Flash as-is"));
    assert!(text.contains("Flash"));
    assert!(!text.contains("-custom-custom.img"));
    let compact = render_app(&app, 38, 20);
    assert!(compact.contains("-custom.img"));
    assert_eq!(app.image_info().unwrap().path, saved);
    assert!(app.take_worker_request().is_none());
}

#[test]
fn main_screen_uses_rtop_shell_title_rules_and_palette() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.set_devices(
        vec![
            Device::synthetic("sdc", "Generic", "MassStorageClass", 15_962_472_448, &[]),
            Device::synthetic("sdd", "SD", "Reader", 8 << 30, &["/media/user/CARD"]),
        ],
        None,
    );
    app.device_highlight = 1;
    let text = render_app(&app, 120, 40);
    assert!(text.contains("Raven Flash"));
    assert!(text.contains("Image"));
    assert!(text.contains("Destination"));
    assert!(text.contains("Media information"));
    assert!(!text.contains("Actions"));
    assert!(text.contains("Overlays"));
    assert!(!text.contains("Refresh"));
    assert!(text.contains("Verified"));
    assert!(text.contains("Generic Mass Storage Class"));
    assert!(text.contains("15.96 GB"));
    assert!(text.contains("/media/user/CARD"));
    assert!(text.contains("q quit"));
    assert!(text.contains("Tab focus"));
    // rtop rounded glamour shell and powerline title glyphs.
    assert!(text.contains("╭") || text.contains("─"));
    // Gradient slash rule from rtop.
    assert!(text.contains("/////"));
    // The default palette is the exact rtop indexed palette.
    let theme = DashboardTheme::default();
    assert_eq!(theme.surface, Color::Indexed(235));
    assert_eq!(theme.processing[2], Color::Indexed(92));
    assert_eq!(theme.quit_frame, [205, 99, 51, 99, 205].map(Color::Indexed));
}

#[test]
fn flash_dashboard_has_single_destination_action_and_disabled_reasons() {
    let no_source = App::new(false, DashboardTheme::default());
    let empty = render_app(&no_source, 80, 24);
    assert!(empty.contains("Insert an SD card"));
    assert!(empty.contains("drive.") || empty.contains("USB flash drive."));
    assert!(empty.contains("open a verified image first"));

    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    assert!(app.selected_device.is_none());

    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    let other = Device::synthetic("sdd", "SanDisk", "Ultra", 32 << 30, &[]);
    app.set_devices(vec![card.clone(), other.clone()], None);
    assert!(app.selected_device.is_none());
    for (width, height) in [(80, 24), (120, 40)] {
        let text = render_app(&app, width, height);
        assert!(text.contains("Destination"));
        assert!(text.contains("/dev/sdc"));
        assert!(text.contains("/dev/sdd"));
        assert!(text.contains("Flash") || text.contains("Flash to"));
        assert!(text.contains("Overlays"));
        assert!(!text.contains("["));
        assert!(!text.contains("Actions"));
        assert!(!text.contains("Refresh"));
        assert!(text.contains("Tab focus"));
        assert!(!text.contains("←→ tabs"));
    }

    app.set_focus(ControlId::DeviceList);
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.device_highlight, 1);
    assert!(app.selected_device.is_none(), "highlight never selects");
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.selected_device, Some(other.clone()));
    assert_eq!(app.focus(), ControlId::Flash);
    assert!(app.take_worker_request().is_none());
    let text = render_app(&app, 80, 24);
    assert!(text.contains("Writing will erase"));
    assert!(text.contains("Flash to /dev/sdd"));
    assert!(!text.contains("[ Flash"));
    app.on_key(key(KeyCode::Enter));
    assert!(app.modal.is_none());
    assert!(app.ready_for_single_action());
    assert!(app.take_worker_request().is_none());

    let tiny = Device::synthetic("sde", "Generic", "Reader", 1024, &[]);
    app.set_devices(vec![tiny.clone()], None);
    assert!(app.selected_device.is_none());
    app.set_focus(ControlId::DeviceList);
    app.on_key(key(KeyCode::Enter));
    let text = render_app(&app, 80, 24);
    assert!(text.contains("too small"));
    assert!(
        !app.actions()
            .iter()
            .find(|action| action.id == crate::tui::app::ActionId::Flash)
            .unwrap()
            .enabled
    );

    app.set_devices(vec![card.clone(), card], None);
    assert!(app.selected_device.is_none());
}

#[test]
fn split_dashboard_shows_flash_and_customise_panes_together() {
    let (image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.set_focus(ControlId::OverlayList);
    for (width, height) in [(80, 24), (120, 40)] {
        let text = render_app(&app, width, height);
        assert!(text.contains("Image"));
        assert!(text.contains("Destination"));
        assert!(text.contains("Overlays"));
        assert!(text.contains("Image filesystem"));
        assert!(text.contains("Inodes:"));
        assert!(text.contains("warnings"));
        assert!(text.contains("Output image"));
        assert!(text.contains("Save image"));
        assert!(!text.contains("[ Save image ]"));
        assert!(!text.contains("Changes //"));
        assert_eq!(text.lines().count(), usize::from(height));
    }
    let pending = std::fs::read(app.image_info().unwrap().path.as_path()).unwrap();
    app.on_key(key(KeyCode::Left));
    assert_eq!(app.focus(), ControlId::OverlayList);
    assert_eq!(app.draft.overlays.len(), 1);
    assert_eq!(
        std::fs::read(app.image_info().unwrap().path.as_path()).unwrap(),
        pending
    );
    let _ = image_dir;
}

#[test]
fn image_information_popup_shows_verification_details() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.on_key(key(KeyCode::Char('i')));
    assert!(matches!(app.modal, Some(Modal::ImageInfo { scroll: 0 })));
    let text = render_app(&app, 110, 34);
    assert!(text.contains("Image information"));
    assert!(text.contains("Declared architecture"));
    assert!(text.contains("Derived architecture"));
    assert!(text.contains("SHA-256"));
    assert!(text.contains("Checksum validation"));
    assert!(text.contains("Manifest consistency"));
    assert!(text.contains("GPT layout"));
    assert!(text.contains("Close"));
    app.on_key(key(KeyCode::Down));
    assert!(matches!(app.modal, Some(Modal::ImageInfo { scroll: 1 })));
    app.on_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
}

fn progress_app(total: u64, done: u64, stage: Stage) -> App {
    let mut app = App::new(false, DashboardTheme::default());
    app.screen = Screen::Progress;
    app.progress = Some(ProgressState {
        request: DeployRequest {
            image: PathBuf::from("ravenbsd-rpi4-0.1-release-custom.img"),
            overlays: Vec::new(),
            deletions: Vec::new(),
            output: None,
            flash: true,
            device: Some(Device::synthetic(
                "sdc",
                "Genesys Logic",
                "SD Reader",
                16 << 30,
                &[],
            )),
        },
        stage,
        done,
        total,
        message: "Writing image".into(),
        bytes_per_second: 18.4 * 1_048_576.0,
        eta_seconds: 9.0,
        cancel_requested: false,
        cancelled: false,
        started_at: std::time::Instant::now(),
        elapsed_seconds: 18.0,
    });
    app
}

#[test]
fn progress_meter_fills_gradient_by_synchronized_fraction() {
    let total = 1000;
    let mut previous_filled = 0usize;
    for (percent, done) in [(0, 0), (1, 10), (50, 500), (99, 990), (100, 1000)] {
        let app = progress_app(total, done, Stage::Writing);
        let text = render_app(&app, 90, 30);
        let meter_row = text
            .lines()
            .find(|line| line.contains('■') || line.contains('□'))
            .expect("meter row");
        let filled = meter_row.chars().filter(|ch| *ch == '■').count();
        let empty = meter_row.chars().filter(|ch| *ch == '□').count();
        assert!(filled >= previous_filled);
        assert!(filled + empty > 10);
        if percent == 0 {
            assert_eq!(filled, 0);
        } else if percent == 100 {
            assert_eq!(empty, 0);
        } else {
            assert!(filled > 0 && empty > 0, "percent {percent}");
        }
        assert!(text.contains(&format!("{percent:>3}%")));
        previous_filled = filled;
    }
    let app = progress_app(total, 500, Stage::Writing);
    let terminal = render_terminal(&app, 90, 30);
    let buffer = terminal.backend().buffer();
    let mut colors = Vec::new();
    for y in 0..30 {
        for x in 0..90 {
            if let Some(cell) = buffer.cell((x, y))
                && cell.symbol() == "■"
            {
                colors.push((y, x, cell.fg));
            }
        }
    }
    assert!(colors.len() > 5);
    let first = colors.first().unwrap().2;
    let last = colors.last().unwrap().2;
    assert_ne!(
        first, last,
        "fire gradient must progress across filled cells"
    );
    let mut reloaded = app;
    reloaded.theme.flame[0] = Color::Indexed(202);
    reloaded.theme.error[0] = Color::Indexed(88);
    let terminal = render_terminal(&reloaded, 90, 30);
    let buffer = terminal.backend().buffer();
    let mut changed = false;
    for (y, x, color) in &colors {
        if buffer.cell((*x, *y)).is_some_and(|cell| cell.fg != *color) {
            changed = true;
            break;
        }
    }
    assert!(changed, "theme reload must change meter colours");
}

#[test]
fn progress_omits_unused_overlay_and_hides_unknown_eta() {
    let mut app = progress_app(1000, 500, Stage::VerifyingImage);
    app.progress.as_mut().unwrap().bytes_per_second = 0.0;
    app.progress.as_mut().unwrap().eta_seconds = 0.0;
    let text = render_app(&app, 90, 30);
    assert!(text.contains("Verifying written data") || text.contains("Verifying image"));
    assert!(!text.contains("Applying overlay"));
    assert!(!text.contains("ETA"));
    app.progress.as_mut().unwrap().bytes_per_second = f64::NAN;
    let text = render_app(&app, 80, 24);
    assert!(!text.contains("NaN"));
    assert!(!text.contains("MiB/s"));
}

#[test]
fn progress_elapsed_time_advances_deterministically() {
    let mut app = progress_app(1000, 500, Stage::Writing);
    app.progress.as_mut().unwrap().started_at =
        std::time::Instant::now() - std::time::Duration::from_secs(3);
    app.progress.as_mut().unwrap().elapsed_seconds = 0.0;
    app.update_progress_clock();
    let elapsed = app.progress.as_ref().unwrap().elapsed_seconds;
    assert!(elapsed >= 3.0 && elapsed.is_finite());
    app.progress.as_mut().unwrap().started_at = std::time::Instant::now();
    app.update_progress_clock();
    assert_eq!(app.progress.as_ref().unwrap().elapsed_seconds, elapsed);
    for (w, h) in [(1, 1), (10, 4), (20, 8), (80, 24)] {
        let _ = render_app(&app, w, h);
    }
}

#[test]
fn contextual_help_sanitizes_controls_and_bounds_scrolling() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.set_devices(
        vec![Device::synthetic(
            "sdc",
            "Evil\u{1b}[31mVendor",
            "Model\nInjected",
            16 << 30,
            &[],
        )],
        None,
    );
    for (w, h) in [(80, 24), (120, 40), (20, 8), (10, 4)] {
        let text = render_app(&app, w, h);
        assert!(!text.contains('\u{1b}'));
        assert_eq!(text.lines().count(), usize::from(h));
    }
    let text = render_app(&app, 80, 24);
    assert!(text.contains("Tab focus"));
    assert!(text.contains("i details"));
    assert!(text.contains("F1 help"));
    assert!(!text.contains("r refresh"));

    app.on_key(key(KeyCode::F(1)));
    let help = render_app(&app, 80, 24);
    assert!(help.contains("Dashboard"));
    assert!(help.contains("Left pane"));
    assert!(help.contains("Right pane"));
    assert!(!help.contains("Actions list"));
    assert!(!help.contains("Refresh and unmount"));
    for _ in 0..30 {
        app.on_key(key(KeyCode::PageDown));
    }
    let help = render_app(&app, 80, 24);
    assert!(help.contains("observes the displayed Flash Enter directly"));
    assert!(!help.contains("Actions list"));
    assert!(!help.contains("Refresh and unmount"));
    app.on_key(key(KeyCode::Esc));
    app.on_key(key(KeyCode::F(1)));
    let help = render_app(&app, 80, 24);
    assert!(help.contains("Right pane: Overlays"));
    app.on_key(key(KeyCode::Esc));

    // Long errors scroll only within the bound of actual result content.
    app.set_focus(ControlId::Save);
    app.on_key(key(KeyCode::Enter));
    let long_error = format!("error {}", "detailed path ".repeat(80));
    app.finish_deploy(Err(long_error));
    for _ in 0..200 {
        app.on_key(key(KeyCode::PageDown));
    }
    assert!(app.result_scroll <= 200);
    let result = render_app(&app, 80, 24);
    assert!(result.contains("Deployment failed"));
    assert!(result.contains("Done"));
    assert!(!result.contains("[ Done ]"));
    app.on_key(key(KeyCode::Esc));
    assert_eq!(app.screen, Screen::Main);
}

#[test]
fn media_inspector_tabs_are_read_only_and_restore_focus() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    let mut card = Device::synthetic("sdc", "Genesys Logic", "SD Reader", 16 << 30, &[]);
    card.serial = "000000001234".into();
    card.partitions.push(raven_flash_core::DevicePartition {
        path: "/dev/sdc1".into(),
        start_lba: 8192,
        sectors: 4096,
        signature: "vfat".into(),
    });
    app.set_devices(vec![card], None);
    app.set_focus(ControlId::DeviceList);
    app.on_key(key(KeyCode::Char('i')));
    assert!(matches!(
        app.modal,
        Some(Modal::MediaInfo {
            tab: crate::tui::app::MediaTab::Overview,
            ..
        })
    ));
    let text = render_app(&app, 120, 40);
    assert!(text.contains("Media information"));
    assert!(text.contains("Overview"));
    assert!(text.contains("Partitions"));
    assert!(text.contains("Files"));
    assert!(text.contains("Genesys Logic"));
    assert!(text.contains("000000001234"));
    assert!(text.contains("Capacity"));
    app.on_key(key(KeyCode::Right));
    let text = render_app(&app, 120, 40);
    assert!(text.contains("/dev/sdc1"));
    assert!(text.contains("signature vfat"));
    app.on_key(key(KeyCode::Right));
    let text = render_app(&app, 120, 40);
    assert!(text.contains("read-only") || text.contains("Requesting bounded read-only"));
    assert!(text.contains("No automatic mount"));
    app.on_key(key(KeyCode::Left));
    app.on_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
    assert_eq!(app.focus(), ControlId::DeviceList);
    assert_eq!(app.device_highlight, 0);
}

#[test]
fn filesystem_and_changes_popups_stage_undo_filter_search_and_inspect() {
    let (image_dir, _overlay_dir, mut app) = app_with_plan(true);
    let source = app.image_info().unwrap().path.clone();
    let source_hash = app.image_info().unwrap().sha256.clone();
    app.set_focus(ControlId::OverlayList);
    app.on_key(key(KeyCode::Char('f')));
    assert!(matches!(app.modal, Some(Modal::Filesystem { .. })));
    for (w, h) in [(80, 24), (120, 40)] {
        let text = render_app(&app, w, h);
        assert!(text.contains("Image filesystem"));
        assert!(text.contains("/usr/bin/raven-demo"));
        assert!(text.contains("Added"));
        assert!(text.contains("Del Delete"));
    }
    app.on_key(key(KeyCode::Delete));
    complete_plan_request(&mut app);
    assert_eq!(app.draft.deletions.len(), 1);
    let text = render_app(&app, 100, 34);
    assert!(text.contains("entries marked for deletion") || text.contains("1 entries"));
    app.on_key(key(KeyCode::Char('u')));
    complete_plan_request(&mut app);
    assert!(app.draft.deletions.is_empty());
    app.on_key(key(KeyCode::Char('d')));
    assert_eq!(app.screen, Screen::Preview);

    for filter in ["All", "Added", "Modified", "Deleted", "Conflicts"] {
        let text = render_app(&app, 110, 34);
        assert!(text.contains(filter));
    }
    app.on_key(key(KeyCode::Right));
    let text = render_app(&app, 110, 34);
    assert!(text.contains("/usr/bin/raven-demo"));
    app.on_key(key(KeyCode::Char('/')));
    for ch in "raven-demo".chars() {
        app.on_key(key(KeyCode::Char(ch)));
    }
    let text = render_app(&app, 110, 34);
    assert!(text.contains("Search: raven-demo"));
    app.on_key(key(KeyCode::Enter));
    app.on_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::ChangeInspect { .. })));
    let text = render_app(&app, 110, 34);
    assert!(text.contains("Inspect /"));
    assert!(text.contains("raven-demo"));
    app.on_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
    assert_eq!(app.screen, Screen::Preview);
    app.on_key(key(KeyCode::Esc));
    assert_eq!(app.screen, Screen::Main);
    assert_eq!(app.image_info().unwrap().path, source);
    assert_eq!(app.image_info().unwrap().sha256, source_hash);
    let _ = image_dir;
}

#[test]
fn binary_change_inspection_is_bounded_and_sanitized() {
    let (image_dir, _overlay_dir, mut app) = app_with_plan(true);
    let overlay = tempfile::tempdir().unwrap();
    let root = overlay.path().join("binary-overlay");
    let binary = root.join("opt/binary.bin");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(&binary, b"\x00\x01\x02ELF-control\x07-data").unwrap();
    app.add_overlay(root);
    complete_plan_request(&mut app);
    // Rebase on Customise and open the changes popup.
    app.set_focus(ControlId::OverlayList);
    app.open_changes();
    app.on_key(key(KeyCode::Char('/')));
    for ch in "binary.bin".chars() {
        app.on_key(key(KeyCode::Char(ch)));
    }
    app.on_key(key(KeyCode::Enter));
    app.on_key(key(KeyCode::Enter));
    assert!(matches!(app.modal, Some(Modal::ChangeInspect { .. })));
    let text = render_app(&app, 110, 34);
    assert!(text.contains("Inspect /opt/binary.bin"));
    assert!(text.contains("SHA-256"));
    assert!(text.contains("Action"));
    assert!(!text.contains('\0'));
    assert!(!text.contains('\u{7}'));
    app.on_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
    app.on_key(key(KeyCode::Esc));
    let _ = image_dir;
}

#[test]
fn quit_modal_matches_rtop_yes_no_buttons() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.on_key(key(KeyCode::Char('q')));
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| render(frame, &app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let text = buffer_text(&terminal);
    assert!(text.contains("Are you sure you want to quit?"));
    assert!(text.contains("Yes"));
    assert!(text.contains("No"));
    // Default choice is No, rendered with the rtop selected button background
    // and underline modifier.
    let mut found_no = false;
    for y in 0..24 {
        for x in 0..80 {
            if let Some(cell) = buffer.cell((x, y))
                && cell.symbol() == "N"
                && cell.modifier.contains(Modifier::UNDERLINED)
                && buffer
                    .cell((x + 1, y))
                    .is_some_and(|c| c.symbol() == "o" && c.modifier.contains(Modifier::UNDERLINED))
            {
                assert_eq!(cell.bg, app.theme.button_selected_bg);
                found_no = true;
            }
        }
    }
    assert!(found_no, "No button must be styled as selected");
    // Toggle to Yes.
    app.on_key(key(KeyCode::Right));
    let _ = render_app(&app, 80, 24);
    assert_eq!(app.modal, Some(Modal::Quit { choice: YesNo::Yes }));
}

#[test]
fn browser_preview_progress_and_modals_render_required_content() {
    let (image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.set_devices(
        vec![Device::synthetic(
            "sdc",
            "Generic",
            "MassStorageClass",
            15_962_472_448,
            &[],
        )],
        None,
    );
    // Browser screen.
    app.open_browser(BrowserPurpose::Overlay);
    let text = render_app(&app, 100, 30);
    assert!(text.contains("Select overlay directory"));
    assert!(text.contains("Use this directory"));
    app.on_key(key(KeyCode::Esc));
    assert_eq!(app.screen, Screen::Main);

    // Preview screen.
    app.set_focus(ControlId::Preview);
    app.on_key(key(KeyCode::Enter));
    let text = render_app(&app, 110, 34);
    assert!(text.contains("Filesystem changes"));
    assert!(text.contains("/usr/bin/raven-demo"));
    assert!(text.contains("/etc/raven-demo.conf"));
    assert!(text.contains("All"));
    assert!(text.contains("Added"));
    assert!(text.contains("Modified"));
    assert!(text.contains("Deleted"));
    assert!(text.contains("Conflicts"));
    assert!(text.contains("Capacity"));
    assert!(text.contains("Target ELF architecture: aarch64"));
    app.on_key(key(KeyCode::Esc));

    // Flash activation is armed without a typed-path dialog.
    app.set_focus(ControlId::DeviceList);
    app.on_key(key(KeyCode::Enter));
    app.set_focus(ControlId::Flash);
    assert!(app.ready_for_single_action());
    let text = render_app(&app, 100, 32);
    assert!(text.contains("/dev/sdc"));
    assert!(text.contains("Writing will erase"));
    assert!(text.contains("/dev/sdc."));
    assert!(!text.contains("Type the exact device path"));
    assert!(app.arm_single_action().is_some());
    app.mark_flash_armed();
    assert!(app.activate_armed_flash());

    // Progress screen with checklist and meter.
    let _ = app.take_worker_request();
    app.apply_progress(raven_flash_core::PipelineProgress {
        stage: Stage::Writing,
        done: 512,
        total: 1024,
        message: "Writing image".into(),
        bytes_per_second: 2.0 * 1_048_576.0,
        eta_seconds: 3.0,
    });
    let text = render_app(&app, 110, 36);
    assert!(text.contains("Deploy"));
    assert!(text.contains("Preparing image"));
    assert!(text.contains("Verifying image"));
    assert!(text.contains("Writing"));
    assert!(text.contains("Full read-back verification"));
    assert!(text.contains("50%"));
    assert!(text.contains("MiB/s"));
    assert!(text.contains("ETA"));
    assert!(!text.contains("Applying overlay (not required)"));
    app.finish_deploy(Ok(DeployResult {
        image_path: PathBuf::from("/tmp/out.img"),
        composed: None,
        flashed: true,
        image_sha256: "b".repeat(64),
        image_size: 1024,
        overlay_operations: 2,
        verified_bytes: 0,
        writing_seconds: 0.0,
        flushing_seconds: 0.0,
        verification_seconds: 0.0,
        total_seconds: 0.0,
    }));
    let text = render_app(&app, 110, 36);
    assert!(text.contains("Image successfully written and verified"));
    assert!(text.contains("All writes flushed"));
    assert!(text.contains("You may safely remove the card."));
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.screen, Screen::Main);

    // Help and diagnostics use the same gradient modal style.
    app.on_key(key(KeyCode::F(1)));
    let text = render_app(&app, 100, 32);
    assert!(text.contains("Help"));
    assert!(text.contains("Tab / Shift-Tab"));
    assert!(text.contains("Close"));
    app.on_key(key(KeyCode::Esc));
    app.on_key(key(KeyCode::Char('v')));
    let text = render_app(&app, 110, 34);
    assert!(text.contains("Diagnostics"));
    assert!(text.contains("Structural integrity"));
    app.on_key(key(KeyCode::Esc));
    let _ = image_dir;
}

#[test]
fn ascii_mode_and_small_terminals_never_panic() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(false);
    app.ascii = true;
    for (width, height) in [(120, 40), (80, 24), (40, 12), (20, 8), (10, 4)] {
        let _ = render_app(&app, width, height);
    }
    app.on_key(key(KeyCode::Char('q')));
    let text = render_app(&app, 80, 24);
    assert!(text.contains("Are you sure you want to quit?"));
    let _ = render_app(&app, 30, 12);
    app.on_key(key(KeyCode::Esc));
}

#[test]
fn split_layout_buttons_and_theme_reload_preserve_state() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.set_devices(
        vec![Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[])],
        None,
    );
    app.set_focus(ControlId::DeviceList);
    app.on_key(key(KeyCode::Enter));
    app.set_focus(ControlId::Flash);
    app.preview_selected = 2;
    app.preview_scroll = 4;

    for (width, height) in [(80, 24), (120, 40)] {
        let text = render_app(&app, width, height);
        assert_eq!(text.lines().count(), usize::from(height));
        assert!(text.contains("Image"));
        assert!(text.contains("Destination"));
        assert!(text.contains("Overlays"));
        assert!(text.contains("Image filesystem"));
        assert!(text.contains("Output image"));
        assert!(text.contains("Tab focus"));
        assert!(!text.contains("←→ tabs"));
        assert!(!text.contains("[ Flash"));
        assert!(!text.contains("[ Browse ]"));
        let terminal = render_terminal(&app, width, height);
        let selected = label_cell_style(&terminal, "Flash to /dev/sdc");
        assert_eq!(
            selected.bg,
            Some(app.theme.button_selected_bg),
            "focused Flash uses rtop marmalade button"
        );
        assert!(
            selected
                .add_modifier
                .contains(ratatui::style::Modifier::UNDERLINED)
        );
        let save = label_cell_style(&terminal, "Save image");
        assert_eq!(save.bg, Some(app.theme.button_unselected_bg));
        let header = label_cell_style(&terminal, "Device");
        assert_eq!(header.fg, Some(app.theme.success[2]));
        assert!(header.add_modifier.contains(ratatui::style::Modifier::BOLD));
    }

    // Tab moves focus across the split panes and changes button selection.
    let before = label_cell_style(&render_terminal(&app, 80, 24), "Save image");
    app.set_focus(ControlId::AddOverlay);
    assert_eq!(app.focus(), ControlId::AddOverlay);
    let after = label_cell_style(&render_terminal(&app, 80, 24), "Add");
    assert_eq!(after.bg, Some(app.theme.button_selected_bg));
    assert_ne!(after.bg, before.bg);

    let state = (
        app.focus(),
        app.selected_device.clone(),
        app.preview_scroll,
        app.preview_selected,
    );
    app.theme.fg = ratatui::style::Color::Indexed(201);
    let reloaded = render_app(&app, 80, 24);
    assert!(reloaded.contains("Destination"));
    assert_eq!(
        (
            app.focus(),
            app.selected_device.clone(),
            app.preview_scroll,
            app.preview_selected,
        ),
        state
    );
}

#[test]
fn narrow_resizes_never_underflow_or_overflow_frame() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.ascii = true;
    for (width, height) in [
        (1, 1),
        (4, 2),
        (10, 4),
        (18, 6),
        (20, 8),
        (40, 12),
        (80, 24),
        (120, 40),
    ] {
        let text = render_app(&app, width, height);
        assert_eq!(text.lines().count(), usize::from(height));
        for line in text.lines() {
            assert!(line.chars().count() <= usize::from(width));
        }
    }
}

#[test]
fn error_modal_remains_render_visible_until_dismissed() {
    let (_image_dir, _overlay_dir, app) = app_with_plan(true);
    let mut app = app;
    // Drive into progress without a live worker by using the public state.
    app.set_focus(ControlId::Save);
    app.on_key(key(KeyCode::Enter));
    app.finish_deploy(Err("simulated flash failure".into()));
    let text = render_app(&app, 100, 30);
    assert!(text.contains("Deployment failed"));
    assert!(text.contains("simulated flash failure"));
    app.on_key(key(KeyCode::Char('x')));
    let text = render_app(&app, 100, 30);
    assert!(text.contains("simulated flash failure"));
    app.on_key(key(KeyCode::Esc));
    assert_eq!(app.screen, Screen::Main);
}

#[test]
fn media_inspector_files_tab_renders_backend_listing_and_preview() {
    use raven_flash_core::{
        CancelToken, MediaBackend, MediaDetailRequest, MediaDetailResponse, MediaKind,
        MediaSnapshot, PartitionSnapshot, SimulatedBackend,
    };

    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    let size = fs::metadata(&fixture.image).unwrap().len();
    let mut snapshot =
        MediaSnapshot::synthetic("sdc", "Fixture", "Reader", size, MediaKind::UsbCardReader);
    snapshot.partition_table = Some("GPT".into());
    snapshot.capacity_bytes = Some(size);
    let mut boot = PartitionSnapshot::new("/dev/sdc1", Some(1), 2048, 2048, 512).unwrap();
    boot.filesystem = Some("vfat".into());
    boot.label = Some("BOOT".into());
    let root_sectors = fixture.root_bytes / 512;
    let mut root = PartitionSnapshot::new("/dev/sdc2", Some(2), 4096, root_sectors, 512).unwrap();
    root.filesystem = Some("ufs".into());
    root.label = Some("ROOT".into());
    snapshot.partitions = vec![boot, root];

    let mut backend = SimulatedBackend::new();
    backend.insert(snapshot).unwrap();
    backend.attach_fixture("/dev/sdc", &fixture.image).unwrap();
    let current = backend
        .inventory()
        .unwrap()
        .media
        .into_iter()
        .next()
        .unwrap();
    let mut app = App::new(false, DashboardTheme::default());
    app.apply_media_snapshots(vec![current.clone()], None);
    app.set_focus(ControlId::DeviceList);
    app.on_key(key(KeyCode::Char('i')));
    let overview = app
        .media_info_lines(crate::tui::app::MediaTab::Overview)
        .join("\n");
    assert!(overview.contains("Fixture"));
    assert!(overview.contains("ROOT"));
    assert!(overview.contains("ufs"));
    assert!(overview.contains("Sector size        512 bytes"));
    app.on_key(key(KeyCode::Right));
    app.on_key(key(KeyCode::Right));
    let (generation, target, request) = app.take_media_detail_request().unwrap();
    assert_eq!(
        request,
        MediaDetailRequest::ListFiles {
            partition_index: 2,
            path: "/".into(),
            max_entries: None,
        }
    );
    let response = backend
        .details(&target, request, &CancelToken::new())
        .unwrap();
    app.apply_media_detail(generation, &target.path, Ok(response));
    let text = render_app(&app, 120, 40);
    assert!(text.contains("Filesystem         ufs"));
    assert!(text.contains("Path               /"));
    assert!(text.contains("etc"));
    assert!(text.contains("usr"));
    assert!(text.contains("Enter open"));
    let listing = match app.media_detail.as_ref().unwrap().as_ref().unwrap() {
        MediaDetailResponse::Files(listing) => listing,
        _ => panic!("expected directory listing"),
    };
    let etc = listing
        .entries
        .iter()
        .position(|entry| entry.name == "etc")
        .unwrap();
    for _ in 0..etc {
        app.on_key(key(KeyCode::Down));
    }
    app.on_key(key(KeyCode::Enter));
    let (generation, target, request) = app.take_media_detail_request().unwrap();
    assert_eq!(
        request,
        MediaDetailRequest::ListFiles {
            partition_index: 2,
            path: "/etc".into(),
            max_entries: None,
        }
    );
    let response = backend
        .details(&target, request, &CancelToken::new())
        .unwrap();
    app.apply_media_detail(generation, &target.path, Ok(response));
    let text = render_app(&app, 120, 40);
    assert!(text.contains("os-release"));
    let listing = match app.media_detail.as_ref().unwrap().as_ref().unwrap() {
        MediaDetailResponse::Files(listing) => listing,
        _ => panic!("expected /etc listing"),
    };
    let os_release = listing
        .entries
        .iter()
        .position(|entry| entry.name == "os-release")
        .unwrap();
    for _ in 0..os_release {
        app.on_key(key(KeyCode::Down));
    }
    app.on_key(key(KeyCode::Enter));
    let (generation, target, request) = app.take_media_detail_request().unwrap();
    assert_eq!(
        request,
        MediaDetailRequest::PreviewFile {
            partition_index: 2,
            path: "/etc/os-release".into(),
            max_bytes: None,
        }
    );
    let response = backend
        .details(&target, request, &CancelToken::new())
        .unwrap();
    app.apply_media_detail(generation, &target.path, Ok(response));
    let text = render_app(&app, 120, 40);
    assert!(text.contains("File               /etc/os-release"));
    assert!(text.contains("NAME=\"RavenBSD\""));
    assert!(text.contains("Backspace returns to the file listing."));

    // Backspace returns explicitly to the current directory listing.
    app.on_key(key(KeyCode::Backspace));
    let (generation, target, request) = app.take_media_detail_request().unwrap();
    assert_eq!(
        request,
        MediaDetailRequest::ListFiles {
            partition_index: 2,
            path: "/etc".into(),
            max_entries: None,
        }
    );
    let response = backend
        .details(&target, request, &CancelToken::new())
        .unwrap();
    app.apply_media_detail(generation, &target.path, Ok(response));
    assert!(render_app(&app, 120, 40).contains("os-release"));

    // Switching partition is explicit and bounded to the snapshot partition list.
    app.on_key(key(KeyCode::Char('[')));
    let (generation, target, request) = app.take_media_detail_request().unwrap();
    assert_eq!(
        request,
        MediaDetailRequest::ListFiles {
            partition_index: 1,
            path: "/".into(),
            max_entries: None,
        }
    );
    let response = backend.details(&target, request, &CancelToken::new());
    app.apply_media_detail(generation, &target.path, response);
    let text = render_app(&app, 120, 40);
    assert!(text.contains("Preview unavailable:"), "{text}");
    assert!(text.contains("No mount, write or repeated authorization"));

    // Closing restores focus and preserves the highlighted destination.
    app.on_key(key(KeyCode::Esc));
    assert!(app.modal.is_none());
    assert_eq!(app.focus(), ControlId::DeviceList);
    assert_eq!(app.device_highlight, 0);
    assert!(app.media_detail.is_none());
    // Only read-only inventory/details calls happened: no mount, prepare, transfer or release.
    assert!(
        backend
            .calls()
            .iter()
            .all(|call| call.path() != Some("/dev/sdc")
                || matches!(call, raven_flash_core::BackendCall::Details { .. })
                || matches!(call, raven_flash_core::BackendCall::Inventory))
    );
}

#[test]
fn split_sections_and_actions_share_alignment_columns() {
    let (_image_dir, _overlay_dir, mut app) = app_with_plan(true);
    app.set_devices(
        vec![Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[])],
        None,
    );
    app.set_focus(ControlId::DeviceList);
    app.on_key(key(KeyCode::Enter));
    let terminal = render_terminal(&app, 120, 40);
    let buffer = terminal.backend().buffer();
    let row_text = |y: u16| -> String {
        let mut line = String::new();
        for x in buffer.area.left()..buffer.area.right() {
            line.push_str(buffer.cell((x, y)).map_or(" ", |cell| cell.symbol()));
        }
        line
    };
    let column_of = |needle: &str, row: &str| -> usize {
        let cell_cols: Vec<(usize, usize)> = row
            .char_indices()
            .scan(0usize, |col, (byte, ch)| {
                let start = *col;
                *col += ch.width().unwrap_or(1);
                Some((byte, start))
            })
            .collect();
        let byte = row.find(needle).expect("needle present");
        cell_cols
            .into_iter()
            .find(|(offset, _)| *offset == byte)
            .map(|(_, col)| col)
            .unwrap()
    };
    let find_row = |needle: &str| -> u16 {
        (buffer.area.top().saturating_add(1)..buffer.area.bottom())
            .find(|y| row_text(*y).contains(needle))
            .expect("row present")
    };

    // Section titles align with their first content row on both panes.
    for (title, content) in [
        ("Image //", "ravenbsd-test.img"),
        ("Destination ", "Device "),
        ("Media information //", "Type"),
        ("Overlays ", "Directory"),
        ("Image filesystem //", "2 additions"),
        ("Output image //", "ravenbsd-test-custom.img"),
    ] {
        let title_row = row_text(find_row(title));
        let content_row = row_text(find_row(content));
        assert_eq!(
            column_of(title, &title_row),
            column_of(content, &content_row),
            "misaligned section {title:?} / {content:?}"
        );
    }

    // Focused and unfocused action buttons use the same rtop style and end
    // at the right content edge of their respective panes.
    let flash_row = row_text(find_row("Flash to /dev/sdc"));
    let save_row = row_text(find_row("Save image"));
    let flash_col = column_of("Flash to /dev/sdc", &flash_row) as u16;
    let save_col = column_of("Save image", &save_row) as u16;
    let button_right = |row_y: u16, label_col: u16, label: &str| -> u16 {
        let label_end = label_col + label.width() as u16;
        let mut right = label_end;
        while right < buffer.area.right()
            && buffer
                .cell((right, row_y))
                .is_some_and(|cell| cell.bg != app.theme.surface)
        {
            right += 1;
        }
        right
    };
    let left_action_y = find_row("Flash to /dev/sdc");
    let right_action_y = find_row("Save image");
    let left_end = button_right(left_action_y, flash_col, "Flash to /dev/sdc");
    let right_end = button_right(right_action_y, save_col, "Save image");
    assert!(
        buffer
            .cell((left_end, left_action_y))
            .is_some_and(|cell| cell.symbol() != " " || cell.bg == app.theme.surface),
        "flash action must align to the content gutter"
    );
    assert!(
        buffer
            .cell((right_end, right_action_y))
            .is_some_and(|cell| cell.symbol() != " " || cell.bg == app.theme.surface),
        "save action must align to the content gutter"
    );
    for (label, y, col, end) in [
        ("Flash to /dev/sdc", left_action_y, flash_col, left_end),
        ("Save image", right_action_y, save_col, right_end),
    ] {
        for x in col..end {
            let cell = buffer.cell((x, y)).unwrap();
            assert_ne!(
                cell.bg, app.theme.surface,
                "{label} at x={x} must have solid button background"
            );
        }
    }
}

#[test]
fn overlay_reorder_uses_light_and_bright_rows_and_compact_hint() {
    let (_image_dir, overlay_dir, mut app) = app_with_plan(true);
    let second = overlay_dir.path().join("second-overlay");
    write_overlay_file(&second, "etc/second.conf", b"second\n", 0o644);
    app.add_overlay(second);
    complete_plan_request(&mut app);
    app.set_focus(ControlId::OverlayList);
    app.draft.plan.as_mut().unwrap().warnings = vec![
        "/etc/raven-demo.conf: overridden by later overlay".into(),
        "second warning".into(),
    ];

    let render = |app: &App| render_terminal(app, 120, 40);
    let row_style = |terminal: &Terminal<TestBackend>, needle: &str| -> ratatui::style::Style {
        let buffer = terminal.backend().buffer();
        for y in buffer.area.top().saturating_add(1)..buffer.area.bottom() {
            let mut row = String::new();
            let mut columns = Vec::new();
            for x in buffer.area.left()..buffer.area.right() {
                if let Some(cell) = buffer.cell((x, y)) {
                    columns.push((row.len(), x));
                    row.push_str(cell.symbol());
                }
            }
            if let Some(byte) = row.find(needle)
                && let Some((_, x)) = columns.into_iter().find(|(offset, _)| *offset == byte)
                && let Some(cell) = buffer.cell((x, y))
            {
                return cell.style();
            }
        }
        panic!("overlay row style not found");
    };

    let light = row_style(&render(&app), "second-overlay");
    assert_eq!(light.bg, Some(app.theme.selected));
    let normal = render_app(&app, 120, 40);
    assert!(normal.contains("Add"));
    assert!(normal.contains("Preview"));
    assert!(!normal.contains("Esc confirm"));
    // Compact directory name is separated from the Changes column.
    let overlay_line = normal
        .lines()
        .find(|line| line.contains("second-overlay"))
        .expect("compact overlay row");
    assert!(
        overlay_line.contains(".../second-overlay"),
        "{overlay_line}"
    );
    assert!(!overlay_line.contains("second-overlay1"), "{overlay_line}");
    // All warnings are shown and the summary is not pushed to the bottom.
    assert!(normal.contains("Warning: /etc/raven-demo.conf: overridden by later"));
    assert!(normal.contains("second warning"));
    let warning_y = normal
        .lines()
        .position(|line| line.contains("overridden by later"))
        .unwrap();
    let output_y = normal
        .lines()
        .position(|line| line.contains("Output image"))
        .unwrap();
    assert!(warning_y < output_y);
    let overlay_section_y = normal
        .lines()
        .position(|line| line.contains("Overlays 2 directories"))
        .unwrap();
    assert!(
        output_y - overlay_section_y <= 16,
        "unnecessary overlay reserve"
    );

    // Enter switches the selected row to the bright reorder highlight and
    // replaces the button bar with the compact movement hint.
    app.on_key(key(KeyCode::Enter));
    assert!(app.overlay_moving);
    let bright_terminal = render(&app);
    let bright = row_style(&bright_terminal, "second-overlay");
    assert_eq!(bright.bg, Some(app.theme.button_selected_bg));
    assert_eq!(bright.fg, Some(app.theme.button_fg));
    assert!(bright.add_modifier.contains(ratatui::style::Modifier::BOLD));
    let moving = buffer_text(&bright_terminal);
    assert!(moving.contains("Esc confirm") || moving.contains("Esc accept"));
    assert!(moving.contains("Del delete"));
    assert!(!moving.contains("Add\n") && !moving.contains("Preview\n"));

    app.on_key(key(KeyCode::Up));
    assert_eq!(
        app.draft.overlays[0],
        overlay_dir.path().join("second-overlay")
    );
    complete_plan_request(&mut app);
    app.on_key(key(KeyCode::Esc));
    assert!(!app.overlay_moving);
    let after = render_app(&app, 120, 40);
    assert!(after.contains("Add"));
    assert!(after.contains("Preview"));
    assert!(!after.contains("Esc confirm"));
    assert!(!after.contains("Esc accept"));
}
