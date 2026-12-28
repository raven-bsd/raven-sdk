// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Versioned per-user browser locations and recent images.
//!
//! The store is intentionally nonfatal: corrupt, stale, unreadable or
//! unwritable state never blocks image selection. No device, session or
//! verification decisions are serialized.

use serde_json::{Map, Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const VERSION: u64 = 1;
const MAX_RECENT: usize = 12;

/// Independent browser directory slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectorySlot {
    /// Source image directory.
    Image,
    /// Overlay directory.
    Overlay,
    /// Output image directory.
    Output,
}

/// Persisted browser locations and recent image paths.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    /// Last source image directory.
    pub image_dir: Option<PathBuf>,
    /// Last overlay directory.
    pub overlay_dir: Option<PathBuf>,
    /// Last output directory.
    pub output_dir: Option<PathBuf>,
    /// Distinct recent image paths, newest first.
    pub recent_images: Vec<PathBuf>,
}

impl History {
    /// Directory remembered for a slot.
    pub fn directory(&self, slot: DirectorySlot) -> Option<&Path> {
        match slot {
            DirectorySlot::Image => self.image_dir.as_deref(),
            DirectorySlot::Overlay => self.overlay_dir.as_deref(),
            DirectorySlot::Output => self.output_dir.as_deref(),
        }
    }

    fn set_directory(&mut self, slot: DirectorySlot, path: PathBuf) {
        match slot {
            DirectorySlot::Image => self.image_dir = Some(path),
            DirectorySlot::Overlay => self.overlay_dir = Some(path),
            DirectorySlot::Output => self.output_dir = Some(path),
        }
    }

    /// Move a path to the front, keeping at most twelve distinct entries.
    pub fn remember_image(&mut self, path: &Path) {
        let path = path.to_path_buf();
        self.recent_images.retain(|entry| entry != &path);
        self.recent_images.insert(0, path);
        self.recent_images.truncate(MAX_RECENT);
    }
}

/// Per-user store rooted at a state directory.
#[derive(Clone, Debug)]
pub struct HistoryStore {
    root: Option<PathBuf>,
    data: History,
    read_only: bool,
}

impl HistoryStore {
    /// Load state from the default per-user location.
    pub fn from_default() -> Self {
        #[cfg(test)]
        {
            Self::load(None)
        }
        #[cfg(not(test))]
        {
            Self::load(default_root())
        }
    }

    /// Load from a specific state root. All errors yield empty state.
    pub fn load(root: Option<PathBuf>) -> Self {
        let Some(root) = root else {
            return Self {
                root: None,
                data: History::default(),
                read_only: true,
            };
        };
        let path = root.join("history.json");
        let mut read_only = false;
        let data = match fs::read_to_string(&path) {
            Ok(text) => match parse(&text) {
                Some(history) => history,
                None => {
                    // Unknown future formats are preserved untouched. Corrupt
                    // or stale v1 files are treated as empty state.
                    if has_unknown_version(&text) {
                        read_only = true;
                    }
                    History::default()
                }
            },
            Err(_) => History::default(),
        };
        Self {
            root: Some(root),
            data,
            read_only,
        }
    }

    /// Current in-memory history.
    pub fn history(&self) -> &History {
        &self.data
    }

    /// Directory remembered for a browser slot.
    pub fn directory(&self, slot: DirectorySlot) -> Option<&Path> {
        self.data.directory(slot)
    }

    /// Remember a directory and persist nonfatally.
    pub fn set_directory(&mut self, slot: DirectorySlot, path: impl AsRef<Path>) {
        self.data.set_directory(slot, path.as_ref().to_path_buf());
        let _ = self.persist();
    }

    /// Remember an opened or composed image and persist nonfatally.
    pub fn remember_image(&mut self, path: impl AsRef<Path>) {
        self.data.remember_image(path.as_ref());
        let _ = self.persist();
    }

    /// Publish the current history atomically with private permissions.
    pub fn persist(&self) -> std::io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        let Some(root) = &self.root else {
            return Ok(());
        };
        if !root.exists() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(root)?;
            let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
        }
        let path = root.join("history.json");
        if let Ok(text) = fs::read_to_string(&path)
            && has_unknown_version(&text)
        {
            return Ok(());
        }
        let payload = encode(&self.data);
        let temp = root.join(format!("history.json.tmp-{}", std::process::id()));
        let result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
            let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
            fs::rename(&temp, &path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

/// Default `$XDG_STATE_HOME/raven-flash` or `~/.local/state/raven-flash`.
#[cfg(not(test))]
pub fn default_root() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("raven-flash"));
    }
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("raven-flash")
        })
}

fn has_unknown_version(text: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    match value.get("version").and_then(Value::as_u64) {
        Some(version) => version != VERSION,
        None => value.is_object(),
    }
}

fn parse(text: &str) -> Option<History> {
    let value = serde_json::from_str::<Value>(text).ok()?;
    let object = value.as_object()?;
    if object.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return None;
    }
    let path = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let recent_images = object
        .get("recent_images")
        .and_then(Value::as_array)
        .map(|items| {
            let mut paths = Vec::new();
            for item in items {
                if let Some(path) = item.as_str().filter(|value| !value.is_empty()) {
                    let path = PathBuf::from(path);
                    if !paths.contains(&path) && paths.len() < MAX_RECENT {
                        paths.push(path);
                    }
                }
            }
            paths
        })
        .unwrap_or_default();
    Some(History {
        image_dir: path("image_dir"),
        overlay_dir: path("overlay_dir"),
        output_dir: path("output_dir"),
        recent_images,
    })
}

fn encode(history: &History) -> String {
    let path_value = |path: &Option<PathBuf>| {
        path.as_ref()
            .map(|path| Value::String(path.to_string_lossy().into_owned()))
            .unwrap_or(Value::Null)
    };
    let mut object = Map::new();
    object.insert("version".into(), json!(VERSION));
    object.insert("image_dir".into(), path_value(&history.image_dir));
    object.insert("overlay_dir".into(), path_value(&history.overlay_dir));
    object.insert("output_dir".into(), path_value(&history.output_dir));
    object.insert(
        "recent_images".into(),
        Value::Array(
            history
                .recent_images
                .iter()
                .map(|path| Value::String(path.to_string_lossy().into_owned()))
                .collect(),
        ),
    );
    serde_json::to_string_pretty(&Value::Object(object)).unwrap_or_else(|_| "{}".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, HistoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::load(Some(dir.path().join("state")));
        (dir, store)
    }

    #[test]
    fn round_trip_preserves_order_unicode_and_independent_slots() {
        let (dir, mut store) = temp_store();
        let root = dir.path().join("state");
        store.set_directory(DirectorySlot::Image, "/images/with space/ünïcode");
        store.set_directory(DirectorySlot::Overlay, "/overlays/with space");
        store.set_directory(DirectorySlot::Output, "/outputs/日本語");
        store.remember_image("/images/with space/one.img");
        store.remember_image("/images/with space/two ü.img");
        store.remember_image("/images/with space/one.img");
        assert_eq!(store.history().recent_images.len(), 2);
        assert_eq!(
            store.history().recent_images[0],
            PathBuf::from("/images/with space/one.img")
        );
        let reloaded = HistoryStore::load(Some(root.clone()));
        assert_eq!(reloaded.history(), store.history());
        assert_eq!(
            reloaded.directory(DirectorySlot::Output),
            Some(Path::new("/outputs/日本語"))
        );
        let text = fs::read_to_string(root.join("history.json")).unwrap();
        assert!(!text.contains("device"));
        assert!(!text.contains("token"));
        assert!(!text.contains("credential"));
        let mode = fs::metadata(root.join("history.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn recents_are_distinct_and_bounded() {
        let (_dir, mut store) = temp_store();
        for index in 0..20 {
            store.remember_image(format!("/images/{index}.img"));
        }
        assert_eq!(store.history().recent_images.len(), MAX_RECENT);
        assert_eq!(
            store.history().recent_images[0].to_string_lossy(),
            "/images/19.img"
        );
        assert_eq!(
            store.history().recent_images[11].to_string_lossy(),
            "/images/8.img"
        );
        let before = store.history().recent_images.clone();
        store.remember_image("/images/8.img");
        assert_eq!(store.history().recent_images.len(), MAX_RECENT);
        assert_eq!(
            store.history().recent_images[0].to_string_lossy(),
            "/images/8.img"
        );
        assert_ne!(store.history().recent_images, before);
    }

    #[test]
    fn future_format_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("history.json");
        let future = r#"{"version":2,"something_new":true}"#;
        fs::write(&path, future).unwrap();
        let mut store = HistoryStore::load(Some(root.clone()));
        assert!(store.history().recent_images.is_empty());
        store.remember_image("/images/new.img");
        assert_eq!(fs::read_to_string(&path).unwrap(), future);
    }

    #[test]
    fn corrupt_and_unwritable_state_are_nonfatal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("history.json"), b"not json").unwrap();
        let mut store = HistoryStore::load(Some(root.clone()));
        store.remember_image("/images/new.img");
        assert_eq!(store.history().recent_images.len(), 1);
        assert!(
            HistoryStore::load(Some(root.join("history.json")))
                .history()
                .recent_images
                .is_empty()
        );
        let blocker = dir.path().join("file-not-dir");
        fs::write(&blocker, b"x").unwrap();
        let mut unwritable = HistoryStore::load(Some(blocker.join("state")));
        unwritable.remember_image("/images/new.img");
        assert_eq!(unwritable.history().recent_images.len(), 1);
    }
}
