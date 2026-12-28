// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors
// Migrated from RavenBSD tools/raven-flash.

//! Sequential write, flush and full read-back verification with progress.

use anyhow::{Context, Result, ensure};
use std::io::{Read, Seek, Write};
use std::time::{Duration, Instant};

/// Transfer phase reported to progress observers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferPhase {
    /// Writing image bytes to the destination.
    Writing,
    /// Flushing media caches.
    Flushing,
    /// Reading every byte back and comparing.
    ReadingBack,
}

impl TransferPhase {
    /// Human-readable phase label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Writing => "Writing",
            Self::Flushing => "Flushing",
            Self::ReadingBack => "Verifying read-back",
        }
    }
}

/// Progress sample for one transfer phase.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransferProgress {
    /// Current phase.
    pub phase: TransferPhase,
    /// Bytes completed in this phase.
    pub done: u64,
    /// Total image bytes.
    pub total: u64,
    /// Throughput in bytes per second.
    pub bytes_per_second: f64,
    /// Estimated seconds remaining.
    pub eta_seconds: f64,
}

/// Write and verify with a progress callback.
pub fn transfer_with_progress<D: Read + Write + Seek>(
    disk: &mut D,
    bytes: &[u8],
    capacity: u64,
    check: impl Fn(&D) -> Result<()>,
    sync: impl Fn(&mut D) -> Result<()>,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= capacity,
        "insufficient destination capacity"
    );
    let mut buffer = vec![0; 1024 * 1024];
    progress(TransferProgress {
        phase: TransferPhase::Writing,
        done: 0,
        total: bytes.len() as u64,
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });
    for reading in [false, true] {
        let phase = if reading {
            TransferPhase::ReadingBack
        } else {
            TransferPhase::Writing
        };
        let start = Instant::now();
        let mut last = start;
        let mut done = 0usize;
        disk.rewind()?;
        for chunk in bytes.chunks(buffer.len()) {
            check(disk)?;
            if reading {
                let part = &mut buffer[..chunk.len()];
                disk.read_exact(part).context("read-back failed")?;
                ensure!(part == chunk, "read-back mismatch at offset {done}");
            } else {
                ensure!(
                    disk.write(chunk).context("write failed")? == chunk.len(),
                    "short write at offset {done}"
                );
            }
            done += chunk.len();
            if last.elapsed() >= Duration::from_millis(200) || done == bytes.len() {
                let speed = done as f64 / start.elapsed().as_secs_f64().max(0.001);
                progress(TransferProgress {
                    phase,
                    done: done as u64,
                    total: bytes.len() as u64,
                    bytes_per_second: speed,
                    eta_seconds: (bytes.len() - done) as f64 / speed.max(0.001),
                });
                last = Instant::now();
            }
        }
        check(disk)?;
        if !reading {
            progress(TransferProgress {
                phase: TransferPhase::Flushing,
                done: 0,
                total: bytes.len() as u64,
                bytes_per_second: 0.0,
                eta_seconds: 0.0,
            });
            disk.flush()?;
            sync(disk).context("media flush failed")?;
            progress(TransferProgress {
                phase: TransferPhase::Flushing,
                done: bytes.len() as u64,
                total: bytes.len() as u64,
                bytes_per_second: 0.0,
                eta_seconds: 0.0,
            });
        }
    }
    Ok(())
}

/// Write and verify without a progress observer.
#[allow(dead_code)]
pub fn transfer<D: Read + Write + Seek>(
    disk: &mut D,
    bytes: &[u8],
    capacity: u64,
    check: impl Fn(&D) -> Result<()>,
    sync: impl Fn(&mut D) -> Result<()>,
) -> Result<()> {
    transfer_with_progress(disk, bytes, capacity, check, sync, &mut |_| {})
}

#[cfg(test)]
#[path = "transfer_ut.rs"]
mod tests;
