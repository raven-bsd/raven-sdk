// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use raven_flash_core::Stage;
use raven_sdk_e2e::{Fixture, build_image, write_official_sidecars, write_overlay_file};
use std::fs;
use std::sync::atomic::Ordering;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn key_ctrl(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

fn press(app: &mut App, code: KeyCode) {
    app.on_key(key(code));
}

fn press_ctrl(app: &mut App, code: KeyCode) {
    app.on_key(key_ctrl(code));
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.on_key(key(KeyCode::Char(ch)));
    }
}

fn base_app() -> App {
    App::new(false, DashboardTheme::default())
}

#[test]
fn passive_discovery_is_automatic_without_manual_refresh() {
    let mut app = base_app();
    assert_eq!(app.take_discovery_request(), Some((0, false)));
    let fixture = workspace(183, false);
    app.select_image(fixture.fixture.image.clone());
    assert!(
        app.take_discovery_request().is_none(),
        "opening an image must not request device access"
    );
    press(&mut app, KeyCode::Char('r'));
    assert!(
        app.take_discovery_request().is_none(),
        "manual dashboard refresh shortcut was removed"
    );
    assert!(app.take_worker_request().is_none());
}

#[test]
fn automatic_inventory_updates_preserve_only_matching_explicit_selection() {
    let mut app = base_app();
    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    let other = Device::synthetic("sdd", "SanDisk", "Ultra", 32 << 30, &[]);
    app.set_devices(vec![card.clone()], None);
    assert!(app.selected_device.is_none());
    assert_eq!(app.focus(), ControlId::BrowseImage);
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.selected_device, Some(card.clone()));
    assert_eq!(app.focus(), ControlId::DeviceList);

    // Reordering keeps identity, and background updates never move focus.
    app.set_focus(ControlId::OverlayList);
    app.set_devices(vec![other.clone(), card.clone()], None);
    assert_eq!(app.selected_device, Some(card.clone()));
    assert_eq!(app.device_highlight, 1);
    assert_eq!(app.focus(), ControlId::OverlayList);

    app.set_devices(vec![other.clone()], None);
    assert!(app.selected_device.is_none());
    app.set_devices(vec![card.clone()], None);
    assert!(
        app.selected_device.is_none(),
        "removal does not re-arm consent"
    );
    let mut replacement = card.clone();
    replacement.disk_seq += 1;
    app.set_devices(vec![replacement], None);
    assert!(app.selected_device.is_none());
    app.set_devices(vec![card.clone(), card], None);
    assert!(
        app.selected_device.is_none(),
        "duplicate identity is ambiguous"
    );
}

struct Workspace {
    fixture: Fixture,
    overlay_one: PathBuf,
    overlay_two: PathBuf,
    _dirs: Vec<tempfile::TempDir>,
}

fn workspace(machine: u16, sidecars: bool) -> Workspace {
    let fixture = build_image(8 * 1024 * 1024, machine, |host| {
        write_overlay_file(host, "etc/one.conf", b"base\n", 0o644);
    });
    if sidecars {
        write_official_sidecars(&fixture);
    }
    let one = tempfile::tempdir().unwrap();
    let overlay_one = one.path().join("overlay-one");
    write_overlay_file(&overlay_one, "etc/one.conf", b"one\n", 0o644);
    write_overlay_file(&overlay_one, "usr/bin/tool", b"#!/usr/bin/sh\n", 0o755);
    let two = tempfile::tempdir().unwrap();
    let overlay_two = two.path().join("overlay-two");
    write_overlay_file(&overlay_two, "etc/two.conf", b"two\n", 0o644);
    write_overlay_file(&overlay_two, "etc/one.conf", b"two wins\n", 0o644);
    Workspace {
        fixture,
        overlay_one,
        overlay_two,
        _dirs: vec![one, two],
    }
}

fn activate_action(app: &mut App, id: ActionId) {
    let control = id.control().expect("focusable action");
    app.set_focus(control);
    press(app, KeyCode::Enter);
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

fn ready_app(sidecars: bool) -> (Workspace, App) {
    let workspace = workspace(183, sidecars);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    app.add_overlay(workspace.overlay_one.clone());
    complete_plan_request(&mut app);
    (workspace, app)
}

#[test]
fn browser_navigates_opened_directory_and_selects_image() {
    let workspace = workspace(183, false);
    let browse = tempfile::tempdir().unwrap();
    let image_dir = browse.path().join("images");
    fs::create_dir_all(&image_dir).unwrap();
    fs::copy(&workspace.fixture.image, image_dir.join("pick.img")).unwrap();
    let nested = image_dir.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("hidden-entry.img"), b"not enumerated").unwrap();

    let mut app = base_app();
    app.open_browser(BrowserPurpose::Image);
    assert_eq!(app.screen, Screen::Browser);
    press(&mut app, KeyCode::Char('p'));
    press_ctrl(&mut app, KeyCode::Char('u'));
    type_text(&mut app, &image_dir.to_string_lossy());
    press(&mut app, KeyCode::Enter);
    let browser = app.browser_state().unwrap();
    let names: Vec<&str> = browser
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert!(names.contains(&"pick.img"));
    assert!(names.contains(&"nested/"));
    // Only the opened directory was enumerated, never recursively.
    assert!(!names.iter().any(|name| name.contains("hidden-entry")));
    let pick_index = browser
        .entries
        .iter()
        .position(|entry| entry.name == "pick.img")
        .unwrap();
    for _ in 0..pick_index {
        press(&mut app, KeyCode::Down);
    }
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Main);
    assert!(app.image_verification_pending());
    complete_image_request(&mut app);
    assert!(!app.image_verification_pending());
    assert!(app.loaded_image.is_some());
    assert!(app.image_error.is_none());
    assert!(app.draft.overlays.is_empty());
    assert_eq!(
        app.actions()
            .iter()
            .filter(|a| a.id == ActionId::Save)
            .count(),
        1
    );
    assert!(
        !app.actions()
            .iter()
            .find(|action| action.id == ActionId::Save)
            .unwrap()
            .enabled
    );
}

#[test]
fn browser_direct_path_and_errors_do_not_change_selection() {
    let workspace = workspace(183, false);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    app.open_browser(BrowserPurpose::Overlay);
    press(&mut app, KeyCode::Char('p'));
    press_ctrl(&mut app, KeyCode::Char('u'));
    type_text(&mut app, "/definitely/not/a/real/path");
    press(&mut app, KeyCode::Enter);
    assert!(app.browser_state().unwrap().error.is_some());
    press(&mut app, KeyCode::Esc);
    assert!(app.browser_state().unwrap().path_input.is_none());
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.screen, Screen::Main);

    app.open_browser(BrowserPurpose::Overlay);
    press(&mut app, KeyCode::Char('p'));
    press_ctrl(&mut app, KeyCode::Char('u'));
    type_text(&mut app, &workspace.overlay_one.to_string_lossy());
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Main);
    assert_eq!(app.draft.overlays, vec![workspace.overlay_one.clone()]);
}

#[test]
fn overlay_add_reorder_remove_and_preview_transitions() {
    let (workspace, mut app) = ready_app(false);
    app.add_overlay(workspace.overlay_two.clone());
    complete_plan_request(&mut app);
    assert_eq!(app.draft.overlays.len(), 2);
    let plan = app.draft.plan.as_ref().unwrap();
    let conflict = plan
        .changes
        .iter()
        .find(|change| change.path == "/etc/one.conf")
        .unwrap();
    assert_eq!(conflict.kind, raven_overlay::ChangeKind::Replaced);
    assert_eq!(conflict.overlay_index, Some(2));

    // Up/Down lightly navigates; Enter arms bright reorder; Up swaps; Esc accepts.
    app.set_focus(ControlId::OverlayList);
    assert_eq!(app.draft.selected_overlay, 1);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.draft.selected_overlay, 0);
    assert!(!app.overlay_moving);
    press(&mut app, KeyCode::Down);
    assert_eq!(app.draft.selected_overlay, 1);
    press(&mut app, KeyCode::Enter);
    assert!(app.overlay_moving);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.draft.overlays[0], workspace.overlay_two);
    assert_eq!(app.draft.selected_overlay, 0);
    assert!(app.overlay_moving);
    complete_plan_request(&mut app);
    press(&mut app, KeyCode::Esc);
    assert!(!app.overlay_moving);
    assert_eq!(app.draft.selected_overlay, 0);
    assert!(app.notice.as_deref().unwrap().contains("accepted"));

    activate_action(&mut app, ActionId::Preview);
    assert_eq!(app.screen, Screen::Preview);
    let count = app.draft.plan.as_ref().unwrap().changes.len();
    press(&mut app, KeyCode::Down);
    assert!(app.preview_selected <= count.saturating_sub(1));
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.screen, Screen::Main);

    app.set_focus(ControlId::OverlayList);
    press(&mut app, KeyCode::Delete);
    assert_eq!(app.draft.overlays, vec![workspace.overlay_one.clone()]);
    assert_eq!(app.draft.selected_overlay, 0);
    complete_plan_request(&mut app);
    assert!(app.draft.plan.is_some());

    // Removing the final overlay clears the plan.
    app.set_focus(ControlId::OverlayList);
    press(&mut app, KeyCode::Delete);
    assert!(app.draft.overlays.is_empty());
    assert!(app.draft.plan.is_none());
    assert!(
        !app.actions()
            .iter()
            .find(|action| action.id == ActionId::Preview)
            .unwrap()
            .enabled
    );
}

#[test]
fn preview_shows_conflicting_and_invalid_entries_as_blocking() {
    let workspace = workspace(183, false);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    let bad = tempfile::tempdir().unwrap();
    let bad_root = bad.path().join("bad");
    write_overlay_file(&bad_root, "usr", b"file where dir exists\n", 0o644);
    app.add_overlay(bad_root.clone());
    complete_plan_request(&mut app);
    let plan = app.draft.plan.as_ref().unwrap();
    assert!(plan.has_blocking_issues());
    assert!(plan.changes.iter().any(
        |change| change.path == "/usr" && change.kind == raven_overlay::ChangeKind::Conflicting
    ));
    let save = app
        .actions()
        .into_iter()
        .find(|action| action.id == ActionId::Save)
        .unwrap();
    assert!(!save.enabled);
    activate_action(&mut app, ActionId::Preview);
    assert_eq!(app.screen, Screen::Preview);
    press(&mut app, KeyCode::Esc);
}

#[test]
fn quit_modal_defaults_to_no_and_requires_confirmation() {
    let mut app = base_app();
    press(&mut app, KeyCode::Char('q'));
    assert_eq!(app.modal, Some(Modal::Quit { choice: YesNo::No }));
    press(&mut app, KeyCode::Enter);
    assert!(app.modal.is_none());
    assert!(!app.should_quit);
    press(&mut app, KeyCode::Char('q'));
    press(&mut app, KeyCode::Esc);
    assert!(app.modal.is_none());
    assert!(!app.should_quit);
    press(&mut app, KeyCode::Char('q'));
    press(&mut app, KeyCode::Right);
    assert_eq!(app.modal, Some(Modal::Quit { choice: YesNo::Yes }));
    press(&mut app, KeyCode::Enter);
    assert!(app.should_quit);
}

#[test]
fn passive_discovery_never_prompts_and_refresh_uses_a_fresh_probe() {
    let previous = std::collections::BTreeMap::from([("same".into(), "verified".into())]);
    let probe = super::super::probe_token;
    let no_prompt = || -> anyhow::Result<String> { panic!("passive authorization") };
    assert_eq!(
        probe(&previous, None, "same", false, no_prompt).unwrap(),
        "verified"
    );
    assert!(probe(&previous, None, "replacement", false, no_prompt).is_err());
    let prepared = ("same".into(), "post-unmount".into());
    assert_eq!(
        probe(&previous, Some(&prepared), "same", true, no_prompt).unwrap(),
        "post-unmount"
    );
    assert!(probe(&previous, Some(&prepared), "replacement", true, no_prompt).is_err());
    assert_eq!(
        super::super::probe_token(&previous, None, "same", true, || Ok("fresh".into())).unwrap(),
        "fresh"
    );
}

#[test]
fn failed_session_cannot_retry_on_repeated_enter() {
    let (_workspace, mut app) = ready_app(true);
    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    app.set_devices(vec![card.clone()], None);
    app.selected_device = Some(card);
    activate_action(&mut app, ActionId::Flash);
    app.card_session_failed("exclusive access unavailable".into());
    assert!(matches!(
        app.modal,
        Some(Modal::Result { success: false, .. })
    ));
    for _ in 0..10 {
        press(&mut app, KeyCode::Enter);
    }
    assert!(app.modal.is_none());
    assert!(app.devices.is_empty());
    assert!(app.selected_device.is_none());
    assert!(app.take_worker_request().is_none());
}

#[test]
fn single_action_activation_binds_displayed_destination_and_image() {
    let fixture = workspace(183, true);
    let mut app = base_app();
    app.select_image(fixture.fixture.image.clone());
    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    app.set_devices(vec![card.clone()], None);
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.focus(), ControlId::Flash);
    assert!(app.ready_for_single_action());
    assert_eq!(app.arm_single_action().unwrap().path, "/dev/sdc");
    assert!(app.take_worker_request().is_none());
    // Changing the displayed media identity invalidates the intent before activation.
    let mut changed = card.clone();
    changed.disk_seq += 1;
    app.set_devices(vec![changed.clone()], None);
    assert!(!app.activate_armed_flash());
    assert!(app.take_worker_request().is_none());
    app.selected_device = Some(changed.clone());
    app.set_focus(ControlId::Flash);
    app.arm_single_action().unwrap();
    assert!(app.activate_armed_flash());
    let request = app.take_worker_request().unwrap();
    assert!(request.flash);
    assert_eq!(request.device.unwrap().path, "/dev/sdc");
    assert!(app.progress.is_some());
}

#[test]
fn device_selection_is_explicit_and_confirmation_requires_exact_path() {
    let workspace = workspace(183, true);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    let devices = vec![
        Device::synthetic("sdc", "Generic", "MassStorageClass", 15_962_472_448, &[]),
        Device::synthetic(
            "sdd",
            "Generic",
            "SD Reader",
            8 << 30,
            &["/media/user/CARD"],
        ),
    ];
    app.set_devices(devices.clone(), None);
    assert_eq!(
        app.selected_device, None,
        "no automatically selected device"
    );
    assert!(
        !app.actions()
            .iter()
            .find(|action| action.id == ActionId::Flash)
            .unwrap()
            .enabled
    );

    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.selected_device, Some(devices[0].clone()));
    assert_eq!(app.focus(), ControlId::Flash);
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Down);
    assert_eq!(app.device_highlight, 1);
    assert_eq!(app.selected_device, Some(devices[0].clone()));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.selected_device, Some(devices[1].clone()));
    assert_eq!(app.focus(), ControlId::Flash);

    // A refresh clears the prior selection (identity/topology may have changed).
    let refreshed = vec![
        Device::synthetic("sdc", "Generic", "MassStorageClass", 16 << 30, &[]),
        Device::synthetic("sdd", "Generic", "SD Reader", 8 << 30, &[]),
    ];
    app.set_devices(refreshed.clone(), None);
    assert_eq!(app.selected_device, None);
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.selected_device, Some(refreshed[0].clone()));

    // A fresh activation binds the displayed snapshot; no typed path dialog exists.
    activate_action(&mut app, ActionId::Flash);
    assert!(app.modal.is_none());
    assert!(app.arm_single_action().is_some());
    assert!(app.pending_worker.is_none());
    app.cancel_armed_flash();
    assert!(app.pending_flash_intent.is_none());
    assert!(app.single_action_suppressed);
    press(&mut app, KeyCode::Esc);
    assert!(app.pending_worker.is_none());
    assert_eq!(app.selected_device, Some(refreshed[0].clone()));

    activate_action(&mut app, ActionId::Flash);
    assert!(app.arm_single_action().is_some());
    assert!(app.activate_armed_flash());
    assert_eq!(app.screen, Screen::Progress);
    let request = app.take_worker_request().expect("worker request");
    assert!(request.flash);
    assert_eq!(request.device.unwrap().path, "/dev/sdc");
}

#[test]
fn saved_copy_can_be_opened_without_reapplying_the_overlay_or_selecting_a_card() {
    let (_workspace, mut app) = ready_app(true);
    assert_eq!(app.take_discovery_request(), Some((0, false)));
    let original = app.image_info().unwrap().path.clone();
    activate_action(&mut app, ActionId::Save);
    let request = app.take_worker_request().unwrap();
    assert!(!request.flash);
    let saved = request.output.clone().unwrap();
    let result =
        raven_flash_core::run_deploy(&request, &AtomicBool::new(false), &mut |_| {}).unwrap();
    let mut restarted = base_app();
    restarted.saved_copy = latest_copy(saved.parent().unwrap());
    assert_eq!(restarted.actions()[0].id, ActionId::OpenSaved);
    press(&mut restarted, KeyCode::Char('s'));
    complete_image_request(&mut restarted);
    assert!(restarted.direct_custom());
    assert_eq!(restarted.image_info().unwrap().path, saved);
    assert!(restarted.selected_device.is_none());
    assert!(restarted.take_worker_request().is_none());
    app.finish_deploy(Ok(result));
    let lines = app.last_result.as_ref().unwrap();
    assert!(lines.contains(saved.to_str().unwrap()));
    assert!(lines.contains("No card was written"));
    assert!(!lines.contains("Remove the card"));
    assert_eq!(app.image_info().unwrap().path, saved);
    assert!(app.direct_custom());
    assert_eq!(app.focus(), ControlId::DeviceList);
    assert_eq!(app.selected_device, None);
    assert!(app.draft.overlays.is_empty() && app.draft.plan.is_none());
    assert!(app.draft.output.is_none());
    assert!(!saved.to_string_lossy().contains("-custom-custom.img"));
    assert!(app.take_worker_request().is_none());
    assert!(app.take_discovery_request().is_none());
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.image_info().unwrap().path, saved);
    assert!(app.draft.overlays.is_empty());
    assert_ne!(saved, original);
    app.open_browser(BrowserPurpose::Image);
    let row = app
        .browser_state()
        .unwrap()
        .entries
        .iter()
        .find(|row| row.path == saved)
        .unwrap();
    assert_eq!(row.detail, "Customised");
    press(&mut app, KeyCode::Esc);
    app.set_devices(
        vec![Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[])],
        None,
    );
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.focus(), ControlId::Flash);
    assert!(app.ready_for_single_action());
    assert_eq!(app.arm_single_action().unwrap().path, "/dev/sdc");
    assert!(app.take_worker_request().is_none());
    assert!(app.modal.is_none());
}

struct PtyBackend {
    device: Device,
    scenario: String,
    armed: Arc<std::sync::atomic::AtomicUsize>,
    transferred: Arc<std::sync::atomic::AtomicUsize>,
}

struct PtySession {
    scenario: String,
    transferred: Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::linux_backend::FrontendBackend for PtyBackend {
    fn reconcile(
        &mut self,
        _minimum: u64,
        _prepare: bool,
        _selected: Option<(String, u64)>,
        _authorize: &mut dyn FnMut(&str, &str, bool) -> anyhow::Result<String>,
    ) -> anyhow::Result<(Vec<Device>, Option<String>)> {
        Ok((vec![self.device.clone()], None))
    }

    fn arm_activation(
        &mut self,
        device: &Device,
        _minimum: u64,
        _authorize: &mut dyn FnMut(&str, &str, bool) -> anyhow::Result<String>,
        _handoff: &mut dyn FnMut(
            &str,
            &str,
        ) -> anyhow::Result<
            Option<Box<dyn crate::device_session::ArmedSession>>,
        >,
    ) -> anyhow::Result<Option<crate::linux_backend::ArmedActivation>> {
        self.armed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.scenario == "auth-refusal" {
            anyhow::bail!("authorization refused in fixture");
        }
        Ok(Some(crate::linux_backend::ArmedActivation {
            device: device.clone(),
            session: Box::new(PtySession {
                scenario: self.scenario.clone(),
                transferred: self.transferred.clone(),
            }),
        }))
    }

    fn media_details(
        &mut self,
        _snapshot: &raven_flash_core::MediaSnapshot,
        _request: raven_flash_core::MediaDetailRequest,
        _cancel: &raven_flash_core::CancelToken,
    ) -> Result<raven_flash_core::MediaDetailResponse, raven_flash_core::MediaError> {
        Err(raven_flash_core::MediaError::Unsupported(
            "media preview not used in PTY flow fixture".into(),
        ))
    }
}

impl crate::device_session::ArmedSession for PtySession {
    fn send_ready(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn wait_activation(&mut self) -> anyhow::Result<crate::device_session::ActivationOutcome> {
        if self.scenario == "helper-disconnect" {
            anyhow::bail!("simulated helper disconnect");
        }
        use crate::device_session::{ActivationObserver, ActivationOutcome, TerminalObserver};
        let mut observer = TerminalObserver;
        observer.flush_pending()?;
        let key = observer.read_key()?;
        Ok(match key.code {
            KeyCode::Enter => ActivationOutcome::Activated,
            KeyCode::Esc => ActivationOutcome::Cancelled,
            _ => ActivationOutcome::Key(key),
        })
    }

    fn transfer(
        &mut self,
        device: &Device,
        image: &raven_flash_core::FlashImage,
        _cancel: &AtomicBool,
        report: &mut dyn FnMut(raven_flash_core::FlashProgress),
    ) -> anyhow::Result<()> {
        assert_eq!(device.path, "/dev/testcard");
        assert!(!image.bytes.is_empty());
        self.transferred
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.scenario == "transfer-fail" {
            anyhow::bail!("simulated helper disconnect during verification");
        }
        let total = image.bytes.len() as u64;
        for stage in [
            raven_flash_core::FlashStage::Writing,
            raven_flash_core::FlashStage::Flushing,
            raven_flash_core::FlashStage::ReadingBack,
            raven_flash_core::FlashStage::Complete,
        ] {
            report(raven_flash_core::FlashProgress {
                stage,
                done: total,
                total,
                bytes_per_second: 4.0 * 1_048_576.0,
                eta_seconds: 0.0,
                message: None,
            });
        }
        Ok(())
    }
}

#[test]
fn terminal_survives_helper_exit() {
    use super::super::{TerminalModes, run_loop_with_backend};
    use rustix::termios::{tcgetattr, tcsetattr};
    use std::io;
    use std::sync::atomic::AtomicUsize;

    if std::env::var_os("RAVEN_TEST_PTY_CHILD").is_none() {
        let output = std::process::Command::new("python3")
            .args(["-c", include_str!("terminal_ut.py")])
            .arg(std::env::current_exe().unwrap())
            .arg("tui::app::tests::terminal_survives_helper_exit")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let scenario = std::env::var("RAVEN_TEST_PTY_SCENARIO").unwrap_or_else(|_| "happy".into());
    let workspace = workspace(183, true);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    let armed = Arc::new(AtomicUsize::new(0));
    let transferred = Arc::new(AtomicUsize::new(0));
    let mut backend = PtyBackend {
        device: Device::synthetic("testcard", "Simulated", "Reader", 16 << 30, &[]),
        scenario: scenario.clone(),
        armed: armed.clone(),
        transferred: transferred.clone(),
    };
    let shell = tcgetattr(io::stdin()).unwrap();
    let mut terminal = ratatui::try_init().unwrap();
    let modes = TerminalModes {
        shell,
        dashboard: tcgetattr(io::stdin()).unwrap(),
    };
    let result = run_loop_with_backend(&mut terminal, &mut app, &modes, &mut backend);
    let _ = tcsetattr(
        io::stdin(),
        rustix::termios::OptionalActions::Now,
        &modes.shell,
    );
    ratatui::restore();
    result.unwrap();
    assert_eq!(armed.load(Ordering::SeqCst), 1, "scenario {scenario}");
    if scenario == "happy" || scenario == "transfer-fail" {
        assert_eq!(transferred.load(Ordering::SeqCst), 1, "scenario {scenario}");
    } else {
        assert_eq!(transferred.load(Ordering::SeqCst), 0, "scenario {scenario}");
    }
    assert!(app.should_quit);
    if scenario == "happy" {
        let last = app.last_result.as_deref().unwrap_or_default();
        assert!(last.contains("Destination: /dev/testcard"), "{last}");
        assert!(last.contains("All writes flushed"), "{last}");
    }
    if scenario == "transfer-fail" {
        let last = app.last_result.as_deref().unwrap_or_default();
        assert!(
            last.contains("simulated helper disconnect during verification"),
            "{last}"
        );
    }
}

#[test]
fn retain_only_the_same_explicit_destination_across_image_selection() {
    let fixture = workspace(183, true);
    let mut app = base_app();
    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    let other = Device::synthetic("sdd", "Generic", "Reader", 16 << 30, &[]);
    app.set_devices(vec![card.clone()], None);
    assert!(app.selected_device.is_none());
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    app.select_image(fixture.fixture.image.clone());
    app.set_devices(vec![other, card.clone()], None);
    assert_eq!(app.selected_device, Some(card.clone()));
    assert_eq!(app.device_highlight, 1);
    let mut replacement = card.clone();
    replacement.disk_seq += 1;
    app.set_devices(vec![replacement], None);
    assert!(app.selected_device.is_none());
    app.set_devices(vec![card.clone()], None);
    app.selected_device = Some(card.clone());
    app.set_devices(vec![card.clone(), card], None);
    assert!(app.selected_device.is_none());
}

#[test]
fn changed_copy_does_not_discard_the_editing_session() {
    let (_workspace, mut app) = ready_app(true);
    let original = app.image_info().unwrap().path.clone();
    app.saved_copy = Some((original.clone(), "changed".into()));
    press(&mut app, KeyCode::Char('s'));
    complete_image_request(&mut app);
    assert_eq!(app.draft.overlays.len(), 1);
    assert_eq!(app.image_info().unwrap().path, original);
    assert!(app.notice.unwrap().contains("Cannot use saved copy"));
}

#[test]
fn progress_tracks_stages_cancellation_and_persistent_results() {
    let (workspace, mut app) = ready_app(true);
    let output = workspace
        .fixture
        .image
        .parent()
        .unwrap()
        .join("progress.img");
    app.draft.output = Some(output.clone());
    activate_action(&mut app, ActionId::Save);
    assert_eq!(app.screen, Screen::Progress);
    let request = app.take_worker_request().expect("worker request");
    assert_eq!(request.output, Some(output.clone()));
    assert!(!request.flash);

    app.apply_progress(PipelineProgress {
        stage: Stage::ApplyingOverlay,
        done: 5,
        total: 10,
        message: "Applying overlay".into(),
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });
    assert_eq!(app.progress.as_ref().unwrap().stage, Stage::ApplyingOverlay);
    press(&mut app, KeyCode::Esc);
    assert!(app.progress.as_ref().unwrap().cancel_requested);
    assert!(app.cancel_flag.as_ref().unwrap().load(Ordering::Relaxed));

    // Once writing begins, cancellation is refused.
    let (_writing_workspace, mut writing_app) = ready_app(true);
    activate_action(&mut writing_app, ActionId::Save);
    writing_app.apply_progress(PipelineProgress {
        stage: Stage::Writing,
        done: 100,
        total: 1000,
        message: "Writing".into(),
        bytes_per_second: 1024.0,
        eta_seconds: 1.0,
    });
    press(&mut writing_app, KeyCode::Esc);
    assert!(!writing_app.progress.as_ref().unwrap().cancel_requested);
    assert!(writing_app.notice.as_deref().unwrap().contains("not safe"));

    let save_request = writing_app.take_worker_request().unwrap();
    let result =
        raven_flash_core::run_deploy(&save_request, &AtomicBool::new(false), &mut |_| {}).unwrap();
    writing_app.finish_deploy(Ok(result));
    let Some(result_state) = writing_app.result.clone() else {
        panic!("result screen");
    };
    assert!(result_state.success);
    assert_eq!(result_state.title, "Image saved");
    assert!(!result_state.safe_removal);
    assert_eq!(writing_app.screen, Screen::Result);
    // Arbitrary keys must not dismiss completion.
    press(&mut writing_app, KeyCode::Char('x'));
    assert!(writing_app.result.is_some());
    press(&mut writing_app, KeyCode::Enter);
    assert!(writing_app.result.is_none());
    assert_eq!(writing_app.screen, Screen::Main);
    assert!(writing_app.progress.is_none());

    let (_, mut failed) = ready_app(true);
    activate_action(&mut failed, ActionId::Save);
    failed.finish_deploy(Err("disk exploded".into()));
    let Some(result_state) = failed.result.clone() else {
        panic!("failure result screen");
    };
    assert!(!result_state.success);
    assert!(result_state.lines.join("\n").contains("disk exploded"));
    press(&mut failed, KeyCode::Char('x'));
    assert!(failed.result.is_some());
    press(&mut failed, KeyCode::Esc);
    assert!(failed.result.is_none());
    assert_eq!(failed.screen, Screen::Main);

    let (_, mut cancelled) = ready_app(true);
    activate_action(&mut cancelled, ActionId::Save);
    cancelled.finish_deploy(Err("cancelled".into()));
    let Some(result_state) = cancelled.result.clone() else {
        panic!("cancel result screen");
    };
    assert_eq!(result_state.title, "Cancelled");
    assert!(!result_state.safe_removal);
}

#[test]
fn selection_errors_are_visible_and_cleared_by_valid_selection() {
    let workspace = workspace(183, false);
    let mut app = base_app();
    app.select_image(PathBuf::from("/no/such/image.img"));
    assert!(app.loaded_image.is_none());
    assert!(
        app.image_error
            .as_deref()
            .unwrap()
            .contains("/no/such/image.img")
    );
    app.select_image(workspace.fixture.image.clone());
    assert!(app.loaded_image.is_some());
    assert!(app.image_error.is_none());
    // Overlay paths that are files or symlinks are refused with a visible notice.
    let file = tempfile::tempdir().unwrap();
    let path = file.path().join("not-a-dir");
    fs::write(&path, b"x").unwrap();
    app.add_overlay(path);
    assert!(app.draft.overlays.is_empty());
    assert!(app.notice.as_deref().unwrap().contains("not a directory"));
}

#[test]
fn help_and_diagnostics_modals_scroll_and_close() {
    let (_, mut app) = ready_app(false);
    press(&mut app, KeyCode::F(1));
    assert!(matches!(app.modal, Some(Modal::Help { scroll: 0 })));
    press(&mut app, KeyCode::Down);
    assert!(matches!(app.modal, Some(Modal::Help { scroll: 1 })));
    press(&mut app, KeyCode::Esc);
    assert!(app.modal.is_none());
    press(&mut app, KeyCode::Char('v'));
    assert!(matches!(app.modal, Some(Modal::Diagnostics { scroll: 0 })));
    let lines = app.diagnostics_lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("Structural integrity"))
    );
    assert!(lines.iter().any(|line| line.contains("Overlay")));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Esc);
    assert!(app.modal.is_none());
}

#[test]
fn output_location_can_be_edited_or_cleared() {
    let (workspace, mut app) = ready_app(false);
    activate_action(&mut app, ActionId::EditOutput);
    assert_eq!(app.screen, Screen::Browser);
    assert_eq!(app.browser_state().unwrap().purpose, BrowserPurpose::Output);
    press(&mut app, KeyCode::Char('p'));
    press_ctrl(&mut app, KeyCode::Char('u'));
    type_text(
        &mut app,
        &workspace
            .fixture
            .image
            .parent()
            .unwrap()
            .join("edited.img")
            .to_string_lossy(),
    );
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Main);
    assert!(app.draft.output.as_ref().unwrap().ends_with("edited.img"));
    activate_action(&mut app, ActionId::EditOutput);
    press(&mut app, KeyCode::Char('p'));
    press_ctrl(&mut app, KeyCode::Char('u'));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Main);
    assert!(app.draft.output.is_none());
    assert!(
        !app.actions()
            .iter()
            .find(|action| action.id == ActionId::Save)
            .unwrap()
            .enabled
    );
}

#[test]
fn split_focus_cycles_both_panes_without_tab_switching() {
    let mut app = base_app();
    assert_eq!(app.focus(), ControlId::BrowseImage);

    press(&mut app, KeyCode::Tab);
    assert_eq!(app.focus(), ControlId::DeviceList);
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.focus(), ControlId::Flash);
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.focus(), ControlId::OverlayList);
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.focus(), ControlId::AddOverlay);

    app.set_focus(ControlId::Flash);
    press(&mut app, KeyCode::Right);
    assert_eq!(
        app.focus(),
        ControlId::Flash,
        "Right no longer switches panes"
    );
    press(&mut app, KeyCode::Left);
    assert_eq!(
        app.focus(),
        ControlId::Flash,
        "Left no longer switches panes"
    );
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.focus(), ControlId::OverlayList);
    press(&mut app, KeyCode::BackTab);
    assert_eq!(app.focus(), ControlId::Flash);
    press(&mut app, KeyCode::BackTab);
    assert_eq!(app.focus(), ControlId::DeviceList);

    // The browser popup owns Left/Right and Tab until it closes.
    app.set_focus(ControlId::Output);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Browser);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.focus(), ControlId::Output);
    assert_eq!(app.screen, Screen::Browser);
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.screen, Screen::Main);
}

#[test]
fn popup_closing_keys_do_not_leak_into_underlying_controls() {
    let workspace = workspace(183, true);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    app.set_devices(
        vec![Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[])],
        None,
    );
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    app.set_focus(ControlId::Flash);
    let _ = app.take_worker_request();
    let _ = app.take_discovery_request();

    press(&mut app, KeyCode::F(1));
    assert!(matches!(app.modal, Some(Modal::Help { .. })));
    press(&mut app, KeyCode::Esc);
    assert!(app.modal.is_none());
    assert_eq!(app.screen, Screen::Main);
    assert!(app.progress.is_none());
    assert!(app.take_worker_request().is_none());

    press(&mut app, KeyCode::F(1));
    assert!(matches!(app.modal, Some(Modal::Help { .. })));
    press(&mut app, KeyCode::Enter);
    assert!(app.modal.is_none());
    assert_eq!(app.screen, Screen::Main);
    assert!(app.take_worker_request().is_none());

    press(&mut app, KeyCode::Char('q'));
    press(&mut app, KeyCode::Enter);
    assert!(app.modal.is_none());
    assert!(!app.should_quit);
    assert!(app.take_worker_request().is_none());
}

#[test]
fn repeat_and_release_never_authorize_a_card_write() {
    let workspace = workspace(183, true);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    app.set_devices(
        vec![Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[])],
        None,
    );
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    app.set_focus(ControlId::Flash);

    let mut repeat = key(KeyCode::Enter);
    repeat.kind = KeyEventKind::Repeat;
    app.on_key(repeat);
    assert!(app.modal.is_none());
    assert!(app.take_worker_request().is_none());
    let mut release = key(KeyCode::Enter);
    release.kind = KeyEventKind::Release;
    app.on_key(release);
    assert!(app.modal.is_none());
    assert!(app.take_worker_request().is_none());

    press(&mut app, KeyCode::Enter);
    assert!(app.modal.is_none());
    assert!(app.pending_flash_intent.is_none());
    assert!(app.take_worker_request().is_none());
    assert_eq!(app.screen, Screen::Main);
    // One fresh helper-observed activation creates exactly one request.
    assert!(app.arm_single_action().is_some());
    assert!(app.activate_armed_flash());
    assert!(app.take_worker_request().is_some());
    assert!(!app.activate_armed_flash(), "activation is single-use");
    assert!(app.take_worker_request().is_none());
}

#[test]
fn image_verification_is_generation_bound_and_disables_deployment() {
    let workspace_a = workspace(183, true);
    let workspace_b = workspace(184, true);
    let mut app = base_app();
    app.select_image(workspace_b.fixture.image.clone());
    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    app.set_devices(vec![card.clone()], None);
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.selected_device, Some(card.clone()));
    assert!(
        app.actions()
            .iter()
            .find(|action| action.id == ActionId::Flash)
            .unwrap()
            .enabled
    );

    app.request_image(workspace_a.fixture.image.clone());
    let request_a = app.take_image_request().expect("A request");
    assert!(app.image_verification_pending());
    let flash = app
        .actions()
        .into_iter()
        .find(|action| action.id == ActionId::Flash)
        .unwrap();
    assert!(!flash.enabled);
    assert!(flash.hint.contains("verification in progress"));

    app.request_image(workspace_b.fixture.image.clone());
    let request_b = app.take_image_request().expect("B request");
    let opened_a = raven_image::open_image(&request_a.path).unwrap();
    app.apply_image_result(request_a, Ok(opened_a));
    assert_eq!(
        app.image_info().unwrap().path,
        workspace_b.fixture.image,
        "slow A must not overwrite newer B"
    );
    assert!(app.image_verification_pending());

    let opened_b = raven_image::open_image(&request_b.path).unwrap();
    app.apply_image_result(request_b, Ok(opened_b));
    assert!(!app.image_verification_pending());
    assert_eq!(app.image_info().unwrap().path, workspace_b.fixture.image);
    assert_eq!(
        app.selected_device,
        Some(card),
        "matching destination is retained"
    );

    app.request_image(workspace_a.fixture.image.clone());
    let cancelled = app.take_image_request().unwrap();
    let previous = app.image_info().unwrap().path.clone();
    app.cancel_image_verification();
    assert!(!app.image_verification_pending());
    let opened_a = raven_image::open_image(&cancelled.path).unwrap();
    app.apply_image_result(cancelled, Ok(opened_a));
    assert_eq!(app.image_info().unwrap().path, previous);
}

#[test]
fn unverified_images_expose_details_without_enabling_deployment() {
    let workspace = workspace(183, true);
    let dir = tempfile::tempdir().unwrap();
    let tampered = dir.path().join("ravenbsd-official.img");
    fs::copy(&workspace.fixture.image, &tampered).unwrap();
    fs::write(
        tampered.with_file_name("ravenbsd-official.img.sha256"),
        format!("{}  ravenbsd-official.img\n", "0".repeat(64)),
    )
    .unwrap();
    fs::copy(
        workspace.fixture.image.with_extension("manifest.json"),
        tampered.with_extension("manifest.json"),
    )
    .unwrap();
    let mut app = base_app();
    let _ = app.take_discovery_request();
    app.select_image(tampered.clone());
    assert!(app.image_info().is_some());
    assert!(!app.image_info().unwrap().verification.deployable());
    assert!(!app.direct_custom());
    app.set_devices(
        vec![Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[])],
        None,
    );
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert!(
        !app.actions()
            .iter()
            .find(|action| action.id == ActionId::Flash)
            .unwrap()
            .enabled
    );
    let lines = app.image_details_lines().join("\n");
    assert!(lines.contains("Classification"));
    assert!(lines.contains("SHA-256"));
    assert!(lines.contains("Checksum validation"));
    assert!(lines.contains("Manifest consistency"));
    assert!(lines.contains("Declared architecture"));
    assert!(lines.contains("Derived architecture"));
    assert!(lines.contains("GPT layout"));
    assert!(lines.contains("Image profile"));
    assert!(lines.contains("Deployment blocker"));
    assert!(app.take_worker_request().is_none());
    assert!(app.take_discovery_request().is_none());
}

#[test]
fn stale_plan_results_cannot_reenable_save() {
    let workspace = workspace(183, true);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    app.add_overlay(workspace.overlay_one.clone());
    let request_one = app.take_plan_request().expect("first plan request");
    app.add_overlay(workspace.overlay_two.clone());
    let request_two = app.take_plan_request().expect("second plan request");
    assert!(app.plan_recalculation_pending());
    let stale = raven_overlay::plan_image_with_deletions(
        &request_one.base,
        &request_one.overlays,
        &request_one.deletions,
    )
    .unwrap();
    app.apply_plan_result(request_one, Ok(stale));
    assert!(app.plan_recalculation_pending());
    assert!(app.draft.plan.is_none());
    let save = app
        .actions()
        .into_iter()
        .find(|action| action.id == ActionId::Save)
        .unwrap();
    assert!(!save.enabled);
    assert!(save.hint.contains("recalculation in progress"));

    let current = raven_overlay::plan_image_with_deletions(
        &request_two.base,
        &request_two.overlays,
        &request_two.deletions,
    )
    .unwrap();
    app.apply_plan_result(request_two, Ok(current));
    assert!(!app.plan_recalculation_pending());
    assert!(app.draft.plan.is_some());
    assert!(
        app.actions()
            .iter()
            .find(|action| action.id == ActionId::Save)
            .unwrap()
            .enabled
    );
}

#[test]
fn default_output_names_never_collide_or_double_custom() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("demo.img");
    fs::write(&source, b"x").unwrap();
    let first = default_output_for(&source).unwrap();
    assert_eq!(first.file_name().unwrap(), "demo-custom.img");
    assert_eq!(first, dir.path().join("demo-custom.img"));
    fs::write(dir.path().join("demo-custom.img.sha256"), b"occupied").unwrap();
    let second = default_output_for(&source).unwrap();
    assert_eq!(second.file_name().unwrap(), "demo-custom-2.img");
    fs::write(dir.path().join("demo-custom-2.manifest.json"), b"occupied").unwrap();
    let third = default_output_for(&source).unwrap();
    assert_eq!(third.file_name().unwrap(), "demo-custom-3.img");

    let existing_custom = dir.path().join("demo-custom.img");
    let fresh_dir = tempfile::tempdir().unwrap();
    let custom_source = fresh_dir.path().join("demo-custom.img");
    fs::write(&custom_source, b"x").unwrap();
    assert_eq!(
        default_output_for(&custom_source)
            .unwrap()
            .file_name()
            .unwrap(),
        "demo-custom-2.img"
    );
    let numbered_source = fresh_dir.path().join("demo-custom-2.img");
    fs::write(&numbered_source, b"x").unwrap();
    assert_eq!(
        default_output_for(&numbered_source)
            .unwrap()
            .file_name()
            .unwrap(),
        "demo-custom-3.img"
    );
    let _ = existing_custom;
}

#[test]
fn failed_published_copy_verification_preserves_editing_state() {
    let (workspace, mut app) = ready_app(true);
    let original = app.image_info().unwrap().path.clone();
    activate_action(&mut app, ActionId::Save);
    let request = app.take_worker_request().unwrap();
    let mut result =
        raven_flash_core::run_deploy(&request, &AtomicBool::new(false), &mut |_| {}).unwrap();
    result.image_sha256 = "0".repeat(64);
    app.finish_deploy(Ok(result));
    let Some(result_state) = app.result.clone() else {
        panic!("verification failure result screen");
    };
    assert!(!result_state.success);
    assert!(result_state.title.contains("verification failed"));
    assert!(
        result_state
            .lines
            .join("\n")
            .contains("No incomplete output")
    );
    assert!(!result_state.safe_removal);
    assert_eq!(app.image_info().unwrap().path, original);
    assert_eq!(app.draft.overlays.len(), 1);
    assert!(app.draft.output.is_some());
    assert_eq!(workspace.fixture.image, original);
    assert!(app.saved_copy.is_none());
}

#[test]
fn dedicated_result_screen_flash_another_and_safe_removal_rules() {
    let workspace = workspace(183, true);
    let mut app = base_app();
    let _ = app.take_discovery_request();
    app.select_image(workspace.fixture.image.clone());
    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    app.set_devices(vec![card.clone()], None);
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    app.set_focus(ControlId::Flash);
    let result = DeployResult {
        image_path: workspace.fixture.image.clone(),
        composed: None,
        flashed: true,
        image_sha256: "a".repeat(64),
        image_size: 1024,
        overlay_operations: 0,
        verified_bytes: 0,
        writing_seconds: 0.0,
        flushing_seconds: 0.0,
        verification_seconds: 0.0,
        total_seconds: 0.0,
    };
    app.begin_deploy(DeployRequest {
        image: workspace.fixture.image.clone(),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: true,
        device: Some(card.clone()),
    });
    let _ = app.take_worker_request();
    app.progress.as_mut().unwrap().elapsed_seconds = 42.0;
    app.finish_deploy(Ok(result));
    let state = app.result.clone().unwrap();
    assert!(state.success && state.safe_removal && state.flashed);
    assert_eq!(state.bytes, 1024);
    assert_eq!(state.sha256, "a".repeat(64));
    assert_eq!(app.screen, Screen::Result);
    assert!(app.selected_device.is_none());
    assert!(app.devices.is_empty());
    assert_eq!(app.result_choice, ResultChoice::Done);
    assert!(app.take_worker_request().is_none());

    press(&mut app, KeyCode::Left);
    assert_eq!(app.result_choice, ResultChoice::FlashAnother);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Main);
    assert_eq!(app.focus(), ControlId::DeviceList);
    assert!(app.selected_device.is_none());
    assert_eq!(
        app.image_info().unwrap().path,
        workspace.fixture.image,
        "Flash another keeps the verified image"
    );
    assert!(app.take_worker_request().is_none());
    app.set_devices(vec![card.clone(), card.clone()], None);
    assert!(app.selected_device.is_none(), "fresh selection is required");

    // A second result defaults to Done; q quits directly from the result screen.
    app.begin_deploy(DeployRequest {
        image: workspace.fixture.image.clone(),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: true,
        device: Some(card.clone()),
    });
    let _ = app.take_worker_request();
    app.finish_deploy(Ok(DeployResult {
        image_path: workspace.fixture.image.clone(),
        composed: None,
        flashed: true,
        image_sha256: "a".repeat(64),
        image_size: 1024,
        overlay_operations: 0,
        verified_bytes: 0,
        writing_seconds: 0.0,
        flushing_seconds: 0.0,
        verification_seconds: 0.0,
        total_seconds: 0.0,
    }));
    assert_eq!(app.result_choice, ResultChoice::Done);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Main);

    app.begin_deploy(DeployRequest {
        image: workspace.fixture.image.clone(),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: true,
        device: Some(card.clone()),
    });
    let _ = app.take_worker_request();
    app.finish_deploy(Ok(DeployResult {
        image_path: workspace.fixture.image.clone(),
        composed: None,
        flashed: true,
        image_sha256: "a".repeat(64),
        image_size: 1024,
        overlay_operations: 0,
        verified_bytes: 0,
        writing_seconds: 0.0,
        flushing_seconds: 0.0,
        verification_seconds: 0.0,
        total_seconds: 0.0,
    }));
    press(&mut app, KeyCode::Char('q'));
    assert!(app.should_quit);

    // Failed and cancelled physical operations never show safe removal.
    let mut failed = base_app();
    let _ = failed.take_discovery_request();
    failed.begin_deploy(DeployRequest {
        image: workspace.fixture.image.clone(),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: true,
        device: Some(card.clone()),
    });
    let _ = failed.take_worker_request();
    failed.finish_deploy(Err("write failed".into()));
    assert!(!failed.result.as_ref().unwrap().safe_removal);
    assert!(
        failed
            .result
            .as_ref()
            .unwrap()
            .lines
            .join("\n")
            .contains("incomplete")
    );
    let mut cancelled = base_app();
    let _ = cancelled.take_discovery_request();
    cancelled.begin_deploy(DeployRequest {
        image: workspace.fixture.image.clone(),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: true,
        device: Some(card),
    });
    let _ = cancelled.take_worker_request();
    cancelled.finish_deploy(Err("cancelled before write".into()));
    let state = cancelled.result.as_ref().unwrap();
    assert!(!state.safe_removal);
    assert!(state.lines.join("\n").contains("was not modified"));
}

#[test]
fn result_records_measured_stage_durations_and_verified_bytes() {
    let workspace = workspace(183, true);
    let mut app = base_app();
    let _ = app.take_discovery_request();
    app.select_image(workspace.fixture.image.clone());
    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    app.begin_deploy(DeployRequest {
        image: workspace.fixture.image.clone(),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: true,
        device: Some(card),
    });
    let _ = app.take_worker_request();
    app.finish_deploy(Ok(DeployResult {
        image_path: workspace.fixture.image.clone(),
        composed: None,
        flashed: true,
        image_sha256: "c".repeat(64),
        image_size: 2_097_152,
        overlay_operations: 0,
        verified_bytes: 2_097_152,
        writing_seconds: 2.0,
        flushing_seconds: 0.25,
        verification_seconds: 4.0,
        total_seconds: 6.25,
    }));
    let result = app.result.as_ref().unwrap();
    assert_eq!(result.verified_bytes, 2_097_152);
    assert!((result.writing_seconds - 2.0).abs() < f64::EPSILON);
    assert!((result.verification_seconds - 4.0).abs() < f64::EPSILON);
    assert!((result.total_seconds - 6.25).abs() < f64::EPSILON);
    assert!((result.writing_seconds / 2.0) > 0.0);
    assert!(result.bytes_per_second.is_finite());
}

#[test]
fn staged_deletions_undo_export_and_source_scoping() {
    let fixture = workspace(183, true);
    let mut app = base_app();
    let _ = app.take_discovery_request();
    app.select_image(fixture.fixture.image.clone());
    let source = fixture.fixture.image.clone();
    let source_bytes = fs::read(&source).unwrap();
    let source_sha = app.image_info().unwrap().sha256.clone();

    assert!(!app.stage_deletion("/"));
    assert!(app.stage_deletion("/etc/one.conf"));
    complete_plan_request(&mut app);
    assert_eq!(app.draft.deletions, vec!["/etc/one.conf"]);
    assert!(
        app.draft
            .plan
            .as_ref()
            .unwrap()
            .changes
            .iter()
            .any(|change| change.path == "/etc/one.conf"
                && change.kind == raven_overlay::ChangeKind::Deleted)
    );
    assert_eq!(fs::read(&source).unwrap(), source_bytes);
    assert_eq!(app.image_info().unwrap().sha256, source_sha);
    assert!(
        app.actions()
            .iter()
            .any(|action| action.id == ActionId::Save && action.enabled)
    );

    // Deletion-only save requests carry the explicit deletion intent.
    activate_action(&mut app, ActionId::Save);
    let request = app.take_worker_request().unwrap();
    assert_eq!(request.deletions, vec!["/etc/one.conf"]);
    assert!(request.overlays.is_empty());
    // Leave progress without running a worker.
    app.finish_deploy(Err("cancelled".into()));
    app.dismiss_result();

    let export_parent = tempfile::tempdir().unwrap();
    let export_dir = export_parent.path().join("removals overlay");
    let manifest = app.export_removals(&export_dir).unwrap();
    assert!(manifest.is_file());
    let exported = fs::read_to_string(&manifest).unwrap();
    assert!(exported.contains("/etc/one.conf"));
    assert!(
        app.export_removals(&export_dir).is_err(),
        "collision rejected"
    );
    assert_eq!(app.draft.deletions.len(), 1);

    // Reimporting the exported layer last produces the same deletion plan.
    let reimport = raven_overlay::plan_image_with_deletions(
        app.loaded_image.as_ref().unwrap(),
        &[export_dir],
        &[],
    )
    .unwrap();
    assert!(
        reimport
            .changes
            .iter()
            .any(|change| change.path == "/etc/one.conf"
                && change.kind == raven_overlay::ChangeKind::Deleted)
    );

    assert!(app.undo_deletion());
    complete_plan_request(&mut app);
    assert!(app.draft.deletions.is_empty());

    // Deletions cannot cross to a different source image.
    let other = workspace(184, true);
    app.stage_deletion("/etc/one.conf");
    complete_plan_request(&mut app);
    app.select_image(other.fixture.image.clone());
    assert!(app.draft.deletions.is_empty());

    let mut empty = base_app();
    assert!(
        empty
            .export_removals(&export_parent.path().join("empty"))
            .is_err()
    );
}

#[test]
fn flash_activation_is_fresh_single_use_and_invalidated_by_changes() {
    let other_image = workspace(184, true).fixture.image.clone();
    let workspace = workspace(183, true);
    let mut app = base_app();
    let _ = app.take_discovery_request();
    app.select_image(workspace.fixture.image.clone());
    let card = Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[]);
    app.set_devices(vec![card.clone()], None);
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert!(app.modal.is_none());
    assert!(app.arm_single_action().is_some());
    assert!(app.activate_armed_flash());
    let request = app.take_worker_request().expect("one request");
    assert_eq!(request.device.as_ref().unwrap().path, "/dev/sdc");
    assert!(app.pending_flash_intent.is_none());
    assert!(app.take_worker_request().is_none());

    // Same-path media replacement with changed mounts invalidates pending intent.
    let mut swapped = base_app();
    let _ = swapped.take_discovery_request();
    swapped.select_image(workspace.fixture.image.clone());
    swapped.set_devices(vec![card.clone()], None);
    swapped.set_focus(ControlId::DeviceList);
    press(&mut swapped, KeyCode::Enter);
    assert!(swapped.arm_single_action().is_some());
    let mut changed = card.clone();
    changed.mounted.push("/media/user/CARD".into());
    swapped.set_devices(vec![changed], None);
    swapped.selected_device = Some(card.clone());
    assert!(!swapped.activate_armed_flash());
    assert!(swapped.take_worker_request().is_none());
    press(&mut swapped, KeyCode::Esc);

    // Image swap invalidates a pending activation.
    let mut image_swap = base_app();
    let _ = image_swap.take_discovery_request();
    image_swap.select_image(workspace.fixture.image.clone());
    image_swap.set_devices(vec![card.clone()], None);
    image_swap.set_focus(ControlId::DeviceList);
    press(&mut image_swap, KeyCode::Enter);
    assert!(image_swap.arm_single_action().is_some());
    image_swap.select_image(other_image);
    assert!(!image_swap.activate_armed_flash());
    assert!(image_swap.take_worker_request().is_none());
}

#[test]
fn full_simulated_workflow_is_mock_only_and_resets_destination() {
    let workspace = workspace(183, true);
    let mut app = base_app();
    let _ = app.take_discovery_request();
    let snapshot = raven_flash_core::MediaSnapshot::synthetic(
        "sdc",
        "Generic",
        "Reader",
        16 << 30,
        raven_flash_core::MediaKind::UsbCardReader,
    );
    app.apply_media_snapshots(vec![snapshot], Some("hotplug fixture".into()));
    assert_eq!(app.devices.len(), 1);
    assert!(app.selected_device.is_none(), "insertion never preselects");
    app.select_image(workspace.fixture.image.clone());
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.focus(), ControlId::Flash);
    assert!(app.modal.is_none());
    assert!(app.arm_single_action().is_some());
    assert!(app.activate_armed_flash());
    let request = app
        .take_worker_request()
        .expect("one fake deployment request");
    assert!(request.flash);
    assert_eq!(request.device.as_ref().unwrap().path, "/dev/sdc");
    app.apply_progress(PipelineProgress {
        stage: Stage::Writing,
        done: 8 * 1024 * 1024,
        total: 16 * 1024 * 1024,
        message: "Writing image".into(),
        bytes_per_second: 2.0 * 1_048_576.0,
        eta_seconds: 4.0,
    });
    assert_eq!(app.progress.as_ref().unwrap().done, 8 * 1024 * 1024);
    app.apply_progress(PipelineProgress {
        stage: Stage::Flushing,
        done: 0,
        total: 16 * 1024 * 1024,
        message: "Flushing".into(),
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });
    app.apply_progress(PipelineProgress {
        stage: Stage::ReadingBack,
        done: 16 * 1024 * 1024,
        total: 16 * 1024 * 1024,
        message: "Full read-back verification".into(),
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });
    app.finish_deploy(Ok(DeployResult {
        image_path: workspace.fixture.image.clone(),
        composed: None,
        flashed: true,
        image_sha256: "d".repeat(64),
        image_size: 16 * 1024 * 1024,
        overlay_operations: 0,
        verified_bytes: 16 * 1024 * 1024,
        writing_seconds: 4.0,
        flushing_seconds: 1.0,
        verification_seconds: 2.0,
        total_seconds: 7.0,
    }));
    let result = app.result.as_ref().unwrap();
    assert!(result.safe_removal);
    assert_eq!(result.verified_bytes, 16 * 1024 * 1024);
    assert_eq!(app.screen, Screen::Result);
    assert!(app.selected_device.is_none());
    assert!(app.devices.is_empty());
    press(&mut app, KeyCode::Left);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Main);
    assert_eq!(app.focus(), ControlId::DeviceList);
    assert!(app.selected_device.is_none());
    assert!(app.take_worker_request().is_none());
}

#[test]
fn browser_popup_uses_history_hides_sidecars_and_recovers_missing_recent() {
    use crate::tui::history::{DirectorySlot, HistoryStore};

    let fixture = workspace(183, true);
    let images = tempfile::tempdir().unwrap();
    let original = images.path().join("original.img");
    fs::copy(&fixture.fixture.image, &original).unwrap();
    let base_name = fixture.fixture.image.file_name().unwrap().to_str().unwrap();
    let sha = fs::read_to_string(
        fixture
            .fixture
            .image
            .with_file_name(format!("{base_name}.sha256")),
    )
    .unwrap();
    fs::write(
        images.path().join("original.img.sha256"),
        sha.replace(base_name, "original.img"),
    )
    .unwrap();
    fs::copy(
        fixture.fixture.image.with_extension("manifest.json"),
        images.path().join("original.manifest.json"),
    )
    .unwrap();
    let custom = images.path().join("custom.img");
    fs::copy(&fixture.fixture.image, &custom).unwrap();
    fs::write(
        images.path().join("custom.manifest.json"),
        serde_json::to_vec(&serde_json::json!({
            "kind": "raven-sdk-composed-image",
            "developer_modified": true,
            "image_name": "custom.img",
            "sha256": "a".repeat(64),
        }))
        .unwrap(),
    )
    .unwrap();
    let missing = images.path().join("missing.img");
    fs::copy(&fixture.fixture.image, &missing).unwrap();

    let state = tempfile::tempdir().unwrap();
    let mut app = base_app();
    app.history = HistoryStore::load(Some(state.path().join("state")));
    app.open_browser(BrowserPurpose::Image);
    press(&mut app, KeyCode::Char('p'));
    press_ctrl(&mut app, KeyCode::Char('u'));
    type_text(&mut app, &images.path().to_string_lossy());
    press(&mut app, KeyCode::Enter);
    let browser = app.browser_state().unwrap();
    let names: Vec<&str> = browser
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert!(!names.iter().any(|name| name.contains(".sha256")));
    assert!(!names.iter().any(|name| name.contains("manifest.json")));
    let detail = |path: &Path| {
        browser
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| entry.detail.as_str())
            .unwrap()
    };
    assert_eq!(detail(&original), "Original");
    assert_eq!(detail(&custom), "Customised");
    assert_eq!(detail(&missing), "Missing sidecar");
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.screen, Screen::Main);

    let gone = images.path().join("gone.img");
    app.history.remember_image(&gone);
    app.history
        .set_directory(DirectorySlot::Image, images.path());
    app.history.remember_image(&original);
    app.open_browser(BrowserPurpose::Image);
    let browser = app.browser_state().unwrap();
    let recent: Vec<&BrowserEntry> = browser
        .entries
        .iter()
        .filter(|entry| entry.kind == BrowserKind::Recent)
        .collect();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].path, original);
    assert_eq!(recent[0].detail, "Original");
    assert_eq!(recent[1].path, gone);
    assert_eq!(recent[1].detail, "Missing");
    assert_eq!(
        browser.selected, 0,
        "newest recent image starts highlighted"
    );

    let gone_index = app
        .browser
        .as_ref()
        .unwrap()
        .entries
        .iter()
        .position(|entry| entry.path == gone)
        .unwrap();
    app.browser.as_mut().unwrap().selected = gone_index;
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen, Screen::Browser);
    assert!(
        app.browser
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("unavailable")
    );

    app.open_browser(BrowserPurpose::Image);
    press(&mut app, KeyCode::Char('~'));
    assert_eq!(
        app.browser_state().unwrap().current_dir,
        PathBuf::from(std::env::var_os("HOME").unwrap())
    );
}

#[test]
fn draft_edits_are_separate_from_loaded_image_and_deployment() {
    let workspace = workspace(183, true);
    let mut app = base_app();
    app.select_image(workspace.fixture.image.clone());
    let image = app.image_info().unwrap().clone();
    let _ = app.take_discovery_request();

    app.add_overlay(workspace.overlay_one.clone());
    app.add_overlay(workspace.overlay_two.clone());
    app.move_overlay(1, true);
    app.remove_overlay(1);
    app.draft.output = Some(workspace.fixture.image.with_file_name("draft-only.img"));
    complete_plan_request(&mut app);

    assert_eq!(app.image_info().unwrap().path, image.path);
    assert_eq!(app.image_info().unwrap().sha256, image.sha256);
    assert_eq!(app.image_info().unwrap().size, image.size);
    assert_eq!(app.draft.overlays.len(), 1);
    assert_eq!(
        app.draft.output.as_ref().unwrap().file_name().unwrap(),
        "draft-only.img"
    );
    assert_eq!(app.screen, Screen::Main);
    assert!(app.progress.is_none());
    assert!(app.pending_worker.is_none());
    assert!(app.take_worker_request().is_none());
    assert!(app.take_discovery_request().is_none());
}

#[test]
fn media_inspector_discards_stale_and_replaced_snapshots() {
    let mut snapshot = raven_flash_core::MediaSnapshot::synthetic(
        "sdc",
        "Fixture",
        "Reader",
        16 << 30,
        raven_flash_core::MediaKind::UsbCardReader,
    );
    let mut partition =
        raven_flash_core::PartitionSnapshot::new("/dev/sdc1", Some(1), 0, 1024, 512).unwrap();
    partition.filesystem = Some("ufs".into());
    snapshot.partitions = vec![partition];
    let mut app = base_app();
    app.apply_media_snapshots(vec![snapshot.clone()], None);
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Char('i'));
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Right);
    let (generation, target, _) = app.take_media_detail_request().expect("files request");

    // Replacement at the same path closes the inspector and discards old data.
    let mut replacement = snapshot.clone();
    replacement.eligibility = raven_flash_core::Eligibility::Provisional {
        missing: vec!["replacement fixture".into()],
    };
    replacement.generation = 9;
    app.apply_media_snapshots(vec![replacement], None);
    assert!(app.modal.is_none());
    assert!(app.media_detail.is_none());
    assert!(app.notice.as_deref().unwrap().contains("inspector closed"));
    let late = raven_flash_core::MediaDetailResponse::Files(raven_flash_core::DirectoryListing {
        partition_index: 1,
        path: "/".into(),
        filesystem: "ufs".into(),
        entries: vec![raven_flash_core::DirectoryEntry {
            name: "REPLACEMENT".into(),
            kind: raven_flash_core::EntryKind::File,
            size_bytes: Some(1),
            mode: Some(0o644),
            link_target: None,
        }],
        truncated: false,
    });
    app.apply_media_detail(generation, &target.path, Ok(late));
    assert!(app.media_detail.is_none());

    // Removal while a Files preview is pending closes and clears it once.
    app.set_focus(ControlId::DeviceList);
    press(&mut app, KeyCode::Char('i'));
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Right);
    assert!(app.take_media_detail_request().is_some());
    app.apply_media_snapshots(Vec::new(), None);
    assert!(app.modal.is_none());
    assert!(app.media_detail.is_none());
    assert!(app.notice.as_deref().unwrap().contains("inspector closed"));
    assert!(app.take_media_detail_request().is_none());
}

#[test]
fn overlay_cannot_be_added_more_than_once() {
    let (workspace, mut app) = ready_app(false);
    assert_eq!(app.draft.overlays, vec![workspace.overlay_one.clone()]);
    assert!(app.draft.plan.is_some());
    let generation = app.draft_generation;

    app.add_overlay(workspace.overlay_one.clone());
    assert_eq!(app.draft.overlays.len(), 1);
    assert_eq!(
        app.draft_generation, generation,
        "duplicate must not replan"
    );
    assert!(app.draft.plan.is_some());
    assert!(app.notice.as_deref().unwrap().contains("already added"));

    // Equivalent non-canonical spelling of the same directory is also refused.
    let alternate = workspace.overlay_one.join(".");
    assert!(alternate.is_dir());
    app.add_overlay(alternate);
    assert_eq!(app.draft.overlays.len(), 1);
    assert_eq!(app.draft_generation, generation);
    assert!(app.notice.as_deref().unwrap().contains("already added"));

    // A distinct overlay directory is still accepted.
    app.add_overlay(workspace.overlay_two.clone());
    assert_eq!(app.draft.overlays.len(), 2);
    assert_eq!(app.draft.overlays[1], workspace.overlay_two);
}
