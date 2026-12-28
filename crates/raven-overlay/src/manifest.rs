// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Strict parser and loader for the overlay-root `.raven-overlay.toml` manifest.
//!
//! Version 1 has only one directive table, `[remove]`, with absolute guest
//! paths in `files` and `directories`. The manifest is composition metadata and
//! is never copied into the guest filesystem.
//!
//! Version 1 semantics (implemented by later planning stages):
//! - an absent removal target is a visible unchanged no-op;
//! - duplicate declarations in one manifest are errors;
//! - nested directory removals collapse to one subtree with traceable origins;
//! - a file/directory type mismatch blocks composition;
//! - removals are applied before additions and replacements in the same layer.

use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Reserved manifest filename at the root of an overlay directory.
pub const OVERLAY_MANIFEST_FILENAME: &str = ".raven-overlay.toml";

/// Supported overlay manifest version.
pub const OVERLAY_MANIFEST_VERSION: u32 = 1;

/// Maximum manifest size accepted from an overlay directory.
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

const LEGACY_ROOT_LAYOUTS: [&str; 5] = ["bin", "sbin", "lib", "lib64", "libexec"];

/// Declarative removals requested by an overlay manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoveSpec {
    /// Absolute guest file or symlink paths to remove.
    pub files: Vec<String>,
    /// Absolute guest directory subtrees to remove.
    pub directories: Vec<String>,
}

impl RemoveSpec {
    /// True when no removal paths were declared.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.directories.is_empty()
    }

    /// Total number of declared removal paths.
    pub fn len(&self) -> usize {
        self.files.len() + self.directories.len()
    }
}

/// Parsed overlay-root manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayManifest {
    /// Manifest format version (always 1 when parsed).
    pub version: u32,
    /// Declarative guest removals.
    pub remove: RemoveSpec,
}

impl Default for OverlayManifest {
    fn default() -> Self {
        Self {
            version: OVERLAY_MANIFEST_VERSION,
            remove: RemoveSpec::default(),
        }
    }
}

fn validate_removal_path(path: &str, list: &str) -> Result<()> {
    if path.is_empty() {
        bail!("{list} path must not be empty");
    }
    if !path.starts_with('/') {
        bail!("{list} path is not absolute: {path:?}");
    }
    if path.contains('\0') {
        bail!("{list} path contains NUL: {path:?}");
    }
    if path == "/" {
        bail!("{list} path may not remove the filesystem root");
    }
    for (index, component) in path[1..].split('/').enumerate() {
        if component.is_empty() {
            bail!("{list} path contains an empty component: {path:?}");
        }
        if component == "." {
            bail!("{list} path contains a dot component: {path:?}");
        }
        if component == ".." {
            bail!("{list} path contains a parent component: {path:?}");
        }
        if index == 0 && LEGACY_ROOT_LAYOUTS.contains(&component) {
            bail!("{list} path attempts to modify obsolete root layout /{component}: {path:?}");
        }
    }
    Ok(())
}

fn parse_string_array(value: &toml::Value, key: &str) -> Result<Vec<String>> {
    let array = match value {
        toml::Value::Array(array) => array,
        _ => bail!("manifest key remove.{key} must be an array of strings"),
    };
    let mut result = Vec::with_capacity(array.len());
    for (index, item) in array.iter().enumerate() {
        match item {
            toml::Value::String(path) => {
                validate_removal_path(path, &format!("remove.{key}[{index}]"))?;
                result.push(path.clone());
            }
            _ => bail!("manifest key remove.{key}[{index}] must be a string"),
        }
    }
    Ok(result)
}

/// Strictly parse `.raven-overlay.toml` version 1 contents.
pub fn parse_overlay_manifest(content: &str) -> Result<OverlayManifest> {
    let table: toml::Table = content.parse().context("malformed overlay manifest TOML")?;
    for key in table.keys() {
        if key != "version" && key != "remove" {
            bail!("unknown overlay manifest key: {key}");
        }
    }
    let version = match table.get("version") {
        Some(toml::Value::Integer(value)) if *value == i64::from(OVERLAY_MANIFEST_VERSION) => {
            OVERLAY_MANIFEST_VERSION
        }
        Some(toml::Value::Integer(other)) => {
            bail!("unsupported overlay manifest version: {other}");
        }
        Some(toml::Value::String(other)) => {
            bail!("overlay manifest version must be an integer, got {other:?}");
        }
        Some(_) => bail!("overlay manifest version must be the integer 1"),
        None => bail!("overlay manifest is missing required version = 1"),
    };
    let mut remove = RemoveSpec::default();
    if let Some(value) = table.get("remove") {
        let remove_table = match value {
            toml::Value::Table(table) => table,
            _ => bail!("overlay manifest key remove must be a table"),
        };
        for key in remove_table.keys() {
            if key != "files" && key != "directories" {
                bail!("unknown overlay manifest key: remove.{key}");
            }
        }
        if let Some(value) = remove_table.get("files") {
            remove.files = parse_string_array(value, "files")?;
        }
        if let Some(value) = remove_table.get("directories") {
            remove.directories = parse_string_array(value, "directories")?;
        }
    }
    let mut declared: BTreeMap<&str, &str> = BTreeMap::new();
    for (list_name, paths) in [
        ("files", &remove.files),
        ("directories", &remove.directories),
    ] {
        for path in paths {
            if let Some(previous) = declared.insert(path.as_str(), list_name) {
                if previous == list_name {
                    bail!("duplicate removal declaration for {path} in remove.{list_name}");
                }
                bail!(
                    "conflicting removal declarations for {path} in remove.{previous} and remove.{list_name}"
                );
            }
        }
    }
    for file in &remove.files {
        for directory in &remove.directories {
            if directory
                .strip_prefix(file.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
            {
                bail!(
                    "conflicting removal declarations: file {file} is an ancestor of directory {directory}"
                );
            }
        }
    }
    Ok(OverlayManifest { version, remove })
}

/// Load and parse the optional manifest at the root of an overlay directory.
///
/// Returns `Ok(None)` when the manifest file is absent. A symlink or non-regular
/// manifest is rejected, as is any invalid or unsupported manifest content.
pub fn load_overlay_manifest(overlay_root: &Path) -> Result<Option<OverlayManifest>> {
    let root_metadata = fs::symlink_metadata(overlay_root).with_context(|| {
        format!(
            "overlay directory not accessible: {}",
            overlay_root.display()
        )
    })?;
    if root_metadata.file_type().is_symlink() {
        bail!(
            "overlay directory may not be a symlink: {}",
            overlay_root.display()
        );
    }
    ensure!(
        root_metadata.is_dir(),
        "overlay path is not a directory: {}",
        overlay_root.display()
    );
    let path = overlay_root.join(OVERLAY_MANIFEST_FILENAME);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("stat overlay manifest {}", path.display()));
        }
    };
    if metadata.file_type().is_symlink() {
        bail!("overlay manifest may not be a symlink: {}", path.display());
    }
    ensure!(
        metadata.is_file(),
        "overlay manifest is not a regular file: {}",
        path.display()
    );
    ensure!(
        metadata.len() <= MAX_MANIFEST_BYTES,
        "overlay manifest is larger than {MAX_MANIFEST_BYTES} bytes: {}",
        path.display()
    );
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .with_context(|| format!("open overlay manifest {}", path.display()))?;
    let opened = file
        .metadata()
        .with_context(|| format!("stat overlay manifest {}", path.display()))?;
    ensure!(
        opened.is_file(),
        "overlay manifest is not a regular file: {}",
        path.display()
    );
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read overlay manifest {}", path.display()))?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST_BYTES,
        "overlay manifest is larger than {MAX_MANIFEST_BYTES} bytes: {}",
        path.display()
    );
    let content = String::from_utf8(bytes)
        .with_context(|| format!("overlay manifest is not valid UTF-8: {}", path.display()))?;
    parse_overlay_manifest(&content)
        .map(Some)
        .with_context(|| format!("invalid overlay manifest {}", path.display()))
}

#[cfg(test)]
#[path = "manifest_ut.rs"]
mod tests;

fn escape_toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

/// Serialize a deterministic version 1 manifest with sorted guest paths.
pub fn serialize_overlay_manifest(manifest: &OverlayManifest) -> Result<String> {
    ensure!(
        manifest.version == OVERLAY_MANIFEST_VERSION,
        "unsupported overlay manifest version: {}",
        manifest.version
    );
    let mut files = manifest.remove.files.clone();
    let mut directories = manifest.remove.directories.clone();
    files.sort();
    files.dedup();
    directories.sort();
    directories.dedup();
    for path in &files {
        validate_removal_path(path, "remove.files")?;
    }
    for path in &directories {
        validate_removal_path(path, "remove.directories")?;
    }
    let mut out = String::from("version = 1\n\n[remove]\n");
    if !files.is_empty() {
        out.push_str("files = [\n");
        for path in &files {
            out.push_str(&format!("  \"{}\",\n", escape_toml_string(path)));
        }
        out.push_str("]\n");
    }
    if !directories.is_empty() {
        if !files.is_empty() {
            out.push('\n');
        }
        out.push_str("directories = [\n");
        for path in &directories {
            out.push_str(&format!("  \"{}\",\n", escape_toml_string(path)));
        }
        out.push_str("]\n");
    }
    Ok(out)
}

#[cfg(test)]
mod serialize_tests {
    use super::*;

    #[test]
    fn serializer_round_trips_escaping_sorting_and_nested_paths() {
        let manifest = OverlayManifest {
            version: 1,
            remove: RemoveSpec {
                files: vec![
                    "/usr/local/bin/old-app".into(),
                    "/etc/with \"quotes\" and space.conf".into(),
                ],
                directories: vec!["/var/db/日本語 old".into()],
            },
        };
        let text = serialize_overlay_manifest(&manifest).unwrap();
        let parsed = parse_overlay_manifest(&text).unwrap();
        assert_eq!(
            parsed.remove.files[0],
            "/etc/with \"quotes\" and space.conf"
        );
        assert_eq!(parsed.remove.files[1], "/usr/local/bin/old-app");
        assert_eq!(parsed.remove.directories, manifest.remove.directories);
        let empty = serialize_overlay_manifest(&OverlayManifest::default()).unwrap();
        assert_eq!(parse_overlay_manifest(&empty).unwrap().remove.len(), 0);
    }
}
