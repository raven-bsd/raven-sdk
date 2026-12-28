// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Host overlay traversal, deterministic merging, filesystem diff planning,
//! ELF validation, dependency reporting and UFS capacity accounting.

use anyhow::{Context, Result, bail, ensure};
use raven_image::{
    BaseEntry, BaseFs, Mutation, OpenedImage, RootFsInfo, Timespec, human_bytes, normalize_target,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::elf::{ElfAnalysis, ElfArch, analyze_elf, is_elf, parse_arch};
use crate::manifest::{OVERLAY_MANIFEST_FILENAME, OverlayManifest, load_overlay_manifest};

const ROOT_UID: u32 = 0;
const ROOT_GID: u32 = 0;
const MAX_ELF_ANALYSIS_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PREFIX: usize = 64;

/// Preview classification of one target path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// New entry added to the base image.
    Added,
    /// Existing entry replaced or its metadata changed.
    Replaced,
    /// Entry already matches the overlay.
    Unchanged,
    /// Unresolvable type or parent conflict.
    Conflicting,
    /// Unsafe path, unsupported file or architecture mismatch.
    Invalid,
}

impl ChangeKind {
    /// Single-character preview marker.
    pub fn marker(self) -> char {
        match self {
            Self::Added => '+',
            Self::Replaced => '~',
            Self::Unchanged => '=',
            Self::Conflicting => '!',
            Self::Invalid => 'x',
        }
    }

    /// Human-readable status.
    pub fn label(self) -> &'static str {
        match self {
            Self::Added => "Added",
            Self::Replaced => "Replaced",
            Self::Unchanged => "Unchanged",
            Self::Conflicting => "Conflicting",
            Self::Invalid => "Invalid",
        }
    }

    /// Whether this status blocks composition.
    pub fn blocks(self) -> bool {
        matches!(self, Self::Conflicting | Self::Invalid)
    }
}

/// Kind of filesystem object described by a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// Regular file.
    File,
    /// Directory.
    Directory,
    /// Symbolic link.
    Symlink,
    /// Unsupported special file.
    Special,
}

impl EntryKind {
    /// Display name.
    pub fn label(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "dir",
            Self::Symlink => "symlink",
            Self::Special => "special",
        }
    }
}

/// One preview change with provenance and reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// Absolute target path.
    pub path: String,
    /// Change classification.
    pub kind: ChangeKind,
    /// Object kind.
    pub entry: EntryKind,
    /// Content size in bytes (link target length for symlinks).
    pub size: u64,
    /// One-based overlay index that supplied the final entry.
    pub overlay_index: Option<usize>,
    /// Overlay root directory that supplied the entry.
    pub overlay_root: Option<PathBuf>,
    /// Human-readable reason for conflicts and invalid entries.
    pub reason: Option<String>,
    /// Non-blocking note (for example an ordered override).
    pub note: Option<String>,
}

/// UFS capacity accounting for the planned overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceEstimate {
    /// Additional bytes estimated to be required.
    pub required_bytes: u64,
    /// Bytes currently available in the base root filesystem.
    pub available_bytes: u64,
    /// Total base root filesystem capacity.
    pub capacity_bytes: u64,
    /// Additional inodes required.
    pub required_inodes: u64,
    /// Free inodes in the base root filesystem.
    pub free_inodes: u64,
    /// True when both byte and inode estimates fit.
    pub sufficient: bool,
}

impl SpaceEstimate {
    /// Shortfall in bytes when insufficient.
    pub fn shortage_bytes(&self) -> u64 {
        self.required_bytes.saturating_sub(self.available_bytes)
    }

    /// Shortfall in inodes when insufficient.
    pub fn shortage_inodes(&self) -> u64 {
        self.required_inodes.saturating_sub(self.free_inodes)
    }
}

/// Final overlay composition plan.
#[derive(Clone, Debug)]
pub struct Plan {
    /// Preview changes sorted by target path.
    pub changes: Vec<Change>,
    /// Ordered UFS mutations (parents before children).
    pub mutations: Vec<Mutation>,
    /// Capacity estimate.
    pub space: SpaceEstimate,
    /// ELF architecture derived from the selected target image.
    pub target_arch: Option<ElfArch>,
    /// Image path or reason used to derive the target architecture.
    pub target_arch_source: Option<String>,
    /// Non-fatal notes and warnings.
    pub warnings: Vec<String>,
    /// Missing dynamic library dependencies (best effort, reliably determinable).
    pub missing_libraries: Vec<String>,
    /// Overlay directories in the order provided.
    pub overlay_dirs: Vec<PathBuf>,
    /// Base root filesystem info.
    pub root_fs: RootFsInfo,
}

impl Plan {
    /// True if any conflict, invalid entry or capacity problem blocks composition.
    pub fn has_blocking_issues(&self) -> bool {
        !self.space.sufficient || self.changes.iter().any(|change| change.kind.blocks())
    }

    /// Count changes of one kind.
    pub fn count(&self, kind: ChangeKind) -> usize {
        self.changes
            .iter()
            .filter(|change| change.kind == kind)
            .count()
    }

    /// Total size of added and replaced file content.
    pub fn incoming_bytes(&self) -> u64 {
        self.changes
            .iter()
            .filter(|change| {
                change.entry != EntryKind::Directory
                    && matches!(
                        change.kind,
                        ChangeKind::Added | ChangeKind::Replaced | ChangeKind::Unchanged
                    )
            })
            .map(|change| change.size)
            .sum()
    }

    /// Concise human-readable space line.
    pub fn space_summary(&self) -> String {
        format!(
            "estimated additional {} of {} available (capacity {})",
            human_bytes(self.space.required_bytes),
            human_bytes(self.space.available_bytes),
            human_bytes(self.space.capacity_bytes)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostKind {
    File,
    Directory,
    Symlink,
    Special,
}

#[derive(Clone, Debug)]
struct Scanned {
    path: String,
    kind: HostKind,
    origin: usize,
    overlay_root: PathBuf,
    host: Option<PathBuf>,
    link: Option<String>,
    mode: u16,
    mtime: Timespec,
    size: u64,
    sha256: Option<String>,
    elf: Option<ElfAnalysis>,
    invalid: Option<String>,
    conflict: Option<String>,
    override_note: Option<String>,
}

fn mtime_of(metadata: &fs::Metadata) -> Timespec {
    Timespec {
        sec: metadata.mtime(),
        nsec: u32::try_from(metadata.mtime_nsec()).unwrap_or(0) % 1_000_000_000,
    }
}

fn mode_of(metadata: &fs::Metadata) -> u16 {
    (metadata.mode() & 0o7777) as u16
}

fn validate_symlink_target(target: &str, target_path: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err("empty symlink target".into());
    }
    if target.contains('\0') {
        return Err("symlink target contains NUL".into());
    }
    if target.len() > 1024 {
        return Err("symlink target is longer than 1024 bytes".into());
    }
    let mut depth = if target.starts_with('/') {
        0usize
    } else {
        target_path
            .trim_start_matches('/')
            .split('/')
            .count()
            .saturating_sub(1)
    };
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return Err("symlink target escapes the target filesystem".into());
                }
                depth -= 1;
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

fn scan_file(
    host: &Path,
    metadata: &fs::Metadata,
    path: &str,
) -> Result<(u64, String, Option<ElfAnalysis>, Option<String>), String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(host)
        .map_err(|error| format!("open overlay file: {error}"))?;
    let opened = file
        .metadata()
        .map_err(|error| format!("stat overlay file: {error}"))?;
    if !opened.is_file() {
        return Err("overlay entry changed into a non-regular file".into());
    }
    let declared_size = opened.len();
    let keep_all = declared_size <= MAX_ELF_ANALYSIS_BYTES;
    let mut full = if keep_all {
        Vec::with_capacity(declared_size as usize)
    } else {
        Vec::new()
    };
    let mut prefix = Vec::with_capacity(MAX_PREFIX);
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("read overlay file: {error}"))?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        hasher.update(chunk);
        total += read as u64;
        if keep_all {
            full.extend_from_slice(chunk);
        }
        if prefix.len() < MAX_PREFIX {
            let take = (MAX_PREFIX - prefix.len()).min(chunk.len());
            prefix.extend_from_slice(&chunk[..take]);
        }
    }
    if total != declared_size {
        return Err("overlay file changed while reading".into());
    }
    let _ = metadata;
    let mut warning = None;
    let elf = if is_elf(&prefix) {
        if keep_all {
            match analyze_elf(&full) {
                Ok(analysis) => {
                    warning = analysis.warning.clone();
                    Some(analysis)
                }
                Err(reason) => {
                    return Err(format!("invalid ELF file {path}: {reason}"));
                }
            }
        } else {
            match parse_arch(&prefix) {
                Ok(arch) => {
                    warning = Some(
                        "ELF larger than 64 MiB; dependency scan skipped (header validated)".into(),
                    );
                    Some(ElfAnalysis {
                        arch,
                        ..ElfAnalysis::default()
                    })
                }
                Err(reason) => return Err(format!("invalid ELF file {path}: {reason}")),
            }
        }
    } else {
        None
    };
    Ok((total, format!("{:x}", hasher.finalize()), elf, warning))
}

fn walk_overlay(
    overlay_root: &Path,
    current: &Path,
    relative: &str,
    origin: usize,
    out: &mut Vec<Scanned>,
) -> Result<()> {
    let mut entries: Vec<(Vec<u8>, std::ffi::OsString)> = Vec::new();
    for entry in
        fs::read_dir(current).with_context(|| format!("read overlay {}", current.display()))?
    {
        let entry =
            entry.with_context(|| format!("read overlay entry in {}", current.display()))?;
        entries.push((entry.file_name().as_bytes().to_vec(), entry.file_name()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (_, name) in entries {
        let name_text = match name.to_str() {
            Some(text) => text.to_owned(),
            None => {
                let lossy = name.to_string_lossy().into_owned();
                let rel = if relative.is_empty() {
                    lossy
                } else {
                    format!("{relative}/{lossy}")
                };
                out.push(Scanned {
                    path: format!("/{rel}"),
                    kind: HostKind::Special,
                    origin,
                    overlay_root: overlay_root.to_path_buf(),
                    host: None,
                    link: None,
                    mode: 0,
                    mtime: Timespec::default(),
                    size: 0,
                    sha256: None,
                    elf: None,
                    invalid: Some("overlay filename is not valid UTF-8".into()),
                    conflict: None,
                    override_note: None,
                });
                continue;
            }
        };
        let rel = if relative.is_empty() {
            name_text.clone()
        } else {
            format!("{relative}/{name_text}")
        };
        if relative.is_empty() && name_text == OVERLAY_MANIFEST_FILENAME {
            continue;
        }
        let target = normalize_target(&format!("/{rel}"))
            .map_err(|reason| anyhow::anyhow!("unsafe overlay path: {reason}"))?;
        if relative.is_empty()
            && matches!(
                name_text.as_str(),
                "bin" | "sbin" | "lib" | "lib64" | "libexec"
            )
        {
            bail!(
                "unsupported RavenBSD root path {target}: use /usr/bin, /usr/lib or /usr/libexec"
            );
        }
        let host = current.join(&name);
        let metadata = fs::symlink_metadata(&host)
            .with_context(|| format!("stat overlay entry {}", host.display()))?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            let mut scanned = Scanned {
                path: target.clone(),
                kind: HostKind::Symlink,
                origin,
                overlay_root: overlay_root.to_path_buf(),
                host: Some(host),
                link: None,
                mode: mode_of(&metadata),
                mtime: mtime_of(&metadata),
                size: 0,
                sha256: None,
                elf: None,
                invalid: None,
                conflict: None,
                override_note: None,
            };
            match fs::read_link(scanned.host.as_ref().unwrap()) {
                Ok(link) => match link.to_str() {
                    None => scanned.invalid = Some("symlink target is not valid UTF-8".into()),
                    Some(text) => {
                        if let Err(reason) = validate_symlink_target(text, &target) {
                            scanned.invalid = Some(reason);
                        } else {
                            scanned.link = Some(text.to_owned());
                            scanned.size = text.len() as u64;
                        }
                    }
                },
                Err(error) => scanned.invalid = Some(format!("readlink failed: {error}")),
            }
            out.push(scanned);
        } else if file_type.is_dir() {
            out.push(Scanned {
                path: target.clone(),
                kind: HostKind::Directory,
                origin,
                overlay_root: overlay_root.to_path_buf(),
                host: Some(host.clone()),
                link: None,
                mode: mode_of(&metadata),
                mtime: mtime_of(&metadata),
                size: 0,
                sha256: None,
                elf: None,
                invalid: None,
                conflict: None,
                override_note: None,
            });
            walk_overlay(overlay_root, &host, &rel, origin, out)?;
        } else if file_type.is_file() {
            let mut scanned = Scanned {
                path: target.clone(),
                kind: HostKind::File,
                origin,
                overlay_root: overlay_root.to_path_buf(),
                host: Some(host.clone()),
                link: None,
                mode: mode_of(&metadata),
                mtime: mtime_of(&metadata),
                size: 0,
                sha256: None,
                elf: None,
                invalid: None,
                conflict: None,
                override_note: None,
            };
            match scan_file(&host, &metadata, &target) {
                Ok((size, sha, elf, warning)) => {
                    scanned.size = size;
                    scanned.sha256 = Some(sha);
                    scanned.elf = elf;
                    if let Some(warning) = warning {
                        // Store as a per-entry invalid? Warnings are collected later.
                        scanned.override_note = Some(format!("warning: {warning}"));
                    }
                }
                Err(reason) => scanned.invalid = Some(reason),
            }
            out.push(scanned);
        } else {
            let reason = if file_type.is_fifo() {
                "unsupported FIFO special file"
            } else if file_type.is_socket() {
                "unsupported socket special file"
            } else if file_type.is_block_device() {
                "unsupported block device special file"
            } else if file_type.is_char_device() {
                "unsupported character device special file"
            } else {
                "unsupported special file"
            };
            out.push(Scanned {
                path: target,
                kind: HostKind::Special,
                origin,
                overlay_root: overlay_root.to_path_buf(),
                host: Some(host),
                link: None,
                mode: 0,
                mtime: Timespec::default(),
                size: 0,
                sha256: None,
                elf: None,
                invalid: Some(reason.into()),
                conflict: None,
                override_note: None,
            });
        }
    }
    Ok(())
}

fn scan_overlay_with_manifest(
    root: &Path,
    origin: usize,
) -> Result<(Vec<Scanned>, Option<OverlayManifest>)> {
    let metadata = fs::symlink_metadata(root)
        .with_context(|| format!("overlay directory not accessible: {}", root.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("overlay directory may not be a symlink: {}", root.display());
    }
    ensure!(
        metadata.is_dir(),
        "overlay path is not a directory: {}",
        root.display()
    );
    let manifest = load_overlay_manifest(root)?;
    let mut out = Vec::new();
    walk_overlay(root, root, "", origin, &mut out)?;
    Ok((out, manifest))
}

#[cfg(test)]
fn scan_overlay(root: &Path, origin: usize) -> Result<Vec<Scanned>> {
    Ok(scan_overlay_with_manifest(root, origin)?.0)
}

type MergedOverlays = (Vec<Scanned>, Vec<String>, Vec<(usize, OverlayManifest)>);

fn merge_overlays(overlays: &[PathBuf]) -> Result<MergedOverlays> {
    let mut merged: BTreeMap<String, Scanned> = BTreeMap::new();
    let mut warnings = Vec::new();
    let mut manifests = Vec::new();
    for (index, root) in overlays.iter().enumerate() {
        let (entries, manifest) = scan_overlay_with_manifest(root, index)?;
        if let Some(manifest) = manifest {
            manifests.push((index, manifest));
        }
        for mut entry in entries {
            if let Some(previous) = merged.get(&entry.path) {
                let previous_type = previous.kind;
                let current_type = entry.kind;
                let type_conflict = previous_type != current_type
                    && !(matches!(previous_type, HostKind::File | HostKind::Symlink)
                        && matches!(current_type, HostKind::File | HostKind::Symlink));
                if type_conflict {
                    entry.conflict = Some(format!(
                        "conflicting entry types between overlay #{} and overlay #{}",
                        previous.origin + 1,
                        entry.origin + 1
                    ));
                    entry.invalid = None;
                } else if entry.invalid.is_none() {
                    entry.override_note = Some(format!(
                        "ordered override of overlay #{}",
                        previous.origin + 1
                    ));
                }
                if entry.override_note.is_some()
                    && previous.kind == HostKind::File
                    && entry.kind == HostKind::File
                {
                    warnings.push(format!(
                        "{}: overridden by later overlay #{}",
                        entry.path,
                        entry.origin + 1
                    ));
                }
            }
            merged.insert(entry.path.clone(), entry);
        }
    }
    Ok((merged.into_values().collect(), warnings, manifests))
}

/// Derive the target ELF architecture from regular ELF files in the image.
pub fn detect_image_arch(base: &OpenedImage) -> Result<(Option<ElfArch>, Option<String>), String> {
    let mut fs = base.base_fs()?;
    Ok(derive_target_arch(&mut fs))
}

fn derive_target_arch(fs: &mut BaseFs) -> (Option<ElfArch>, Option<String>) {
    let mut candidates: Vec<String> = vec!["/usr/bin/sh".into()];
    for directory in ["/usr/bin", "/usr/libexec", "/usr/lib"] {
        if let Ok(names) = fs.read_dir(directory) {
            for name in names.into_iter().take(256) {
                candidates.push(format!("{directory}/{name}"));
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut attempts = 0usize;
    for path in candidates {
        if !seen.insert(path.clone()) {
            continue;
        }
        attempts += 1;
        if attempts > 512 {
            break;
        }
        let Ok(BaseEntry::Present(attr)) = fs.lstat(&path) else {
            continue;
        };
        if attr.kind != ufs_core::FileType::Regular {
            continue;
        }
        let Ok(prefix) = fs.read_prefix(&attr, MAX_PREFIX) else {
            continue;
        };
        if is_elf(&prefix)
            && let Ok(arch) = parse_arch(&prefix)
        {
            return (Some(arch), Some(path));
        }
    }
    (None, None)
}

fn round_up(value: u64, align: u64) -> u64 {
    let align = align.max(1);
    let rem = value % align;
    if rem == 0 {
        value
    } else {
        value.saturating_add(align - rem)
    }
}

fn depth_of(path: &str) -> usize {
    path.matches('/').count()
}

fn target_of_mutation(mutation: &Mutation) -> &str {
    match mutation {
        Mutation::Mkdir { target, .. }
        | Mutation::PutFile { target, .. }
        | Mutation::Symlink { target, .. }
        | Mutation::Unlink { target, .. }
        | Mutation::Rmdir { target, .. } => target,
    }
}

fn mutation_paths(mutations: &[Mutation]) -> BTreeSet<String> {
    mutations
        .iter()
        .map(|mutation| target_of_mutation(mutation).to_owned())
        .collect()
}

fn parent_candidates(path: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = path;
    while let Some(index) = current.rfind('/') {
        if index == 0 {
            break;
        }
        current = &current[..index];
        result.push(current.to_owned());
    }
    result
}

fn dependency_exists(fs: &mut BaseFs, planned_paths: &BTreeSet<String>, path: &str) -> bool {
    if planned_paths.contains(path) {
        return true;
    }
    matches!(fs.lstat(path), Ok(BaseEntry::Present(_)))
}

/// Build a deterministic composition plan for one or more overlay directories.
pub fn plan_image(base: &OpenedImage, overlays: &[PathBuf]) -> Result<Plan> {
    if overlays.is_empty() {
        bail!("at least one overlay directory is required");
    }
    let (scanned, mut warnings, manifests) = merge_overlays(overlays)?;
    for (index, manifest) in manifests {
        if !manifest.remove.is_empty() {
            bail!(
                "overlay #{} declares {} unsupported removal declaration(s) in {}; removal planning is not implemented yet",
                index + 1,
                manifest.remove.len(),
                OVERLAY_MANIFEST_FILENAME
            );
        }
    }
    let mut fs = base.base_fs().map_err(anyhow::Error::msg)?;
    let (target_arch, target_arch_source) = derive_target_arch(&mut fs);
    if target_arch.is_none() {
        warnings.push(
            "target ELF architecture could not be derived from the image; ELF validation skipped"
                .into(),
        );
    }
    let root_fs = base.info.root_fs.clone();
    let fragment = u64::from(root_fs.fragment_size.max(512));
    let block = u64::from(root_fs.block_size.max(512));
    let mut required_bytes = 0u64;
    let mut required_inodes = 0u64;
    let mut changes = Vec::new();
    let mut mutations = Vec::new();
    let mut status_by_path: BTreeMap<String, ChangeKind> = BTreeMap::new();
    let mut valid_elfs: Vec<(String, ElfAnalysis)> = Vec::new();
    let mut planned_paths = BTreeSet::new();

    for entry in scanned {
        let overlay_index = Some(entry.origin + 1);
        let overlay_root = Some(entry.overlay_root.clone());
        let entry_kind = match entry.kind {
            HostKind::File => EntryKind::File,
            HostKind::Directory => EntryKind::Directory,
            HostKind::Symlink => EntryKind::Symlink,
            HostKind::Special => EntryKind::Special,
        };
        let push_change = |changes: &mut Vec<Change>,
                           status_by_path: &mut BTreeMap<String, ChangeKind>,
                           kind: ChangeKind,
                           reason: Option<String>,
                           note: Option<String>| {
            status_by_path.insert(entry.path.clone(), kind);
            changes.push(Change {
                path: entry.path.clone(),
                kind,
                entry: entry_kind,
                size: entry.size,
                overlay_index,
                overlay_root: overlay_root.clone(),
                reason,
                note,
            });
        };
        if let Some(conflict) = entry.conflict.clone() {
            push_change(
                &mut changes,
                &mut status_by_path,
                ChangeKind::Conflicting,
                Some(conflict),
                entry.override_note.clone(),
            );
            continue;
        }
        if let Some(reason) = entry.invalid.clone() {
            push_change(
                &mut changes,
                &mut status_by_path,
                ChangeKind::Invalid,
                Some(reason),
                entry.override_note.clone(),
            );
            continue;
        }
        // Inheritance of blocked parents.
        if let Some(parent) = parent_candidates(&entry.path)
            .into_iter()
            .find(|parent| status_by_path.get(parent).is_some_and(|kind| kind.blocks()))
        {
            let parent_kind = status_by_path
                .get(&parent)
                .copied()
                .unwrap_or(ChangeKind::Conflicting);
            push_change(
                &mut changes,
                &mut status_by_path,
                parent_kind,
                Some(format!(
                    "parent {parent} is already {}",
                    parent_kind.label().to_lowercase()
                )),
                entry.override_note.clone(),
            );
            continue;
        }
        // ELF architecture check derived from the target image.
        if let Some(analysis) = &entry.elf {
            if let Some(target) = target_arch
                && analysis.arch != target
            {
                push_change(
                    &mut changes,
                    &mut status_by_path,
                    ChangeKind::Invalid,
                    Some(format!(
                        "ELF architecture mismatch: binary is {}, target is {}",
                        analysis.arch, target
                    )),
                    entry.override_note.clone(),
                );
                continue;
            }
            if let Some(warning) = &analysis.warning {
                warnings.push(format!("{}: {warning}", entry.path));
            }
            valid_elfs.push((entry.path.clone(), analysis.clone()));
        }
        let base_entry = match fs.lstat(&entry.path) {
            Ok(entry) => entry,
            Err(reason) => {
                push_change(
                    &mut changes,
                    &mut status_by_path,
                    ChangeKind::Conflicting,
                    Some(format!("base path cannot be traversed safely: {reason}")),
                    entry.override_note.clone(),
                );
                continue;
            }
        };
        let status;
        let mut reason = None;
        let mut mutation = None;
        match (&base_entry, entry.kind) {
            (BaseEntry::Missing, HostKind::Directory) => {
                status = ChangeKind::Added;
                required_bytes = required_bytes.saturating_add(block.max(fragment));
                required_inodes += 1;
                mutation = Some(Mutation::Mkdir {
                    target: entry.path.clone(),
                    mode: entry.mode,
                    uid: ROOT_UID,
                    gid: ROOT_GID,
                    mtime: entry.mtime,
                });
            }
            (BaseEntry::Missing, HostKind::File) => {
                status = ChangeKind::Added;
                let size = round_up(entry.size, fragment);
                required_bytes = required_bytes.saturating_add(size);
                required_inodes += 1;
                mutation = Some(Mutation::PutFile {
                    target: entry.path.clone(),
                    host: entry
                        .host
                        .clone()
                        .context("scanned file has no host path")?,
                    mode: entry.mode,
                    uid: ROOT_UID,
                    gid: ROOT_GID,
                    mtime: entry.mtime,
                    expected_size: entry.size,
                    expected_sha256: entry.sha256.clone().context("scanned file has no hash")?,
                });
            }
            (BaseEntry::Missing, HostKind::Symlink) => {
                status = ChangeKind::Added;
                let link_len = entry
                    .link
                    .as_ref()
                    .map_or(entry.size, |link| link.len() as u64);
                let bytes = if link_len > 120 {
                    round_up(link_len, fragment)
                } else {
                    0
                };
                required_bytes = required_bytes.saturating_add(bytes);
                required_inodes += 1;
                mutation = Some(Mutation::Symlink {
                    target: entry.path.clone(),
                    link: entry
                        .link
                        .clone()
                        .context("scanned symlink has no target")?,
                    uid: ROOT_UID,
                    gid: ROOT_GID,
                    mtime: entry.mtime,
                });
            }
            (BaseEntry::Present(attr), HostKind::Directory) => match attr.kind {
                ufs_core::FileType::Directory => {
                    // Existing directory metadata is preserved.
                    status = ChangeKind::Unchanged;
                }
                _ => {
                    status = ChangeKind::Conflicting;
                    reason = Some(format!(
                        "base {} exists where overlay has a directory",
                        raven_image::kind_name(attr.kind)
                    ));
                }
            },
            (BaseEntry::Present(attr), HostKind::File) => match attr.kind {
                ufs_core::FileType::Regular => {
                    let base_hash = fs.hash_regular(attr).map_err(anyhow::Error::msg)?;
                    let same_content = attr.size == entry.size
                        && Some(base_hash.as_str()) == entry.sha256.as_deref();
                    let same_meta =
                        attr.mode == entry.mode && attr.uid == ROOT_UID && attr.gid == ROOT_GID;
                    if same_content && same_meta {
                        status = ChangeKind::Unchanged;
                    } else {
                        status = ChangeKind::Replaced;
                        let new_bytes = round_up(entry.size, fragment);
                        let old_bytes = attr.blocks.saturating_mul(512);
                        let delta = new_bytes.saturating_sub(old_bytes);
                        required_bytes = required_bytes.saturating_add(delta);
                        mutation = Some(Mutation::PutFile {
                            target: entry.path.clone(),
                            host: entry
                                .host
                                .clone()
                                .context("scanned file has no host path")?,
                            mode: entry.mode,
                            uid: ROOT_UID,
                            gid: ROOT_GID,
                            mtime: entry.mtime,
                            expected_size: entry.size,
                            expected_sha256: entry
                                .sha256
                                .clone()
                                .context("scanned file has no hash")?,
                        });
                    }
                }
                ufs_core::FileType::Symlink => {
                    status = ChangeKind::Replaced;
                    let new_bytes = round_up(entry.size, fragment);
                    required_bytes = required_bytes.saturating_add(new_bytes);
                    required_inodes += 1;
                    mutation = Some(Mutation::PutFile {
                        target: entry.path.clone(),
                        host: entry
                            .host
                            .clone()
                            .context("scanned file has no host path")?,
                        mode: entry.mode,
                        uid: ROOT_UID,
                        gid: ROOT_GID,
                        mtime: entry.mtime,
                        expected_size: entry.size,
                        expected_sha256: entry
                            .sha256
                            .clone()
                            .context("scanned file has no hash")?,
                    });
                }
                other => {
                    status = ChangeKind::Conflicting;
                    reason = Some(format!(
                        "base {} cannot be replaced by a regular file",
                        raven_image::kind_name(other)
                    ));
                }
            },
            (BaseEntry::Present(attr), HostKind::Symlink) => match attr.kind {
                ufs_core::FileType::Directory => {
                    status = ChangeKind::Conflicting;
                    reason = Some("base directory cannot be replaced by a symbolic link".into());
                }
                ufs_core::FileType::Regular | ufs_core::FileType::Symlink => {
                    let same = if attr.kind == ufs_core::FileType::Symlink {
                        let current = fs.read_link(attr).map_err(anyhow::Error::msg)?;
                        current == entry.link.clone().unwrap_or_default()
                            && attr.uid == ROOT_UID
                            && attr.gid == ROOT_GID
                    } else {
                        false
                    };
                    if same {
                        status = ChangeKind::Unchanged;
                    } else {
                        status = ChangeKind::Replaced;
                        let link_len = entry.link.as_ref().map_or(0, String::len) as u64;
                        let bytes = if link_len > 120 {
                            round_up(link_len, fragment)
                        } else {
                            0
                        };
                        required_bytes = required_bytes.saturating_add(bytes);
                        required_inodes += 1;
                        mutation = Some(Mutation::Symlink {
                            target: entry.path.clone(),
                            link: entry
                                .link
                                .clone()
                                .context("scanned symlink has no target")?,
                            uid: ROOT_UID,
                            gid: ROOT_GID,
                            mtime: entry.mtime,
                        });
                    }
                }
                other => {
                    status = ChangeKind::Conflicting;
                    reason = Some(format!(
                        "base {} cannot be replaced by a symbolic link",
                        raven_image::kind_name(other)
                    ));
                }
            },
            (_, HostKind::Special) => {
                status = ChangeKind::Invalid;
                reason = Some("unsupported special file".into());
            }
        }
        if let Some(mutation) = mutation {
            planned_paths.insert(entry.path.clone());
            mutations.push(mutation);
        } else if !status.blocks() {
            planned_paths.insert(entry.path.clone());
        }
        push_change(
            &mut changes,
            &mut status_by_path,
            status,
            reason,
            entry.override_note.clone(),
        );
    }

    // Check dynamic dependencies against the target image and planned overlay.
    let mut missing_libraries = Vec::new();
    let search_dirs = ["/usr/lib", "/usr/local/lib"];
    for (elf_path, analysis) in &valid_elfs {
        for needed in &analysis.needed {
            let found = if needed.contains('/') {
                let candidate = if needed.starts_with('/') {
                    normalize_target(needed).ok()
                } else {
                    let parent = elf_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
                    normalize_target(&format!("{parent}/{needed}")).ok()
                };
                candidate.is_some_and(|path| dependency_exists(&mut fs, &planned_paths, &path))
            } else {
                search_dirs.iter().any(|directory| {
                    dependency_exists(&mut fs, &planned_paths, &format!("{directory}/{needed}"))
                })
            };
            if !found {
                missing_libraries.push(format!("{elf_path}: missing dynamic library {needed}"));
            }
        }
    }

    mutations.sort_by(|left, right| {
        let left_path = target_of_mutation(left);
        let right_path = target_of_mutation(right);
        depth_of(left_path)
            .cmp(&depth_of(right_path))
            .then_with(|| left_path.cmp(right_path))
    });
    changes.sort_by(|left, right| left.path.cmp(&right.path));
    let space = SpaceEstimate {
        required_bytes,
        available_bytes: root_fs.available_bytes,
        capacity_bytes: root_fs.capacity_bytes,
        required_inodes,
        free_inodes: root_fs.free_inodes,
        sufficient: required_bytes <= root_fs.available_bytes
            && required_inodes <= root_fs.free_inodes,
    };
    // Sanity: mutation paths must be unique.
    debug_assert_eq!(mutation_paths(&mutations).len(), mutations.len());
    Ok(Plan {
        changes,
        mutations,
        space,
        target_arch,
        target_arch_source,
        warnings,
        missing_libraries,
        overlay_dirs: overlays.to_vec(),
        root_fs,
    })
}

#[cfg(test)]
#[path = "plan_ut.rs"]
mod tests;
