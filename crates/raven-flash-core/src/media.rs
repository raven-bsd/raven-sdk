// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Platform-neutral, immutable media snapshots and backend operations.
//!
//! This module intentionally contains no Linux ioctl, sysfs, process or raw
//! device handle types. Backends attach an opaque [`BackendIdentity`] to the
//! snapshots they produce; the frontend only passes snapshots back to the
//! same backend for explicit read-only details, preparation and transfer.

use raven_image::{BaseEntry, BaseFs, parse_boot_sector};
use std::collections::BTreeSet;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Maximum number of directory entries returned by a preview request.
pub const MAX_DIRECTORY_ENTRIES: usize = 512;
/// Maximum number of preview bytes returned for one file.
pub const MAX_PREVIEW_BYTES: usize = 64 * 1024;
/// Maximum accepted guest path length for previews.
pub const MAX_PREVIEW_PATH_BYTES: usize = 1024;

/// Opaque identity assigned by a media backend.
///
/// The token is deliberately not exposed as a device path or file handle. It
/// only binds a snapshot, detail request and prepared session to the backend
/// instance that produced it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BackendIdentity(String);

impl BackendIdentity {
    pub(crate) fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl fmt::Debug for BackendIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BackendIdentity(<opaque>)")
    }
}

/// Reader-side identifiers kept distinct from the removable medium itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReaderIdentity {
    /// Reader manufacturer, when positively reported.
    pub manufacturer: Option<String>,
    /// Reader product/model name, when positively reported.
    pub model: Option<String>,
    /// USB vendor identifier, when positively reported.
    pub usb_vendor_id: Option<String>,
    /// USB product identifier, when positively reported.
    pub usb_product_id: Option<String>,
    /// Combined USB identifier such as `05e3:0748`.
    pub usb_identifier: Option<String>,
    /// Reader or bridge serial number, when positively reported.
    pub serial: Option<String>,
    /// Number of logical units exposed by a card reader.
    pub slot_count: Option<u8>,
}

/// Stable identity of the removable medium.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaIdentity {
    /// Medium serial number, when reported by the medium.
    pub serial: Option<String>,
    /// SD card identification (CID) for native SD media.
    pub cid: Option<String>,
    /// Kernel disk sequence number, when available.
    pub disk_sequence: Option<u64>,
}

/// The broad media class established by the eligibility classifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MediaKind {
    /// Native SD or microSD medium.
    SdCard,
    /// A supported USB SD card reader with a positively identified card.
    UsbCardReader,
    /// A USB flash drive identified by reviewed positive evidence.
    UsbFlashDrive,
    /// Unknown or unclassified media.
    #[default]
    Unknown,
}

impl MediaKind {
    /// Short display label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SdCard => "SD card",
            Self::UsbCardReader => "USB SD reader",
            Self::UsbFlashDrive => "USB flash drive",
            Self::Unknown => "Unknown",
        }
    }
}

/// Mount state of a medium or one of its partitions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MountState {
    /// Known to be unmounted.
    #[default]
    Unmounted,
    /// Mounted at one or more mount points.
    Mounted {
        /// Mount points in stable order.
        points: Vec<String>,
    },
    /// Mount inventory was unavailable or could not be parsed.
    Unknown,
}

impl MountState {
    /// Build a mount state from known mount points.
    pub fn from_points(mut points: Vec<String>) -> Self {
        if points.is_empty() {
            Self::Unmounted
        } else {
            points.sort();
            points.dedup();
            Self::Mounted { points }
        }
    }

    /// Whether the object is currently mounted.
    pub fn is_mounted(&self) -> bool {
        matches!(self, Self::Mounted { .. })
    }
}

/// One known mount record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountRecord {
    /// Device or partition path.
    pub device_path: String,
    /// Mount point path.
    pub mount_point: String,
    /// Kernel mount identifier, when known.
    pub mount_id: Option<u64>,
    /// Filesystem type reported by the mount inventory, when known.
    pub file_system: Option<String>,
    /// Whether the mount is read-only, when known.
    pub read_only: Option<bool>,
}

/// One partition record with explicit LBA and byte units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionSnapshot {
    /// Partition device path such as `/dev/sdc1`.
    pub device_path: String,
    /// One-based partition index, when known.
    pub index: Option<u32>,
    /// First logical block address on the medium.
    pub start_lba: u64,
    /// Partition length in sectors.
    pub sector_count: u64,
    /// Logical sector size in bytes.
    pub sector_size_bytes: u32,
    /// Byte offset of the first sector.
    pub start_bytes: u64,
    /// Partition length in bytes.
    pub size_bytes: u64,
    /// Filesystem signature reported by metadata, when known.
    pub filesystem: Option<String>,
    /// Filesystem or partition label, when known.
    pub label: Option<String>,
    /// Mount state of this partition.
    pub mount_state: MountState,
    /// Read-only state of this partition, when known.
    pub read_only: Option<bool>,
}

impl PartitionSnapshot {
    /// Construct a partition record and compute checked byte units.
    pub fn new(
        device_path: impl Into<String>,
        index: Option<u32>,
        start_lba: u64,
        sector_count: u64,
        sector_size_bytes: u32,
    ) -> Result<Self, MediaError> {
        if sector_size_bytes == 0 {
            return Err(MediaError::InvalidData(
                "partition sector size is zero".into(),
            ));
        }
        let start_bytes = start_lba
            .checked_mul(u64::from(sector_size_bytes))
            .ok_or_else(|| MediaError::InvalidData("partition start overflows".into()))?;
        let size_bytes = sector_count
            .checked_mul(u64::from(sector_size_bytes))
            .ok_or_else(|| MediaError::InvalidData("partition size overflows".into()))?;
        Ok(Self {
            device_path: device_path.into(),
            index,
            start_lba,
            sector_count,
            sector_size_bytes,
            start_bytes,
            size_bytes,
            filesystem: None,
            label: None,
            mount_state: MountState::Unmounted,
            read_only: None,
        })
    }
}

/// Detected operating-system metadata. Unknown fields stay `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstallationInfo {
    /// Operating-system name, when detected from content.
    pub operating_system: Option<String>,
    /// Operating-system version, when detected from content.
    pub version: Option<String>,
    /// Guest CPU architecture, when detected.
    pub architecture: Option<String>,
    /// Guest platform or board name, when detected.
    pub platform: Option<String>,
    /// Partition table type, when positively detected.
    pub partition_table: Option<String>,
}

/// Conservative eligibility decision for a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Eligibility {
    /// Metadata and identity passed the eligibility policy.
    Eligible,
    /// Policy-eligible metadata is available, but optional raw validation or
    /// an authorized live session is not. This is never a live write handle.
    Provisional {
        /// Unavailable optional details or access failures.
        missing: Vec<String>,
    },
    /// The snapshot must not be listed or opened.
    Excluded {
        /// Reasons the policy rejected the medium.
        reasons: Vec<String>,
    },
}

impl Eligibility {
    /// Whether the policy itself accepted the medium.
    pub fn is_eligible(&self) -> bool {
        matches!(self, Self::Eligible | Self::Provisional { .. })
    }

    /// Whether the snapshot is metadata-only/provisional.
    pub fn is_provisional(&self) -> bool {
        matches!(self, Self::Provisional { .. })
    }

    /// Whether the snapshot can be presented in a destination list.
    pub fn is_presentable(&self) -> bool {
        self.is_eligible()
    }

    /// Missing optional details for provisional snapshots.
    pub fn missing(&self) -> &[String] {
        match self {
            Self::Provisional { missing } => missing,
            _ => &[],
        }
    }

    /// Exclusion reasons, if excluded.
    pub fn reasons(&self) -> &[String] {
        match self {
            Self::Excluded { reasons } => reasons,
            _ => &[],
        }
    }
}

/// Immutable platform-neutral snapshot of one removable medium.
#[derive(Clone, Debug)]
pub struct MediaSnapshot {
    /// Kernel device name (`sdc`, `mmcblk1`).
    pub name: String,
    /// Exact device path (`/dev/sdc`).
    pub path: String,
    /// Opaque backend identity.
    pub backend: BackendIdentity,
    /// Freshness tag assigned by the backend or watcher. It is not part of
    /// media identity equality.
    pub generation: u64,
    /// Broad media class.
    pub kind: MediaKind,
    /// Manufacturer string, when known.
    pub vendor: Option<String>,
    /// Model string, when known.
    pub model: Option<String>,
    /// Transport description, when known.
    pub transport: Option<String>,
    /// Capacity in bytes, when known.
    pub capacity_bytes: Option<u64>,
    /// Logical sector size in bytes, when known.
    pub logical_sector_size_bytes: Option<u32>,
    /// Whether the medium is read-only, when known.
    pub read_only: Option<bool>,
    /// Stable medium identity.
    pub identity: MediaIdentity,
    /// Reader identity, kept separate from the medium identity.
    pub reader: Option<ReaderIdentity>,
    /// Aggregate mount state of the medium.
    pub mount_state: MountState,
    /// Known mount records for the medium and its partitions.
    pub mounts: Vec<MountRecord>,
    /// Partition table type, when known.
    pub partition_table: Option<String>,
    /// Partition records.
    pub partitions: Vec<PartitionSnapshot>,
    /// Detected guest installation metadata, if safely known.
    pub installation: InstallationInfo,
    /// Eligibility classification.
    pub eligibility: Eligibility,
}

impl PartialEq for MediaSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.same_snapshot(other)
    }
}

impl Eq for MediaSnapshot {}

impl MediaSnapshot {
    /// Construct a synthetic snapshot for tests and offline previews.
    ///
    /// The snapshot has no live backend handle and cannot be written through
    /// the legacy device path.
    pub fn synthetic(
        name: &str,
        vendor: &str,
        model: &str,
        capacity_bytes: u64,
        kind: MediaKind,
    ) -> Self {
        Self {
            name: name.to_owned(),
            path: format!("/dev/{name}"),
            backend: BackendIdentity::new("synthetic"),
            generation: 0,
            kind,
            vendor: Some(vendor.to_owned()),
            model: Some(model.to_owned()),
            transport: Some(match kind {
                MediaKind::SdCard => "SD/MMC".into(),
                MediaKind::UsbCardReader | MediaKind::UsbFlashDrive => "USB".into(),
                MediaKind::Unknown => "Unknown".into(),
            }),
            capacity_bytes: Some(capacity_bytes),
            logical_sector_size_bytes: Some(512),
            read_only: Some(false),
            identity: MediaIdentity {
                serial: Some(format!("SYNTHETIC-{name}")),
                cid: (kind == MediaKind::SdCard).then(|| "a".repeat(32)),
                disk_sequence: Some(1),
            },
            reader: None,
            mount_state: MountState::Unmounted,
            mounts: Vec::new(),
            partition_table: None,
            partitions: Vec::new(),
            installation: InstallationInfo::default(),
            eligibility: Eligibility::Eligible,
        }
    }

    /// Compare complete snapshot content, ignoring only the freshness tag.
    /// A different disk sequence, mount inventory, partition geometry or
    /// filesystem signature is never equal.
    pub fn same_snapshot(&self, other: &Self) -> bool {
        self.name == other.name
            && self.path == other.path
            && self.backend == other.backend
            && self.kind == other.kind
            && self.vendor == other.vendor
            && self.model == other.model
            && self.transport == other.transport
            && self.capacity_bytes == other.capacity_bytes
            && self.logical_sector_size_bytes == other.logical_sector_size_bytes
            && self.read_only == other.read_only
            && self.identity == other.identity
            && self.reader == other.reader
            && self.mount_state == other.mount_state
            && self.mounts == other.mounts
            && self.partition_table == other.partition_table
            && self.partitions == other.partitions
            && self.installation == other.installation
            && self.eligibility == other.eligibility
    }

    /// Set the generation tag.
    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }
}

/// Hardware overview returned by a read-only detail request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaOverview {
    /// Freshness generation of the response.
    pub generation: u64,
    /// Device name.
    pub name: String,
    /// Device path.
    pub path: String,
    /// Media class.
    pub kind: MediaKind,
    /// Manufacturer.
    pub manufacturer: Option<String>,
    /// Model.
    pub model: Option<String>,
    /// Transport description.
    pub transport: Option<String>,
    /// Separate reader identity.
    pub reader: Option<ReaderIdentity>,
    /// Separate medium identity.
    pub media_identity: MediaIdentity,
    /// Capacity in bytes.
    pub capacity_bytes: Option<u64>,
    /// Logical sector size in bytes.
    pub logical_sector_size_bytes: Option<u32>,
    /// Read-only state, when known.
    pub read_only: Option<bool>,
    /// Mount state.
    pub mount_state: MountState,
    /// Guest installation metadata, if known.
    pub installation: InstallationInfo,
    /// Partition table type.
    pub partition_table: Option<String>,
    /// Partition records with explicit units.
    pub partitions: Vec<PartitionSnapshot>,
}

impl MediaOverview {
    /// Build an overview from a snapshot.
    pub fn from_snapshot(snapshot: &MediaSnapshot) -> Self {
        Self {
            generation: snapshot.generation,
            name: snapshot.name.clone(),
            path: snapshot.path.clone(),
            kind: snapshot.kind,
            manufacturer: snapshot.vendor.clone(),
            model: snapshot.model.clone(),
            transport: snapshot.transport.clone(),
            reader: snapshot.reader.clone(),
            media_identity: snapshot.identity.clone(),
            capacity_bytes: snapshot.capacity_bytes,
            logical_sector_size_bytes: snapshot.logical_sector_size_bytes,
            read_only: snapshot.read_only,
            mount_state: snapshot.mount_state.clone(),
            installation: snapshot.installation.clone(),
            partition_table: snapshot.partition_table.clone(),
            partitions: snapshot.partitions.clone(),
        }
    }
}

/// Kind of one directory entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// Regular file.
    File,
    /// Directory.
    Directory,
    /// Symbolic link (never followed by the preview).
    Symlink,
    /// Another filesystem object.
    Other,
    /// Metadata did not identify the entry kind.
    Unknown,
}

/// One bounded, sanitised directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    /// Sanitised display name.
    pub name: String,
    /// Entry kind.
    pub kind: EntryKind,
    /// Size in bytes, when known.
    pub size_bytes: Option<u64>,
    /// Permission bits, when known.
    pub mode: Option<u16>,
    /// Symlink target, when safely available. Never followed.
    pub link_target: Option<String>,
}

/// Bounded directory listing from one partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryListing {
    /// One-based partition index.
    pub partition_index: u32,
    /// Normalised guest path.
    pub path: String,
    /// Filesystem type used to read the listing.
    pub filesystem: String,
    /// Entries in stable order.
    pub entries: Vec<DirectoryEntry>,
    /// Whether entries were omitted due to the configured bound.
    pub truncated: bool,
}

/// Bounded, sanitised file preview from one partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePreview {
    /// One-based partition index.
    pub partition_index: u32,
    /// Normalised guest path.
    pub path: String,
    /// Filesystem type used to read the preview.
    pub filesystem: String,
    /// Full file size in bytes, when known.
    pub size_bytes: Option<u64>,
    /// Leading file bytes, capped at [`MAX_PREVIEW_BYTES`].
    pub bytes: Vec<u8>,
    /// Sanitised lossy text representation of `bytes`.
    pub text: String,
    /// Whether the preview was truncated by the byte bound or file size.
    pub truncated: bool,
}

/// Geometry and explanation for a filesystem preview that is not supported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedPreview {
    /// Partition geometry and metadata.
    pub partition: PartitionSnapshot,
    /// Normalised guest path.
    pub path: String,
    /// Why preview is unavailable.
    pub explanation: String,
}

/// Request for one read-only media detail view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaDetailRequest {
    /// Hardware, installation and partition overview.
    Overview,
    /// Partition geometry and mount records.
    Partitions,
    /// List one directory on a partition.
    ListFiles {
        /// One-based partition index.
        partition_index: u32,
        /// Absolute guest path.
        path: String,
        /// Optional entry limit; clamped to [`MAX_DIRECTORY_ENTRIES`].
        max_entries: Option<usize>,
    },
    /// Preview one regular file on a partition.
    PreviewFile {
        /// One-based partition index.
        partition_index: u32,
        /// Absolute guest path.
        path: String,
        /// Optional byte limit; clamped to [`MAX_PREVIEW_BYTES`].
        max_bytes: Option<usize>,
    },
}

/// Response to a read-only detail request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaDetailResponse {
    /// Hardware/installation overview.
    Overview(Box<MediaOverview>),
    /// Partition records.
    Partitions(Vec<PartitionSnapshot>),
    /// Directory listing.
    Files(DirectoryListing),
    /// Bounded file preview.
    File(FilePreview),
    /// Unsupported filesystem preview with geometry and explanation.
    Unsupported(UnsupportedPreview),
}

/// Typed media backend failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaError {
    /// The operation was cancelled before completion.
    Cancelled,
    /// The requested media or path no longer exists.
    NotFound(String),
    /// The media is not eligible for the requested operation.
    NotEligible(String),
    /// Access to raw media or a fixture was denied.
    PermissionDenied(String),
    /// The feature or filesystem is unsupported.
    Unsupported(String),
    /// The request was invalid.
    InvalidRequest(String),
    /// A guest path was unsafe or traversed.
    InvalidPath(String),
    /// The snapshot or session is stale.
    StaleSnapshot(String),
    /// A provisional metadata-only snapshot cannot be used for this action.
    Provisional(String),
    /// The medium is busy or still mounted.
    Busy(String),
    /// The medium or session is read-only.
    ReadOnly(String),
    /// The image does not fit or has invalid size.
    Capacity(String),
    /// Metadata or filesystem bytes were malformed or out of bounds.
    InvalidData(String),
    /// A backend I/O failure.
    Io(String),
    /// A scripted or backend-specific failure.
    Backend(String),
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::NotFound(reason) => write!(f, "not found: {reason}"),
            Self::NotEligible(reason) => write!(f, "not eligible: {reason}"),
            Self::PermissionDenied(reason) => write!(f, "permission denied: {reason}"),
            Self::Unsupported(reason) => write!(f, "unsupported: {reason}"),
            Self::InvalidRequest(reason) => write!(f, "invalid request: {reason}"),
            Self::InvalidPath(reason) => write!(f, "invalid path: {reason}"),
            Self::StaleSnapshot(reason) => write!(f, "stale snapshot: {reason}"),
            Self::Provisional(reason) => write!(f, "provisional snapshot: {reason}"),
            Self::Busy(reason) => write!(f, "busy: {reason}"),
            Self::ReadOnly(reason) => write!(f, "read-only: {reason}"),
            Self::Capacity(reason) => write!(f, "capacity: {reason}"),
            Self::InvalidData(reason) => write!(f, "invalid media data: {reason}"),
            Self::Io(reason) => write!(f, "I/O error: {reason}"),
            Self::Backend(reason) => write!(f, "backend error: {reason}"),
        }
    }
}

impl std::error::Error for MediaError {}

impl From<std::io::Error> for MediaError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Cooperative cancellation token shared by detail, preparation and transfer.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// Create a fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel the operation.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Return [`MediaError::Cancelled`] when cancelled.
    pub fn check(&self) -> Result<(), MediaError> {
        if self.is_cancelled() {
            Err(MediaError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Kind of media event reported by a backend or watcher source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaEventKind {
    /// New media appeared.
    Inserted,
    /// Media disappeared.
    Removed,
    /// Existing media metadata or content changed.
    Changed,
    /// Inventory order changed.
    Reordered,
    /// Events were lost or the source overflowed.
    LostEvents,
    /// Event source failed; timed reconciliation takes over.
    Error,
}

/// One event from a media event source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaEvent {
    /// Event category.
    pub kind: MediaEventKind,
    /// Affected device path, when known.
    pub path: Option<String>,
    /// Optional sanitised detail.
    pub detail: Option<String>,
}

impl MediaEvent {
    /// Insertion event.
    pub fn inserted(path: impl Into<String>) -> Self {
        Self {
            kind: MediaEventKind::Inserted,
            path: Some(path.into()),
            detail: None,
        }
    }

    /// Removal event.
    pub fn removed(path: impl Into<String>) -> Self {
        Self {
            kind: MediaEventKind::Removed,
            path: Some(path.into()),
            detail: None,
        }
    }

    /// Change event.
    pub fn changed(path: impl Into<String>) -> Self {
        Self {
            kind: MediaEventKind::Changed,
            path: Some(path.into()),
            detail: None,
        }
    }

    /// Reorder event.
    pub fn reordered(detail: impl Into<String>) -> Self {
        Self {
            kind: MediaEventKind::Reordered,
            path: None,
            detail: Some(detail.into()),
        }
    }

    /// Lost-event overflow notification.
    pub fn lost_events() -> Self {
        Self {
            kind: MediaEventKind::LostEvents,
            path: None,
            detail: Some("device event queue overflowed".into()),
        }
    }

    /// Event source error.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            kind: MediaEventKind::Error,
            path: None,
            detail: Some(message.into()),
        }
    }
}

/// Backend operation names used for call recording and notices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BackendOperation {
    /// Passive inventory.
    Inventory,
    /// Event polling.
    Events,
    /// Read-only details.
    Details,
    /// Explicit preparation of one selected destination.
    Prepare,
    /// Scoped transfer to a prepared destination.
    Transfer,
    /// Release of a prepared destination.
    Release,
}

/// A non-fatal notice retained for an explicit operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaNotice {
    /// Affected device path, when applicable.
    pub device_path: Option<String>,
    /// Operation that produced the notice.
    pub operation: BackendOperation,
    /// Freshness generation.
    pub generation: u64,
    /// Sanitised actionable reason.
    pub message: String,
}

/// Passive inventory result with its freshness generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InventorySnapshot {
    /// Increasing generation of this inventory.
    pub generation: u64,
    /// Presentable media snapshots in backend order.
    pub media: Vec<MediaSnapshot>,
    /// Deduplicated non-fatal notices.
    pub notices: Vec<MediaNotice>,
}

/// Opaque prepared-media session. Raw handles live only inside the backend.
#[derive(Clone, Debug)]
pub struct PreparedMedia {
    snapshot: MediaSnapshot,
    backend: BackendIdentity,
    session: u64,
}

impl PreparedMedia {
    pub(crate) fn new(snapshot: MediaSnapshot, backend: BackendIdentity, session: u64) -> Self {
        Self {
            snapshot,
            backend,
            session,
        }
    }

    /// Snapshot bound to this prepared session.
    pub fn snapshot(&self) -> &MediaSnapshot {
        &self.snapshot
    }

    /// Backend that owns this prepared session.
    pub fn backend(&self) -> &BackendIdentity {
        &self.backend
    }

    pub(crate) fn session(&self) -> u64 {
        self.session
    }
}

/// Transfer phase reported by a media backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaTransferPhase {
    /// Writing image bytes.
    Writing,
    /// Flushing media caches.
    Flushing,
    /// Independent read-back verification.
    ReadingBack,
    /// Complete and verified.
    Complete,
}

/// Progress sample from a media backend transfer.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaTransferProgress {
    /// Current phase.
    pub phase: MediaTransferPhase,
    /// Completed bytes in this phase.
    pub done_bytes: u64,
    /// Total image bytes.
    pub total_bytes: u64,
}

/// Successful scoped transfer result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferReport {
    /// Number of bytes written.
    pub written_bytes: u64,
    /// Whether complete read-back verification succeeded.
    pub verified: bool,
    /// Freshness generation of the media snapshot.
    pub generation: u64,
}

/// Platform-neutral media backend operations.
///
/// Backends own all raw handles. Frontends refer to media only through
/// immutable snapshots, opaque prepared sessions and typed errors.
pub trait MediaBackend {
    /// Passive inventory. Must not prompt, unmount or detach media.
    fn inventory(&mut self) -> Result<InventorySnapshot, MediaError>;
    /// Drain queued metadata events without blocking.
    fn poll_events(&mut self) -> Result<Vec<MediaEvent>, MediaError>;
    /// Read-only detail request bound to an existing snapshot.
    fn details(
        &mut self,
        snapshot: &MediaSnapshot,
        request: MediaDetailRequest,
        cancel: &CancelToken,
    ) -> Result<MediaDetailResponse, MediaError>;
    /// Prepare one explicitly selected eligible destination.
    fn prepare(
        &mut self,
        snapshot: &MediaSnapshot,
        cancel: &CancelToken,
    ) -> Result<PreparedMedia, MediaError>;
    /// Transfer image bytes through a prepared, scoped session.
    fn transfer(
        &mut self,
        prepared: PreparedMedia,
        image: &[u8],
        cancel: &CancelToken,
        progress: &mut dyn FnMut(MediaTransferProgress),
    ) -> Result<TransferReport, MediaError>;
    /// Release a prepared session that was not transferred.
    fn release(&mut self, prepared: PreparedMedia);
}

/// Replace control characters with `?` and bound display length.
pub fn sanitize_display(input: &str, max_chars: usize) -> String {
    input
        .chars()
        .take(max_chars)
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

/// Normalise and validate an absolute guest path.
///
/// Traversal, NUL, control bytes, backslashes and overlong paths are rejected.
pub fn normalize_guest_path(path: &str) -> Result<String, MediaError> {
    if path.len() > MAX_PREVIEW_PATH_BYTES {
        return Err(MediaError::InvalidPath("guest path is too long".into()));
    }
    if !path.starts_with('/') {
        return Err(MediaError::InvalidPath(
            "guest path must be absolute".into(),
        ));
    }
    if path
        .chars()
        .any(|ch| ch == '\0' || ch == '\\' || ch.is_control())
    {
        return Err(MediaError::InvalidPath(
            "guest path contains a forbidden character".into(),
        ));
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(MediaError::InvalidPath(
                    "guest path contains traversal".into(),
                ));
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        Ok("/".into())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

fn clamp_limit(requested: Option<usize>, maximum: usize) -> usize {
    requested.unwrap_or(maximum).clamp(1, maximum)
}

/// A read-only bounded file slice used only by fixture/session backends.
#[derive(Debug)]
pub(crate) struct BoundedReader {
    file: File,
    base: u64,
    size: u64,
}

impl BoundedReader {
    pub(crate) fn open(path: &Path, offset: u64, size: u64) -> Result<Self, MediaError> {
        if size == 0 {
            return Err(MediaError::InvalidData("preview slice is empty".into()));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|error| MediaError::Io(format!("open preview fixture: {error}")))?;
        let metadata = file
            .metadata()
            .map_err(|error| MediaError::Io(format!("stat preview fixture: {error}")))?;
        let block_device = metadata.file_type().is_block_device();
        if !metadata.is_file() && !block_device {
            return Err(MediaError::InvalidData(
                "preview source is not a regular fixture or block device".into(),
            ));
        }
        let end = offset
            .checked_add(size)
            .ok_or_else(|| MediaError::InvalidData("preview slice overflows".into()))?;
        if metadata.is_file() && end > metadata.len() {
            return Err(MediaError::InvalidData(format!(
                "preview slice {offset}+{size} exceeds {} bytes",
                metadata.len()
            )));
        }
        if block_device && (!offset.is_multiple_of(512) || !size.is_multiple_of(512)) {
            return Err(MediaError::InvalidData(
                "block preview slice is not sector aligned".into(),
            ));
        }
        Ok(Self {
            file,
            base: offset,
            size,
        })
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, len: usize) -> Result<Vec<u8>, MediaError> {
        let len_u64 =
            u64::try_from(len).map_err(|_| MediaError::InvalidData("read is too large".into()))?;
        let end = offset
            .checked_add(len_u64)
            .ok_or_else(|| MediaError::InvalidData("read range overflows".into()))?;
        if end > self.size {
            return Err(MediaError::InvalidData(format!(
                "read {offset}+{len} exceeds preview slice {}",
                self.size
            )));
        }
        let mut buffer = vec![0u8; len];
        self.file
            .read_exact_at(&mut buffer, self.base + offset)
            .map_err(|error| MediaError::Io(format!("read preview fixture: {error}")))?;
        Ok(buffer)
    }
}

fn checked_read(reader: &BoundedReader, offset: u64, len: usize) -> Result<Vec<u8>, MediaError> {
    reader.read(offset, len)
}

fn sanitized_preview_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    sanitize_display(&text, MAX_PREVIEW_BYTES)
}

fn partition_for(
    snapshot: &MediaSnapshot,
    partition_index: u32,
) -> Result<&PartitionSnapshot, MediaError> {
    let position = partition_index
        .checked_sub(1)
        .ok_or_else(|| MediaError::InvalidRequest("partition index is one-based".into()))?;
    let partition = snapshot
        .partitions
        .get(position as usize)
        .ok_or_else(|| MediaError::NotFound(format!("partition {partition_index} is absent")))?;
    if partition.sector_size_bytes == 0
        || partition
            .start_bytes
            .checked_add(partition.size_bytes)
            .is_none()
    {
        return Err(MediaError::InvalidData(
            "partition geometry is malformed".into(),
        ));
    }
    Ok(partition)
}

fn unsupported_preview(
    snapshot: &MediaSnapshot,
    partition: &PartitionSnapshot,
    path: String,
    explanation: impl Into<String>,
) -> MediaDetailResponse {
    let _ = snapshot;
    MediaDetailResponse::Unsupported(UnsupportedPreview {
        partition: partition.clone(),
        path,
        explanation: explanation.into(),
    })
}

/// Whether the metadata signature names a filesystem with a bounded preview reader.
pub(crate) fn is_supported_preview_fs(filesystem: Option<&str>) -> bool {
    let Some(filesystem) = filesystem else {
        return false;
    };
    matches!(
        filesystem.trim().to_ascii_lowercase().as_str(),
        "vfat" | "fat" | "fat12" | "fat16" | "fat32" | "msdos" | "ufs" | "ufs1" | "ufs2"
    )
}

/// Execute one explicit bounded read-only preview against a media snapshot.
///
/// Raw block devices are opened read-only without following symlinks; no host
/// mount, write or authorization call is performed. The caller must revalidate
/// the live snapshot identity before and after this operation. An excluded
/// snapshot is refused; provisional snapshots may attempt a read-only preview
/// and surface permission denial as a typed error once.
pub fn preview_media_snapshot(
    snapshot: &MediaSnapshot,
    request: &MediaDetailRequest,
    cancel: &CancelToken,
) -> Result<MediaDetailResponse, MediaError> {
    cancel.check()?;
    if let Eligibility::Excluded { reasons } = &snapshot.eligibility {
        return Err(MediaError::NotEligible(reasons.join("; ")));
    }
    if snapshot.path.is_empty() || !snapshot.path.starts_with('/') {
        return Err(MediaError::InvalidPath(
            "media snapshot path is not absolute".into(),
        ));
    }
    match request {
        MediaDetailRequest::Overview => {
            return Ok(MediaDetailResponse::Overview(Box::new(
                MediaOverview::from_snapshot(snapshot),
            )));
        }
        MediaDetailRequest::Partitions => {
            return Ok(MediaDetailResponse::Partitions(snapshot.partitions.clone()));
        }
        MediaDetailRequest::ListFiles { .. } | MediaDetailRequest::PreviewFile { .. } => {}
    }
    let response =
        preview_fixture(Path::new(&snapshot.path), snapshot, request).map_err(map_preview_error)?;
    cancel.check()?;
    Ok(response)
}

fn map_preview_error(error: MediaError) -> MediaError {
    match error {
        MediaError::Io(message) | MediaError::InvalidData(message)
            if message.to_ascii_lowercase().contains("permission denied") =>
        {
            MediaError::PermissionDenied(message)
        }
        other => other,
    }
}

/// Execute a directory or file preview against a read-only regular fixture.
///
/// This is the shared bounded reader used by simulated sessions and tests.
/// The caller must have already verified snapshot identity and cancellation.
pub(crate) fn preview_fixture(
    fixture_path: &Path,
    snapshot: &MediaSnapshot,
    request: &MediaDetailRequest,
) -> Result<MediaDetailResponse, MediaError> {
    match request {
        MediaDetailRequest::Overview => Ok(MediaDetailResponse::Overview(Box::new(
            MediaOverview::from_snapshot(snapshot),
        ))),
        MediaDetailRequest::Partitions => {
            Ok(MediaDetailResponse::Partitions(snapshot.partitions.clone()))
        }
        MediaDetailRequest::ListFiles {
            partition_index,
            path,
            max_entries,
        } => {
            let normalized = normalize_guest_path(path)?;
            let partition = partition_for(snapshot, *partition_index)?;
            let filesystem = partition.filesystem.as_deref().unwrap_or("").trim();
            let lower = filesystem.to_ascii_lowercase();
            let limit = clamp_limit(*max_entries, MAX_DIRECTORY_ENTRIES);
            match lower.as_str() {
                "vfat" | "fat" | "fat12" | "fat16" | "fat32" | "msdos" => {
                    let reader = BoundedReader::open(
                        fixture_path,
                        partition.start_bytes,
                        partition.size_bytes,
                    )?;
                    list_fat(&reader, partition, &normalized, limit, filesystem)
                }
                "ufs" | "ufs1" | "ufs2" => {
                    list_ufs(fixture_path, partition, &normalized, limit, filesystem)
                }
                _ => Ok(unsupported_preview(
                    snapshot,
                    partition,
                    normalized,
                    if filesystem.is_empty() {
                        "unknown filesystem signature; only geometry is available".to_owned()
                    } else {
                        format!("filesystem {filesystem:?} does not support read-only file preview")
                    },
                )),
            }
        }
        MediaDetailRequest::PreviewFile {
            partition_index,
            path,
            max_bytes,
        } => {
            let normalized = normalize_guest_path(path)?;
            let partition = partition_for(snapshot, *partition_index)?;
            let filesystem = partition.filesystem.as_deref().unwrap_or("").trim();
            let lower = filesystem.to_ascii_lowercase();
            let limit = clamp_limit(*max_bytes, MAX_PREVIEW_BYTES);
            match lower.as_str() {
                "vfat" | "fat" | "fat12" | "fat16" | "fat32" | "msdos" => {
                    let reader = BoundedReader::open(
                        fixture_path,
                        partition.start_bytes,
                        partition.size_bytes,
                    )?;
                    preview_fat(&reader, partition, &normalized, limit, filesystem)
                }
                "ufs" | "ufs1" | "ufs2" => {
                    preview_ufs(fixture_path, partition, &normalized, limit, filesystem)
                }
                _ => Ok(unsupported_preview(
                    snapshot,
                    partition,
                    normalized,
                    if filesystem.is_empty() {
                        "unknown filesystem signature; only geometry is available".to_owned()
                    } else {
                        format!("filesystem {filesystem:?} does not support read-only file preview")
                    },
                )),
            }
        }
    }
}

fn list_ufs(
    fixture_path: &Path,
    partition: &PartitionSnapshot,
    path: &str,
    limit: usize,
    filesystem: &str,
) -> Result<MediaDetailResponse, MediaError> {
    let mut fs = BaseFs::open(fixture_path, partition.start_bytes, partition.size_bytes)
        .map_err(|error| MediaError::InvalidData(format!("invalid UFS filesystem: {error}")))?;
    let target = fs.lstat(path).map_err(MediaError::InvalidData)?;
    match target {
        BaseEntry::Missing => return Err(MediaError::NotFound(path.to_owned())),
        BaseEntry::Present(attr) if raven_image::kind_name(attr.kind) == "directory" => {}
        BaseEntry::Present(attr) if raven_image::kind_name(attr.kind) == "symlink" => {
            return Err(MediaError::InvalidPath(
                "symlink escapes are not followed".into(),
            ));
        }
        BaseEntry::Present(_) => {
            return Err(MediaError::InvalidRequest(format!(
                "{path} is not a directory"
            )));
        }
    }
    let names = fs.read_dir(path).map_err(MediaError::InvalidData)?;
    let truncated = names.len() > limit;
    let mut entries = Vec::new();
    for name in names.into_iter().take(limit) {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            continue;
        }
        let child_path = if path == "/" {
            format!("/{name}")
        } else {
            format!("{path}/{name}")
        };
        let attr = match fs.lstat(&child_path).map_err(MediaError::InvalidData)? {
            BaseEntry::Present(attr) => attr,
            BaseEntry::Missing => continue,
        };
        let kind = match raven_image::kind_name(attr.kind) {
            "file" => EntryKind::File,
            "directory" => EntryKind::Directory,
            "symlink" => EntryKind::Symlink,
            _ => EntryKind::Other,
        };
        let link_target = if kind == EntryKind::Symlink {
            fs.read_link(&attr)
                .ok()
                .map(|target| sanitize_display(&target, 256))
        } else {
            None
        };
        entries.push(DirectoryEntry {
            name: sanitize_display(&name, 255),
            kind,
            size_bytes: (kind == EntryKind::File).then_some(attr.size),
            mode: Some(attr.mode),
            link_target,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(MediaDetailResponse::Files(DirectoryListing {
        partition_index: partition.index.unwrap_or(1),
        path: path.to_owned(),
        filesystem: filesystem.to_owned(),
        entries,
        truncated,
    }))
}

fn preview_ufs(
    fixture_path: &Path,
    partition: &PartitionSnapshot,
    path: &str,
    limit: usize,
    filesystem: &str,
) -> Result<MediaDetailResponse, MediaError> {
    let mut fs = BaseFs::open(fixture_path, partition.start_bytes, partition.size_bytes)
        .map_err(|error| MediaError::InvalidData(format!("invalid UFS filesystem: {error}")))?;
    let attr = match fs.lstat(path).map_err(MediaError::InvalidData)? {
        BaseEntry::Missing => return Err(MediaError::NotFound(path.to_owned())),
        BaseEntry::Present(attr) if raven_image::kind_name(attr.kind) == "symlink" => {
            return Err(MediaError::InvalidPath(
                "symlink escapes are not followed".into(),
            ));
        }
        BaseEntry::Present(attr) if raven_image::kind_name(attr.kind) == "file" => attr,
        BaseEntry::Present(_) => {
            return Err(MediaError::InvalidRequest(format!(
                "{path} is not a regular file"
            )));
        }
    };
    let bytes = fs
        .read_prefix(&attr, limit)
        .map_err(MediaError::InvalidData)?;
    let truncated = attr.size > bytes.len() as u64;
    let text = sanitized_preview_text(&bytes);
    Ok(MediaDetailResponse::File(FilePreview {
        partition_index: partition.index.unwrap_or(1),
        path: path.to_owned(),
        filesystem: filesystem.to_owned(),
        size_bytes: Some(attr.size),
        bytes,
        text,
        truncated,
    }))
}

const MAX_FAT_DIRECTORY_BYTES: usize = 1024 * 1024;
const MAX_FAT_CHAIN_CLUSTERS: u32 = 65536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FatKind {
    Fat12,
    Fat16,
    Fat32,
}

impl FatKind {
    fn entry_size(self) -> usize {
        match self {
            Self::Fat12 => 2,
            Self::Fat16 => 2,
            Self::Fat32 => 4,
        }
    }

    fn end_of_chain(self, value: u32) -> bool {
        match self {
            Self::Fat12 => value >= 0x0ff8,
            Self::Fat16 => value >= 0xfff8,
            Self::Fat32 => value >= 0x0fff_fff8,
        }
    }

    fn bad_cluster(self, value: u32) -> bool {
        match self {
            Self::Fat12 => value == 0x0ff7,
            Self::Fat16 => value == 0xfff7,
            Self::Fat32 => value == 0x0fff_fff7,
        }
    }
}

#[derive(Clone, Debug)]
struct FatGeometry {
    kind: FatKind,
    bytes_per_sector: u32,
    sectors_per_cluster: u32,
    fat_start_sector: u64,
    fat_sectors: u32,
    root_dir_sectors: u32,
    total_sectors: u32,
    data_start_sector: u64,
    root_start_sector: u64,
    root_cluster: u32,
    cluster_count: u32,
}

impl FatGeometry {
    fn cluster_bytes(&self) -> Result<usize, MediaError> {
        let bytes = u64::from(self.sectors_per_cluster)
            .checked_mul(u64::from(self.bytes_per_sector))
            .ok_or_else(|| MediaError::InvalidData("FAT cluster size overflows".into()))?;
        usize::try_from(bytes)
            .map_err(|_| MediaError::InvalidData("FAT cluster size is too large".into()))
    }

    fn sector_offset(&self, sector: u64) -> Result<u64, MediaError> {
        if sector >= u64::from(self.total_sectors) {
            return Err(MediaError::InvalidData(
                "FAT sector outside filesystem bounds".into(),
            ));
        }
        sector
            .checked_mul(u64::from(self.bytes_per_sector))
            .ok_or_else(|| MediaError::InvalidData("FAT sector offset overflows".into()))
    }

    fn cluster_sector(&self, cluster: u32) -> Result<u64, MediaError> {
        if cluster < 2 || cluster >= self.cluster_count.saturating_add(2) {
            return Err(MediaError::InvalidData(
                "FAT cluster outside filesystem bounds".into(),
            ));
        }
        let relative = u64::from(cluster - 2)
            .checked_mul(u64::from(self.sectors_per_cluster))
            .ok_or_else(|| MediaError::InvalidData("FAT cluster offset overflows".into()))?;
        self.data_start_sector
            .checked_add(relative)
            .ok_or_else(|| MediaError::InvalidData("FAT cluster offset overflows".into()))
    }
}

fn le16(bytes: &[u8], offset: usize) -> Result<u16, MediaError> {
    let raw = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| MediaError::InvalidData("FAT boot sector is truncated".into()))?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}

fn le32(bytes: &[u8], offset: usize) -> Result<u32, MediaError> {
    let raw = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| MediaError::InvalidData("FAT boot sector is truncated".into()))?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn parse_fat_geometry(reader: &BoundedReader) -> Result<FatGeometry, MediaError> {
    if reader.size() < 512 {
        return Err(MediaError::InvalidData(
            "FAT partition is shorter than one sector".into(),
        ));
    }
    let boot = checked_read(reader, 0, 512)?;
    let info = parse_boot_sector(&boot)
        .map_err(|reason| MediaError::InvalidData(format!("invalid FAT boot sector: {reason}")))?;
    let reserved = u32::from(le16(&boot, 14)?);
    let fats = u32::from(boot[16]);
    let root_entries = u32::from(le16(&boot, 17)?);
    let total16 = u32::from(le16(&boot, 19)?);
    let fat16 = u32::from(le16(&boot, 22)?);
    let total32 = le32(&boot, 32)?;
    let fat32 = le32(&boot, 36)?;
    let root_cluster = if info.kind == "FAT32" {
        le32(&boot, 44)?
    } else {
        0
    };
    let total = if total16 != 0 { total16 } else { total32 };
    let fat_sectors = if fat16 != 0 { fat16 } else { fat32 };
    let kind = match info.kind.as_str() {
        "FAT12" => FatKind::Fat12,
        "FAT16" => FatKind::Fat16,
        "FAT32" => FatKind::Fat32,
        other => {
            return Err(MediaError::Unsupported(format!(
                "unsupported FAT variant {other:?}"
            )));
        }
    };
    if reserved == 0 || !(1..=4).contains(&fats) || fat_sectors == 0 || total == 0 {
        return Err(MediaError::InvalidData(
            "FAT geometry has zero or out-of-range fields".into(),
        ));
    }
    let root_dir_sectors = if kind == FatKind::Fat32 {
        if root_entries != 0 || root_cluster < 2 {
            return Err(MediaError::InvalidData(
                "FAT32 root directory fields are invalid".into(),
            ));
        }
        0
    } else {
        root_entries
            .checked_mul(32)
            .ok_or_else(|| MediaError::InvalidData("FAT root directory overflows".into()))?
            .div_ceil(info.bytes_per_sector)
    };
    let fat_total = fats
        .checked_mul(fat_sectors)
        .ok_or_else(|| MediaError::InvalidData("FAT table size overflows".into()))?;
    let root_start_sector = u64::from(reserved) + u64::from(fat_total);
    let data_start_sector = root_start_sector + u64::from(root_dir_sectors);
    let total_u64 = u64::from(total);
    if data_start_sector >= total_u64 {
        return Err(MediaError::InvalidData(
            "FAT data region is outside filesystem bounds".into(),
        ));
    }
    let data_sectors = total_u64 - data_start_sector;
    let cluster_count = data_sectors / u64::from(info.sectors_per_cluster);
    if cluster_count == 0 || cluster_count > u64::from(MAX_FAT_CHAIN_CLUSTERS) {
        return Err(MediaError::InvalidData(
            "FAT cluster count is out of bounds".into(),
        ));
    }
    let total_bytes = total_u64
        .checked_mul(u64::from(info.bytes_per_sector))
        .ok_or_else(|| MediaError::InvalidData("FAT size overflows".into()))?;
    if total_bytes > reader.size() {
        return Err(MediaError::InvalidData(format!(
            "FAT filesystem size {total_bytes} exceeds partition {}",
            reader.size()
        )));
    }
    let fat_bytes = u64::from(fat_sectors) * u64::from(info.bytes_per_sector);
    let minimum_fat_bytes =
        cluster_count.saturating_add(2) * u64::try_from(kind.entry_size()).unwrap_or(4);
    if minimum_fat_bytes > fat_bytes {
        return Err(MediaError::InvalidData(
            "FAT table is too small for declared clusters".into(),
        ));
    }
    Ok(FatGeometry {
        kind,
        bytes_per_sector: info.bytes_per_sector,
        sectors_per_cluster: info.sectors_per_cluster,
        fat_start_sector: u64::from(reserved),
        fat_sectors,
        root_dir_sectors,
        total_sectors: total,
        data_start_sector,
        root_start_sector,
        root_cluster,
        cluster_count: u32::try_from(cluster_count)
            .map_err(|_| MediaError::InvalidData("FAT cluster count overflows".into()))?,
    })
}

fn fat_entry(reader: &BoundedReader, geom: &FatGeometry, cluster: u32) -> Result<u32, MediaError> {
    if cluster < 2 || cluster >= geom.cluster_count.saturating_add(2) {
        return Err(MediaError::InvalidData(
            "FAT cluster outside filesystem bounds".into(),
        ));
    }
    let byte_offset = match geom.kind {
        FatKind::Fat12 => u64::from(cluster) + u64::from(cluster / 2),
        FatKind::Fat16 => u64::from(cluster) * 2,
        FatKind::Fat32 => u64::from(cluster) * 4,
    };
    let fat_bytes = u64::from(geom.fat_sectors)
        .checked_mul(u64::from(geom.bytes_per_sector))
        .ok_or_else(|| MediaError::InvalidData("FAT table size overflows".into()))?;
    if byte_offset + geom.kind.entry_size() as u64 > fat_bytes {
        return Err(MediaError::InvalidData(
            "FAT entry outside table bounds".into(),
        ));
    }
    let table_offset = geom
        .fat_start_sector
        .checked_mul(u64::from(geom.bytes_per_sector))
        .ok_or_else(|| MediaError::InvalidData("FAT table offset overflows".into()))?;
    let start = table_offset
        .checked_add(byte_offset)
        .ok_or_else(|| MediaError::InvalidData("FAT table offset overflows".into()))?;
    let raw = reader.read(start, geom.kind.entry_size())?;
    match geom.kind {
        FatKind::Fat12 => {
            if raw.len() < 2 {
                return Err(MediaError::InvalidData("FAT12 entry is short".into()));
            }
            let pair = u16::from_le_bytes([raw[0], raw[1]]);
            Ok(if cluster & 1 == 0 {
                u32::from(pair & 0x0fff)
            } else {
                u32::from(pair >> 4)
            })
        }
        FatKind::Fat16 => {
            if raw.len() < 2 {
                return Err(MediaError::InvalidData("FAT16 entry is short".into()));
            }
            Ok(u32::from(u16::from_le_bytes([raw[0], raw[1]])))
        }
        FatKind::Fat32 => {
            if raw.len() < 4 {
                return Err(MediaError::InvalidData("FAT32 entry is short".into()));
            }
            Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) & 0x0fff_ffff)
        }
    }
}

#[derive(Clone, Debug)]
struct FatEntry {
    name: String,
    is_dir: bool,
    cluster: u32,
    size_bytes: u64,
}

#[derive(Clone, Copy, Debug)]
enum FatDirRef {
    RootFixed,
    Cluster(u32),
}

fn decode_fat_name(raw: &[u8]) -> String {
    let mut out = String::new();
    for byte in raw {
        let byte = if *byte == b'\0' { b' ' } else { *byte };
        if byte == b' ' {
            break;
        }
        let ch = if (0x21..=0x7e).contains(&byte) {
            byte as char
        } else {
            '?'
        };
        out.push(ch);
    }
    out
}

fn parse_fat_entries(
    chunk: &[u8],
    geom: &FatGeometry,
    entries: &mut Vec<FatEntry>,
    limit: usize,
) -> Result<(bool, bool), MediaError> {
    let mut truncated = false;
    for raw in chunk.chunks_exact(32) {
        if raw[0] == 0 {
            return Ok((true, truncated));
        }
        if raw[0] == 0xe5 {
            continue;
        }
        let attr = raw[11];
        if attr == 0x0f || attr & 0x08 != 0 {
            continue;
        }
        let mut short = [0u8; 11];
        short.copy_from_slice(&raw[..11]);
        if short[0] == 0x05 {
            short[0] = 0xe5;
        }
        let base = decode_fat_name(&short[..8]);
        let ext = decode_fat_name(&short[8..11]);
        let name = if ext.is_empty() {
            base
        } else {
            format!("{base}.{ext}")
        };
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        if entries.len() >= limit {
            truncated = true;
            continue;
        }
        let high = match geom.kind {
            FatKind::Fat32 => u32::from(u16::from_le_bytes([raw[20], raw[21]])),
            _ => 0,
        };
        let low = u32::from(u16::from_le_bytes([raw[26], raw[27]]));
        let cluster = (high << 16) | low;
        let size_bytes = u64::from(u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]));
        entries.push(FatEntry {
            name: sanitize_display(&name, 255),
            is_dir: attr & 0x10 != 0,
            cluster,
            size_bytes,
        });
    }
    Ok((false, truncated))
}

fn fat_read_directory(
    reader: &BoundedReader,
    geom: &FatGeometry,
    dir: FatDirRef,
    limit: usize,
) -> Result<(Vec<FatEntry>, bool), MediaError> {
    let mut entries = Vec::new();
    let mut truncated = false;
    match dir {
        FatDirRef::RootFixed => {
            let bytes = u64::from(geom.root_dir_sectors)
                .checked_mul(u64::from(geom.bytes_per_sector))
                .ok_or_else(|| MediaError::InvalidData("FAT root size overflows".into()))?;
            if bytes > MAX_FAT_DIRECTORY_BYTES as u64 {
                return Err(MediaError::InvalidData(
                    "FAT root directory exceeds preview bound".into(),
                ));
            }
            let offset = geom.sector_offset(geom.root_start_sector)?;
            let mut consumed = 0u64;
            while consumed < bytes {
                let take = (bytes - consumed).min(u64::from(geom.bytes_per_sector)) as usize;
                let chunk = reader.read(offset + consumed, take)?;
                let (end, cut) = parse_fat_entries(&chunk, geom, &mut entries, limit)?;
                truncated |= cut;
                consumed += take as u64;
                if end {
                    break;
                }
            }
        }
        FatDirRef::Cluster(start) => {
            let mut cluster = start;
            let mut visited = BTreeSet::new();
            loop {
                if !visited.insert(cluster) || visited.len() > MAX_FAT_CHAIN_CLUSTERS as usize {
                    return Err(MediaError::InvalidData(
                        "FAT directory chain loops or exceeds bounds".into(),
                    ));
                }
                let sector = geom.cluster_sector(cluster)?;
                let offset = geom.sector_offset(sector)?;
                let len = geom.cluster_bytes()?;
                if len > MAX_FAT_DIRECTORY_BYTES {
                    return Err(MediaError::InvalidData(
                        "FAT directory cluster exceeds preview bound".into(),
                    ));
                }
                let chunk = reader.read(offset, len)?;
                let (end, cut) = parse_fat_entries(&chunk, geom, &mut entries, limit)?;
                truncated |= cut;
                if end || cut {
                    break;
                }
                let next = fat_entry(reader, geom, cluster)?;
                if geom.kind.bad_cluster(next) || next == 0 {
                    return Err(MediaError::InvalidData(
                        "FAT directory chain is malformed".into(),
                    ));
                }
                if geom.kind.end_of_chain(next) {
                    break;
                }
                cluster = next;
            }
        }
    }
    Ok((entries, truncated))
}

fn fat_resolve_dir(
    reader: &BoundedReader,
    geom: &FatGeometry,
    path: &str,
) -> Result<FatDirRef, MediaError> {
    let mut current = if geom.kind == FatKind::Fat32 {
        FatDirRef::Cluster(geom.root_cluster)
    } else {
        FatDirRef::RootFixed
    };
    let components: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    for (index, component) in components.iter().enumerate() {
        if *component == "." || *component == ".." || component.contains('\\') {
            return Err(MediaError::InvalidPath(
                "guest path contains traversal".into(),
            ));
        }
        let (entries, _) = fat_read_directory(reader, geom, current, MAX_DIRECTORY_ENTRIES)?;
        let entry = entries
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(component))
            .ok_or_else(|| MediaError::NotFound(path.to_owned()))?;
        if !entry.is_dir {
            if index + 1 == components.len() {
                return Err(MediaError::InvalidRequest(format!(
                    "{path} is not a directory"
                )));
            }
            return Err(MediaError::NotFound(path.to_owned()));
        }
        if entry.cluster < 2 {
            return Err(MediaError::InvalidData(
                "FAT directory has an invalid cluster".into(),
            ));
        }
        current = FatDirRef::Cluster(entry.cluster);
    }
    Ok(current)
}

fn list_fat(
    reader: &BoundedReader,
    partition: &PartitionSnapshot,
    path: &str,
    limit: usize,
    filesystem: &str,
) -> Result<MediaDetailResponse, MediaError> {
    let geom = parse_fat_geometry(reader)?;
    let dir = fat_resolve_dir(reader, &geom, path)?;
    let (mut entries, truncated) = fat_read_directory(reader, &geom, dir, limit)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let entries = entries
        .into_iter()
        .map(|entry| DirectoryEntry {
            name: entry.name,
            kind: if entry.is_dir {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            size_bytes: (!entry.is_dir).then_some(entry.size_bytes),
            mode: None,
            link_target: None,
        })
        .collect();
    Ok(MediaDetailResponse::Files(DirectoryListing {
        partition_index: partition.index.unwrap_or(1),
        path: path.to_owned(),
        filesystem: filesystem.to_owned(),
        entries,
        truncated,
    }))
}

fn preview_fat(
    reader: &BoundedReader,
    partition: &PartitionSnapshot,
    path: &str,
    limit: usize,
    filesystem: &str,
) -> Result<MediaDetailResponse, MediaError> {
    let geom = parse_fat_geometry(reader)?;
    let components: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let Some((file_name, parent_parts)) = components.split_last() else {
        return Err(MediaError::InvalidRequest("a file path is required".into()));
    };
    let parent_path = if parent_parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parent_parts.join("/"))
    };
    let parent = fat_resolve_dir(reader, &geom, &parent_path)?;
    let (entries, _) = fat_read_directory(reader, &geom, parent, MAX_DIRECTORY_ENTRIES)?;
    let entry = entries
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(file_name))
        .ok_or_else(|| MediaError::NotFound(path.to_owned()))?;
    if entry.is_dir {
        return Err(MediaError::InvalidRequest(format!("{path} is a directory")));
    }
    let want = u64::try_from(limit)
        .unwrap_or(u64::MAX)
        .min(entry.size_bytes);
    let mut bytes = Vec::with_capacity(want as usize);
    if want > 0 {
        if entry.cluster < 2 {
            return Err(MediaError::InvalidData(
                "FAT file has an invalid start cluster".into(),
            ));
        }
        let mut cluster = entry.cluster;
        let mut visited = BTreeSet::new();
        while (bytes.len() as u64) < want {
            if !visited.insert(cluster) || visited.len() > MAX_FAT_CHAIN_CLUSTERS as usize {
                return Err(MediaError::InvalidData(
                    "FAT file chain loops or exceeds bounds".into(),
                ));
            }
            let sector = geom.cluster_sector(cluster)?;
            let offset = geom.sector_offset(sector)?;
            let cluster_len = geom.cluster_bytes()?;
            let remaining = (want - bytes.len() as u64) as usize;
            let take = remaining.min(cluster_len);
            let chunk = reader.read(offset, take)?;
            bytes.extend_from_slice(&chunk);
            if (bytes.len() as u64) >= want {
                break;
            }
            let next = fat_entry(reader, &geom, cluster)?;
            if geom.kind.bad_cluster(next) || geom.kind.end_of_chain(next) || next == 0 {
                return Err(MediaError::InvalidData(
                    "FAT file chain ended before the declared size".into(),
                ));
            }
            cluster = next;
        }
    }
    let truncated = entry.size_bytes > bytes.len() as u64;
    let text = sanitized_preview_text(&bytes);
    Ok(MediaDetailResponse::File(FilePreview {
        partition_index: partition.index.unwrap_or(1),
        path: path.to_owned(),
        filesystem: filesystem.to_owned(),
        size_bytes: Some(entry.size_bytes),
        bytes,
        text,
        truncated,
    }))
}

#[cfg(test)]
#[path = "media_ut.rs"]
mod tests;
