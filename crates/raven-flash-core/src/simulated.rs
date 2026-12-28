// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Deterministic in-memory media backend for tests and offline UI work.
//!
//! Scripted media transitions and backend responses are synchronous and
//! deterministic. Synthetic transfers only touch memory and recorded calls;
//! they never open device nodes.

use crate::media::{
    BackendIdentity, BackendOperation, CancelToken, Eligibility, InventorySnapshot, MediaBackend,
    MediaDetailRequest, MediaDetailResponse, MediaError, MediaEvent, MediaNotice, MediaOverview,
    MediaSnapshot, MediaTransferPhase, MediaTransferProgress, PreparedMedia, TransferReport,
    is_supported_preview_fs, preview_fixture,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

/// One recorded backend operation call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendCall {
    /// Passive inventory request.
    Inventory,
    /// Event poll request.
    Events,
    /// Read-only details request.
    Details {
        /// Snapshot device path.
        path: String,
        /// Requested detail view.
        request: MediaDetailRequest,
        /// Snapshot generation supplied by the caller.
        generation: u64,
    },
    /// Explicit preparation request.
    Prepare {
        /// Snapshot device path.
        path: String,
        /// Snapshot generation supplied by the caller.
        generation: u64,
    },
    /// Scoped transfer request.
    Transfer {
        /// Snapshot device path.
        path: String,
        /// Image size in bytes.
        bytes: usize,
    },
    /// Prepared-session release request.
    Release {
        /// Snapshot device path.
        path: String,
    },
}

impl BackendCall {
    /// Operation category for call-count assertions.
    pub fn operation(&self) -> BackendOperation {
        match self {
            Self::Inventory => BackendOperation::Inventory,
            Self::Events => BackendOperation::Events,
            Self::Details { .. } => BackendOperation::Details,
            Self::Prepare { .. } => BackendOperation::Prepare,
            Self::Transfer { .. } => BackendOperation::Transfer,
            Self::Release { .. } => BackendOperation::Release,
        }
    }

    /// Device path associated with the call, when applicable.
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Inventory | Self::Events => None,
            Self::Details { path, .. }
            | Self::Prepare { path, .. }
            | Self::Transfer { path, .. }
            | Self::Release { path, .. } => Some(path),
        }
    }
}

enum ScheduledAction {
    Insert(MediaSnapshot),
    Remove(String),
    Change(MediaSnapshot),
}

struct Scheduled {
    at_ms: u64,
    action: ScheduledAction,
}

/// Deterministic scriptable media backend.
pub struct SimulatedBackend {
    instance: u64,
    next_media_id: u64,
    session_counter: u64,
    generation: u64,
    now_ms: u64,
    media: Vec<MediaSnapshot>,
    events: VecDeque<MediaEvent>,
    calls: Vec<BackendCall>,
    failures: VecDeque<(BackendOperation, MediaError)>,
    delays: BTreeMap<BackendOperation, u32>,
    scheduled: Vec<Scheduled>,
    fixtures: BTreeMap<String, PathBuf>,
    denied: BTreeMap<String, String>,
    remove_after_details: BTreeSet<String>,
    last_transfer_verified: BTreeSet<String>,
    active_sessions: BTreeSet<u64>,
}

impl Default for SimulatedBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl SimulatedBackend {
    /// Create an empty deterministic backend.
    pub fn new() -> Self {
        static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            instance: NEXT_INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            next_media_id: 1,
            session_counter: 0,
            generation: 0,
            now_ms: 0,
            media: Vec::new(),
            events: VecDeque::new(),
            calls: Vec::new(),
            failures: VecDeque::new(),
            delays: BTreeMap::new(),
            scheduled: Vec::new(),
            fixtures: BTreeMap::new(),
            denied: BTreeMap::new(),
            remove_after_details: BTreeSet::new(),
            last_transfer_verified: BTreeSet::new(),
            active_sessions: BTreeSet::new(),
        }
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    fn assign_identity(&mut self, mut snapshot: MediaSnapshot) -> MediaSnapshot {
        let id = self.next_media_id;
        self.next_media_id += 1;
        snapshot.backend = BackendIdentity::new(format!("simulated:{}:{id}", self.instance));
        snapshot.generation = self.generation;
        snapshot
    }

    fn record(&mut self, call: BackendCall) {
        self.calls.push(call);
    }

    fn take_prescripted_failure(&mut self, operation: BackendOperation) -> Result<(), MediaError> {
        if let Some(position) = self
            .failures
            .iter()
            .position(|(candidate, _)| *candidate == operation)
        {
            let (_, error) = self.failures.remove(position).expect("position exists");
            return Err(error);
        }
        Ok(())
    }

    fn take_delay(&mut self, operation: BackendOperation) -> Result<(), MediaError> {
        if let Some(remaining) = self.delays.get_mut(&operation)
            && *remaining > 0
        {
            *remaining -= 1;
            return Err(MediaError::Busy(format!(
                "delayed simulated {operation:?} response"
            )));
        }
        Ok(())
    }

    fn begin(&mut self, operation: BackendOperation) -> Result<(), MediaError> {
        self.take_delay(operation)?;
        self.take_prescripted_failure(operation)
    }

    /// Insert media immediately and queue an insertion event.
    pub fn insert(&mut self, snapshot: MediaSnapshot) -> Result<(), MediaError> {
        self.apply_insert(snapshot)
    }

    fn apply_insert(&mut self, snapshot: MediaSnapshot) -> Result<(), MediaError> {
        if self.media.iter().any(|item| item.path == snapshot.path) {
            return Err(MediaError::InvalidRequest(format!(
                "{} is already present",
                snapshot.path
            )));
        }
        self.bump_generation();
        let path = snapshot.path.clone();
        let snapshot = self.assign_identity(snapshot);
        self.media.push(snapshot);
        self.events.push_back(MediaEvent::inserted(path));
        Ok(())
    }

    /// Remove media immediately, clearing stale notices and fixtures.
    pub fn remove(&mut self, path: &str) -> Result<MediaSnapshot, MediaError> {
        self.apply_remove(path)
    }

    fn apply_remove(&mut self, path: &str) -> Result<MediaSnapshot, MediaError> {
        let position = self
            .media
            .iter()
            .position(|item| item.path == path)
            .ok_or_else(|| MediaError::NotFound(path.to_owned()))?;
        self.bump_generation();
        let removed = self.media.remove(position);
        self.denied.remove(path);
        self.fixtures.remove(path);
        self.remove_after_details.remove(path);
        self.last_transfer_verified.remove(path);
        self.events.push_back(MediaEvent::removed(path));
        Ok(removed)
    }

    /// Replace metadata for an existing path and queue a change event.
    pub fn change(&mut self, snapshot: MediaSnapshot) -> Result<(), MediaError> {
        self.apply_change(snapshot)
    }

    fn apply_change(&mut self, snapshot: MediaSnapshot) -> Result<(), MediaError> {
        let position = self
            .media
            .iter()
            .position(|item| item.path == snapshot.path)
            .ok_or_else(|| MediaError::NotFound(snapshot.path.clone()))?;
        self.bump_generation();
        let path = snapshot.path.clone();
        let mut replacement = self.assign_identity(snapshot);
        replacement.generation = self.generation;
        self.media[position] = replacement;
        self.denied.remove(&path);
        self.events.push_back(MediaEvent::changed(path));
        Ok(())
    }

    /// Reorder inventory and queue a reorder event.
    pub fn reorder(&mut self, paths: &[String]) -> Result<(), MediaError> {
        let current: BTreeSet<&str> = self.media.iter().map(|item| item.path.as_str()).collect();
        let wanted: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
        if paths.len() != self.media.len() || current != wanted {
            return Err(MediaError::InvalidRequest(
                "reorder must list every present media exactly once".into(),
            ));
        }
        let mut reordered = Vec::with_capacity(self.media.len());
        for path in paths {
            if let Some(position) = self.media.iter().position(|item| &item.path == path) {
                reordered.push(self.media.remove(position));
            }
        }
        self.media = reordered;
        self.bump_generation();
        self.events
            .push_back(MediaEvent::reordered(paths.join(",")));
        Ok(())
    }

    /// Queue an insertion to occur after `delay_ms` virtual milliseconds.
    pub fn schedule_insert(&mut self, delay_ms: u64, snapshot: MediaSnapshot) {
        self.scheduled.push(Scheduled {
            at_ms: self.now_ms.saturating_add(delay_ms),
            action: ScheduledAction::Insert(snapshot),
        });
    }

    /// Queue a removal to occur after `delay_ms` virtual milliseconds.
    pub fn schedule_remove(&mut self, delay_ms: u64, path: impl Into<String>) {
        self.scheduled.push(Scheduled {
            at_ms: self.now_ms.saturating_add(delay_ms),
            action: ScheduledAction::Remove(path.into()),
        });
    }

    /// Queue a metadata change to occur after `delay_ms` virtual milliseconds.
    pub fn schedule_change(&mut self, delay_ms: u64, snapshot: MediaSnapshot) {
        self.scheduled.push(Scheduled {
            at_ms: self.now_ms.saturating_add(delay_ms),
            action: ScheduledAction::Change(snapshot),
        });
    }

    /// Advance deterministic virtual time and apply due scripted transitions.
    pub fn advance_time(&mut self, millis: u64) -> Result<usize, MediaError> {
        self.now_ms = self.now_ms.saturating_add(millis);
        let mut due = Vec::new();
        let mut pending = Vec::new();
        for scheduled in self.scheduled.drain(..) {
            if scheduled.at_ms <= self.now_ms {
                due.push(scheduled);
            } else {
                pending.push(scheduled);
            }
        }
        self.scheduled = pending;
        due.sort_by_key(|scheduled| scheduled.at_ms);
        let count = due.len();
        for scheduled in due {
            match scheduled.action {
                ScheduledAction::Insert(snapshot) => self.apply_insert(snapshot)?,
                ScheduledAction::Remove(path) => {
                    let _ = self.apply_remove(&path)?;
                }
                ScheduledAction::Change(snapshot) => self.apply_change(snapshot)?,
            }
        }
        Ok(count)
    }

    /// Script a typed failure for the next matching backend operation.
    pub fn fail_next(&mut self, operation: BackendOperation, error: MediaError) {
        self.failures.push_back((operation, error));
    }

    /// Delay the next `calls` matching operations with a deterministic busy error.
    pub fn delay_next(&mut self, operation: BackendOperation, calls: u32) {
        self.delays.insert(operation, calls);
    }

    /// Mark raw reads/preparation for a path as denied.
    ///
    /// Inventory keeps returning presentable metadata and one deduplicated
    /// notice. Removing or changing the media clears the notice.
    pub fn deny_reads(&mut self, path: &str, reason: impl Into<String>) {
        self.denied.insert(path.to_owned(), reason.into());
    }

    /// Clear a simulated access-denied state.
    pub fn clear_denial(&mut self, path: &str) {
        self.denied.remove(path);
    }

    /// Attach a read-only regular-fixture image to a simulated device path.
    ///
    /// Details previews open this fixture read-only and never mount it.
    pub fn attach_fixture(
        &mut self,
        device_path: &str,
        fixture_path: impl Into<PathBuf>,
    ) -> Result<(), MediaError> {
        let fixture = fixture_path.into();
        if fixture.as_os_str().is_empty() {
            return Err(MediaError::InvalidRequest(
                "fixture path cannot be empty".into(),
            ));
        }
        self.fixtures.insert(device_path.to_owned(), fixture);
        Ok(())
    }

    /// Remove the media after the next detail preview read completes, causing
    /// the stale result to be discarded.
    pub fn remove_after_next_details(&mut self, path: impl Into<String>) {
        self.remove_after_details.insert(path.into());
    }

    /// All recorded backend calls in order.
    pub fn calls(&self) -> &[BackendCall] {
        &self.calls
    }

    /// Number of recorded calls of one operation kind.
    pub fn call_count(&self, operation: BackendOperation) -> usize {
        self.calls
            .iter()
            .filter(|call| call.operation() == operation)
            .count()
    }

    /// Clear recorded calls without changing media state.
    pub fn clear_calls(&mut self) {
        self.calls.clear();
    }

    /// Whether the last transfer for a path was verified in memory.
    pub fn last_transfer_verified(&self, path: &str) -> bool {
        self.last_transfer_verified.contains(path)
    }

    fn current_snapshot(&self, path: &str) -> Result<MediaSnapshot, MediaError> {
        let snapshot = self
            .media
            .iter()
            .find(|item| item.path == path)
            .ok_or_else(|| MediaError::StaleSnapshot(format!("{path} is no longer present")))?;
        if !snapshot.eligibility.is_presentable()
            || snapshot.kind == crate::media::MediaKind::Unknown
        {
            return Err(MediaError::NotEligible(format!(
                "{path} is not presentable"
            )));
        }
        let mut snapshot = snapshot.clone();
        snapshot.generation = self.generation;
        if let Some(reason) = self.denied.get(path) {
            snapshot.eligibility = Eligibility::Provisional {
                missing: vec![reason.clone()],
            };
        }
        Ok(snapshot)
    }
}

impl MediaBackend for SimulatedBackend {
    fn inventory(&mut self) -> Result<InventorySnapshot, MediaError> {
        self.record(BackendCall::Inventory);
        self.begin(BackendOperation::Inventory)?;
        self.bump_generation();
        let generation = self.generation;
        let mut media = Vec::new();
        let mut notices = Vec::new();
        for stored in &self.media {
            if !stored.eligibility.is_presentable()
                || stored.kind == crate::media::MediaKind::Unknown
            {
                continue;
            }
            let mut snapshot = stored.clone();
            snapshot.generation = generation;
            if let Some(reason) = self.denied.get(&stored.path) {
                snapshot.eligibility = Eligibility::Provisional {
                    missing: vec![reason.clone()],
                };
                notices.push(MediaNotice {
                    device_path: Some(stored.path.clone()),
                    operation: BackendOperation::Details,
                    generation,
                    message: reason.clone(),
                });
            }
            media.push(snapshot);
        }
        Ok(InventorySnapshot {
            generation,
            media,
            notices,
        })
    }

    fn poll_events(&mut self) -> Result<Vec<MediaEvent>, MediaError> {
        self.record(BackendCall::Events);
        self.begin(BackendOperation::Events)?;
        Ok(self.events.drain(..).collect())
    }

    fn details(
        &mut self,
        snapshot: &MediaSnapshot,
        request: MediaDetailRequest,
        cancel: &CancelToken,
    ) -> Result<MediaDetailResponse, MediaError> {
        self.record(BackendCall::Details {
            path: snapshot.path.clone(),
            request: request.clone(),
            generation: snapshot.generation,
        });
        self.begin(BackendOperation::Details)?;
        cancel.check()?;
        let current = self.current_snapshot(&snapshot.path)?;
        if !current.same_snapshot(snapshot) {
            return Err(MediaError::StaleSnapshot(
                "snapshot no longer matches current media".into(),
            ));
        }
        match &request {
            MediaDetailRequest::Overview => Ok(MediaDetailResponse::Overview(Box::new(
                MediaOverview::from_snapshot(&current),
            ))),
            MediaDetailRequest::Partitions => {
                Ok(MediaDetailResponse::Partitions(current.partitions.clone()))
            }
            MediaDetailRequest::ListFiles { .. } | MediaDetailRequest::PreviewFile { .. } => {
                if let Some(reason) = self.denied.get(&current.path) {
                    return Err(MediaError::PermissionDenied(reason.clone()));
                }
                let response = match self.fixtures.get(&current.path) {
                    Some(fixture) => preview_fixture(fixture, &current, &request)?,
                    None => {
                        let partition_index = match &request {
                            MediaDetailRequest::ListFiles {
                                partition_index, ..
                            }
                            | MediaDetailRequest::PreviewFile {
                                partition_index, ..
                            } => *partition_index,
                            _ => unreachable!(),
                        };
                        let position = partition_index
                            .checked_sub(1)
                            .and_then(|index| current.partitions.get(index as usize))
                            .ok_or_else(|| {
                                MediaError::NotFound(format!(
                                    "partition {partition_index} is absent"
                                ))
                            })?;
                        if is_supported_preview_fs(position.filesystem.as_deref()) {
                            return Err(MediaError::Unsupported(format!(
                                "no read-only preview source attached for {}",
                                current.path
                            )));
                        }
                        preview_fixture(std::path::Path::new(""), &current, &request)?
                    }
                };
                cancel.check()?;
                if self.remove_after_details.remove(&current.path) {
                    let _ = self.apply_remove(&current.path);
                    return Err(MediaError::StaleSnapshot(
                        "media removed during preview".into(),
                    ));
                }
                let after = self.current_snapshot(&current.path)?;
                if after.backend != current.backend || !after.same_snapshot(&current) {
                    return Err(MediaError::StaleSnapshot(
                        "media changed during preview".into(),
                    ));
                }
                Ok(response)
            }
        }
    }

    fn prepare(
        &mut self,
        snapshot: &MediaSnapshot,
        cancel: &CancelToken,
    ) -> Result<PreparedMedia, MediaError> {
        self.record(BackendCall::Prepare {
            path: snapshot.path.clone(),
            generation: snapshot.generation,
        });
        self.begin(BackendOperation::Prepare)?;
        cancel.check()?;
        let current = self.current_snapshot(&snapshot.path)?;
        if !current.same_snapshot(snapshot) {
            return Err(MediaError::StaleSnapshot(
                "snapshot no longer matches current media".into(),
            ));
        }
        if let Some(reason) = self.denied.get(&current.path) {
            return Err(MediaError::PermissionDenied(reason.clone()));
        }
        match &current.eligibility {
            Eligibility::Eligible => {}
            Eligibility::Provisional { missing } => {
                return Err(MediaError::Provisional(if missing.is_empty() {
                    "metadata-only snapshot".into()
                } else {
                    missing.join("; ")
                }));
            }
            Eligibility::Excluded { reasons } => {
                return Err(MediaError::NotEligible(reasons.join("; ")));
            }
        }
        self.session_counter += 1;
        let session = self.session_counter;
        self.active_sessions.insert(session);
        Ok(PreparedMedia::new(
            current.clone(),
            current.backend.clone(),
            session,
        ))
    }

    fn transfer(
        &mut self,
        prepared: PreparedMedia,
        image: &[u8],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(MediaTransferProgress),
    ) -> Result<TransferReport, MediaError> {
        let path = prepared.snapshot().path.clone();
        self.record(BackendCall::Transfer {
            path: path.clone(),
            bytes: image.len(),
        });
        self.begin(BackendOperation::Transfer)?;
        cancel.check()?;
        if !self.active_sessions.remove(&prepared.session()) {
            return Err(MediaError::StaleSnapshot(
                "prepared session is no longer active".into(),
            ));
        }
        let current = self.current_snapshot(&path)?;
        if prepared.backend() != &current.backend
            || !prepared.snapshot().same_snapshot(&current)
            || prepared.snapshot().backend != current.backend
        {
            return Err(MediaError::StaleSnapshot(
                "prepared media identity changed".into(),
            ));
        }
        if !matches!(current.eligibility, Eligibility::Eligible) {
            return Err(MediaError::Provisional(
                "provisional snapshot cannot start a transfer".into(),
            ));
        }
        let capacity = current
            .capacity_bytes
            .ok_or_else(|| MediaError::Capacity("media capacity is unknown".into()))?;
        if image.is_empty() {
            return Err(MediaError::Capacity("image is empty".into()));
        }
        if image.len() as u64 > capacity {
            return Err(MediaError::Capacity(format!(
                "image {} bytes exceeds media capacity {capacity} bytes",
                image.len()
            )));
        }
        let total = image.len() as u64;
        progress(MediaTransferProgress {
            phase: MediaTransferPhase::Writing,
            done_bytes: total,
            total_bytes: total,
        });
        progress(MediaTransferProgress {
            phase: MediaTransferPhase::Flushing,
            done_bytes: total,
            total_bytes: total,
        });
        progress(MediaTransferProgress {
            phase: MediaTransferPhase::ReadingBack,
            done_bytes: total,
            total_bytes: total,
        });
        // Synthetic transfers stay strictly in memory and validate the buffer
        // length instead of opening a device node.
        if image.len() as u64 != total {
            return Err(MediaError::Backend(
                "synthetic transfer size changed".into(),
            ));
        }
        self.last_transfer_verified.insert(path);
        progress(MediaTransferProgress {
            phase: MediaTransferPhase::Complete,
            done_bytes: total,
            total_bytes: total,
        });
        Ok(TransferReport {
            written_bytes: total,
            verified: true,
            generation: current.generation,
        })
    }

    fn release(&mut self, prepared: PreparedMedia) {
        self.record(BackendCall::Release {
            path: prepared.snapshot().path.clone(),
        });
        self.active_sessions.remove(&prepared.session());
    }
}

#[cfg(test)]
#[path = "simulated_ut.rs"]
mod tests;
