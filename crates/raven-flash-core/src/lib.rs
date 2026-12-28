// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Shared deployment core: device discovery and safety, image composition
//! pipeline, exclusive writing, flushing and complete read-back verification.
//!
//! All destructive safety decisions live here so every presentation layer
//! (CLI, TUI and future GUI) enforces the same rules.

mod linux;
mod media;
mod pipeline;
mod simulated;
mod transfer;
mod watcher;

#[cfg(test)]
#[path = "lib_ut.rs"]
mod tests;

pub use linux::{
    authorize_selected_card, prepare_refresh, probe_identified_card, revalidate_identity,
    unmount_identified_card,
};
pub use media::*;
pub use pipeline::{
    DeployRequest, DeployResult, PipelineProgress, Stage, run_deploy, run_deploy_with,
};
pub use raven_image::{
    FlashImage, ImageInfo, human_bytes, load_for_flash, open_image, verify_image,
};
pub use raven_overlay::plan_image;
pub use simulated::{BackendCall, SimulatedBackend};
pub use transfer::{TransferPhase, TransferPolicy, TransferProgress};
pub use watcher::*;

use anyhow::{Context, Result, bail, ensure};
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// Summary of one kernel partition of an eligible card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevicePartition {
    /// Partition device path.
    pub path: String,
    /// First LBA on the card.
    pub start_lba: u64,
    /// Partition length in 512-byte sectors.
    pub sectors: u64,
    /// Existing filesystem signature, if any.
    pub signature: String,
}

/// An eligible removable deployment device.
#[derive(Clone, Debug)]
pub struct Device {
    /// Kernel block device name (`sdc`, `mmcblk1`).
    pub name: String,
    /// Exact device path (`/dev/sdc`).
    pub path: String,
    /// Manufacturer string.
    pub vendor: String,
    /// Model string.
    pub model: String,
    /// Capacity in bytes.
    pub capacity: u64,
    /// Serial identity used by the Linux safety checks.
    pub serial: String,
    /// Disk sequence number.
    pub disk_seq: u64,
    /// Transport description.
    pub transport: String,
    /// Desktop mount paths eligible for unmount after confirmation.
    pub mounted: Vec<String>,
    /// Kernel partitions.
    pub partitions: Vec<DevicePartition>,
    card: Option<linux::Card>,
    authorized_identity: Option<String>,
}

impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.path == other.path
            && self.vendor == other.vendor
            && self.model == other.model
            && self.capacity == other.capacity
            && self.serial == other.serial
            && self.disk_seq == other.disk_seq
            && self.transport == other.transport
            && self.mounted == other.mounted
            && self.partitions == other.partitions
            && self.card == other.card
            && self.authorized_identity == other.authorized_identity
    }
}

impl Eq for Device {}

impl Device {
    /// Retain explicit user intent only across identical discovery snapshots.
    pub fn same_snapshot(&self, other: &Self) -> bool {
        self == other
    }

    /// Full device fingerprint returned by a separate privileged probe, if required.
    pub fn authorized_identity(&self) -> Option<&str> {
        self.authorized_identity.as_deref()
    }

    /// Compact card summary (path, manufacturer/model, decimal capacity).
    pub fn summary(&self) -> String {
        if let Some(card) = &self.card {
            card.summary()
        } else {
            let model = match self.model.as_str() {
                "MassStorageClass" => "Mass Storage Class",
                other => other,
            };
            format!(
                "{}  {} {}  {}",
                self.path,
                self.vendor,
                model,
                decimal_capacity(self.capacity)
            )
        }
    }

    /// Detailed diagnostics lines.
    pub fn detail_lines(&self) -> Vec<String> {
        if let Some(card) = &self.card {
            card.details()
        } else {
            vec![format!(
                "   serial={} · {} bytes · diskseq {} · {}",
                self.serial, self.capacity, self.disk_seq, self.transport
            )]
        }
    }

    /// Manufacturer and model combined for card display.
    pub fn display_name(&self) -> String {
        let model = match self.model.as_str() {
            "MassStorageClass" => "Mass Storage Class",
            other => other,
        };
        format!("{} {model}", self.vendor)
            .chars()
            .map(|ch| {
                if ch == '_' || ch.is_control() {
                    ' '
                } else {
                    ch
                }
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Construct a synthetic card for tests and offline UI previews.
    ///
    /// It has no live Linux handle, so any attempt to write to it fails safely.
    pub fn synthetic(
        name: &str,
        vendor: &str,
        model: &str,
        capacity: u64,
        mounted: &[&str],
    ) -> Self {
        Self {
            name: name.to_owned(),
            path: format!("/dev/{name}"),
            vendor: vendor.to_owned(),
            model: model.to_owned(),
            capacity,
            serial: format!("SYNTHETIC-{name}"),
            disk_seq: 1,
            transport: "synthetic".into(),
            mounted: mounted.iter().map(|value| (*value).to_owned()).collect(),
            partitions: Vec::new(),
            card: None,
            authorized_identity: None,
        }
    }
}

impl Device {
    /// Build a legacy display device from an immutable media snapshot.
    ///
    /// The result has no live backend handle, so the legacy write path refuses
    /// it; a provisional snapshot can never be used as a write destination.
    pub fn from_media_snapshot(snapshot: &MediaSnapshot) -> Self {
        let serial = snapshot
            .identity
            .serial
            .clone()
            .or_else(|| {
                snapshot
                    .reader
                    .as_ref()
                    .and_then(|reader| reader.serial.clone())
            })
            .unwrap_or_default();
        Self {
            name: snapshot.name.clone(),
            path: snapshot.path.clone(),
            vendor: snapshot.vendor.clone().unwrap_or_default(),
            model: snapshot.model.clone().unwrap_or_default(),
            capacity: snapshot.capacity_bytes.unwrap_or(0),
            serial,
            disk_seq: snapshot.identity.disk_sequence.unwrap_or(0),
            transport: snapshot
                .transport
                .clone()
                .unwrap_or_else(|| "unknown".into()),
            mounted: snapshot
                .mounts
                .iter()
                .map(|mount| mount.mount_point.clone())
                .collect(),
            partitions: snapshot
                .partitions
                .iter()
                .map(|partition| DevicePartition {
                    path: partition.device_path.clone(),
                    start_lba: partition.start_lba,
                    sectors: partition.sector_count,
                    signature: partition.filesystem.clone().unwrap_or_default(),
                })
                .collect(),
            card: None,
            authorized_identity: None,
        }
    }
}

impl From<&MediaSnapshot> for Device {
    fn from(snapshot: &MediaSnapshot) -> Self {
        Self::from_media_snapshot(snapshot)
    }
}

impl From<MediaSnapshot> for Device {
    fn from(snapshot: MediaSnapshot) -> Self {
        Self::from_media_snapshot(&snapshot)
    }
}

fn decimal_capacity(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        if value < 1000.0 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    format!("{value:.2} {unit}")
}

impl From<linux::Card> for Device {
    fn from(card: linux::Card) -> Self {
        let partitions = card
            .partition_summaries()
            .into_iter()
            .map(|(path, start, len, signature)| DevicePartition {
                path,
                start_lba: start,
                sectors: len,
                signature,
            })
            .collect();
        Self {
            name: card.name.clone(),
            path: card.device_path(),
            vendor: card.vendor().to_owned(),
            model: card.model().to_owned(),
            capacity: card.capacity(),
            serial: card.serial.clone(),
            disk_seq: card.seq,
            transport: card.transport().to_owned(),
            mounted: card.mount_paths(),
            partitions,
            card: Some(card),
            authorized_identity: None,
        }
    }
}

/// Discover eligible removable SD devices for an image of at least `minimum_bytes`.
///
/// Discovery never selects a destination and never opens ineligible devices
/// for signatures. Verbose refusal diagnostics go to `log`.
pub fn discover_devices(
    minimum_bytes: u64,
    verbose: bool,
    log: &mut dyn FnMut(&str),
) -> Result<Vec<Device>> {
    let snapshots = linux::discover(verbose, minimum_bytes, log)?;
    Ok(snapshots.iter().map(Device::from_media_snapshot).collect())
}

/// Read-only TUI inventory. Probe failures are shown separately from eligible cards.
pub fn device_inventory(minimum: u64) -> Result<(Vec<Device>, Vec<String>)> {
    device_inventory_with(minimum, |_, _| bail!("press r to authorize card access"))
}

/// Request a privileged read-only probe only when the local probe lacks access.
pub fn device_inventory_with(
    minimum: u64,
    authorize: impl FnMut(&str, &str) -> Result<String>,
) -> Result<(Vec<Device>, Vec<String>)> {
    linux::inventory(minimum, authorize)
}

/// Return passive media snapshots and deduplicated notices without prompting,
/// unmounting or selecting a destination.
pub fn passive_media_inventory(
    minimum: u64,
) -> Result<(Vec<MediaSnapshot>, Vec<MediaNotice>, Vec<String>)> {
    linux::media_inventory_live(minimum)
}

/// Validate the exact device-path confirmation.
///
/// Empty input (Enter) cancels without changing anything. Any other input must
/// be a newline-terminated exact path matching exactly one eligible device.
pub fn confirm_destination<'a>(input: &str, devices: &'a [Device]) -> Result<Option<&'a Device>> {
    if matches!(input, "" | "\n") {
        return Ok(None);
    }
    let path = input
        .strip_suffix('\n')
        .context("incomplete device path; cancelled")?;
    let mut matches = devices.iter().filter(|device| device.path == path);
    let device = matches
        .next()
        .context("device path does not match an eligible card; cancelled")?;
    ensure!(matches.next().is_none(), "ambiguous device path; cancelled");
    Ok(Some(device))
}

/// Flash stage reported to a progress observer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FlashStage {
    /// Unmounting a confirmed card partition.
    Unmounting,
    /// Revalidating device identity and opening exclusively.
    Revalidating,
    /// Writing image bytes.
    Writing,
    /// Flushing media caches.
    Flushing,
    /// Reading back the complete image.
    ReadingBack,
    /// Transfer complete and verified.
    Complete,
}

/// Flash progress event.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FlashProgress {
    /// Stage label.
    pub stage: FlashStage,
    /// Bytes done in this stage.
    pub done: u64,
    /// Total image bytes.
    pub total: u64,
    /// Throughput.
    pub bytes_per_second: f64,
    /// Estimated seconds remaining.
    pub eta_seconds: f64,
    /// Optional detail (for example an unmounted path).
    pub message: Option<String>,
}

impl FlashProgress {
    fn stage(stage: FlashStage, total: u64, message: Option<String>) -> Self {
        Self {
            stage,
            done: 0,
            total,
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
            message,
        }
    }
}

/// Flash an already verified immutable image snapshot to a confirmed device.
///
/// Performs unmount of eligible partitions, identity revalidation, exclusive
/// access, write, flush and complete read-back verification. Cancellation is
/// only honoured before the write starts.
pub fn flash_bytes(
    device: &Device,
    bytes: &[u8],
    cancel: Option<&AtomicBool>,
    progress: &mut dyn FnMut(FlashProgress),
) -> Result<()> {
    flash_bytes_checked(device, bytes, cancel, progress, || Ok(()))
}

/// As `flash_bytes`, with a final cancellation check after exclusive open
/// and before the first write. The check must succeed to start the transfer.
pub fn flash_bytes_checked(
    device: &Device,
    bytes: &[u8],
    cancel: Option<&AtomicBool>,
    progress: &mut dyn FnMut(FlashProgress),
    before_write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let card = device
        .card
        .as_ref()
        .context("device has no live Linux handle; refusing to write")?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= card.capacity(),
        "insufficient destination capacity"
    );
    if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
        bail!("cancelled");
    }
    if !card.mount_paths().is_empty() {
        progress(FlashProgress::stage(
            FlashStage::Unmounting,
            bytes.len() as u64,
            Some(format!("Unmounting eligible partitions on {}", device.path)),
        ));
    }
    progress(FlashProgress::stage(
        FlashStage::Revalidating,
        bytes.len() as u64,
        Some(format!("Revalidating {}", device.path)),
    ));
    let mut file = card.exclusive_with(&mut |path| {
        progress(FlashProgress::stage(
            FlashStage::Unmounting,
            bytes.len() as u64,
            Some(format!("Unmounting {path}")),
        ));
    })?;
    if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
        bail!("cancelled");
    }
    before_write()?;
    transfer::transfer_with_progress(
        &mut file,
        bytes,
        card.capacity(),
        |handle| card.check(handle),
        |handle| linux::sync_batch(handle),
        |handle| linux::flush(handle),
        &mut |sample| {
            let stage = match sample.phase {
                TransferPhase::Writing => FlashStage::Writing,
                TransferPhase::Flushing => FlashStage::Flushing,
                TransferPhase::ReadingBack => FlashStage::ReadingBack,
            };
            progress(FlashProgress {
                stage,
                done: sample.done,
                total: sample.total,
                bytes_per_second: sample.bytes_per_second,
                eta_seconds: sample.eta_seconds,
                message: None,
            });
        },
    )?;
    progress(FlashProgress {
        stage: FlashStage::Complete,
        done: bytes.len() as u64,
        total: bytes.len() as u64,
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
        message: None,
    });
    Ok(())
}

/// Image size helper used by list discovery.
pub fn image_minimum_bytes(path: &Path) -> Result<u64> {
    let metadata =
        std::fs::metadata(path).with_context(|| format!("cannot read image {}", path.display()))?;
    ensure!(metadata.is_file(), "image is not a regular file");
    Ok(metadata.len())
}
