// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! RavenBSD image inspection, structural validation and sidecar verification.
//!
//! Structural integrity is established from the image bytes (GPT, FAT BPB and a
//! read-only UFS mount). Checksum and manifest sidecars establish consistency
//! only; they are unsigned and never authenticated release provenance.

#![deny(unsafe_code)]

#[path = "fs.rs"]
mod basefs;
mod blockio;
mod compose;
mod fat;
mod verify;

#[cfg(test)]
#[path = "lib_ut.rs"]
mod tests;

pub use basefs::{BaseEntry, BaseFs, fsck_slice, normalize_target};
pub use blockio::FileSlice;
pub use compose::{
    COMPOSE_STAGE_COPYING, COMPOSE_STAGE_PUBLISHING, COMPOSE_STAGE_VERIFYING,
    COMPOSE_STAGE_WRITING, ComposeChangeRecord, ComposeCounts, ComposeProgress, ComposeProvenance,
    ComposedImage, Mutation, compose_image, compose_image_with_provenance,
};
pub use fat::{FatInfo, parse_boot_sector};
pub use ufs_core::Timespec;
pub use verify::{
    DeclaredPartition, ManifestData, SidecarState, Sidecars, check_sidecars, parse_checksum,
    parse_manifest,
};

use anyhow::{Context, Result, bail, ensure};
use raven_proto_block::gpt::{self, GptError, Partition, SectorSource};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Maximum image size kept in memory for a flash transfer.
pub const MAX_FLASH_IMAGE_BYTES: u64 = 1024 * 1024 * 1024;

/// GPT partition role used by the RavenBSD image layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionRole {
    /// FAT boot partition.
    Boot,
    /// UFS root partition.
    Root,
}

impl PartitionRole {
    /// Human-readable role.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Boot => "BOOT",
            Self::Root => "ROOT",
        }
    }
}

/// One validated partition with byte geometry and role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionSummary {
    /// One-based GPT index.
    pub index: u32,
    /// GPT name.
    pub name: String,
    /// First LBA.
    pub start_lba: u64,
    /// Sector count.
    pub sectors: u64,
    /// Byte offset in the image.
    pub start_byte: u64,
    /// Partition length in bytes.
    pub size_bytes: u64,
    /// Detected role.
    pub role: PartitionRole,
    /// Detected filesystem name.
    pub filesystem: String,
    /// GPT partition type GUID bytes as canonical text.
    pub type_guid: String,
}

/// GPT summary for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptSummary {
    /// Disk GUID.
    pub disk_guid: String,
    /// Canonical backup header at the physical end of the image.
    pub canonical_backup: bool,
    /// Partitions in entry order.
    pub partitions: Vec<PartitionSummary>,
}

/// UFS root capacity and free counters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootFsInfo {
    /// Total filesystem capacity in bytes.
    pub capacity_bytes: u64,
    /// Available bytes.
    pub available_bytes: u64,
    /// UFS fragment size.
    pub fragment_size: u32,
    /// UFS block size.
    pub block_size: u32,
    /// Free inode count.
    pub free_inodes: u64,
    /// Total usable inode count.
    pub total_inodes: u64,
}

/// Checksum, manifest and provenance classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationReport {
    /// Structural validation passed (only constructed for valid structures).
    pub structural: bool,
    /// Checksum sidecar status.
    pub checksum: SidecarState,
    /// Manifest sidecar status.
    pub manifest: SidecarState,
    /// Official release manifest (unsigned).
    pub official_metadata: bool,
    /// SDK-composed developer-modified manifest.
    pub developer_modified: bool,
    /// Provenance statement (always unauthenticated for local sidecars).
    pub provenance: String,
    /// Sidecar paths used.
    pub sidecars: Sidecars,
}

impl VerificationReport {
    /// Whether the image is acceptable for physical deployment.
    pub fn deployable(&self) -> bool {
        self.structural
            && self.checksum == SidecarState::Verified
            && self.manifest == SidecarState::Verified
            && (self.official_metadata || self.developer_modified)
    }

    /// Short classification label.
    pub fn classification(&self) -> &'static str {
        match (
            &self.checksum,
            &self.manifest,
            self.official_metadata,
            self.developer_modified,
        ) {
            (SidecarState::Mismatch(_), _, _, _)
            | (SidecarState::Invalid(_), _, _, _)
            | (_, SidecarState::Mismatch(_), _, _)
            | (_, SidecarState::Invalid(_), _, _) => "metadata mismatch",
            (SidecarState::Verified, SidecarState::Verified, true, _) => {
                "official release metadata (unauthenticated)"
            }
            (SidecarState::Verified, SidecarState::Verified, _, true) => "developer-modified image",
            (SidecarState::Missing, SidecarState::Missing, _, _) => {
                "unverified (no release metadata)"
            }
            _ => "incomplete release metadata",
        }
    }

    /// Reason deployment is refused, if any.
    pub fn deployment_blocker(&self) -> Option<String> {
        if self.deployable() {
            return None;
        }
        let detail = |state: &SidecarState| match state {
            SidecarState::Mismatch(reason) | SidecarState::Invalid(reason) => {
                format!(": {reason}")
            }
            SidecarState::Missing => " is missing".into(),
            SidecarState::Verified => String::new(),
        };
        if self.checksum != SidecarState::Verified {
            return Some(format!(
                "release checksum sidecar {}{}",
                self.checksum.label(),
                detail(&self.checksum)
            ));
        }
        if self.manifest != SidecarState::Verified {
            return Some(format!(
                "release manifest {}{}",
                self.manifest.label(),
                detail(&self.manifest)
            ));
        }
        Some("image is not an official or developer-modified release".into())
    }
}

/// Complete inspected image information.
#[derive(Clone, Debug)]
pub struct ImageInfo {
    /// Host path to the base image.
    pub path: PathBuf,
    /// File length in bytes.
    pub size: u64,
    /// SHA-256 of the complete image.
    pub sha256: String,
    /// Validated GPT layout.
    pub gpt: GptSummary,
    /// FAT boot partition.
    pub boot: PartitionSummary,
    /// UFS root partition.
    pub root: PartitionSummary,
    /// FAT boot filesystem summary.
    pub fat: FatInfo,
    /// UFS version string.
    pub ufs_version: String,
    /// Root capacity and free space.
    pub root_fs: RootFsInfo,
    /// OS name from `/etc/os-release` or "RavenBSD".
    pub os_name: String,
    /// OS version from `/etc/os-release` or manifest.
    pub os_version: Option<String>,
    /// Image profile from manifest.
    pub profile: Option<String>,
    /// Platform from manifest.
    pub platform: Option<String>,
    /// Architecture from manifest metadata (ELF validation derives separately).
    pub architecture: Option<String>,
    /// Embedded kernel revision from manifest.
    pub kernel_revision: Option<String>,
    /// Source revision from manifest.
    pub revision: Option<String>,
    /// Manifest version field.
    pub version: Option<String>,
    /// Verification classification.
    pub verification: VerificationReport,
    /// Non-fatal inspection notes.
    pub warnings: Vec<String>,
}

/// Opened, structurally validated image with its canonical GPT partitions.
#[derive(Clone, Debug)]
pub struct OpenedImage {
    /// Inspected image data.
    pub info: ImageInfo,
    /// Raw GPT partitions.
    pub parts: Vec<Partition>,
}

impl OpenedImage {
    /// Mount the root filesystem read-only through the safe no-follow wrapper.
    pub fn base_fs(&self) -> Result<BaseFs, String> {
        BaseFs::open(
            &self.info.path,
            self.info.root.start_byte,
            self.info.root.size_bytes,
        )
    }

    /// Byte offset of the UFS root partition.
    pub fn root_offset(&self) -> u64 {
        self.info.root.start_byte
    }

    /// Byte length of the UFS root partition.
    pub fn root_size(&self) -> u64 {
        self.info.root.size_bytes
    }
}

/// Bytes verified and snapshotted for deployment.
#[derive(Clone, Debug)]
pub struct FlashImage {
    /// Inspected image information.
    pub info: ImageInfo,
    /// Immutable verified snapshot.
    pub bytes: Vec<u8>,
}

struct DiskSource {
    file: File,
    total_sectors: u64,
}

impl SectorSource for DiskSource {
    fn total_sectors(&self) -> u64 {
        self.total_sectors
    }

    fn read_sectors(&mut self, lba: u64, buffer: &mut [u8]) -> Result<(), GptError> {
        let offset = lba.checked_mul(512).ok_or(GptError::BadHeader)?;
        self.file
            .read_exact_at(buffer, offset)
            .map_err(|_| GptError::Io)
    }
}

/// Format raw GPT type GUID bytes in canonical lowercase text.
fn format_guid(bytes: &[u8; 16]) -> String {
    let d1 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let d2 = u16::from_le_bytes([bytes[4], bytes[5]]);
    let d3 = u16::from_le_bytes([bytes[6], bytes[7]]);
    format!(
        "{d1:08x}-{d2:04x}-{d3:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Read the GPT type GUID for a partition index from a validated table.
fn partition_type_guids(file: &File, entries_lba: u64, count: u32) -> Vec<String> {
    let mut buffer = vec![0u8; count as usize * 128];
    let offset = entries_lba * 512;
    if file.read_exact_at(&mut buffer, offset).is_err() {
        return vec![String::new(); count as usize];
    }
    let mut out = Vec::new();
    for chunk in buffer.chunks_exact(128) {
        let raw: [u8; 16] = chunk[..16].try_into().unwrap_or([0; 16]);
        if raw.iter().any(|b| *b != 0) {
            out.push(format_guid(&raw));
        }
    }
    out
}

fn sha256_reader(file: &mut File) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .context("read image while computing SHA-256")?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn detect_ufs_version(file: &File, offset: u64) -> String {
    for superblock in [8192u64, 65536, 0, 262_144] {
        let magic_offset = offset + superblock + 1372;
        let mut raw = [0u8; 4];
        if file.read_exact_at(&mut raw, magic_offset).is_ok() {
            match u32::from_le_bytes(raw) {
                0x1954_0119 => return "UFS2".into(),
                0x0001_1954 => return "UFS1".into(),
                _ => {}
            }
        }
    }
    "UFS".into()
}

fn parse_os_release(content: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut version = None;
    for line in content.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_owned();
        match key.trim() {
            "NAME" if !value.is_empty() => name = Some(value),
            "VERSION_ID" if !value.is_empty() => version = Some(value),
            "VERSION" if version.is_none() && !value.is_empty() => version = Some(value),
            _ => {}
        }
    }
    (name, version)
}

fn read_os_release(fs: &mut BaseFs) -> (Option<String>, Option<String>) {
    for path in ["/etc/os-release", "/etc/ravenbsd-release", "/etc/release"] {
        if let Ok(bytes) = fs.read_file(path) {
            let (name, version) = parse_os_release(&String::from_utf8_lossy(&bytes));
            if name.is_some() || version.is_some() {
                return (name, version);
            }
        }
    }
    (None, None)
}

fn inspect_open(path: &Path, manifest_only: bool) -> Result<OpenedImage> {
    let metadata =
        fs::metadata(path).with_context(|| format!("cannot read image {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "image is not a regular file: {}",
        path.display()
    );
    let size = metadata.len();
    ensure!(size > 0, "image is empty");
    ensure!(size % 512 == 0, "image size is not a multiple of 512 bytes");
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut source = DiskSource {
        file: file.try_clone().context("clone image handle")?,
        total_sectors: size / 512,
    };
    let gpt =
        gpt::scan_device(&mut source).map_err(|error| anyhow::anyhow!("invalid GPT: {error:?}"))?;
    ensure!(
        gpt.noncanonical_backup_lba.is_none(),
        "non-canonical GPT backup header"
    );
    ensure!(
        gpt.partitions.len() == 2,
        "expected exactly two partitions (FAT boot and UFS root), found {}",
        gpt.partitions.len()
    );
    let boot_part = &gpt.partitions[0];
    let root_part = &gpt.partitions[1];
    ensure!(
        boot_part.last_lba < root_part.start_lba,
        "boot partition must precede the root partition"
    );
    let boot_offset = boot_part
        .start_lba
        .checked_mul(512)
        .context("boot offset overflow")?;
    let boot_size = boot_part
        .sectors()
        .checked_mul(512)
        .context("boot size overflow")?;
    ensure!(
        boot_offset + boot_size <= size,
        "boot partition exceeds the image"
    );
    let root_offset = root_part
        .start_lba
        .checked_mul(512)
        .context("root offset overflow")?;
    let root_size = root_part
        .sectors()
        .checked_mul(512)
        .context("root size overflow")?;
    ensure!(
        root_offset + root_size <= size,
        "root partition exceeds the image"
    );
    let mut boot_sector = [0u8; 512];
    file.read_exact_at(&mut boot_sector, boot_offset)
        .context("read boot sector")?;
    let fat = parse_boot_sector(&boot_sector)
        .map_err(|reason| anyhow::anyhow!("invalid FAT boot partition: {reason}"))?;
    ensure!(
        u64::from(fat.total_sectors)
            .checked_mul(u64::from(fat.bytes_per_sector))
            .is_some_and(|bytes| bytes <= boot_size),
        "FAT boot filesystem exceeds its partition"
    );
    let ufs_base = BaseFs::open(path, root_offset, root_size)
        .map_err(|reason| anyhow::anyhow!("invalid UFS root partition: {reason}"))?;
    let statfs = ufs_base.statfs();
    let fragment = u64::from(statfs.fragment_size);
    let root_fs = RootFsInfo {
        capacity_bytes: statfs.blocks.saturating_mul(fragment),
        available_bytes: statfs.blocks_free.saturating_mul(fragment),
        fragment_size: statfs.fragment_size,
        block_size: statfs.block_size,
        free_inodes: statfs.files_free,
        total_inodes: statfs.files,
    };
    let ufs_version = detect_ufs_version(&file, root_offset);

    // Read the type GUIDs for display.
    let mut header = [0u8; 92];
    file.read_exact_at(&mut header, 512)
        .context("read GPT header")?;
    let entries_lba = u64::from_le_bytes(header[72..80].try_into().unwrap_or([0; 8]));
    let entry_count = u32::from_le_bytes(header[80..84].try_into().unwrap_or([0; 4]));
    let guids = partition_type_guids(&file, entries_lba, entry_count);
    let mut summary_parts = Vec::new();
    for (index, part) in gpt.partitions.iter().enumerate() {
        let (role, filesystem, fs_size, start_byte) = if index == 0 {
            (
                PartitionRole::Boot,
                fat.kind.clone(),
                boot_size,
                boot_offset,
            )
        } else {
            (
                PartitionRole::Root,
                ufs_version.clone(),
                root_size,
                root_offset,
            )
        };
        summary_parts.push(PartitionSummary {
            index: part.index,
            name: part.name.clone(),
            start_lba: part.start_lba,
            sectors: part.sectors(),
            start_byte,
            size_bytes: fs_size,
            role,
            filesystem,
            type_guid: guids.get(index).cloned().unwrap_or_default(),
        });
    }
    let gpt_summary = GptSummary {
        disk_guid: format_guid(&gpt.disk_guid),
        canonical_backup: gpt.noncanonical_backup_lba.is_none(),
        partitions: summary_parts,
    };
    let boot_info = gpt_summary.partitions[0].clone();
    let root_info = gpt_summary.partitions[1].clone();

    // Hashing is the expensive part; it is still always computed for display and validation.
    let mut hash_file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let sha256 = sha256_reader(&mut hash_file)?;

    let image_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("image filename is not UTF-8")?;
    let (checksum, manifest, metadata_data, sidecars) =
        check_sidecars(path, image_name, size, &sha256, &gpt.partitions);

    let mut warnings = Vec::new();
    if checksum == SidecarState::Missing && manifest == SidecarState::Missing {
        warnings.push("no release sidecars: checksum and provenance are unverified".into());
    }
    let mut os_name = "RavenBSD".to_owned();
    let mut os_version = metadata_data.as_ref().and_then(|data| data.version.clone());
    if !manifest_only {
        // Read os-release from the already validated root slice.
        let mut fs = BaseFs::open(path, root_offset, root_size)
            .map_err(|reason| anyhow::anyhow!("mount UFS root: {reason}"))?;
        let (name, version) = read_os_release(&mut fs);
        if let Some(name) = name {
            os_name = name;
        }
        if let Some(version) = version {
            os_version = Some(version);
        }
    }
    let (official_metadata, developer_modified) = match &metadata_data {
        Some(data) => (!data.developer_modified, data.developer_modified),
        None => (false, false),
    };
    let verification = VerificationReport {
        structural: true,
        checksum,
        manifest,
        official_metadata,
        developer_modified,
        provenance: if official_metadata || developer_modified {
            "unsigned local sidecars; release provenance is not authenticated".into()
        } else {
            "no authenticated release provenance".into()
        },
        sidecars,
    };
    let info = ImageInfo {
        path: path.to_path_buf(),
        size,
        sha256,
        gpt: gpt_summary,
        boot: boot_info,
        root: root_info,
        fat,
        ufs_version,
        root_fs,
        os_name,
        os_version,
        profile: metadata_data.as_ref().and_then(|data| data.profile.clone()),
        platform: metadata_data
            .as_ref()
            .and_then(|data| data.platform.clone()),
        architecture: metadata_data
            .as_ref()
            .and_then(|data| data.architecture.clone()),
        kernel_revision: metadata_data
            .as_ref()
            .and_then(|data| data.kernel_revision.clone()),
        revision: metadata_data
            .as_ref()
            .and_then(|data| data.revision.clone()),
        version: metadata_data.as_ref().and_then(|data| data.version.clone()),
        verification,
        warnings,
    };
    let parts = gpt.partitions.clone();
    Ok(OpenedImage { info, parts })
}

/// Inspect and structurally validate an image.
pub fn open_image(path: &Path) -> Result<OpenedImage> {
    inspect_open(path, false)
}

/// Verify structural integrity and run a read-only UFS filesystem check.
///
/// Missing sidecars are reported as unverified, not fatal. Sidecars that exist
/// must match; mismatches are verification failures.
pub fn verify_image(path: &Path) -> Result<OpenedImage> {
    let opened = open_image(path).map_err(|error| {
        anyhow::anyhow!(
            "structural verification failed for {}: {error}",
            path.display()
        )
    })?;
    if let Some(problem) = sidecar_problem(&opened.info.verification) {
        bail!("verification failed for {}: {problem}", path.display());
    }
    let report = fsck_slice(path, opened.root_offset(), opened.root_size())
        .map_err(|reason| anyhow::anyhow!("verification failed: {reason}"))?;
    ensure!(
        report.findings.is_empty() && report.clean_after,
        "verification failed: UFS check reported {} finding(s)",
        report.findings.len()
    );
    Ok(opened)
}

fn sidecar_problem(report: &VerificationReport) -> Option<String> {
    for (name, state) in [
        ("checksum sidecar", &report.checksum),
        ("manifest", &report.manifest),
    ] {
        if let SidecarState::Mismatch(reason) | SidecarState::Invalid(reason) = state {
            return Some(format!("{name} {}: {reason}", state.label().to_lowercase()));
        }
    }
    if report.manifest == SidecarState::Verified
        && !(report.official_metadata || report.developer_modified)
    {
        return Some(
            "manifest is neither an official release nor a developer-modified marker".into(),
        );
    }
    None
}

/// Load and snapshot an image for physical deployment.
///
/// Preserves the original flasher guarantee: the image, checksum and manifest
/// must all be present, mutually consistent and structurally valid before any
/// destination is listed or written.
pub fn load_for_flash(path: &Path) -> Result<FlashImage> {
    let opened = open_image(path)?;
    if let Some(blocker) = opened.info.verification.deployment_blocker() {
        bail!("refusing to deploy {}: {blocker}", path.display());
    }
    ensure!(
        opened.info.size <= MAX_FLASH_IMAGE_BYTES,
        "image is larger than the {} MiB flash limit",
        MAX_FLASH_IMAGE_BYTES / (1024 * 1024)
    );
    let file = File::open(path).context("open image for snapshot")?;
    let mut bytes = Vec::with_capacity(opened.info.size as usize);
    file.take(opened.info.size + 1)
        .read_to_end(&mut bytes)
        .context("read image snapshot")?;
    ensure!(
        bytes.len() as u64 == opened.info.size,
        "image changed while reading"
    );
    let actual = format!("{:x}", Sha256::digest(&bytes));
    ensure!(
        actual == opened.info.sha256,
        "image changed while reading (SHA-256 differs)"
    );
    Ok(FlashImage {
        info: opened.info,
        bytes,
    })
}

/// Short name for a UFS file type.
pub fn kind_name(kind: ufs_core::FileType) -> &'static str {
    match kind {
        ufs_core::FileType::Regular => "file",
        ufs_core::FileType::Directory => "directory",
        ufs_core::FileType::Symlink => "symlink",
        ufs_core::FileType::CharDevice => "char-device",
        ufs_core::FileType::BlockDevice => "block-device",
        ufs_core::FileType::Fifo => "fifo",
        ufs_core::FileType::Socket => "socket",
    }
}

/// Format a size in IEC units for concise display.
pub fn human_bytes(bytes: u64) -> String {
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
    } else {
        format!("{value:.1} {unit}")
    }
}

/// Format a byte count as a timestamp-independent check label.
pub fn size_with_units(bytes: u64) -> String {
    human_bytes(bytes)
}

/// Current time helper for manifests.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}
