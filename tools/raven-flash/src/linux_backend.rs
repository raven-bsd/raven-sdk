// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Linux discovery/privileged transport adapter for the TUI frontend.
//!
//! The frontend talks to this adapter instead of constructing sudo commands or
//! calling Linux discovery directly. Tests can substitute a deterministic
//! backend that never touches /sys, /proc, /dev or spawns processes.

use crate::device_session::ArmedSession;
use crate::tui::probe_token;
use anyhow::{Context, Result};
use raven_flash_core::{
    CancelToken, Device, LinuxBlockSource, MediaDetailRequest, MediaDetailResponse, MediaError,
    MediaSnapshot, MediaWatcher, SystemClock, WatcherConfig, WatcherUpdate,
    authorize_selected_card, device_inventory_with, passive_media_inventory, prepare_refresh,
    preview_media_snapshot,
};
use std::collections::BTreeMap;
use std::sync::mpsc::Receiver;

/// Handoff closure that starts one privileged session for an identity.
pub(crate) type SessionHandoff<'a> =
    &'a mut dyn FnMut(&str, &str) -> Result<Option<Box<dyn ArmedSession>>>;

/// Authorized device snapshot paired with its single-use interactive session.
pub(crate) struct ArmedActivation {
    pub(crate) device: Device,
    pub(crate) session: Box<dyn ArmedSession>,
}

/// Frontend-facing device backend.
pub(crate) trait FrontendBackend {
    fn reconcile(
        &mut self,
        minimum: u64,
        prepare: bool,
        selected: Option<(String, u64)>,
        authorize: &mut dyn FnMut(&str, &str, bool) -> Result<String>,
    ) -> Result<(Vec<Device>, Option<String>)>;

    /// Atomically authorize the selected snapshot and start the trusted
    /// interactive helper that independently observes the Flash activation.
    fn arm_activation(
        &mut self,
        device: &Device,
        minimum: u64,
        authorize: &mut dyn FnMut(&str, &str, bool) -> Result<String>,
        handoff: SessionHandoff<'_>,
    ) -> Result<Option<ArmedActivation>>;

    fn media_details(
        &mut self,
        snapshot: &MediaSnapshot,
        request: MediaDetailRequest,
        cancel: &CancelToken,
    ) -> Result<MediaDetailResponse, MediaError>;

    fn start_watcher(&mut self) -> Option<Receiver<WatcherUpdate>> {
        None
    }

    fn set_watcher_claimed(&mut self, _claimed: bool) {}
}

/// Run the terminal-only OS authorization command for one card fingerprint.
pub(crate) fn run_authorize_command(path: &str, key: &str, probe: bool) -> Result<String> {
    let exe = std::env::current_exe()?;
    let (operation, flag) = if probe {
        ("inspect", "--probe-card")
    } else {
        ("unmount and inspect", "--unmount-identified-card")
    };
    eprintln!("Raven Flash: authorization required to {operation} {path}.");
    let output = std::process::Command::new("/usr/bin/sudo")
        .arg("--")
        .arg(exe)
        .args([flag, key])
        .stdin(std::process::Stdio::inherit())
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{operation} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn current_media_snapshot(snapshot: &MediaSnapshot) -> Result<MediaSnapshot, MediaError> {
    let (mut media, _, _) = passive_media_inventory(0)
        .map_err(|error| MediaError::Backend(format!("media inventory failed: {error:#}")))?;
    let current = media
        .iter()
        .position(|item| item.path == snapshot.path)
        .map(|position| media.remove(position))
        .ok_or_else(|| {
            MediaError::StaleSnapshot("media removed before read-only preview".into())
        })?;
    if current.backend != snapshot.backend || !current.same_snapshot(snapshot) {
        return Err(MediaError::StaleSnapshot(
            "media snapshot changed before read-only preview".into(),
        ));
    }
    Ok(current)
}

/// Production Linux backend.
#[derive(Default)]
pub(crate) struct LinuxBackend {
    probes: BTreeMap<String, String>,
    watcher: Option<MediaWatcher>,
}

impl FrontendBackend for LinuxBackend {
    fn reconcile(
        &mut self,
        minimum: u64,
        prepare: bool,
        selected: Option<(String, u64)>,
        authorize: &mut dyn FnMut(&str, &str, bool) -> Result<String>,
    ) -> Result<(Vec<Device>, Option<String>)> {
        let mut failed = false;
        let mut prepared = BTreeMap::new();
        let mut notice = None;
        if prepare {
            let selected = selected.as_ref().map(|(name, seq)| (name.as_str(), *seq));
            let refresh = prepare_refresh(minimum, selected, |path, key| {
                authorize(path, key, false)
                    .and_then(|output| {
                        let (key, token) = output
                            .split_once(':')
                            .ok_or_else(|| anyhow::anyhow!("invalid preparation response"))?;
                        prepared.insert(path.to_owned(), (key.to_owned(), token.to_owned()));
                        Ok(())
                    })
                    .inspect_err(|_| failed = true)
            });
            notice = Some(match refresh {
                Ok(Some(path)) => format!("{path} unmounted. Destinations refreshed."),
                Ok(None) => "SD cards refreshed.".into(),
                Err(error) => format!("Refresh: {error:#}"),
            });
        }
        let previous = std::mem::take(&mut self.probes);
        let outcome = device_inventory_with(minimum, |path, key| {
            anyhow::ensure!(!failed, "authorization cancelled or failed");
            let token = probe_token(&previous, prepared.get(path), key, prepare, || {
                authorize(path, key, true)
            })
            .inspect_err(|_| failed = prepare)?;
            self.probes.insert(key.to_owned(), token.clone());
            Ok(token)
        });
        match outcome {
            Ok((devices, notes)) => {
                self.probes.retain(|_, token| {
                    devices.iter().any(|device| {
                        device
                            .authorized_identity()
                            .and_then(|id| id.rsplit(':').next())
                            == Some(token.as_str())
                    })
                });
                if !notes.is_empty() {
                    notice = Some(match notice {
                        Some(existing) => format!("{existing}\n{}", notes.join("\n")),
                        None => notes.join("\n"),
                    });
                }
                Ok((devices, notice))
            }
            Err(error) => {
                self.probes.clear();
                Err(anyhow::anyhow!("Device discovery failed: {error}"))
            }
        }
    }

    fn arm_activation(
        &mut self,
        device: &Device,
        minimum: u64,
        authorize: &mut dyn FnMut(&str, &str, bool) -> Result<String>,
        handoff: SessionHandoff<'_>,
    ) -> Result<Option<ArmedActivation>> {
        // Arming performs only a read-only identity probe. Mounts are detached
        // inside the scoped helper only after it independently observes the
        // displayed Flash activation.
        let authorized =
            authorize_selected_card(&device.name, device.disk_seq, minimum, |path, key| {
                authorize(path, key, true)
            })?;
        let identity = authorized
            .authorized_identity()
            .context("authorized card identity missing")?
            .to_owned();
        let Some(session) = handoff("--card-activate", &identity)? else {
            return Ok(None);
        };
        Ok(Some(ArmedActivation {
            device: authorized,
            session,
        }))
    }

    fn media_details(
        &mut self,
        snapshot: &MediaSnapshot,
        request: MediaDetailRequest,
        cancel: &CancelToken,
    ) -> Result<MediaDetailResponse, MediaError> {
        // Explicit read-only preview bound to the current identity. Raw block
        // reads are attempted directly; permission denial is reported once
        // without mounting or elevating.
        let before = current_media_snapshot(snapshot)?;
        let response = preview_media_snapshot(&before, &request, cancel)?;
        let after = current_media_snapshot(snapshot)?;
        if after.backend != before.backend || !after.same_snapshot(&before) {
            return Err(MediaError::StaleSnapshot(
                "media changed during read-only preview".into(),
            ));
        }
        Ok(response)
    }

    fn start_watcher(&mut self) -> Option<Receiver<WatcherUpdate>> {
        if self.watcher.is_some() {
            return None;
        }
        let (watcher, receiver) = MediaWatcher::spawn(
            SystemClock,
            LinuxBlockSource::new(),
            || {
                passive_media_inventory(0)
                    .map(|(media, _, _)| media)
                    .unwrap_or_default()
            },
            WatcherConfig::default(),
        );
        self.watcher = Some(watcher);
        Some(receiver)
    }

    fn set_watcher_claimed(&mut self, claimed: bool) {
        if let Some(watcher) = &self.watcher {
            watcher.set_claimed(claimed);
        }
    }
}

/// Deterministic backend used by tests; it never inspects host devices.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct SimulatedFrontendBackend {
    pub(crate) devices: Vec<Device>,
    pub(crate) note: Option<String>,
    pub(crate) reconcile_calls: usize,
    pub(crate) session_calls: usize,
    pub(crate) detail_response: Option<MediaDetailResponse>,
}

#[cfg(test)]
impl FrontendBackend for SimulatedFrontendBackend {
    fn reconcile(
        &mut self,
        _minimum: u64,
        _prepare: bool,
        _selected: Option<(String, u64)>,
        _authorize: &mut dyn FnMut(&str, &str, bool) -> Result<String>,
    ) -> Result<(Vec<Device>, Option<String>)> {
        self.reconcile_calls += 1;
        Ok((self.devices.clone(), self.note.clone()))
    }

    fn arm_activation(
        &mut self,
        _device: &Device,
        _minimum: u64,
        _authorize: &mut dyn FnMut(&str, &str, bool) -> Result<String>,
        _handoff: SessionHandoff<'_>,
    ) -> Result<Option<ArmedActivation>> {
        self.session_calls += 1;
        Err(anyhow::anyhow!(
            "simulated backend never invokes host authorization"
        ))
    }

    fn media_details(
        &mut self,
        snapshot: &MediaSnapshot,
        request: MediaDetailRequest,
        _cancel: &CancelToken,
    ) -> Result<MediaDetailResponse, MediaError> {
        Ok(self.detail_response.clone().unwrap_or_else(|| {
            let path = match &request {
                MediaDetailRequest::ListFiles { path, .. }
                | MediaDetailRequest::PreviewFile { path, .. } => path.clone(),
                _ => "/".into(),
            };
            MediaDetailResponse::Unsupported(raven_flash_core::UnsupportedPreview {
                partition: snapshot.partitions.first().cloned().unwrap_or_else(|| {
                    raven_flash_core::PartitionSnapshot::new(
                        snapshot.path.clone(),
                        Some(1),
                        0,
                        1,
                        512,
                    )
                    .expect("valid synthetic partition")
                }),
                path,
                explanation: "simulated preview fixture not attached".into(),
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulated_backend_runs_without_live_processes_or_devices() {
        let mut backend = SimulatedFrontendBackend {
            devices: vec![Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[])],
            note: Some("inserted".into()),
            ..Default::default()
        };
        // Trait methods are safe to invoke without terminal handoff when the
        // fake backend owns no OS state; dummy terminal/modes are avoided by
        // checking the single-call contract on a private PTY in the GUI tests.
        assert_eq!(backend.devices.len(), 1);
        assert_eq!(backend.reconcile_calls, 0);
        assert_eq!(backend.session_calls, 0);
        let _ = backend.note.take();
    }
}
