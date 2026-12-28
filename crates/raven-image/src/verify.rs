// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Sidecar parsing and explicit verification classification.
//!
//! Sidecars prove consistency only. They are not signed and therefore never
//! constitute authenticated release provenance.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

use raven_proto_block::gpt::Partition;

/// Outcome of checking one sidecar against the image bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidecarState {
    /// The sidecar file does not exist.
    Missing,
    /// The sidecar exists and agrees with the image.
    Verified,
    /// The sidecar exists but disagrees with the image or its sibling.
    Mismatch(String),
    /// The sidecar is malformed or unsupported.
    Invalid(String),
}

impl SidecarState {
    /// Human-readable status.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Missing => "not available",
            Self::Verified => "verified",
            Self::Mismatch(_) => "MISMATCH",
            Self::Invalid(_) => "invalid",
        }
    }
}

/// Paths of the release metadata sidecars for an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sidecars {
    /// `<image>.sha256`
    pub checksum: PathBuf,
    /// `<image>.manifest.json`
    pub manifest: PathBuf,
}

impl Sidecars {
    /// Derive conventional sidecar paths next to an image.
    pub fn for_image(image: &Path) -> Option<Self> {
        let name = image.file_name()?.to_str()?;
        Some(Self {
            checksum: image.with_file_name(format!("{name}.sha256")),
            manifest: image.with_extension("manifest.json"),
        })
    }
}

/// Parsed manifest fields relevant to validation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestData {
    /// True for SDK-produced modified images, false for official release metadata.
    pub developer_modified: bool,
    /// Declared SHA-256.
    pub sha256: String,
    /// Declared image size.
    pub size: u64,
    /// Original official `verification` value.
    pub verification: Option<String>,
    /// Official `dirty` flag.
    pub dirty: Option<bool>,
    /// Version string.
    pub version: Option<String>,
    /// Profile name.
    pub profile: Option<String>,
    /// Target platform (from metadata).
    pub platform: Option<String>,
    /// Target architecture (from metadata; ELF checks derive from the image).
    pub architecture: Option<String>,
    /// Embedded kernel revision.
    pub kernel_revision: Option<String>,
    /// Source revision.
    pub revision: Option<String>,
    /// Declared partition layout.
    pub partitions: Vec<DeclaredPartition>,
}

/// One manifest partition row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredPartition {
    /// One-based GPT index.
    pub index: u32,
    /// Partition name.
    pub name: String,
    /// First LBA.
    pub start_lba: u64,
    /// Sector count.
    pub sectors: u64,
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn layout_matches(parts: &[Partition], declared: &[DeclaredPartition]) -> bool {
    parts.len() == declared.len()
        && parts.iter().zip(declared).all(|(part, row)| {
            part.index == row.index
                && part.name == row.name
                && part.start_lba == row.start_lba
                && part.sectors() == row.sectors
        })
}

/// Parse and validate a manifest JSON document against the scanned GPT.
pub fn parse_manifest(bytes: &[u8], parts: &[Partition]) -> Result<ManifestData, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "manifest is not a JSON object".to_string())?;
    let verification = string_field(&value, "verification");
    let dirty = value.get("dirty").and_then(Value::as_bool);
    let developer_modified = value
        .get("developer_modified")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || verification.as_deref() == Some("developer-modified");
    if developer_modified {
        let kind = value.get("kind").and_then(Value::as_str).unwrap_or("");
        if !kind.is_empty() && kind != "raven-sdk-composed-image" {
            return Err("unknown developer manifest kind".into());
        }
    } else {
        if verification.as_deref() != Some("passed") {
            return Err("manifest verification is not passed".into());
        }
        if dirty != Some(false) {
            return Err("manifest marks the image dirty".into());
        }
        for key in ["version", "profile", "platform", "architecture"] {
            if string_field(&value, key).is_none() {
                return Err(format!("official manifest is missing {key}"));
            }
        }
    }
    let sha256 =
        string_field(&value, "sha256").ok_or_else(|| "manifest is missing sha256".to_string())?;
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("manifest sha256 is malformed".into());
    }
    let size = value
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| "manifest is missing size".to_string())?;
    let rows = value
        .get("partitions")
        .and_then(Value::as_array)
        .ok_or_else(|| "manifest is missing partitions".to_string())?;
    let mut partitions = Vec::with_capacity(rows.len());
    for row in rows {
        let index = row
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "manifest partition has no index".to_string())?;
        let name = string_field(row, "name")
            .ok_or_else(|| "manifest partition has no name".to_string())?;
        let start_lba = row
            .get("start_lba")
            .and_then(Value::as_u64)
            .ok_or_else(|| "manifest partition has no start_lba".to_string())?;
        let sectors = row
            .get("sectors")
            .and_then(Value::as_u64)
            .ok_or_else(|| "manifest partition has no sectors".to_string())?;
        partitions.push(DeclaredPartition {
            index,
            name,
            start_lba,
            sectors,
        });
    }
    if !layout_matches(parts, &partitions) {
        return Err("manifest partition layout does not match the image GPT".into());
    }
    if object.get("kind").and_then(Value::as_str) == Some("raven-sdk-composed-image") {
        // Composed images always carry the developer marker.
        return Ok(ManifestData {
            developer_modified: true,
            sha256,
            size,
            verification,
            dirty,
            version: string_field(&value, "version"),
            profile: string_field(&value, "profile"),
            platform: string_field(&value, "platform"),
            architecture: string_field(&value, "architecture"),
            kernel_revision: string_field(&value, "kernel_revision"),
            revision: string_field(&value, "revision"),
            partitions,
        });
    }
    Ok(ManifestData {
        developer_modified,
        sha256,
        size,
        verification,
        dirty,
        version: string_field(&value, "version"),
        profile: string_field(&value, "profile"),
        platform: string_field(&value, "platform"),
        architecture: string_field(&value, "architecture"),
        kernel_revision: string_field(&value, "kernel_revision"),
        revision: string_field(&value, "revision"),
        partitions,
    })
}

/// Parse a `sha256sum`-style checksum file.
pub fn parse_checksum(bytes: &[u8], image_name: &str) -> Result<String, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "checksum file is not UTF-8".to_string())?;
    let line = text.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return Err("checksum file is empty".into());
    }
    let mut fields = line.split_whitespace();
    let digest = fields.next().unwrap_or("");
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("checksum is not a SHA-256 digest".into());
    }
    if let Some(name) = fields.next() {
        let name = name.strip_prefix('*').unwrap_or(name);
        if name != image_name {
            return Err(format!(
                "checksum file names {name:?}, expected {image_name:?}"
            ));
        }
    }
    if fields.next().is_some() {
        return Err("checksum file has trailing fields".into());
    }
    Ok(digest.to_ascii_lowercase())
}

/// Check sidecars against the computed values.
pub fn check_sidecars(
    image: &Path,
    image_name: &str,
    image_size: u64,
    image_sha: &str,
    parts: &[Partition],
) -> (SidecarState, SidecarState, Option<ManifestData>, Sidecars) {
    let sidecars = Sidecars::for_image(image).unwrap_or_else(|| Sidecars {
        checksum: image.with_extension("sha256"),
        manifest: image.with_extension("manifest.json"),
    });
    let checksum_state = match fs::read(&sidecars.checksum) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SidecarState::Missing,
        Err(error) => SidecarState::Invalid(format!("unreadable checksum file: {error}")),
        Ok(bytes) => match parse_checksum(&bytes, image_name) {
            Err(reason) => SidecarState::Invalid(reason),
            Ok(expected) if expected == image_sha.to_ascii_lowercase() => SidecarState::Verified,
            Ok(_) => SidecarState::Mismatch("checksum file does not match the image".into()),
        },
    };
    let mut manifest_data = None;
    let manifest_state = match fs::read(&sidecars.manifest) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SidecarState::Missing,
        Err(error) => SidecarState::Invalid(format!("unreadable manifest: {error}")),
        Ok(bytes) => match parse_manifest(&bytes, parts) {
            Err(reason) => SidecarState::Invalid(reason),
            Ok(data) => {
                let mismatch = if !data.sha256.eq_ignore_ascii_case(image_sha) {
                    Some("manifest sha256 does not match the image".to_string())
                } else if data.size != image_size {
                    Some(format!(
                        "manifest size {} does not match image size {image_size}",
                        data.size
                    ))
                } else {
                    None
                };
                manifest_data = Some(data);
                match mismatch {
                    Some(reason) => SidecarState::Mismatch(reason),
                    None => SidecarState::Verified,
                }
            }
        },
    };
    let checksum_state = match (&checksum_state, &manifest_state, &manifest_data) {
        (SidecarState::Verified, _, Some(data)) => {
            if !data.sha256.eq_ignore_ascii_case(image_sha) {
                SidecarState::Mismatch("checksum file and manifest disagree".into())
            } else {
                checksum_state
            }
        }
        _ => checksum_state,
    };
    (checksum_state, manifest_state, manifest_data, sidecars)
}

#[cfg(test)]
#[path = "verify_ut.rs"]
mod tests;
