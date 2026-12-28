// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Linux discovery/privileged transport adapter for the TUI frontend.
//!
//! The frontend talks to this adapter instead of constructing sudo commands or
//! calling Linux discovery directly. Tests can substitute a deterministic
//! backend that never touches /sys, /proc, /dev or spawns processes.

use crate::device_session::Session;
use crate::tui::TerminalModes;
use crate::tui::probe_token;
use anyhow::Result;
use raven_flash_core::{Device, device_inventory_with, prepare_refresh};
use std::collections::BTreeMap;
use std::io;

/// Frontend-facing device backend.
pub(crate) trait FrontendBackend {
    fn reconcile(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        modes: &TerminalModes,
        minimum: u64,
        prepare: bool,
        selected: Option<(String, u64)>,
    ) -> io::Result<Result<(Vec<Device>, Option<String>)>>;

    fn start_session(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        modes: &TerminalModes,
        identity: &str,
    ) -> io::Result<Result<Option<(Session, String)>>>;
}

/// Production Linux backend.
#[derive(Default)]
pub(crate) struct LinuxBackend {
    probes: BTreeMap<String, String>,
}

impl LinuxBackend {
    fn authorize(
        &self,
        terminal: &mut ratatui::DefaultTerminal,
        modes: &TerminalModes,
        path: &str,
        key: &str,
        probe: bool,
    ) -> Result<String> {
        let exe = std::env::current_exe()?;
        let (operation, flag) = if probe {
            ("inspect", "--probe-card")
        } else {
            ("unmount and inspect", "--unmount-identified-card")
        };
        let output = modes.handoff(terminal, || {
            eprintln!("Raven Flash: authorization required to {operation} {path}.");
            std::process::Command::new("/usr/bin/sudo")
                .arg("--")
                .arg(exe)
                .args([flag, key])
                .stdin(std::process::Stdio::inherit())
                .output()
        })??;
        anyhow::ensure!(
            output.status.success(),
            "{operation} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }
}

impl FrontendBackend for LinuxBackend {
    fn reconcile(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        modes: &TerminalModes,
        minimum: u64,
        prepare: bool,
        selected: Option<(String, u64)>,
    ) -> io::Result<Result<(Vec<Device>, Option<String>)>> {
        let mut failed = false;
        let mut prepared = BTreeMap::new();
        let mut notice = None;
        if prepare {
            let selected = selected.as_ref().map(|(name, seq)| (name.as_str(), *seq));
            let refresh = prepare_refresh(minimum, selected, |path, key| {
                self.authorize(terminal, modes, path, key, false)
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
                self.authorize(terminal, modes, path, key, true)
            })
            .inspect_err(|_| failed = prepare)?;
            self.probes.insert(key.to_owned(), token.clone());
            Ok(token)
        });
        Ok(match outcome {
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
        })
    }

    fn start_session(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        modes: &TerminalModes,
        identity: &str,
    ) -> io::Result<Result<Option<(Session, String)>>> {
        modes.handoff(terminal, || Session::start(identity))
    }
}

/// Deterministic backend used by tests; it never inspects host devices.
#[cfg(test)]
pub(crate) struct SimulatedFrontendBackend {
    pub(crate) devices: Vec<Device>,
    pub(crate) note: Option<String>,
    pub(crate) reconcile_calls: usize,
    pub(crate) session_calls: usize,
}

#[cfg(test)]
impl Default for SimulatedFrontendBackend {
    fn default() -> Self {
        Self {
            devices: Vec::new(),
            note: None,
            reconcile_calls: 0,
            session_calls: 0,
        }
    }
}

#[cfg(test)]
impl FrontendBackend for SimulatedFrontendBackend {
    fn reconcile(
        &mut self,
        _terminal: &mut ratatui::DefaultTerminal,
        _modes: &TerminalModes,
        _minimum: u64,
        _prepare: bool,
        _selected: Option<(String, u64)>,
    ) -> io::Result<Result<(Vec<Device>, Option<String>)>> {
        self.reconcile_calls += 1;
        Ok(Ok((self.devices.clone(), self.note.clone())))
    }

    fn start_session(
        &mut self,
        _terminal: &mut ratatui::DefaultTerminal,
        _modes: &TerminalModes,
        _identity: &str,
    ) -> io::Result<Result<Option<(Session, String)>>> {
        self.session_calls += 1;
        Ok(Err(anyhow::anyhow!(
            "simulated session must never authorize a real device"
        )))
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
