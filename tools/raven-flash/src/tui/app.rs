// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Terminal-independent TUI state machine.
//!
//! Every navigation, selection, confirmation and progress transition is
//! testable without a real terminal. Destructive decisions are delegated to
//! `raven-flash-core`; this module only collects explicit user intent.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use raven_flash_core::{
    DeployRequest, DeployResult, Device, MediaDetailRequest, MediaDetailResponse, MediaError,
    MediaSnapshot, PipelineProgress, Stage,
};
use raven_image::{ImageInfo, OpenedImage, open_image};
use raven_overlay::{
    ChangeKind, EntryKind, OVERLAY_MANIFEST_FILENAME, OverlayManifest, Plan, RemoveSpec,
    serialize_overlay_manifest,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::history::{DirectorySlot, History, HistoryStore};
use super::theme::DashboardTheme;

/// Which top-level screen is active.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Screen {
    /// Main dashboard.
    Main,
    /// Filesystem browser for an image or overlay directory.
    Browser,
    /// Filesystem change preview.
    Preview,
    /// Composition / deployment progress.
    Progress,
    /// Dedicated deployment result screen.
    Result,
}

/// Persistent top-level tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    /// Flash an existing verified image.
    Flash,
    /// Edit an ordered overlay draft and save a copy.
    Customise,
}

impl Tab {
    fn next(self) -> Self {
        match self {
            Self::Flash => Self::Customise,
            Self::Customise => Self::Flash,
        }
    }

    fn previous(self) -> Self {
        self.next()
    }
}

/// Focusable control, identified by meaning rather than list offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlId {
    /// Image browser entry point.
    BrowseImage,
    /// Highlighted eligible destination list.
    DeviceList,
    /// Flash the explicitly selected destination.
    Flash,
    /// Ordered overlay directory list.
    OverlayList,
    /// Append an overlay directory.
    AddOverlay,
    /// Remove the highlighted overlay from the draft.
    RemoveOverlay,
    /// Raise the highlighted overlay priority.
    MoveOverlayUp,
    /// Lower the highlighted overlay priority.
    MoveOverlayDown,
    /// Open the filesystem change preview.
    Preview,
    /// Edit the output image location.
    Output,
    /// Compose and save the draft.
    Save,
}

/// Edits staged in the Customise tab, separate from the loaded image.
#[derive(Clone, Debug, Default)]
pub struct Draft {
    /// Ordered overlay directories.
    pub overlays: Vec<PathBuf>,
    /// Explicit final guest deletion intents.
    pub deletions: Vec<String>,
    /// Selected overlay index.
    pub selected_overlay: usize,
    /// Output image path (None means flash-only temporary composition).
    pub output: Option<PathBuf>,
    /// Latest overlay plan.
    pub plan: Option<Plan>,
    /// Last plan error.
    pub plan_error: Option<String>,
}

/// Filter tab in the filesystem changes popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeFilter {
    /// All changes.
    All,
    /// Added entries.
    Added,
    /// Replaced entries.
    Modified,
    /// Deleted entries.
    Deleted,
    /// Conflicts and invalid entries.
    Conflicts,
}

impl ChangeFilter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Added,
            Self::Added => Self::Modified,
            Self::Modified => Self::Deleted,
            Self::Deleted => Self::Conflicts,
            Self::Conflicts => Self::All,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::All => Self::Conflicts,
            Self::Added => Self::All,
            Self::Modified => Self::Added,
            Self::Deleted => Self::Modified,
            Self::Conflicts => Self::Deleted,
        }
    }

    fn matches(self, kind: ChangeKind) -> bool {
        match self {
            Self::All => true,
            Self::Added => kind == ChangeKind::Added,
            Self::Modified => kind == ChangeKind::Replaced,
            Self::Deleted => kind == ChangeKind::Deleted,
            Self::Conflicts => matches!(kind, ChangeKind::Conflicting | ChangeKind::Invalid),
        }
    }
}

/// Browser selection purpose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserPurpose {
    /// Choose a base image file.
    Image,
    /// Choose an overlay directory.
    Overlay,
    /// Choose an output image path.
    Output,
    /// Choose a new standalone removal-overlay directory.
    Export,
}

/// Browser row kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserKind {
    /// Recently opened or composed image.
    Recent,
    /// Parent directory navigation.
    Parent,
    /// Select the opened directory itself as an overlay.
    UseDirectory,
    /// Directory that can be entered.
    Directory,
    /// Regular file (selectable for images).
    File,
}

/// One asynchronous image verification request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRequest {
    /// Increasing selection generation.
    pub generation: u64,
    /// Path to inspect.
    pub path: PathBuf,
    /// Expected digest for reopening the last saved copy as-is.
    pub expected_saved_digest: Option<String>,
}

/// One asynchronous overlay plan request.
#[derive(Clone, Debug)]
pub struct PlanRequest {
    /// Draft generation.
    pub generation: u64,
    /// Verified base image snapshot.
    pub base: OpenedImage,
    /// Ordered overlays captured for this planning pass.
    pub overlays: Vec<PathBuf>,
    /// Final interactive deletion intents for this planning pass.
    pub deletions: Vec<String>,
}

/// One-shot Flash activation bound to the displayed image and device.
#[derive(Clone, Debug)]
pub struct FlashIntent {
    pub generation: u64,
    pub device: Device,
    pub image_path: PathBuf,
    pub image_sha256: String,
    pub image_size: u64,
}

/// One browser row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserEntry {
    /// Display name.
    pub name: String,
    /// Full path.
    pub path: PathBuf,
    /// Entry kind.
    pub kind: BrowserKind,
    /// Size in bytes for files.
    pub size: u64,
    /// Lightweight untrusted hint or classification.
    pub detail: String,
}

/// Interactive filesystem browser state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Browser {
    /// What is being selected.
    pub purpose: BrowserPurpose,
    /// Directory currently displayed.
    pub current_dir: PathBuf,
    /// Current directory entries.
    pub entries: Vec<BrowserEntry>,
    /// Highlighted row.
    pub selected: usize,
    /// Direct path entry, when active.
    pub path_input: Option<String>,
    /// Inline browser error.
    pub error: Option<String>,
}

/// Actions available on the main screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionId {
    /// Verify and open the locally discovered copy.
    OpenSaved,
    /// Choose base image.
    ChooseImage,
    /// Add overlay directory.
    AddOverlay,
    /// Remove selected overlay.
    RemoveOverlay,
    /// Move selected overlay up.
    MoveOverlayUp,
    /// Move selected overlay down.
    MoveOverlayDown,
    /// Open change preview.
    Preview,
    /// Edit output image location.
    EditOutput,
    /// Save customised image.
    Save,
    /// Flash to selected card.
    Flash,
    /// Quit with confirmation.
    Quit,
}

impl ActionId {
    /// Focusable control that exposes this legacy action.
    #[cfg(test)]
    pub fn control(self) -> Option<ControlId> {
        Some(match self {
            Self::OpenSaved => return None,
            Self::ChooseImage => ControlId::BrowseImage,
            Self::AddOverlay => ControlId::AddOverlay,
            Self::RemoveOverlay => ControlId::RemoveOverlay,
            Self::MoveOverlayUp => ControlId::MoveOverlayUp,
            Self::MoveOverlayDown => ControlId::MoveOverlayDown,
            Self::Preview => ControlId::Preview,
            Self::EditOutput => ControlId::Output,
            Self::Save => ControlId::Save,
            Self::Flash => ControlId::Flash,
            Self::Quit => return None,
        })
    }
}

/// One actionable main-screen entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionItem {
    /// Stable action id.
    pub id: ActionId,
    /// Display label.
    pub label: String,
    /// Whether action can currently run.
    pub enabled: bool,
    /// Explanation shown when disabled or selected.
    pub hint: String,
}

/// Yes/No selection used by modal dialogs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YesNo {
    /// Confirm.
    Yes,
    /// Cancel.
    No,
}

/// Read-only media inspector tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaTab {
    /// Hardware and existing installation overview.
    Overview,
    /// Partition geometry and mount state.
    Partitions,
    /// Bounded filesystem contents preview.
    Files,
}

impl MediaTab {
    fn next(self) -> Self {
        match self {
            Self::Overview => Self::Partitions,
            Self::Partitions => Self::Files,
            Self::Files => Self::Overview,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::Overview => Self::Files,
            Self::Partitions => Self::Overview,
            Self::Files => Self::Partitions,
        }
    }
}

/// Modal overlay state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Modal {
    /// Help panel.
    Help {
        /// Scroll offset.
        scroll: usize,
    },
    /// Diagnostics panel.
    Diagnostics {
        /// Scroll offset.
        scroll: usize,
    },
    /// Quit confirmation with Yes/No buttons, matching rtop.
    Quit {
        /// Selected button (defaults to No).
        choice: YesNo,
    },
    /// Read-only selected image information.
    ImageInfo {
        /// Scroll offset in wrapped lines.
        scroll: usize,
    },
    /// Read-only selected media information.
    MediaInfo {
        /// Active inspector tab.
        tab: MediaTab,
        /// Scroll offset.
        scroll: usize,
    },
    /// Effective image filesystem browser with reversible deletions.
    Filesystem {
        /// Highlighted entry.
        selected: usize,
        /// Scroll offset.
        scroll: usize,
    },
    /// Unified diff or bounded binary inspection for one change.
    ChangeInspect {
        /// Guest path being inspected.
        path: String,
        /// Scroll offset.
        scroll: usize,
    },
    /// Persistent error or completion result until dismissed.
    Result {
        /// True for success.
        success: bool,
        /// Headline.
        title: String,
        /// Detail lines.
        lines: Vec<String>,
    },
}

/// Progress screen state.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressState {
    /// Request being executed.
    pub request: DeployRequest,
    /// Latest stage.
    pub stage: Stage,
    /// Bytes/items done.
    pub done: u64,
    /// Total bytes/items.
    pub total: u64,
    /// Latest detail line.
    pub message: String,
    /// Transfer speed.
    pub bytes_per_second: f64,
    /// Transfer ETA.
    pub eta_seconds: f64,
    /// Cancellation requested (only honoured before writing).
    pub cancel_requested: bool,
    /// Last observed transfer progress for footer.
    pub cancelled: bool,
    /// Monotonic start of the active operation.
    pub started_at: std::time::Instant,
    /// Measured elapsed time in seconds.
    pub elapsed_seconds: f64,
}

/// Selected action on the dedicated completion screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultChoice {
    /// Return to the dashboard.
    Done,
    /// Keep the verified image and clear the destination.
    FlashAnother,
}

/// Dedicated result screen state.
#[derive(Clone, Debug, PartialEq)]
pub struct ResultState {
    /// Whether the operation succeeded.
    pub success: bool,
    /// Headline.
    pub title: String,
    /// Detail lines.
    pub lines: Vec<String>,
    /// Whether this was a physical transfer.
    pub flashed: bool,
    /// Safe removal is shown only after verified success and release.
    pub safe_removal: bool,
    /// Source image filename.
    pub image_name: String,
    /// Source image path.
    pub image_path: PathBuf,
    /// Destination summary.
    pub destination: Option<String>,
    /// Exact verified bytes.
    pub bytes: u64,
    /// Verified digest.
    pub sha256: String,
    /// Measured total duration.
    pub elapsed_seconds: f64,
    /// Last measured throughput.
    pub bytes_per_second: f64,
    /// Measured writing duration in seconds.
    pub writing_seconds: f64,
    /// Measured verification/read-back duration in seconds.
    pub verification_seconds: f64,
    /// Measured total duration in seconds.
    pub total_seconds: f64,
    /// Actual verified bytes.
    pub verified_bytes: u64,
    /// Applied overlay mutation count.
    pub overlay_operations: usize,
}

/// Terminal-independent application state.
pub struct App {
    /// Current screen.
    pub screen: Screen,
    /// ASCII glyph mode.
    pub ascii: bool,
    /// Active palette.
    pub theme: DashboardTheme,
    /// Loaded verified image, independent from staged edits.
    pub loaded_image: Option<OpenedImage>,
    /// Last image loading error (persistent until next selection).
    pub image_error: Option<String>,
    /// Monotonic image verification generation.
    image_generation: u64,
    /// Queued image request for the terminal worker.
    image_request: Option<ImageRequest>,
    /// Currently outstanding image verification.
    image_loading: Option<ImageRequest>,
    /// Monotonic draft/plan generation.
    draft_generation: u64,
    /// Queued plan request for the terminal worker.
    plan_request: Option<PlanRequest>,
    /// Currently outstanding plan computation.
    plan_loading: Option<PlanRequest>,
    /// Staged Customise edits.
    pub draft: Draft,
    /// Source digest to which staged deletions are bound.
    pub deletion_source: Option<String>,
    /// Presentation generation for destructive activation binding.
    state_generation: u64,
    /// One-shot activation captured from the visible enabled Flash control.
    pending_flash_intent: Option<FlashIntent>,
    /// True while the privileged helper is independently waiting for the Flash key.
    pub flash_armed: bool,
    /// Suppress automatic re-arming after the user explicitly cancels activation.
    single_action_suppressed: bool,
    /// Active filter in the changes popup.
    pub preview_filter: ChangeFilter,
    /// Search text in the changes popup.
    pub preview_search: String,
    /// Whether the changes popup is editing its search field.
    pub preview_search_editing: bool,
    /// Whether a nested inspection should return to the filesystem popup.
    pub inspect_from_filesystem: bool,
    /// Last passive media snapshots aligned with devices.
    pub media_snapshots: Vec<MediaSnapshot>,
    /// Explicitly requested read-only media detail result.
    pub media_detail: Option<Result<MediaDetailResponse, MediaError>>,
    /// Generation of the explicit media detail request.
    media_detail_generation: u64,
    /// Queued explicit media detail request for the backend.
    media_detail_request: Option<(u64, MediaSnapshot, MediaDetailRequest)>,
    /// Device path bound to the current media detail request.
    media_detail_target: Option<String>,
    /// Device snapshot captured when the read-only media inspector opened.
    media_inspector_device: Option<Device>,
    /// Media snapshot captured when the read-only media inspector opened.
    media_inspector_snapshot: Option<MediaSnapshot>,
    /// Partition index selected in the Files inspector tab.
    media_files_partition: u32,
    /// Current guest directory path in the Files inspector tab.
    media_files_path: String,
    /// Highlighted entry in the current Files directory listing.
    media_files_selected: usize,
    /// File path currently previewed inside the Files inspector tab.
    media_files_preview_path: Option<String>,
    /// Per-user browser history and recent images.
    pub history: HistoryStore,
    /// Eligible devices from the last discovery.
    pub devices: Vec<Device>,
    /// Highlighted device row (not destructive).
    pub device_highlight: usize,
    /// Explicitly selected device snapshot, independent from the highlight.
    pub selected_device: Option<Device>,
    /// Device discovery note/error.
    pub devices_note: Option<String>,
    /// Active top-level tab.
    pub tab: Tab,
    /// Remembered focus on the Flash tab.
    flash_focus: ControlId,
    /// Remembered focus on the Customise tab.
    customise_focus: ControlId,
    /// Transient notice line.
    pub notice: Option<String>,
    /// Active browser.
    pub browser: Option<Browser>,
    /// Preview scroll offset.
    pub preview_selected: usize,
    /// Preview scroll offset.
    pub preview_scroll: usize,
    /// Active modal.
    pub modal: Option<Modal>,
    /// Progress state when deploying.
    pub progress: Option<ProgressState>,
    /// Quit requested after confirmation.
    pub should_quit: bool,
    /// Pending worker request for the terminal controller.
    pending_worker: Option<DeployRequest>,
    /// Cancellation flag shared with the worker.
    pub cancel_flag: Option<Arc<AtomicBool>>,
    /// Minimum size and whether the user explicitly requested unmounting.
    pending_discovery: Option<(u64, bool)>,
    /// Last completed result lines (for diagnostics/history).
    pub last_result: Option<String>,
    /// Persistent output from the latest successful save, pinned to its digest.
    pub saved_copy: Option<(PathBuf, String)>,
    /// First visible wrapped line of the result dialog.
    pub result_scroll: usize,
    /// Dedicated result screen state.
    pub result: Option<ResultState>,
    /// Selected completion action.
    pub result_choice: ResultChoice,
}

fn default_output_for(image: &Path) -> Option<PathBuf> {
    let stem = image.file_stem()?.to_str()?;
    let base = if let Some(base) = stem.strip_suffix("-custom") {
        base
    } else if let Some((base, suffix)) = stem.rsplit_once("-custom-")
        && !suffix.is_empty()
        && suffix.chars().all(|ch| ch.is_ascii_digit())
    {
        base
    } else {
        stem
    };
    if base.is_empty() {
        return None;
    }
    let parent = image
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    for suffix in 1u32.. {
        let name = if suffix == 1 {
            format!("{base}-custom.img")
        } else {
            format!("{base}-custom-{suffix}.img")
        };
        let candidate = match parent {
            Some(parent) => parent.join(&name),
            None => PathBuf::from(&name),
        };
        if output_available(image, &candidate) {
            return Some(candidate);
        }
    }
    None
}

fn output_available(source: &Path, candidate: &Path) -> bool {
    if candidate == source {
        return false;
    }
    let checksum = candidate.with_file_name(format!(
        "{}.sha256",
        candidate
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
    ));
    let manifest = candidate.with_extension("manifest.json");
    [candidate, checksum.as_path(), manifest.as_path()]
        .into_iter()
        .all(|path| fs::symlink_metadata(path).is_err())
}

fn is_regular_or_symlink_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

impl App {
    /// Create an empty app state.
    pub fn new(ascii: bool, theme: DashboardTheme) -> Self {
        Self {
            screen: Screen::Main,
            ascii,
            theme,
            loaded_image: None,
            image_error: None,
            image_generation: 0,
            image_request: None,
            image_loading: None,
            draft_generation: 0,
            plan_request: None,
            plan_loading: None,
            draft: Draft::default(),
            deletion_source: None,
            state_generation: 0,
            pending_flash_intent: None,
            flash_armed: false,
            single_action_suppressed: false,
            preview_filter: ChangeFilter::All,
            preview_search: String::new(),
            preview_search_editing: false,
            inspect_from_filesystem: false,
            media_snapshots: Vec::new(),
            media_detail: None,
            media_detail_generation: 0,
            media_detail_request: None,
            media_detail_target: None,
            media_inspector_device: None,
            media_inspector_snapshot: None,
            media_files_partition: 1,
            media_files_path: "/".into(),
            media_files_selected: 0,
            media_files_preview_path: None,
            history: HistoryStore::from_default(),
            devices: Vec::new(),
            device_highlight: 0,
            selected_device: None,
            devices_note: None,
            tab: Tab::Flash,
            flash_focus: ControlId::BrowseImage,
            customise_focus: ControlId::BrowseImage,
            notice: None,
            browser: None,
            preview_selected: 0,
            preview_scroll: 0,
            modal: None,
            progress: None,
            should_quit: false,
            pending_worker: None,
            cancel_flag: None,
            pending_discovery: Some((0, false)),
            last_result: None,
            saved_copy: None,
            result_scroll: 0,
            result: None,
            result_choice: ResultChoice::Done,
        }
    }

    /// Create an app with initial image and overlays from the command line.
    pub fn with_selections(
        ascii: bool,
        theme: DashboardTheme,
        image: Option<PathBuf>,
        overlays: Vec<PathBuf>,
    ) -> Self {
        let mut app = Self::new(ascii, theme);
        if let Some(image) = image {
            app.select_image(image);
        } else if overlays.is_empty()
            && let Ok(dir) = std::env::current_dir()
        {
            app.saved_copy = latest_copy(&dir);
        }
        for overlay in overlays {
            app.add_overlay(overlay);
        }
        app
    }

    /// Base image info when loaded.
    pub fn image_info(&self) -> Option<&ImageInfo> {
        self.loaded_image.as_ref().map(|opened| &opened.info)
    }

    /// Currently focused control on the active tab.
    pub fn focus(&self) -> ControlId {
        match self.tab {
            Tab::Flash => self.flash_focus,
            Tab::Customise => self.customise_focus,
        }
    }

    /// Visible controls for a tab in keyboard traversal order.
    pub fn visible_controls(&self, tab: Tab) -> Vec<ControlId> {
        match tab {
            Tab::Flash => vec![
                ControlId::BrowseImage,
                ControlId::DeviceList,
                ControlId::Flash,
            ],
            Tab::Customise => vec![
                ControlId::BrowseImage,
                ControlId::OverlayList,
                ControlId::AddOverlay,
                ControlId::RemoveOverlay,
                ControlId::MoveOverlayUp,
                ControlId::MoveOverlayDown,
                ControlId::Preview,
                ControlId::Output,
                ControlId::Save,
            ],
        }
    }

    fn assign_focus(&mut self, tab: Tab, control: ControlId) {
        match tab {
            Tab::Flash => self.flash_focus = control,
            Tab::Customise => self.customise_focus = control,
        }
    }

    fn normalize_focus(&mut self) {
        let controls = self.visible_controls(self.tab);
        if controls.contains(&self.focus()) {
            return;
        }
        let replacement = if controls.contains(&ControlId::BrowseImage) {
            ControlId::BrowseImage
        } else {
            controls.first().copied().unwrap_or(ControlId::BrowseImage)
        };
        let tab = self.tab;
        self.assign_focus(tab, replacement);
    }

    /// Switch to a tab and restore its own remembered focus.
    pub fn select_tab(&mut self, tab: Tab) {
        if self.tab != tab {
            self.pending_flash_intent = None;
            self.flash_armed = false;
            self.single_action_suppressed = false;
        }
        self.tab = tab;
        self.normalize_focus();
    }

    /// Focus a control, switching tabs when necessary.
    pub fn set_focus(&mut self, control: ControlId) {
        self.normalize_focus();
        if self.focus() != control {
            self.pending_flash_intent = None;
            self.flash_armed = false;
            self.single_action_suppressed = false;
        }
        if self.visible_controls(self.tab).contains(&control) {
            let tab = self.tab;
            self.assign_focus(tab, control);
            return;
        }
        let other = self.tab.next();
        if self.visible_controls(other).contains(&control) {
            self.tab = other;
            self.assign_focus(other, control);
            self.normalize_focus();
        }
    }

    fn cycle_focus(&mut self, forward: bool) {
        self.normalize_focus();
        let controls = self.visible_controls(self.tab);
        if controls.is_empty() {
            return;
        }
        let index = controls
            .iter()
            .position(|control| *control == self.focus())
            .unwrap_or(0);
        let next = if forward {
            (index + 1) % controls.len()
        } else {
            (index + controls.len() - 1) % controls.len()
        };
        let tab = self.tab;
        self.assign_focus(tab, controls[next]);
    }

    /// Current browser, if active.
    #[cfg(test)]
    pub fn browser_state(&self) -> Option<&Browser> {
        self.browser.as_ref()
    }

    /// Take a pending worker deployment request.
    pub fn take_worker_request(&mut self) -> Option<DeployRequest> {
        self.pending_worker.take()
    }

    /// Take a pending inventory request and its explicit preparation flag.
    pub fn take_discovery_request(&mut self) -> Option<(u64, bool)> {
        self.pending_discovery.take()
    }

    /// Replace a device snapshot with its authorized counterpart without
    /// changing the activation generation or selection.
    pub fn apply_authorized_device(&mut self, device: Device) {
        if let Some(slot) = self
            .devices
            .iter_mut()
            .find(|current| current.path == device.path)
        {
            *slot = device.clone();
        }
        if self
            .selected_device
            .as_ref()
            .is_some_and(|selected| selected.path == device.path)
        {
            self.selected_device = Some(device.clone());
        }
        if let Some(intent) = self.pending_flash_intent.as_mut()
            && intent.device.path == device.path
        {
            intent.device = device.clone();
        }
        if self
            .media_inspector_device
            .as_ref()
            .is_some_and(|captured| captured.path == device.path)
        {
            self.media_inspector_device = Some(device.clone());
        }
    }

    /// Apply passive watcher snapshots while preserving an unchanged
    /// authorized snapshot for the same media identity.
    pub fn apply_media_snapshots(
        &mut self,
        snapshots: Vec<raven_flash_core::MediaSnapshot>,
        note: Option<String>,
    ) {
        if let Some(captured) = &self.media_inspector_snapshot
            && !snapshots
                .iter()
                .any(|snapshot| snapshot.same_snapshot(captured))
        {
            if matches!(self.modal, Some(Modal::MediaInfo { .. })) {
                self.modal = None;
                self.notice = Some("Media changed or removed; inspector closed.".into());
            }
            self.media_inspector_device = None;
            self.media_inspector_snapshot = None;
            self.media_files_preview_path = None;
            self.invalidate_media_detail();
        }
        let existing = self.devices.clone();
        self.media_snapshots = snapshots.clone();
        let devices = snapshots
            .into_iter()
            .map(|snapshot| {
                let mut device = Device::from_media_snapshot(&snapshot);
                if let Some(current) = existing.iter().find(|current| {
                    current.path == device.path
                        && current.disk_seq == device.disk_seq
                        && current.capacity == device.capacity
                        && current.serial == device.serial
                        && current.mounted == device.mounted
                        && current.partitions == device.partitions
                }) {
                    device = current.clone();
                }
                device
            })
            .collect();
        self.set_devices(devices, note);
    }

    /// Remove one disconnected device path immediately.
    pub fn remove_device_path(&mut self, path: &str) {
        let devices: Vec<Device> = self
            .devices
            .iter()
            .filter(|device| device.path != path)
            .cloned()
            .collect();
        self.set_devices(devices, None);
    }

    /// Keep a user's selection only if the entire snapshot still matches uniquely.
    pub fn set_devices(&mut self, devices: Vec<Device>, note: Option<String>) {
        let inspector_was_open = self.media_inspector_device.is_some();
        let inspector_match = self.media_inspector_device.as_ref().and_then(|captured| {
            devices
                .iter()
                .find(|device| captured.same_snapshot(device))
                .cloned()
        });
        if inspector_was_open && inspector_match.is_none() {
            if matches!(self.modal, Some(Modal::MediaInfo { .. })) {
                self.modal = None;
                self.notice = Some("Media changed or removed; inspector closed.".into());
            }
            self.media_inspector_device = None;
            self.media_inspector_snapshot = None;
            self.media_files_preview_path = None;
        } else if let Some(updated) = inspector_match {
            self.media_inspector_device = Some(updated);
            if let Some(snapshot) = &self.media_inspector_snapshot
                && let Some(updated) = self
                    .media_snapshots
                    .iter()
                    .find(|item| item.same_snapshot(snapshot))
            {
                self.media_inspector_snapshot = Some(updated.clone());
            }
        }
        if self.media_inspector_device.is_none() {
            self.media_detail_generation = self.media_detail_generation.wrapping_add(1);
            self.media_detail_request = None;
            self.media_detail = None;
            self.media_detail_target = None;
        }
        self.state_generation = self.state_generation.wrapping_add(1);
        self.pending_flash_intent = None;
        self.flash_armed = false;
        self.single_action_suppressed = false;
        let retained = self.selected_device.as_ref().and_then(|old| {
            let mut matches = devices
                .iter()
                .filter(|current| current.path == old.path && old.same_snapshot(current));
            let current = matches.next()?;
            matches.next().is_none().then(|| current.clone())
        });
        self.devices = devices;
        let retained_index = retained.as_ref().and_then(|selected| {
            let mut matches = self.devices.iter().enumerate().filter(|(_, current)| {
                current.path == selected.path && selected.same_snapshot(current)
            });
            let (index, _) = matches.next()?;
            matches.next().is_none().then_some(index)
        });
        self.selected_device = retained;
        self.device_highlight = retained_index.unwrap_or(0);
        self.devices_note = note;
    }

    /// Select and inspect a base image synchronously (CLI startup and tests).
    pub fn select_image(&mut self, path: PathBuf) {
        self.image_generation = self.image_generation.wrapping_add(1);
        self.image_request = None;
        self.image_loading = None;
        let request = ImageRequest {
            generation: self.image_generation,
            path: path.clone(),
            expected_saved_digest: None,
        };
        self.image_loading = Some(request.clone());
        let result = open_image(&path).map_err(|error| format!("{error:#}"));
        self.apply_image_result(request, result);
    }

    /// Queue asynchronous verification for a selected image.
    pub fn request_image(&mut self, path: PathBuf) {
        self.image_generation = self.image_generation.wrapping_add(1);
        let request = ImageRequest {
            generation: self.image_generation,
            path,
            expected_saved_digest: None,
        };
        self.notice = Some(format!(
            "Verifying {}...",
            request
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| request.path.display().to_string())
        ));
        self.image_request = Some(request.clone());
        self.image_loading = Some(request);
        self.normalize_focus();
    }

    /// Take the next verification request for the terminal worker.
    pub fn take_image_request(&mut self) -> Option<ImageRequest> {
        self.image_request.take()
    }

    /// Current in-flight verification request, if any.
    pub fn pending_image_request(&self) -> Option<ImageRequest> {
        self.image_loading.clone()
    }

    /// Whether image verification is still outstanding.
    pub fn image_verification_pending(&self) -> bool {
        self.image_loading.is_some()
    }

    /// Path currently being verified, if any.
    pub fn pending_image_path(&self) -> Option<&Path> {
        self.image_loading
            .as_ref()
            .map(|request| request.path.as_path())
    }

    /// Cancel outstanding image verification without changing the selection.
    pub fn cancel_image_verification(&mut self) {
        if self.image_loading.take().is_some() {
            self.image_generation = self.image_generation.wrapping_add(1);
            self.image_request = None;
            self.notice = Some("Image verification cancelled.".into());
        }
    }

    /// Apply a completed verification only when it matches the live request.
    pub fn apply_image_result(
        &mut self,
        request: ImageRequest,
        result: Result<OpenedImage, String>,
    ) {
        if self.image_loading.as_ref() != Some(&request) {
            return;
        }
        self.image_loading = None;
        self.image_request = None;
        if let Some(expected_digest) = request.expected_saved_digest {
            match result {
                Ok(opened)
                    if opened.info.sha256 == expected_digest
                        && opened.info.verification.developer_modified
                        && opened.info.verification.deployable() =>
                {
                    self.draft.overlays.clear();
                    self.draft.selected_overlay = 0;
                    self.set_image(opened);
                    self.tab = Tab::Flash;
                    self.set_focus(ControlId::DeviceList);
                    self.notice =
                        Some("Saved copy selected. Choose a card, then choose Flash.".into());
                }
                Ok(_) => {
                    self.notice = Some("Cannot use saved copy: image or sidecars changed".into());
                }
                Err(error) => {
                    self.notice = Some(format!("Cannot use saved copy: {error}"));
                }
            }
            return;
        }
        match result {
            Ok(opened) => self.set_image(opened),
            Err(error) => {
                self.loaded_image = None;
                self.image_error = Some(format!("{}: {error}", request.path.display()));
                self.recompute_plan();
                self.normalize_focus();
            }
        }
    }

    fn set_image(&mut self, opened: OpenedImage) {
        self.state_generation = self.state_generation.wrapping_add(1);
        self.pending_flash_intent = None;
        self.flash_armed = false;
        self.single_action_suppressed = false;
        let previous_digest = self
            .loaded_image
            .as_ref()
            .map(|image| image.info.sha256.clone());
        if previous_digest.as_deref() != Some(opened.info.sha256.as_str()) {
            self.draft.deletions.clear();
            self.deletion_source = None;
        }
        self.draft.output = default_output_for(&opened.info.path);
        self.notice = Some(format!("Selected image {}", opened.info.path.display()));
        self.history.remember_image(&opened.info.path);
        if let Some(parent) = opened.info.path.parent() {
            self.history.set_directory(DirectorySlot::Image, parent);
        }
        self.loaded_image = Some(opened);
        self.image_error = None;
        self.recompute_plan();
        self.normalize_focus();
    }

    /// A verified, previously composed image with no additional overlays.
    pub fn direct_custom(&self) -> bool {
        self.draft.overlays.is_empty()
            && self.image_info().is_some_and(|info| {
                info.verification.developer_modified && info.verification.deployable()
            })
    }

    fn use_saved_copy(&mut self) {
        let Some((path, digest)) = self.saved_copy.clone() else {
            return;
        };
        self.image_generation = self.image_generation.wrapping_add(1);
        let request = ImageRequest {
            generation: self.image_generation,
            path,
            expected_saved_digest: Some(digest),
        };
        self.notice = Some("Verifying saved copy...".into());
        self.image_request = Some(request.clone());
        self.image_loading = Some(request);
        self.normalize_focus();
    }

    /// Add an ordered overlay directory.
    pub fn add_overlay(&mut self, path: PathBuf) {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                self.notice = Some(format!(
                    "Overlay directory may not be a symlink: {}",
                    path.display()
                ));
                return;
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                self.notice = Some(format!(
                    "Overlay path is not a directory: {}",
                    path.display()
                ));
                return;
            }
            Err(error) => {
                self.notice = Some(format!(
                    "Cannot open overlay directory {}: {error}",
                    path.display()
                ));
                return;
            }
        }
        self.draft.overlays.push(path);
        self.draft.selected_overlay = self.draft.overlays.len().saturating_sub(1);
        self.recompute_plan();
        self.normalize_focus();
    }

    /// Remove the selected overlay (does not affect the host directory).
    pub fn remove_overlay(&mut self, index: usize) {
        if index < self.draft.overlays.len() {
            self.draft.overlays.remove(index);
            self.draft.selected_overlay = self
                .draft
                .selected_overlay
                .min(self.draft.overlays.len().saturating_sub(1));
            self.recompute_plan();
        }
    }

    /// Move an overlay up or down in deterministic priority order.
    pub fn move_overlay(&mut self, index: usize, up: bool) {
        let target = if up {
            index.checked_sub(1)
        } else if index + 1 < self.draft.overlays.len() {
            Some(index + 1)
        } else {
            None
        };
        if let Some(target) = target {
            self.draft.overlays.swap(index, target);
            self.draft.selected_overlay = target;
            self.recompute_plan();
        }
    }

    /// Stage one final guest deletion, bound to the loaded source digest.
    pub fn stage_deletion(&mut self, path: &str) -> bool {
        if path == "/" || !path.starts_with('/') || path.contains('\0') {
            self.notice = Some("The filesystem root or unsafe path cannot be deleted.".into());
            return false;
        }
        let Some(digest) = self.image_info().map(|info| info.sha256.clone()) else {
            self.notice = Some("Select a verified source image before editing.".into());
            return false;
        };
        if self
            .deletion_source
            .as_ref()
            .is_some_and(|source| source != &digest)
        {
            self.draft.deletions.clear();
        }
        self.deletion_source = Some(digest);
        if !self.draft.deletions.iter().any(|entry| entry == path) {
            self.draft.deletions.push(path.to_owned());
            self.notice = Some(format!("Staged deletion of {path}"));
        }
        self.recompute_plan();
        true
    }

    /// Undo the most recently staged deletion group.
    pub fn undo_deletion(&mut self) -> bool {
        let Some(path) = self.draft.deletions.pop() else {
            return false;
        };
        if self.draft.deletions.is_empty() {
            self.deletion_source = None;
        }
        self.notice = Some(format!("Restored {path}"));
        self.recompute_plan();
        true
    }

    /// Filtered plan changes for the changes popup.
    pub fn filtered_preview_changes(&self) -> Vec<&raven_overlay::Change> {
        let Some(plan) = &self.draft.plan else {
            return Vec::new();
        };
        let needle = self.preview_search.to_lowercase();
        plan.changes
            .iter()
            .filter(|change| self.preview_filter.matches(change.kind))
            .filter(|change| needle.is_empty() || change.path.to_lowercase().contains(&needle))
            .collect()
    }

    /// Open the read-only effective image filesystem editor.
    pub fn open_filesystem(&mut self) {
        self.modal = Some(Modal::Filesystem {
            selected: 0,
            scroll: 0,
        });
    }

    /// Open the searchable filtered changes popup.
    pub fn open_changes(&mut self) {
        if self.draft.plan.is_none() {
            self.notice = Some("Stage an overlay or deletion first.".into());
            return;
        }
        self.modal = None;
        self.screen = Screen::Preview;
        self.preview_selected = 0;
        self.preview_scroll = 0;
        self.preview_search.clear();
        self.preview_search_editing = false;
        self.notice = None;
    }

    /// Export staged removals as a deterministic standalone overlay manifest.
    pub fn export_removals(&mut self, destination: &Path) -> Result<PathBuf, String> {
        if self.draft.deletions.is_empty() {
            return Err("no staged removals to export".into());
        }
        let plan = self
            .draft
            .plan
            .as_ref()
            .ok_or_else(|| "no valid plan available for staged removals".to_string())?;
        let mut files = Vec::new();
        let mut directories = Vec::new();
        for path in &self.draft.deletions {
            let entry = plan
                .changes
                .iter()
                .find(|change| change.path == *path)
                .map(|change| change.entry)
                .or_else(|| {
                    plan.changes
                        .iter()
                        .find(|change| change.path == *path)
                        .and_then(|change| change.before.as_ref().map(|before| before.kind))
                });
            if entry == Some(EntryKind::Directory) {
                directories.push(path.clone());
            } else {
                files.push(path.clone());
            }
        }
        let manifest = OverlayManifest {
            version: 1,
            remove: RemoveSpec { files, directories },
        };
        let text = serialize_overlay_manifest(&manifest).map_err(|error| error.to_string())?;
        match fs::symlink_metadata(destination) {
            Ok(_) => {
                return Err(format!(
                    "export destination already exists: {}",
                    destination.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect export destination: {error}")),
        }
        if let Some(parent) = destination.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            return Err(format!(
                "export parent directory does not exist: {}",
                parent.display()
            ));
        }
        fs::create_dir(destination).map_err(|error| format!("create export directory: {error}"))?;
        let manifest_path = destination.join(OVERLAY_MANIFEST_FILENAME);
        let result = (|| -> std::io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o644)
                .open(&manifest_path)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&manifest_path);
            let _ = fs::remove_dir(destination);
            return Err(format!("write export manifest: {error}"));
        }
        self.notice = Some(format!(
            "Removed overlay exported to {}. Add it last in priority order.",
            destination.display()
        ));
        Ok(manifest_path)
    }

    fn recompute_plan(&mut self) {
        self.draft_generation = self.draft_generation.wrapping_add(1);
        self.draft.plan = None;
        self.draft.plan_error = None;
        self.plan_request = None;
        self.plan_loading = None;
        if self.draft.overlays.is_empty() && self.draft.deletions.is_empty() {
            return;
        }
        let Some(base) = &self.loaded_image else {
            self.draft.plan_error = Some("select a base image first".into());
            return;
        };
        let request = PlanRequest {
            generation: self.draft_generation,
            base: base.clone(),
            overlays: self.draft.overlays.clone(),
            deletions: self.draft.deletions.clone(),
        };
        self.plan_request = Some(request.clone());
        self.plan_loading = Some(request);
    }

    /// Take the next plan request for the terminal worker.
    pub fn take_plan_request(&mut self) -> Option<PlanRequest> {
        self.plan_request.take()
    }

    /// Current in-flight plan request, if any.
    pub fn pending_plan_request(&self) -> Option<PlanRequest> {
        self.plan_loading.clone()
    }

    /// Whether overlay plan recalculation is still outstanding.
    pub fn plan_recalculation_pending(&self) -> bool {
        self.plan_loading.is_some()
    }

    /// Apply a plan result only when it matches the live draft request.
    pub fn apply_plan_result(&mut self, request: PlanRequest, result: Result<Plan, String>) {
        let matches = self.plan_loading.as_ref().is_some_and(|current| {
            current.generation == request.generation
                && current.base.info.path == request.base.info.path
                && current.base.info.sha256 == request.base.info.sha256
                && current.overlays == request.overlays
                && current.deletions == request.deletions
        });
        if !matches {
            return;
        }
        self.plan_loading = None;
        self.plan_request = None;
        match result {
            Ok(plan) => self.draft.plan = Some(plan),
            Err(error) => self.draft.plan_error = Some(error),
        }
        self.normalize_focus();
    }

    /// Open the filesystem browser for an image or overlay directory.
    pub fn open_browser(&mut self, purpose: BrowserPurpose) {
        let slot = match purpose {
            BrowserPurpose::Image => DirectorySlot::Image,
            BrowserPurpose::Overlay => DirectorySlot::Overlay,
            BrowserPurpose::Output | BrowserPurpose::Export => DirectorySlot::Output,
        };
        let remembered = self
            .history
            .directory(slot)
            .map(Path::to_path_buf)
            .filter(|path| path.is_dir());
        let current_dir = remembered.unwrap_or_else(|| match purpose {
            BrowserPurpose::Image => self
                .image_info()
                .map(|info| &info.path)
                .or_else(|| self.saved_copy.as_ref().map(|(path, _)| path))
                .and_then(|path| path.parent().map(Path::to_path_buf))
                .filter(|path| path.is_dir())
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("/")),
            BrowserPurpose::Overlay => self
                .image_info()
                .and_then(|info| info.path.parent().map(Path::to_path_buf))
                .filter(|path| path.is_dir())
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("/")),
            BrowserPurpose::Output | BrowserPurpose::Export => self
                .draft
                .output
                .as_ref()
                .and_then(|path| path.parent().map(Path::to_path_buf))
                .filter(|path| path.is_dir())
                .or_else(|| {
                    self.image_info()
                        .and_then(|info| info.path.parent().map(Path::to_path_buf))
                })
                .filter(|path| path.is_dir())
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("/")),
        });
        let mut browser = Browser {
            purpose,
            current_dir,
            entries: Vec::new(),
            selected: 0,
            path_input: None,
            error: None,
        };
        refresh_browser_entries(&mut browser, self.history.history());
        let first_recent = if purpose == BrowserPurpose::Image {
            browser
                .entries
                .iter()
                .position(|entry| entry.kind == BrowserKind::Recent)
                .unwrap_or(0)
        } else {
            0
        };
        browser.selected = first_recent;
        self.browser = Some(browser);
        self.screen = Screen::Browser;
    }

    fn close_browser(&mut self) {
        self.browser = None;
        self.screen = Screen::Main;
    }

    fn remember_browser_directory(&mut self, path: &Path) {
        let Some(purpose) = self.browser.as_ref().map(|browser| browser.purpose) else {
            return;
        };
        let slot = match purpose {
            BrowserPurpose::Image => DirectorySlot::Image,
            BrowserPurpose::Overlay => DirectorySlot::Overlay,
            BrowserPurpose::Output | BrowserPurpose::Export => DirectorySlot::Output,
        };
        self.history.set_directory(slot, path);
    }

    fn browser_navigate_parent(&mut self) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        if let Some(parent) = browser.current_dir.parent() {
            browser.current_dir = parent.to_path_buf();
            browser.selected = 0;
            browser.error = None;
            refresh_browser_entries(browser, self.history.history());
            let parent = browser.current_dir.clone();
            self.remember_browser_directory(&parent);
        }
    }

    fn browser_enter_selected(&mut self) {
        let Some(browser) = self.browser.as_ref() else {
            return;
        };
        let Some(entry) = browser.entries.get(browser.selected).cloned() else {
            return;
        };
        match entry.kind {
            BrowserKind::Recent => {
                if !is_regular_or_symlink_file(&entry.path) {
                    if let Some(browser) = self.browser.as_mut() {
                        browser.error = Some(format!(
                            "recent image is unavailable: {}",
                            entry.path.display()
                        ));
                    }
                    return;
                }
                self.close_browser();
                self.image_error = None;
                self.request_image(entry.path);
            }
            BrowserKind::Parent => {
                self.browser_navigate_parent();
            }
            BrowserKind::UseDirectory => {
                let Some(browser) = self.browser.as_mut() else {
                    return;
                };
                browser.error = None;
                let path = browser.current_dir.clone();
                self.close_browser();
                self.add_overlay(path);
            }
            BrowserKind::Directory => {
                let Some(browser) = self.browser.as_mut() else {
                    return;
                };
                browser.current_dir = entry.path;
                browser.selected = 0;
                browser.error = None;
                refresh_browser_entries(browser, self.history.history());
                let dir = browser.current_dir.clone();
                self.remember_browser_directory(&dir);
            }
            BrowserKind::File => {
                let Some(purpose) = self.browser.as_ref().map(|browser| browser.purpose) else {
                    return;
                };
                match purpose {
                    BrowserPurpose::Image => {
                        self.close_browser();
                        self.image_error = None;
                        self.request_image(entry.path);
                    }
                    BrowserPurpose::Overlay => {
                        if let Some(browser) = self.browser.as_mut() {
                            browser.error = Some("select a directory, not a file".into());
                        }
                    }
                    BrowserPurpose::Output => {
                        if let Some(parent) = entry.path.parent() {
                            self.remember_browser_directory(parent);
                        }
                        self.draft.output = Some(entry.path);
                        self.notice = Some(format!(
                            "Output set to {}",
                            self.draft.output.as_ref().unwrap().display()
                        ));
                        self.close_browser();
                    }
                    BrowserPurpose::Export => {
                        if let Some(browser) = self.browser.as_mut() {
                            browser.error = Some("export requires a new directory path (p)".into());
                        }
                    }
                }
            }
        }
    }

    fn browser_apply_path_input(&mut self) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        let Some(raw) = browser.path_input.clone() else {
            return;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            if browser.purpose == BrowserPurpose::Output {
                self.draft.output = None;
                self.notice = Some("Output path cleared".into());
                self.close_browser();
            } else {
                browser.error = Some("enter a path".into());
            }
            return;
        }
        let candidate = PathBuf::from(trimmed);
        let path = if candidate.is_absolute() {
            candidate
        } else {
            browser.current_dir.join(candidate)
        };
        let purpose = browser.purpose;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_error) if purpose == BrowserPurpose::Export => {
                browser.path_input = None;
                let destination = path.clone();
                if let Some(parent) = destination.parent() {
                    self.remember_browser_directory(parent);
                }
                self.close_browser();
                if let Err(error) = self.export_removals(&destination) {
                    self.notice = Some(error);
                }
                return;
            }
            Err(_error) if purpose == BrowserPurpose::Output => {
                browser.path_input = None;
                self.draft.output = Some(path.clone());
                self.notice = Some(format!("Output set to {}", path.display()));
                if let Some(parent) = path.parent() {
                    self.remember_browser_directory(parent);
                }
                self.close_browser();
                return;
            }
            Err(error) => {
                browser.error = Some(format!("cannot access {}: {error}", path.display()));
                return;
            }
        };
        match purpose {
            BrowserPurpose::Image => {
                if metadata.is_dir() {
                    browser.current_dir = path;
                    browser.selected = 0;
                    browser.path_input = None;
                    browser.error = None;
                    refresh_browser_entries(browser, self.history.history());
                    let dir = browser.current_dir.clone();
                    self.remember_browser_directory(&dir);
                } else if is_regular_or_symlink_file(&path) {
                    self.close_browser();
                    self.image_error = None;
                    self.request_image(path);
                } else {
                    browser.error = Some("path is not a regular image file".into());
                }
            }
            BrowserPurpose::Overlay => {
                if metadata.file_type().is_symlink() {
                    browser.error = Some("overlay directory may not be a symlink".into());
                } else if metadata.is_dir() {
                    let parent = path.parent().map(Path::to_path_buf);
                    self.close_browser();
                    self.add_overlay(path);
                    if let Some(parent) = parent {
                        self.remember_browser_directory(&parent);
                    }
                } else {
                    browser.error = Some("path is not a directory".into());
                }
            }
            BrowserPurpose::Export => {
                browser.error = Some("export destination must not exist".into());
            }
            BrowserPurpose::Output => {
                if metadata.is_dir() {
                    browser.current_dir = path;
                    browser.selected = 0;
                    browser.path_input = None;
                    browser.error = None;
                    refresh_browser_entries(browser, self.history.history());
                    let dir = browser.current_dir.clone();
                    self.remember_browser_directory(&dir);
                } else if metadata.is_file() {
                    if let Some(parent) = path.parent() {
                        self.remember_browser_directory(parent);
                    }
                    self.draft.output = Some(path);
                    self.notice = Some(format!(
                        "Output set to {}",
                        self.draft.output.as_ref().unwrap().display()
                    ));
                    self.close_browser();
                } else {
                    browser.error = Some("path is not a regular output file".into());
                }
            }
        }
    }

    /// Currently available main-screen actions.
    pub fn actions(&self) -> Vec<ActionItem> {
        let image = self.loaded_image.is_some();
        let overlays = !self.draft.overlays.is_empty();
        let deletions = !self.draft.deletions.is_empty();
        let edits = overlays || deletions;
        let planning = self.plan_recalculation_pending();
        let plan_ready = !planning
            && self
                .draft
                .plan
                .as_ref()
                .is_some_and(|plan| !plan.has_blocking_issues() && plan.space.sufficient);
        let selected_device = self.selected_device.as_ref().and_then(|selected| {
            let mut matches = self
                .devices
                .iter()
                .filter(|current| current.path == selected.path && selected.same_snapshot(current));
            matches.next()?;
            matches.next().is_none().then_some(selected)
        });
        let device_fits = selected_device.is_some_and(|device| {
            self.image_info()
                .is_none_or(|info| device.capacity >= info.size)
        });
        let base_deployable = self
            .image_info()
            .is_some_and(|info| info.verification.deployable());
        let verifying = self.image_loading.is_some();
        let flash_reason = if verifying {
            "image verification in progress".to_owned()
        } else if !image {
            "open a verified image first".to_owned()
        } else if !base_deployable {
            self.image_info()
                .and_then(|info| info.verification.deployment_blocker())
                .map(|reason| format!("image cannot be flashed: {reason}"))
                .unwrap_or_else(|| "image is not deployable".into())
        } else if selected_device.is_none() {
            "select a destination card first (focus Destination and press Enter)".into()
        } else if !device_fits {
            "selected card is too small for this image".into()
        } else {
            "verified image and card ready; press Flash once to activate".into()
        };
        let save_reason = if verifying {
            "image verification in progress".to_owned()
        } else if planning {
            "overlay plan recalculation in progress".to_owned()
        } else if !image {
            "select a base image first".to_owned()
        } else if !edits {
            "add an overlay directory or deletion first".into()
        } else if !plan_ready {
            "overlay plan has conflicts, invalid entries or insufficient space".into()
        } else if self.draft.output.is_none() {
            "set an output image location first".into()
        } else {
            "compose, verify and atomically publish a customised image".into()
        };
        let save_enabled =
            !verifying && image && edits && plan_ready && self.draft.output.is_some();
        let flash_enabled =
            !verifying && image && selected_device.is_some() && device_fits && base_deployable;
        let preview_reason = if planning {
            "overlay plan recalculation in progress".into()
        } else if !image {
            "select a base image first".into()
        } else if !edits {
            "add an overlay directory or deletion first".into()
        } else if self.draft.plan.is_none() {
            self.draft
                .plan_error
                .clone()
                .unwrap_or_else(|| "no plan available".into())
        } else {
            "browse added, replaced, unchanged, conflicting and invalid entries".into()
        };
        let mut actions = vec![
            ActionItem {
                id: ActionId::ChooseImage,
                label: "Open image (original or customised)...".into(),
                enabled: true,
                hint: "browse directories and select a RavenBSD image".into(),
            },
            ActionItem {
                id: ActionId::AddOverlay,
                label: "Add overlay directory...".into(),
                enabled: true,
                hint: "browse directories and append an ordered overlay".into(),
            },
            ActionItem {
                id: ActionId::RemoveOverlay,
                label: "Remove selected overlay".into(),
                enabled: overlays,
                hint: if overlays {
                    "remove the highlighted overlay from the list".into()
                } else {
                    "no overlays selected".into()
                },
            },
            ActionItem {
                id: ActionId::MoveOverlayUp,
                label: "Move overlay up".into(),
                enabled: self.draft.selected_overlay > 0 && overlays,
                hint: "earlier overlays have lower priority".into(),
            },
            ActionItem {
                id: ActionId::MoveOverlayDown,
                label: "Move overlay down".into(),
                enabled: overlays && self.draft.selected_overlay + 1 < self.draft.overlays.len(),
                hint: "later overlays override earlier entries deterministically".into(),
            },
            ActionItem {
                id: ActionId::Preview,
                label: "Preview filesystem changes".into(),
                enabled: image && edits && self.draft.plan.is_some(),
                hint: preview_reason,
            },
            ActionItem {
                id: ActionId::EditOutput,
                label: "Edit output image location".into(),
                enabled: true,
                hint: "empty path means flash-only composition for overlays".into(),
            },
            ActionItem {
                id: ActionId::Save,
                label: "Save customised image".into(),
                enabled: save_enabled,
                hint: save_reason,
            },
            ActionItem {
                id: ActionId::Flash,
                label: selected_device
                    .map(|device| format!("Flash to {}", device.path))
                    .unwrap_or_else(|| "Flash to selected SD card".into()),
                enabled: flash_enabled,
                hint: flash_reason,
            },
            ActionItem {
                id: ActionId::Quit,
                label: "Quit".into(),
                enabled: true,
                hint: "quit when no write is in progress".into(),
            },
        ];
        if self.loaded_image.is_none()
            && self.draft.overlays.is_empty()
            && let Some((path, _)) = &self.saved_copy
        {
            actions.insert(
                0,
                ActionItem {
                    id: ActionId::OpenSaved,
                    label: format!(
                        "Open saved image: {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                    enabled: true,
                    hint: "verify and use as-is".into(),
                },
            );
        }
        actions
    }

    fn action_enabled(&mut self, id: ActionId) -> bool {
        match self.actions().into_iter().find(|action| action.id == id) {
            Some(action) if action.enabled => true,
            Some(action) => {
                self.notice = Some(action.hint);
                false
            }
            None => false,
        }
    }

    fn activate_control(&mut self, control: ControlId) {
        match control {
            ControlId::BrowseImage => self.open_browser(BrowserPurpose::Image),
            ControlId::DeviceList => {
                let Some(device) = self.devices.get(self.device_highlight).cloned() else {
                    return;
                };
                self.state_generation = self.state_generation.wrapping_add(1);
                self.pending_flash_intent = None;
                self.flash_armed = false;
                self.single_action_suppressed = false;
                self.selected_device = Some(device.clone());
                self.notice = Some(format!(
                    "Selected {} ({}). Press Flash to activate.",
                    device.path,
                    device.display_name()
                ));
                if self
                    .actions()
                    .iter()
                    .any(|action| action.id == ActionId::Flash && action.enabled)
                {
                    self.select_tab(Tab::Flash);
                    self.set_focus(ControlId::Flash);
                }
            }
            ControlId::Flash => {
                if self.action_enabled(ActionId::Flash) {
                    self.pending_flash_intent = None;
                    self.flash_armed = false;
                    self.single_action_suppressed = false;
                    self.notice = Some("Preparing reviewed Flash activation...".into());
                }
            }
            ControlId::OverlayList | ControlId::AddOverlay => {
                self.open_browser(BrowserPurpose::Overlay);
            }
            ControlId::RemoveOverlay => {
                if self.action_enabled(ActionId::RemoveOverlay) {
                    let index = self.draft.selected_overlay;
                    self.remove_overlay(index);
                    self.notice = Some("Removed overlay".into());
                }
            }
            ControlId::MoveOverlayUp => {
                if self.action_enabled(ActionId::MoveOverlayUp) {
                    let index = self.draft.selected_overlay;
                    self.move_overlay(index, true);
                }
            }
            ControlId::MoveOverlayDown => {
                if self.action_enabled(ActionId::MoveOverlayDown) {
                    let index = self.draft.selected_overlay;
                    self.move_overlay(index, false);
                }
            }
            ControlId::Preview => {
                if self.action_enabled(ActionId::Preview) && self.draft.plan.is_some() {
                    self.open_changes();
                }
            }
            ControlId::Output => self.open_browser(BrowserPurpose::Output),
            ControlId::Save => {
                if self.action_enabled(ActionId::Save) {
                    self.begin_save();
                }
            }
        }
    }

    fn begin_save(&mut self) {
        let (Some(image), Some(output)) = (
            self.image_info().map(|info| info.path.clone()),
            self.draft.output.clone(),
        ) else {
            self.notice = Some("select a base image and overlay first".into());
            return;
        };
        let request = DeployRequest {
            image,
            overlays: self.draft.overlays.clone(),
            deletions: self.draft.deletions.clone(),
            output: Some(output),
            flash: false,
            device: None,
        };
        self.begin_deploy(request);
    }

    pub(super) fn card_session_failed(&mut self, reason: String) {
        self.pending_flash_intent = None;
        self.set_devices(Vec::new(), None);
        self.tab = Tab::Flash;
        self.set_focus(ControlId::DeviceList);
        self.result_scroll = 0;
        self.modal = Some(Modal::Result {
            success: false,
            title: "Cannot confirm card".into(),
            lines: vec![
                reason,
                "Nothing was written. Close this dialog and select a card again after discovery refreshes.".into(),
            ],
        });
    }

    fn unique_selected_device(&self) -> Option<Device> {
        let selected = self.selected_device.as_ref()?;
        let mut matches = self
            .devices
            .iter()
            .filter(|current| current.path == selected.path && selected.same_snapshot(current));
        let current = matches.next()?;
        matches.next().is_none().then(|| current.clone())
    }

    /// Whether the visible dashboard is ready to arm the reviewed helper.
    pub fn ready_for_single_action(&self) -> bool {
        if self.single_action_suppressed
            || self.flash_armed
            || self.screen != Screen::Main
            || self.tab != Tab::Flash
            || self.focus() != ControlId::Flash
            || self.modal.is_some()
            || self.progress.is_some()
            || self.result.is_some()
            || self.pending_worker.is_some()
            || self.image_verification_pending()
        {
            return false;
        }
        let Some(device) = self.unique_selected_device() else {
            return false;
        };
        self.image_info()
            .is_some_and(|info| info.verification.deployable() && device.capacity >= info.size)
    }

    /// Bind one arm attempt to the displayed verified image and destination.
    pub fn arm_single_action(&mut self) -> Option<Device> {
        if !self.ready_for_single_action() {
            return None;
        }
        if let Some(intent) = &self.pending_flash_intent {
            return Some(intent.device.clone());
        }
        let device = self.unique_selected_device()?;
        let info = self.image_info()?.clone();
        if !(info.verification.deployable() && device.capacity >= info.size) {
            return None;
        }
        self.pending_flash_intent = Some(FlashIntent {
            generation: self.state_generation,
            device: device.clone(),
            image_path: info.path.clone(),
            image_sha256: info.sha256.clone(),
            image_size: info.size,
        });
        Some(device)
    }

    /// Mark the trusted helper as armed and waiting for the physical key.
    pub fn mark_flash_armed(&mut self) {
        self.flash_armed = true;
        self.notice = None;
    }

    /// Explicit cancellation by the user before any write.
    pub fn cancel_armed_flash(&mut self) {
        self.pending_flash_intent = None;
        self.flash_armed = false;
        self.single_action_suppressed = true;
        self.notice = Some("Flash cancelled; destination retained.".into());
    }

    /// A non-activation key observed by the helper is handled by the TUI.
    pub fn handle_forwarded_key(&mut self, key: KeyEvent) {
        self.pending_flash_intent = None;
        self.flash_armed = false;
        self.on_key(key);
    }

    /// Consume the helper-observed activation once and begin deployment.
    pub fn activate_armed_flash(&mut self) -> bool {
        let Some(intent) = self.pending_flash_intent.take() else {
            return false;
        };
        self.flash_armed = false;
        self.single_action_suppressed = false;
        let current_device = self.unique_selected_device();
        let image_matches = self.image_info().is_some_and(|info| {
            info.path == intent.image_path
                && info.sha256 == intent.image_sha256
                && info.size == intent.image_size
                && info.verification.deployable()
        });
        let device_matches = current_device.is_some_and(|device| {
            device.path == intent.device.path
                && device.capacity == intent.device.capacity
                && device.disk_seq == intent.device.disk_seq
                && device.serial == intent.device.serial
                && device.mounted == intent.device.mounted
                && device.partitions == intent.device.partitions
                && device.authorized_identity() == intent.device.authorized_identity()
        });
        if intent.generation != self.state_generation || !image_matches || !device_matches {
            self.notice = Some(
                "Displayed image or destination changed; Flash activation invalidated.".into(),
            );
            return false;
        }
        let request = DeployRequest {
            image: intent.image_path,
            overlays: Vec::new(),
            deletions: Vec::new(),
            output: None,
            flash: true,
            device: Some(intent.device),
        };
        self.begin_deploy(request);
        true
    }

    fn begin_deploy(&mut self, request: DeployRequest) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(cancel);
        self.progress = Some(ProgressState {
            request: request.clone(),
            stage: Stage::PreparingImage,
            done: 0,
            total: 0,
            message: "Preparing image".into(),
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
            cancel_requested: false,
            cancelled: false,
            started_at: std::time::Instant::now(),
            elapsed_seconds: 0.0,
        });
        self.pending_worker = Some(request);
        self.modal = None;
        self.screen = Screen::Progress;
    }

    /// Advance the measured operation clock while work is pending.
    pub fn update_progress_clock(&mut self) {
        if let Some(progress) = self.progress.as_mut() {
            let measured = progress.started_at.elapsed().as_secs_f64();
            if measured.is_finite() && measured > progress.elapsed_seconds {
                progress.elapsed_seconds = measured;
            }
        }
    }

    /// Apply one progress sample from the worker.
    pub fn apply_progress(&mut self, sample: PipelineProgress) {
        if let Some(progress) = self.progress.as_mut() {
            progress.stage = sample.stage;
            progress.done = sample.done;
            progress.total = sample.total;
            progress.message = sample.message;
            progress.bytes_per_second = sample.bytes_per_second;
            progress.eta_seconds = sample.eta_seconds;
        }
    }

    /// Complete or fail the active deployment on a dedicated result screen.
    pub fn finish_deploy(&mut self, result: Result<DeployResult, String>) {
        let Some(progress) = self.progress.as_ref() else {
            return;
        };
        let request = progress.request.clone();
        let elapsed_seconds = progress.elapsed_seconds;
        let bytes_per_second = progress.bytes_per_second;
        if request.flash {
            self.set_devices(
                Vec::new(),
                Some("Choose a destination card before flashing again.".into()),
            );
            self.tab = Tab::Flash;
            self.set_focus(ControlId::DeviceList);
        }
        self.result_scroll = 0;
        match result {
            Ok(result) => {
                let published = if request.output.is_some() && !result.flashed {
                    let path = std::path::absolute(&result.image_path)
                        .unwrap_or(result.image_path.clone());
                    let verification = raven_image::open_image(&path)
                        .map_err(|error| format!("{error:#}"))
                        .and_then(|opened| {
                            if opened.info.sha256 != result.image_sha256 {
                                return Err("published digest does not match composed image".into());
                            }
                            if opened.info.size != result.image_size {
                                return Err("published size does not match composed image".into());
                            }
                            if !(opened.info.verification.developer_modified
                                && opened.info.verification.deployable())
                            {
                                return Err(opened
                                    .info
                                    .verification
                                    .deployment_blocker()
                                    .unwrap_or_else(|| {
                                        "published sidecars are incomplete or inconsistent".into()
                                    }));
                            }
                            Ok(opened)
                        });
                    Some((path, verification))
                } else {
                    None
                };
                let mut lines = Vec::new();
                if let Some((path, verification)) = published {
                    match verification {
                        Ok(opened) => {
                            self.saved_copy = Some((path.clone(), result.image_sha256.clone()));
                            self.history.remember_image(&path);
                            if let Some(parent) = path.parent() {
                                self.history.set_directory(DirectorySlot::Image, parent);
                            }
                            self.loaded_image = Some(opened);
                            self.image_error = None;
                            let applied = self.draft.overlays == request.overlays
                                && self.draft.output == request.output;
                            if applied {
                                self.draft = Draft::default();
                                self.draft_generation = self.draft_generation.wrapping_add(1);
                                self.plan_request = None;
                                self.plan_loading = None;
                            } else {
                                self.recompute_plan();
                            }
                            self.tab = Tab::Flash;
                            let ready = self
                                .actions()
                                .iter()
                                .any(|action| action.id == ActionId::Flash && action.enabled);
                            if ready {
                                self.set_focus(ControlId::Flash);
                            } else {
                                self.set_focus(ControlId::DeviceList);
                            }
                            lines.push(format!(
                                "Saved: {}",
                                path.file_name().unwrap_or_default().to_string_lossy()
                            ));
                            lines.push(format!("Location: {}", path.display()));
                            lines.push(
                                "No card was written. The verified copy is selected on the Flash tab."
                                    .into(),
                            );
                            self.show_result(ResultState {
                                success: true,
                                title: "Image saved".into(),
                                lines,
                                flashed: false,
                                safe_removal: false,
                                image_name: path
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| path.display().to_string()),
                                image_path: path,
                                destination: None,
                                bytes: result.image_size,
                                sha256: result.image_sha256.clone(),
                                elapsed_seconds,
                                bytes_per_second,
                                writing_seconds: result.writing_seconds,
                                verification_seconds: result.verification_seconds,
                                total_seconds: result.total_seconds.max(elapsed_seconds),
                                verified_bytes: result.verified_bytes,
                                overlay_operations: result.overlay_operations,
                            });
                            if let Some(progress) = self.progress.as_mut() {
                                progress.cancel_requested = false;
                            }
                            return;
                        }
                        Err(error) => {
                            self.tab = Tab::Customise;
                            self.set_focus(ControlId::Save);
                            lines.push(format!("Published image verification failed: {error}"));
                            lines.push(String::new());
                            lines.push("No incomplete output is published as successful.".into());
                            self.show_result(ResultState {
                                success: false,
                                title: "Image save verification failed".into(),
                                lines,
                                flashed: false,
                                safe_removal: false,
                                image_name: request
                                    .image
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                                image_path: request.image.clone(),
                                destination: None,
                                bytes: result.image_size,
                                sha256: result.image_sha256.clone(),
                                elapsed_seconds,
                                bytes_per_second,
                                writing_seconds: result.writing_seconds,
                                verification_seconds: result.verification_seconds,
                                total_seconds: result.total_seconds.max(elapsed_seconds),
                                verified_bytes: result.verified_bytes,
                                overlay_operations: result.overlay_operations,
                            });
                            if let Some(progress) = self.progress.as_mut() {
                                progress.cancel_requested = false;
                            }
                            return;
                        }
                    }
                } else if request.overlays.is_empty() {
                    lines.push(format!("Image: {}", result.image_path.display()));
                } else {
                    lines.push("Temporary image only. No copy was saved.".into());
                }
                if !result.flashed && request.output.is_none() {
                    lines.push("No card was written. Overlays are included in the copy.".into());
                }
                lines.push(format!("SHA-256: {}", result.image_sha256));
                lines.push(format!(
                    "Size: {} bytes ({})",
                    result.image_size,
                    raven_image::human_bytes(result.image_size)
                ));
                if result.composed.is_some() {
                    lines.push(format!("Overlay operations: {}", result.overlay_operations));
                }
                let destination = request.device.as_ref().map(|device| {
                    format!(
                        "{} · {} · {} bytes",
                        device.path,
                        device.display_name(),
                        device.capacity
                    )
                });
                let safe_removal = result.flashed;
                if result.flashed {
                    lines.push(format!(
                        "Destination: {}",
                        request
                            .device
                            .as_ref()
                            .map(|device| device.path.as_str())
                            .unwrap_or("device")
                    ));
                    lines.push(
                        "All writes flushed and every written byte verified by read-back.".into(),
                    );
                    lines.push("Remove the card safely before booting.".into());
                }
                self.show_result(ResultState {
                    success: true,
                    title: if result.flashed {
                        "Deployment complete".into()
                    } else {
                        "Image saved".into()
                    },
                    lines,
                    flashed: result.flashed,
                    safe_removal,
                    image_name: result
                        .image_path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| result.image_path.display().to_string()),
                    image_path: result.image_path.clone(),
                    destination,
                    bytes: result.image_size,
                    sha256: result.image_sha256.clone(),
                    elapsed_seconds,
                    bytes_per_second,
                    writing_seconds: result.writing_seconds,
                    verification_seconds: result.verification_seconds,
                    total_seconds: result.total_seconds.max(elapsed_seconds),
                    verified_bytes: result.verified_bytes,
                    overlay_operations: result.overlay_operations,
                });
            }
            Err(error) => {
                let cancelled = error.contains("cancelled");
                let lines = vec![
                    error.clone(),
                    String::new(),
                    if request.flash && cancelled {
                        "Cancelled before writing. The card was not modified.".to_owned()
                    } else if request.flash {
                        "If a write started, treat the card as incomplete. Do not boot it."
                            .to_owned()
                    } else {
                        "No incomplete output is published as successful.".to_owned()
                    },
                ];
                if !request.flash {
                    self.tab = Tab::Customise;
                    self.set_focus(ControlId::Save);
                }
                let destination = request.device.as_ref().map(|device| {
                    format!(
                        "{} · {} · {} bytes",
                        device.path,
                        device.display_name(),
                        device.capacity
                    )
                });
                self.show_result(ResultState {
                    success: false,
                    title: if cancelled {
                        "Cancelled".into()
                    } else {
                        "Deployment failed".into()
                    },
                    lines,
                    flashed: request.flash,
                    safe_removal: false,
                    image_name: request
                        .image
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    image_path: request.image.clone(),
                    destination,
                    bytes: 0,
                    sha256: String::new(),
                    elapsed_seconds,
                    bytes_per_second,
                    writing_seconds: 0.0,
                    verification_seconds: 0.0,
                    total_seconds: elapsed_seconds,
                    verified_bytes: 0,
                    overlay_operations: 0,
                });
            }
        }
        if let Some(progress) = self.progress.as_mut() {
            progress.cancel_requested = false;
        }
    }

    fn show_result(&mut self, state: ResultState) {
        self.last_result = Some(state.lines.join("\n"));
        self.result_scroll = 0;
        self.result_choice = ResultChoice::Done;
        self.result = Some(state);
        self.modal = None;
        self.screen = Screen::Result;
    }

    fn dismiss_result(&mut self) {
        self.modal = None;
        self.result = None;
        self.result_choice = ResultChoice::Done;
        self.progress = None;
        self.cancel_flag = None;
        self.screen = Screen::Main;
    }

    fn flash_another(&mut self) {
        let Some(result) = self.result.as_ref() else {
            return;
        };
        if !(result.success && result.flashed) {
            return;
        }
        self.result = None;
        self.result_choice = ResultChoice::Done;
        self.progress = None;
        self.cancel_flag = None;
        self.modal = None;
        self.selected_device = None;
        self.tab = Tab::Flash;
        self.set_focus(ControlId::DeviceList);
        self.screen = Screen::Main;
        self.notice = Some("Choose a destination card before flashing again.".into());
    }

    fn handle_result_key(&mut self, key: KeyEvent) {
        let max_scroll = self.result.as_ref().map_or(0, |result| {
            result
                .lines
                .len()
                .saturating_add(result.sha256.len() / 32)
                .saturating_add(4)
        });
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.result_scroll = self.result_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.result_scroll = self.result_scroll.saturating_add(1).min(max_scroll);
            }
            KeyCode::PageUp => {
                self.result_scroll = self.result_scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                self.result_scroll = self.result_scroll.saturating_add(10).min(max_scroll);
            }
            KeyCode::Home => self.result_scroll = 0,
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                let can_flash_another = self
                    .result
                    .as_ref()
                    .is_some_and(|result| result.success && result.flashed);
                if can_flash_another {
                    self.result_choice = if self.result_choice == ResultChoice::Done {
                        ResultChoice::FlashAnother
                    } else {
                        ResultChoice::Done
                    };
                }
            }
            KeyCode::Enter => {
                if self.result_choice == ResultChoice::FlashAnother {
                    self.flash_another();
                } else {
                    self.dismiss_result();
                }
            }
            KeyCode::Esc => self.dismiss_result(),
            KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    /// Request cancellation before any destructive write starts.
    pub fn request_cancel(&mut self) {
        let Some(progress) = self.progress.as_mut() else {
            return;
        };
        let safe = matches!(
            progress.stage,
            Stage::PreparingImage
                | Stage::ApplyingOverlay
                | Stage::VerifyingImage
                | Stage::Unmounting
                | Stage::Revalidating
        );
        if safe {
            progress.cancel_requested = true;
            if let Some(flag) = &self.cancel_flag {
                flag.store(true, Ordering::Relaxed);
            }
            self.notice = Some("Cancellation requested".into());
        } else {
            self.notice =
                Some("Write or verification in progress; cancellation is not safe".into());
        }
    }

    /// Read-only image information lines for the `i` popup.
    pub fn image_details_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(path) = self.pending_image_path() {
            lines.push(format!("Verification pending  {}", path.display()));
        }
        match &self.loaded_image {
            Some(opened) => {
                let info = &opened.info;
                lines.push(format!(
                    "Declared architecture {}",
                    info.architecture.as_deref().unwrap_or("(unknown)")
                ));
                match raven_overlay::detect_image_arch(opened) {
                    Ok((Some(arch), Some(source))) => {
                        lines.push(format!("Derived architecture  {arch} (from {source})"))
                    }
                    _ => {
                        if let Some(arch) = self
                            .draft
                            .plan
                            .as_ref()
                            .and_then(|plan| plan.target_arch.map(|arch| arch.label()))
                        {
                            lines.push(format!("Derived architecture  {arch} (from overlay plan)"));
                        } else {
                            lines.push("Derived architecture  (unknown)".into());
                        }
                    }
                }
                lines.push(String::new());
                lines.extend(crate::cli::inspection_lines(opened, true));
                if let Some(reason) = info.verification.deployment_blocker() {
                    lines.push(format!("Deployment blocker    {reason}"));
                }
            }
            None => lines.push("No verified image loaded.".into()),
        }
        if let Some(error) = &self.image_error {
            lines.push(format!("Image error           {error}"));
        }
        lines
    }

    /// Snapshot corresponding to the highlighted destination.
    pub fn highlighted_media_snapshot(&self) -> Option<MediaSnapshot> {
        let device = self.devices.get(self.device_highlight)?;
        if let Some(snapshot) = self.media_snapshots.iter().find(|snapshot| {
            snapshot.path == device.path
                && snapshot.identity.disk_sequence == Some(device.disk_seq)
                && snapshot.capacity_bytes == Some(device.capacity)
        }) {
            return Some(snapshot.clone());
        }
        let mut snapshot = MediaSnapshot::synthetic(
            &device.name,
            &device.vendor,
            &device.model,
            device.capacity,
            raven_flash_core::MediaKind::Unknown,
        );
        snapshot.path = device.path.clone();
        snapshot.transport = Some(device.transport.clone());
        snapshot.identity.serial = Some(device.serial.clone());
        snapshot.identity.disk_sequence = Some(device.disk_seq);
        snapshot.mounts = device
            .mounted
            .iter()
            .map(|point| raven_flash_core::MountRecord {
                device_path: device.path.clone(),
                mount_point: point.clone(),
                mount_id: None,
                file_system: None,
                read_only: None,
            })
            .collect();
        snapshot.mount_state = raven_flash_core::MountState::from_points(device.mounted.clone());
        snapshot.partitions = device
            .partitions
            .iter()
            .enumerate()
            .filter_map(|(index, partition)| {
                let mut row = raven_flash_core::PartitionSnapshot::new(
                    partition.path.clone(),
                    Some(index as u32 + 1),
                    partition.start_lba,
                    partition.sectors,
                    512,
                )
                .ok()?;
                row.filesystem = Some(partition.signature.clone());
                Some(row)
            })
            .collect();
        Some(snapshot)
    }

    fn invalidate_media_detail(&mut self) {
        self.media_detail_generation = self.media_detail_generation.wrapping_add(1);
        self.media_detail_request = None;
        self.media_detail = None;
        self.media_detail_target = None;
    }

    /// Open the read-only inspector bound to the highlighted device snapshot.
    pub fn open_media_inspector(&mut self) {
        let Some(device) = self.devices.get(self.device_highlight).cloned() else {
            self.notice = Some("Highlight a destination card first.".into());
            return;
        };
        let Some(snapshot) = self.highlighted_media_snapshot() else {
            self.notice = Some("No media snapshot is available for this card.".into());
            return;
        };
        self.media_inspector_device = Some(device);
        self.media_files_partition = snapshot
            .partitions
            .iter()
            .filter(|partition| partition.index.is_some())
            .max_by_key(|partition| partition.size_bytes)
            .and_then(|partition| partition.index)
            .unwrap_or(1);
        self.media_files_path = "/".into();
        self.media_files_selected = 0;
        self.media_files_preview_path = None;
        self.media_inspector_snapshot = Some(snapshot);
        self.invalidate_media_detail();
        self.modal = Some(Modal::MediaInfo {
            tab: MediaTab::Overview,
            scroll: 0,
        });
    }

    fn close_media_inspector(&mut self) {
        self.modal = None;
        self.media_inspector_device = None;
        self.media_inspector_snapshot = None;
        self.media_files_path = "/".into();
        self.media_files_selected = 0;
        self.media_files_preview_path = None;
        self.invalidate_media_detail();
    }

    fn queue_media_detail(&mut self, request: MediaDetailRequest) {
        let fallback = self.highlighted_media_snapshot();
        let Some(snapshot) = self
            .media_inspector_snapshot
            .clone()
            .or_else(|| fallback.clone())
        else {
            self.media_detail = Some(Err(MediaError::NotFound(
                "no highlighted media snapshot".into(),
            )));
            return;
        };
        self.media_detail_generation = self.media_detail_generation.wrapping_add(1);
        self.media_detail_request = None;
        self.media_detail_target = Some(snapshot.path.clone());
        self.media_detail = None;
        self.media_detail_request = Some((self.media_detail_generation, snapshot, request));
    }

    /// Explicitly request the bounded read-only file listing for the Files tab.
    pub fn request_media_files_preview(&mut self) {
        let partition_index = self.media_files_partition;
        let path = self.media_files_path.clone();
        self.media_files_preview_path = None;
        self.queue_media_detail(MediaDetailRequest::ListFiles {
            partition_index,
            path,
            max_entries: None,
        });
    }

    /// Take one queued explicit media detail request.
    pub fn take_media_detail_request(
        &mut self,
    ) -> Option<(u64, MediaSnapshot, MediaDetailRequest)> {
        self.media_detail_request.take()
    }

    /// Apply an explicit media detail result only if it matches the live target.
    pub fn apply_media_detail(
        &mut self,
        generation: u64,
        path: &str,
        result: Result<MediaDetailResponse, MediaError>,
    ) {
        let target_matches = if let Some(snapshot) = &self.media_inspector_snapshot {
            snapshot.path == path
        } else {
            self.devices
                .get(self.device_highlight)
                .is_some_and(|device| device.path == path)
        };
        if generation != self.media_detail_generation
            || self.media_detail_target.as_deref() != Some(path)
            || !target_matches
        {
            return;
        }
        if let Ok(MediaDetailResponse::Files(listing)) = &result {
            self.media_files_path = listing.path.clone();
            self.media_files_partition = listing.partition_index;
            self.media_files_selected = self
                .media_files_selected
                .min(listing.entries.len().saturating_sub(1));
            self.media_files_preview_path = None;
        }
        self.media_detail = Some(result);
    }

    fn media_inspector_partitions(&self) -> Vec<u32> {
        let Some(snapshot) = &self.media_inspector_snapshot else {
            return vec![self.media_files_partition];
        };
        let mut indices: Vec<u32> = snapshot
            .partitions
            .iter()
            .filter_map(|partition| partition.index)
            .collect();
        if indices.is_empty() {
            indices.push(self.media_files_partition);
        }
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    /// Read-only media inspector lines for the captured destination snapshot.
    pub fn media_info_lines(&self, tab: MediaTab) -> Vec<String> {
        let device = self
            .media_inspector_device
            .as_ref()
            .or_else(|| self.devices.get(self.device_highlight));
        let Some(device) = device else {
            return vec!["No eligible destination highlighted.".into()];
        };
        let snapshot = self.media_inspector_snapshot.as_ref();
        match tab {
            MediaTab::Overview => {
                let vendor = snapshot
                    .and_then(|item| item.vendor.as_deref())
                    .unwrap_or(device.vendor.as_str());
                let model = snapshot
                    .and_then(|item| item.model.as_deref())
                    .unwrap_or(device.model.as_str());
                let media_type = snapshot
                    .map(|item| item.kind.as_str().to_owned())
                    .unwrap_or_else(|| {
                        if device.name.starts_with("mmcblk") {
                            "SD card".into()
                        } else {
                            "Removable flash media".into()
                        }
                    });
                let transport = snapshot
                    .and_then(|item| item.transport.as_deref())
                    .unwrap_or(device.transport.as_str());
                let capacity = snapshot
                    .and_then(|item| item.capacity_bytes)
                    .unwrap_or(device.capacity);
                let sector = snapshot
                    .and_then(|item| item.logical_sector_size_bytes)
                    .map(|size| format!("{size} bytes"))
                    .unwrap_or_else(|| "Unknown".into());
                let mounts = match snapshot.map(|item| &item.mount_state) {
                    Some(raven_flash_core::MountState::Unmounted) => "Not mounted".to_owned(),
                    Some(raven_flash_core::MountState::Mounted { points }) => points.join(", "),
                    Some(raven_flash_core::MountState::Unknown) => "Unknown".to_owned(),
                    None if device.mounted.is_empty() => "Not mounted".to_owned(),
                    None => device.mounted.join(", "),
                };
                let mut lines = vec![
                    "Hardware".into(),
                    format!("Manufacturer       {}", vendor),
                    format!("Model              {}", model),
                    format!("Media              {media_type}"),
                    format!("Connection         {transport}"),
                ];
                if let Some(reader) = snapshot.and_then(|item| item.reader.as_ref()) {
                    let label = format!(
                        "{} {}",
                        reader.manufacturer.as_deref().unwrap_or("Unknown"),
                        reader.model.as_deref().unwrap_or("")
                    );
                    lines.push(format!("Reader             {}", label.trim()));
                    if let Some(usb) = &reader.usb_identifier {
                        lines.push(format!("USB identifier     {usb}"));
                    }
                    if let Some(serial) = &reader.serial {
                        lines.push(format!("Reader serial      {serial}"));
                    }
                    if let Some(slots) = reader.slot_count {
                        lines.push(format!("Reader slots       {slots}"));
                    }
                }
                let serial = snapshot
                    .and_then(|item| item.identity.serial.as_deref())
                    .unwrap_or(device.serial.as_str());
                lines.push(format!("Serial             {serial}"));
                if let Some(cid) = snapshot.and_then(|item| item.identity.cid.as_deref()) {
                    lines.push(format!("CID                {cid}"));
                }
                let disk_seq = snapshot
                    .and_then(|item| item.identity.disk_sequence)
                    .unwrap_or(device.disk_seq);
                lines.push(format!("Disk sequence      {disk_seq}"));
                lines.push(format!(
                    "Capacity           {} · {} · {} bytes",
                    decimal_bytes(capacity),
                    raven_image::human_bytes(capacity),
                    capacity
                ));
                lines.push(format!("Sector size        {sector}"));
                lines.push(format!("Mount              {mounts}"));
                if let Some(read_only) = snapshot.and_then(|item| item.read_only) {
                    lines.push(format!(
                        "Write protection   {}",
                        if read_only { "read-only" } else { "writable" }
                    ));
                }
                lines.push(String::new());
                lines.push("Existing installation".into());
                let installation = snapshot.map(|item| &item.installation);
                let install = |value: Option<&str>| value.unwrap_or("Unknown").to_owned();
                lines.push(format!(
                    "Operating system   {}",
                    install(installation.and_then(|item| item.operating_system.as_deref()))
                ));
                if let Some(version) = installation.and_then(|item| item.version.as_deref()) {
                    lines.push(format!("OS version         {version}"));
                }
                lines.push(format!(
                    "Architecture       {}",
                    install(installation.and_then(|item| item.architecture.as_deref()))
                ));
                lines.push(format!(
                    "Platform           {}",
                    install(installation.and_then(|item| item.platform.as_deref()))
                ));
                lines.push(format!(
                    "Partition table    {}",
                    snapshot
                        .and_then(|item| item.partition_table.as_deref())
                        .unwrap_or("Unknown")
                ));
                let partitions = snapshot
                    .map(|item| item.partitions.clone())
                    .unwrap_or_default();
                if partitions.is_empty() {
                    lines.push(format!("Partitions         {}", device.partitions.len()));
                } else {
                    lines.push(format!("Partitions         {}", partitions.len()));
                    for partition in &partitions {
                        let filesystem = partition.filesystem.as_deref().unwrap_or("Unknown");
                        let label = partition
                            .label
                            .as_deref()
                            .map(|label| format!(" · label {label}"))
                            .unwrap_or_default();
                        lines.push(format!(
                            "  {} · {} · {}{} · {} bytes",
                            partition.device_path,
                            filesystem,
                            raven_image::human_bytes(partition.size_bytes),
                            label,
                            partition.size_bytes
                        ));
                    }
                }
                lines
            }
            MediaTab::Partitions => {
                let snapshot_parts = snapshot.map(|item| item.partitions.as_slice());
                if let Some(partitions) = snapshot_parts {
                    if partitions.is_empty() {
                        vec![
                            format!("Destination        {}", device.path),
                            "No partition details available for this snapshot.".into(),
                        ]
                    } else {
                        let mut lines = vec![
                            "Partition geometry".into(),
                            format!("Destination        {}", device.path),
                            String::new(),
                        ];
                        for partition in partitions {
                            let signature = partition.filesystem.as_deref().unwrap_or("Unknown");
                            let mount = match &partition.mount_state {
                                raven_flash_core::MountState::Unmounted => "unmounted",
                                raven_flash_core::MountState::Mounted { .. } => "mounted",
                                raven_flash_core::MountState::Unknown => "mount unknown",
                            };
                            lines.push(format!(
                                "{}  start LBA {}  sectors {}  signature {}  size {} bytes  {}  {}",
                                partition.device_path,
                                partition.start_lba,
                                partition.sector_count,
                                signature,
                                partition.size_bytes,
                                partition
                                    .label
                                    .as_deref()
                                    .map(|label| format!("label {label}"))
                                    .unwrap_or_else(|| "no label".into()),
                                mount
                            ));
                        }
                        lines
                    }
                } else if device.partitions.is_empty() {
                    vec![
                        format!("Destination        {}", device.path),
                        "No partition details available for this snapshot.".into(),
                    ]
                } else {
                    let mut lines = vec![
                        "Partition geometry".into(),
                        format!("Destination        {}", device.path),
                        String::new(),
                    ];
                    for partition in &device.partitions {
                        lines.push(format!(
                            "{}  start LBA {}  sectors {}  signature {}",
                            partition.path,
                            partition.start_lba,
                            partition.sectors,
                            if partition.signature.is_empty() {
                                "Unknown"
                            } else {
                                partition.signature.as_str()
                            }
                        ));
                    }
                    lines
                }
            }
            MediaTab::Files => match &self.media_detail {
                None => vec![
                    format!("Destination        {}", device.path),
                    "Requesting bounded read-only filesystem preview...".into(),
                    "No automatic mount or write is performed.".into(),
                ],
                Some(Err(error)) => {
                    let mut lines = vec![
                        format!("Destination        {}", device.path),
                        format!("Preview unavailable: {error}"),
                        "No mount, write or repeated authorization was attempted.".into(),
                    ];
                    if self.media_files_preview_path.is_some() {
                        lines.push("Backspace returns to the file listing.".into());
                    }
                    lines
                }
                Some(Ok(MediaDetailResponse::Files(listing))) => {
                    let partitions = self.media_inspector_partitions();
                    let position = partitions
                        .iter()
                        .position(|index| *index == listing.partition_index)
                        .map(|index| index + 1)
                        .unwrap_or(1);
                    let mut lines = vec![
                        format!("Destination        {}", device.path),
                        format!(
                            "Partition          {} of {}",
                            listing.partition_index,
                            partitions.len().max(position)
                        ),
                        format!("Path               {}", listing.path),
                        format!("Filesystem         {}", listing.filesystem),
                        "Entries".into(),
                    ];
                    if listing.entries.is_empty() {
                        lines.push("Directory is empty.".into());
                    }
                    for (index, entry) in listing.entries.iter().enumerate() {
                        let kind = match entry.kind {
                            raven_flash_core::EntryKind::File => "file",
                            raven_flash_core::EntryKind::Directory => "dir",
                            raven_flash_core::EntryKind::Symlink => "link",
                            raven_flash_core::EntryKind::Other => "other",
                            raven_flash_core::EntryKind::Unknown => "unknown",
                        };
                        let marker = if index == self.media_files_selected {
                            "> "
                        } else {
                            "  "
                        };
                        let mut line = format!("{marker}{kind:<5} {}", entry.name);
                        if let Some(size) = entry.size_bytes {
                            line.push_str(&format!(" · {} bytes", size));
                        }
                        if let Some(mode) = entry.mode {
                            line.push_str(&format!(" · {:04o}", mode));
                        }
                        if let Some(link) = &entry.link_target {
                            line.push_str(&format!(" -> {link}"));
                        }
                        lines.push(line);
                    }
                    if listing.truncated {
                        lines.push("Listing truncated to the configured bound.".into());
                    }
                    lines.push(String::new());
                    lines.push("Enter open   Backspace parent   [ ] partition   Esc close".into());
                    lines
                }
                Some(Ok(MediaDetailResponse::File(preview))) => {
                    let mut lines = vec![
                        format!("File               {}", preview.path),
                        format!("Filesystem         {}", preview.filesystem),
                        format!(
                            "Size               {} bytes",
                            preview.size_bytes.unwrap_or(0)
                        ),
                    ];
                    if preview.text.is_empty() {
                        lines.push("(empty file)".into());
                    } else {
                        lines.extend(
                            preview
                                .text
                                .lines()
                                .map(|line| raven_flash_core::sanitize_display(line, 512)),
                        );
                    }
                    if preview.truncated {
                        lines.push("Preview truncated to the configured byte bound.".into());
                    }
                    lines.push("Backspace returns to the file listing.".into());
                    lines
                }
                Some(Ok(MediaDetailResponse::Unsupported(unsupported))) => vec![
                    format!("Path               {}", unsupported.path),
                    format!(
                        "Partition          {} · {} bytes",
                        unsupported.partition.device_path, unsupported.partition.size_bytes
                    ),
                    format!("Preview            {}", unsupported.explanation),
                ],
                Some(Ok(MediaDetailResponse::Overview(_)))
                | Some(Ok(MediaDetailResponse::Partitions(_))) => vec![
                    format!("Destination        {}", device.path),
                    "Select Files again to request the bounded read-only listing.".into(),
                ],
            },
        }
    }

    /// Build diagnostics lines for the `v` modal.
    pub fn diagnostics_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        match &self.loaded_image {
            Some(opened) => {
                lines.extend(crate::cli::inspection_lines(opened, true));
            }
            None => {
                lines.push("No image selected.".into());
                if let Some((path, _)) = &self.saved_copy {
                    lines.push(format!("Saved image: {}", path.display()));
                }
            }
        }
        if let Some(error) = &self.image_error {
            lines.push(format!("Base image error: {error}"));
        }
        if !self.draft.overlays.is_empty() {
            lines.push(String::new());
            lines.push("Overlays (priority order):".into());
            for (index, overlay) in self.draft.overlays.iter().enumerate() {
                lines.push(format!("  {}. {}", index + 1, overlay.display()));
            }
        }
        if let Some(plan) = &self.draft.plan {
            lines.push(String::new());
            lines.extend(crate::cli::preview_lines(plan, true));
        }
        if let Some(error) = &self.draft.plan_error {
            lines.push(format!("Plan error: {error}"));
        }
        if let Some(note) = &self.devices_note {
            lines.extend(note.lines().map(str::to_owned));
        }
        if !self.devices.is_empty() {
            lines.push(String::new());
            lines.push("Eligible devices:".into());
            for device in &self.devices {
                lines.push(device.summary());
                lines.extend(device.detail_lines());
            }
        }
        if let Some(result) = &self.last_result {
            lines.push(String::new());
            lines.push("Last operation:".into());
            lines.extend(result.lines().map(str::to_owned));
        }
        lines
    }

    /// Handle a key event and mutate state.
    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            self.handle_interrupt();
            return;
        }
        // The topmost popup owns its input until closed. A closing key is
        // consumed here and can never reach the tab underneath.
        if self.modal.is_some() {
            self.handle_modal_key(key);
            return;
        }
        if key.code == KeyCode::F(1) {
            self.modal = Some(Modal::Help { scroll: 0 });
            return;
        }
        match self.screen {
            Screen::Main => self.handle_main_key(key),
            Screen::Browser => self.handle_browser_key(key),
            Screen::Preview => self.handle_preview_key(key),
            Screen::Progress => self.handle_progress_key(key),
            Screen::Result => self.handle_result_key(key),
        }
    }

    fn handle_interrupt(&mut self) {
        match self.screen {
            Screen::Progress if self.modal.is_none() => self.request_cancel(),
            _ => {
                if self.modal.is_none() {
                    self.modal = Some(Modal::Quit { choice: YesNo::No });
                }
            }
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent) {
        let modal = self.modal.take();
        match modal {
            Some(Modal::Help { mut scroll }) => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::F(1) => {}
                KeyCode::Up | KeyCode::Char('k') => {
                    scroll = scroll.saturating_sub(1);
                    self.modal = Some(Modal::Help { scroll });
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    scroll = scroll.saturating_add(1).min(48);
                    self.modal = Some(Modal::Help { scroll });
                }
                KeyCode::PageUp => {
                    scroll = scroll.saturating_sub(10);
                    self.modal = Some(Modal::Help { scroll });
                }
                KeyCode::PageDown => {
                    scroll = scroll.saturating_add(10).min(48);
                    self.modal = Some(Modal::Help { scroll });
                }
                _ => self.modal = Some(Modal::Help { scroll }),
            },
            Some(Modal::Diagnostics { mut scroll }) => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('v') => {}
                KeyCode::Up | KeyCode::Char('k') => {
                    scroll = scroll.saturating_sub(1);
                    self.modal = Some(Modal::Diagnostics { scroll });
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max = self.diagnostics_lines().len().saturating_sub(1);
                    scroll = scroll.saturating_add(1).min(max);
                    self.modal = Some(Modal::Diagnostics { scroll });
                }
                KeyCode::PageUp => {
                    scroll = scroll.saturating_sub(10);
                    self.modal = Some(Modal::Diagnostics { scroll });
                }
                KeyCode::PageDown => {
                    let max = self.diagnostics_lines().len().saturating_sub(1);
                    scroll = scroll.saturating_add(10).min(max);
                    self.modal = Some(Modal::Diagnostics { scroll });
                }
                _ => self.modal = Some(Modal::Diagnostics { scroll }),
            },
            Some(Modal::ImageInfo { mut scroll }) => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('i') => {}
                KeyCode::Up | KeyCode::Char('k') => {
                    scroll = scroll.saturating_sub(1);
                    self.modal = Some(Modal::ImageInfo { scroll });
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max = self.image_details_lines().len().saturating_sub(1);
                    scroll = scroll.saturating_add(1).min(max);
                    self.modal = Some(Modal::ImageInfo { scroll });
                }
                KeyCode::PageUp => {
                    scroll = scroll.saturating_sub(10);
                    self.modal = Some(Modal::ImageInfo { scroll });
                }
                KeyCode::PageDown => {
                    let max = self.image_details_lines().len().saturating_sub(1);
                    scroll = scroll.saturating_add(10).min(max);
                    self.modal = Some(Modal::ImageInfo { scroll });
                }
                _ => self.modal = Some(Modal::ImageInfo { scroll }),
            },
            Some(Modal::Quit { mut choice }) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {}
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                    choice = if choice == YesNo::Yes {
                        YesNo::No
                    } else {
                        YesNo::Yes
                    };
                    self.modal = Some(Modal::Quit { choice });
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.should_quit = true;
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {}
                KeyCode::Enter => {
                    if choice == YesNo::Yes {
                        self.should_quit = true;
                    }
                }
                _ => self.modal = Some(Modal::Quit { choice }),
            },
            Some(Modal::MediaInfo {
                mut tab,
                mut scroll,
            }) => {
                let listing = match &self.media_detail {
                    Some(Ok(MediaDetailResponse::Files(listing))) => Some(listing.clone()),
                    _ => None,
                };
                if tab == MediaTab::Files {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('i') => {
                            self.close_media_inspector();
                        }
                        KeyCode::Enter => {
                            if let Some(listing) = listing {
                                if let Some(entry) =
                                    listing.entries.get(self.media_files_selected).cloned()
                                {
                                    let child_path = if listing.path == "/" {
                                        format!("/{}", entry.name)
                                    } else {
                                        format!("{}/{}", listing.path, entry.name)
                                    };
                                    match entry.kind {
                                        raven_flash_core::EntryKind::Directory => {
                                            self.media_files_path = child_path;
                                            self.media_files_selected = 0;
                                            self.request_media_files_preview();
                                        }
                                        raven_flash_core::EntryKind::File
                                        | raven_flash_core::EntryKind::Symlink => {
                                            self.media_files_preview_path =
                                                Some(child_path.clone());
                                            self.queue_media_detail(
                                                MediaDetailRequest::PreviewFile {
                                                    partition_index: listing.partition_index,
                                                    path: child_path,
                                                    max_bytes: None,
                                                },
                                            );
                                        }
                                        _ => {
                                            self.notice = Some(
                                                "Only regular files and directories can be previewed."
                                                    .into(),
                                            );
                                        }
                                    }
                                    scroll = 0;
                                    self.modal = Some(Modal::MediaInfo { tab, scroll });
                                } else {
                                    self.close_media_inspector();
                                }
                            } else {
                                self.close_media_inspector();
                            }
                        }
                        KeyCode::Backspace => {
                            if self.media_files_preview_path.take().is_some() {
                                self.request_media_files_preview();
                                scroll = 0;
                            } else if self.media_files_path != "/" {
                                let parent = self
                                    .media_files_path
                                    .rsplit_once('/')
                                    .map(|(parent, _)| {
                                        if parent.is_empty() {
                                            "/".into()
                                        } else {
                                            parent.into()
                                        }
                                    })
                                    .unwrap_or_else(|| "/".into());
                                self.media_files_path = parent;
                                self.media_files_selected = 0;
                                self.request_media_files_preview();
                                scroll = 0;
                            }
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::Char('[') | KeyCode::Char(']') => {
                            let partitions = self.media_inspector_partitions();
                            if partitions.len() > 1 {
                                let position = partitions
                                    .iter()
                                    .position(|index| *index == self.media_files_partition)
                                    .unwrap_or(0);
                                let next = if key.code == KeyCode::Char(']') {
                                    (position + 1) % partitions.len()
                                } else {
                                    (position + partitions.len() - 1) % partitions.len()
                                };
                                self.media_files_partition = partitions[next];
                                self.media_files_path = "/".into();
                                self.media_files_selected = 0;
                                self.request_media_files_preview();
                                scroll = 0;
                            }
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::Left | KeyCode::BackTab => {
                            tab = tab.previous();
                            scroll = 0;
                            self.invalidate_media_detail();
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::Right | KeyCode::Tab => {
                            tab = tab.next();
                            scroll = 0;
                            self.invalidate_media_detail();
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            if listing.is_some() {
                                self.media_files_selected =
                                    self.media_files_selected.saturating_sub(1);
                                scroll = self.media_files_selected.saturating_sub(2);
                            } else {
                                scroll = scroll.saturating_sub(1);
                            }
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if let Some(listing) = &listing {
                                let last = listing.entries.len().saturating_sub(1);
                                self.media_files_selected =
                                    (self.media_files_selected + 1).min(last);
                                scroll = self.media_files_selected.saturating_sub(2);
                            } else {
                                scroll = scroll.saturating_add(1).min(64);
                            }
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::PageUp => {
                            scroll = scroll.saturating_sub(10);
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::PageDown => {
                            scroll = scroll.saturating_add(10).min(64);
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        _ => self.modal = Some(Modal::MediaInfo { tab, scroll }),
                    }
                } else {
                    match key.code {
                        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char('i') => {
                            self.close_media_inspector();
                        }
                        KeyCode::Left | KeyCode::BackTab => {
                            tab = tab.previous();
                            scroll = 0;
                            self.invalidate_media_detail();
                            if tab == MediaTab::Files {
                                self.request_media_files_preview();
                            }
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::Right | KeyCode::Tab => {
                            tab = tab.next();
                            scroll = 0;
                            self.invalidate_media_detail();
                            if tab == MediaTab::Files {
                                self.media_files_selected = 0;
                                self.request_media_files_preview();
                            }
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            scroll = scroll.saturating_sub(1);
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            scroll = scroll.saturating_add(1).min(64);
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::PageUp => {
                            scroll = scroll.saturating_sub(10);
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        KeyCode::PageDown => {
                            scroll = scroll.saturating_add(10).min(64);
                            self.modal = Some(Modal::MediaInfo { tab, scroll });
                        }
                        _ => self.modal = Some(Modal::MediaInfo { tab, scroll }),
                    }
                }
            }
            Some(Modal::Filesystem {
                mut selected,
                mut scroll,
            }) => {
                let change_count = self
                    .draft
                    .plan
                    .as_ref()
                    .map_or(0, |plan| plan.changes.len());
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('f') => {}
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = selected.saturating_sub(1);
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if change_count > 0 {
                            selected = (selected + 1).min(change_count - 1);
                        }
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                    }
                    KeyCode::Home => {
                        selected = 0;
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                    }
                    KeyCode::End => {
                        selected = change_count.saturating_sub(1);
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                    }
                    KeyCode::PageUp => {
                        selected = selected.saturating_sub(10);
                        scroll = scroll.saturating_sub(10);
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                    }
                    KeyCode::PageDown => {
                        if change_count > 0 {
                            selected = (selected + 10).min(change_count - 1);
                        }
                        scroll = scroll.saturating_add(10);
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                    }
                    KeyCode::Delete => {
                        let path = self
                            .draft
                            .plan
                            .as_ref()
                            .and_then(|plan| plan.changes.get(selected))
                            .map(|change| change.path.clone());
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                        if let Some(path) = path {
                            self.stage_deletion(&path);
                        }
                        let count = self
                            .draft
                            .plan
                            .as_ref()
                            .map_or(0, |plan| plan.changes.len());
                        selected = selected.min(count.saturating_sub(1));
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                    }
                    KeyCode::Char('u') => {
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                        self.undo_deletion();
                        let count = self
                            .draft
                            .plan
                            .as_ref()
                            .map_or(0, |plan| plan.changes.len());
                        selected = selected.min(count.saturating_sub(1));
                        self.modal = Some(Modal::Filesystem { selected, scroll });
                    }
                    KeyCode::Char('d') => {
                        self.modal = None;
                        self.open_changes();
                    }
                    KeyCode::Char('e') => {
                        self.modal = None;
                        self.open_browser(BrowserPurpose::Export);
                    }
                    KeyCode::Enter => {
                        let path = self
                            .draft
                            .plan
                            .as_ref()
                            .and_then(|plan| plan.changes.get(selected))
                            .map(|change| change.path.clone());
                        self.inspect_from_filesystem = true;
                        if let Some(path) = path {
                            self.modal = Some(Modal::ChangeInspect { path, scroll: 0 });
                        } else {
                            self.modal = Some(Modal::Filesystem { selected, scroll });
                        }
                    }
                    _ => self.modal = Some(Modal::Filesystem { selected, scroll }),
                }
            }
            Some(Modal::ChangeInspect { path, mut scroll }) => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                    if self.inspect_from_filesystem {
                        self.inspect_from_filesystem = false;
                        self.modal = Some(Modal::Filesystem {
                            selected: 0,
                            scroll: 0,
                        });
                    } else {
                        self.modal = None;
                        self.screen = Screen::Preview;
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    scroll = scroll.saturating_sub(1);
                    self.modal = Some(Modal::ChangeInspect { path, scroll });
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    scroll = scroll.saturating_add(1).min(2000);
                    self.modal = Some(Modal::ChangeInspect { path, scroll });
                }
                KeyCode::PageUp => {
                    scroll = scroll.saturating_sub(15);
                    self.modal = Some(Modal::ChangeInspect { path, scroll });
                }
                KeyCode::PageDown => {
                    scroll = scroll.saturating_add(15).min(2000);
                    self.modal = Some(Modal::ChangeInspect { path, scroll });
                }
                _ => self.modal = Some(Modal::ChangeInspect { path, scroll }),
            },
            Some(Modal::Result {
                success,
                title,
                lines,
            }) => match key.code {
                KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q') => self.dismiss_result(),
                _ => {
                    match key.code {
                        KeyCode::Down => self.result_scroll = self.result_scroll.saturating_add(1),
                        KeyCode::Up => self.result_scroll = self.result_scroll.saturating_sub(1),
                        KeyCode::Home => self.result_scroll = 0,
                        _ => {}
                    }
                    // Keep the result visible until explicitly dismissed.
                    self.modal = Some(Modal::Result {
                        success,
                        title,
                        lines,
                    });
                }
            },
            None => {}
        }
    }

    fn handle_main_key(&mut self, key: KeyEvent) {
        self.normalize_focus();
        match key.code {
            KeyCode::Left => {
                self.select_tab(self.tab.previous());
                self.notice = None;
            }
            KeyCode::Right => {
                self.select_tab(self.tab.next());
                self.notice = None;
            }
            KeyCode::Char('s') if self.saved_copy.is_some() => self.use_saved_copy(),
            KeyCode::Char('q') => {
                self.modal = Some(Modal::Quit { choice: YesNo::No });
            }
            KeyCode::Char('v') => {
                self.modal = Some(Modal::Diagnostics { scroll: 0 });
            }
            KeyCode::Char('d') if self.tab == Tab::Customise => self.open_changes(),
            KeyCode::Char('f') if self.tab == Tab::Customise => self.open_filesystem(),
            KeyCode::Char('i') => {
                if self.tab == Tab::Flash && self.focus() == ControlId::DeviceList {
                    self.open_media_inspector();
                } else {
                    self.modal = Some(Modal::ImageInfo { scroll: 0 });
                }
            }
            KeyCode::Tab => {
                self.cycle_focus(true);
                self.notice = None;
            }
            KeyCode::BackTab => {
                self.cycle_focus(false);
                self.notice = None;
            }
            KeyCode::Esc => {
                if self.image_verification_pending() {
                    self.cancel_image_verification();
                } else {
                    self.notice = None;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_main(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_main(1),
            KeyCode::Home => self.move_main_edge(true),
            KeyCode::End => self.move_main_edge(false),
            KeyCode::Enter => self.activate_main(),
            _ => {}
        }
    }

    fn move_main(&mut self, delta: isize) {
        match self.focus() {
            ControlId::OverlayList => {
                if self.draft.overlays.is_empty() {
                    return;
                }
                let len = self.draft.overlays.len() as isize;
                self.draft.selected_overlay =
                    ((self.draft.selected_overlay as isize + delta).rem_euclid(len)) as usize;
            }
            ControlId::DeviceList => {
                if self.devices.is_empty() {
                    return;
                }
                let len = self.devices.len() as isize;
                self.device_highlight =
                    ((self.device_highlight as isize + delta).rem_euclid(len)) as usize;
            }
            _ => {}
        }
    }

    fn move_main_edge(&mut self, start: bool) {
        match self.focus() {
            ControlId::OverlayList if !self.draft.overlays.is_empty() => {
                self.draft.selected_overlay = if start {
                    0
                } else {
                    self.draft.overlays.len() - 1
                };
            }
            ControlId::DeviceList if !self.devices.is_empty() => {
                self.device_highlight = if start { 0 } else { self.devices.len() - 1 };
            }
            _ => {}
        }
    }

    fn activate_main(&mut self) {
        let control = self.focus();
        self.activate_control(control);
    }

    fn handle_browser_key(&mut self, key: KeyEvent) {
        let path_entry_active = self
            .browser
            .as_ref()
            .is_some_and(|browser| browser.path_input.is_some());
        if path_entry_active {
            let Some(browser) = self.browser.as_mut() else {
                return;
            };
            let input = browser.path_input.as_mut().unwrap();
            match key.code {
                KeyCode::Esc => {
                    browser.path_input = None;
                    browser.error = None;
                }
                KeyCode::Enter => self.browser_apply_path_input(),
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.clear();
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    input.push(ch);
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.close_browser(),
            KeyCode::Char('q') => self.close_browser(),
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(browser) = self.browser.as_mut()
                    && !browser.entries.is_empty()
                {
                    let len = browser.entries.len() as isize;
                    browser.selected = ((browser.selected as isize - 1).rem_euclid(len)) as usize;
                    browser.error = None;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(browser) = self.browser.as_mut()
                    && !browser.entries.is_empty()
                {
                    let len = browser.entries.len() as isize;
                    browser.selected = ((browser.selected as isize + 1).rem_euclid(len)) as usize;
                    browser.error = None;
                }
            }
            KeyCode::Home => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.selected = 0;
                }
            }
            KeyCode::End => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.selected = browser.entries.len().saturating_sub(1);
                }
            }
            KeyCode::PageUp => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.selected = browser.selected.saturating_sub(10);
                }
            }
            KeyCode::PageDown => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.selected =
                        (browser.selected + 10).min(browser.entries.len().saturating_sub(1));
                }
            }
            KeyCode::Enter => self.browser_enter_selected(),
            KeyCode::Left | KeyCode::Backspace => self.browser_navigate_parent(),
            KeyCode::Char('r') => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.error = None;
                    refresh_browser_entries(browser, self.history.history());
                }
            }
            KeyCode::Char('~') => {
                if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
                    let home = PathBuf::from(home);
                    if home.is_dir() {
                        if let Some(browser) = self.browser.as_mut() {
                            browser.current_dir = home;
                            browser.selected = 0;
                            browser.path_input = None;
                            browser.error = None;
                            refresh_browser_entries(browser, self.history.history());
                        }
                        let home = self
                            .browser
                            .as_ref()
                            .map(|browser| browser.current_dir.clone());
                        if let Some(home) = home {
                            self.remember_browser_directory(&home);
                        }
                    }
                }
            }
            KeyCode::Char('p') => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.path_input = Some(browser.current_dir.to_string_lossy().into_owned());
                    browser.error = None;
                }
            }
            KeyCode::Char('v') => {
                self.modal = Some(Modal::Diagnostics { scroll: 0 });
            }
            _ => {}
        }
    }

    fn handle_preview_key(&mut self, key: KeyEvent) {
        if self.preview_search_editing {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    self.preview_search_editing = false;
                }
                KeyCode::Backspace => {
                    self.preview_search.pop();
                    self.preview_selected = 0;
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.preview_search.clear();
                    self.preview_selected = 0;
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    self.preview_search.push(ch);
                    self.preview_selected = 0;
                }
                _ => {}
            }
            return;
        }
        let change_count = self.filtered_preview_changes().len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.screen = Screen::Main;
            }
            KeyCode::Left => {
                self.preview_filter = self.preview_filter.previous();
                self.preview_selected = 0;
                self.preview_scroll = 0;
            }
            KeyCode::Right => {
                self.preview_filter = self.preview_filter.next();
                self.preview_selected = 0;
                self.preview_scroll = 0;
            }
            KeyCode::Char('/') => {
                self.preview_search_editing = true;
            }
            KeyCode::Char('v') => {
                self.modal = Some(Modal::Diagnostics { scroll: 0 });
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.preview_selected = self.preview_selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if change_count > 0 {
                    self.preview_selected =
                        (self.preview_selected + 1).min(change_count.saturating_sub(1));
                }
            }
            KeyCode::Home => self.preview_selected = 0,
            KeyCode::End => self.preview_selected = change_count.saturating_sub(1),
            KeyCode::PageUp => {
                self.preview_selected = self.preview_selected.saturating_sub(10);
            }
            KeyCode::PageDown if change_count > 0 => {
                self.preview_selected =
                    (self.preview_selected + 10).min(change_count.saturating_sub(1));
            }
            KeyCode::PageDown => {}
            KeyCode::Enter => {
                let path = self
                    .filtered_preview_changes()
                    .get(self.preview_selected)
                    .map(|change| change.path.clone());
                if let Some(path) = path {
                    self.inspect_from_filesystem = false;
                    self.modal = Some(Modal::ChangeInspect { path, scroll: 0 });
                }
            }
            _ => {}
        }
    }

    fn handle_progress_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.request_cancel(),
            KeyCode::Char('v') => {
                self.modal = Some(Modal::Diagnostics { scroll: 0 });
            }
            _ => {}
        }
    }
}

// A browser badge is a hint only. Opening the image checks both sidecars
// against its actual bytes before any deployment action becomes available.
fn custom_manifest_hint(path: &Path) -> Option<String> {
    use std::io::Read;
    if path.extension().is_none_or(|ext| ext != "img") {
        return None;
    }
    let manifest = path.with_extension("manifest.json");
    if !fs::symlink_metadata(&manifest).is_ok_and(|m| m.is_file() && m.len() <= 65536) {
        return None;
    }
    let file = fs::File::open(manifest).ok()?;
    let data = serde_json::from_reader::<_, serde_json::Value>(file.take(65537)).ok()?;
    let digest = data["sha256"].as_str()?;
    (data["kind"] == "raven-sdk-composed-image"
        && data["developer_modified"] == true
        && data["image_name"].as_str()? == path.file_name()?.to_str()?
        && digest.len() == 64
        && digest.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| digest.to_owned())
}

pub(super) fn latest_copy(dir: &Path) -> Option<(PathBuf, String)> {
    [dir.to_owned(), dir.join("examples")]
        .into_iter()
        .filter(|root| fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()))
        .filter_map(|root| fs::read_dir(root).ok())
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let digest = custom_manifest_hint(&path)?;
            Some((entry.metadata().ok()?.modified().ok()?, path, digest))
        })
        .max()
        .map(|(_, path, digest)| (path, digest))
}

fn image_sidecar_hint(path: &Path) -> &'static str {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return "Unknown";
    };
    if !path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("img"))
    {
        return "Unsupported";
    }
    if custom_manifest_hint(path).is_some() {
        return "Customised";
    }
    let checksum = path.with_file_name(format!("{name}.sha256"));
    let manifest = path.with_extension("manifest.json");
    if checksum.is_file() && manifest.is_file() {
        "Original"
    } else {
        "Missing sidecar"
    }
}

fn refresh_browser_entries(browser: &mut Browser, history: &History) {
    let mut rows = Vec::new();
    if browser.purpose == BrowserPurpose::Image {
        for path in &history.recent_images {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let metadata = fs::metadata(path).ok();
            let available = metadata.as_ref().is_some_and(|meta| meta.is_file());
            let detail = if available {
                image_sidecar_hint(path)
            } else {
                "Missing"
            };
            rows.push(BrowserEntry {
                name,
                path: path.clone(),
                kind: BrowserKind::Recent,
                size: metadata.map_or(0, |meta| meta.len()),
                detail: detail.into(),
            });
        }
    }
    if let Some(parent) = browser.current_dir.parent() {
        rows.push(BrowserEntry {
            name: "..".into(),
            path: parent.to_path_buf(),
            kind: BrowserKind::Parent,
            size: 0,
            detail: "Parent directory".into(),
        });
    }
    if browser.purpose == BrowserPurpose::Overlay {
        rows.push(BrowserEntry {
            name: "Use this directory".into(),
            path: browser.current_dir.clone(),
            kind: BrowserKind::UseDirectory,
            size: 0,
            detail: "Select current directory".into(),
        });
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    match fs::read_dir(&browser.current_dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                let Ok(metadata) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if metadata.file_type().is_symlink() {
                    // Symlinks are never followed into directories.
                    if matches!(
                        browser.purpose,
                        BrowserPurpose::Image | BrowserPurpose::Output
                    ) && is_regular_or_symlink_file(&path)
                        && path
                            .extension()
                            .and_then(|extension| extension.to_str())
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("img"))
                    {
                        let detail = image_sidecar_hint(&path).into();
                        files.push(BrowserEntry {
                            name: format!("{name}@"),
                            path,
                            kind: BrowserKind::File,
                            size: metadata.len(),
                            detail,
                        });
                    }
                    continue;
                }
                if metadata.is_dir() {
                    dirs.push(BrowserEntry {
                        name: format!("{name}/"),
                        path,
                        kind: BrowserKind::Directory,
                        size: 0,
                        detail: String::new(),
                    });
                } else if metadata.is_file()
                    && matches!(
                        browser.purpose,
                        BrowserPurpose::Image | BrowserPurpose::Output
                    )
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("img"))
                {
                    files.push(BrowserEntry {
                        name,
                        path: path.clone(),
                        kind: BrowserKind::File,
                        size: metadata.len(),
                        detail: image_sidecar_hint(&path).into(),
                    });
                }
            }
        }
        Err(_) => {
            browser.error = Some(format!(
                "cannot read directory {}",
                browser.current_dir.display()
            ));
        }
    }
    dirs.sort_by_key(|entry| entry.name.to_lowercase());
    files.sort_by_key(|entry| entry.name.to_lowercase());
    rows.extend(dirs);
    rows.extend(files);
    browser.entries = rows;
    browser.selected = browser
        .selected
        .min(browser.entries.len().saturating_sub(1));
}

fn decimal_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KB", "MB", "GB", "TB"] {
        if value < 1000.0 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {unit}")
    }
}

#[cfg(test)]
#[path = "app_ut.rs"]
mod tests;
