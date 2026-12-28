// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors
// Migrated from RavenBSD tools/raven-flash.

//! Sequential write, flush and full read-back verification with progress.

use anyhow::{Context, Result, ensure};
use std::io::{Read, Seek, Write};
use std::time::{Duration, Instant};

const WRITE_CHUNK_BYTES: usize = 1024 * 1024;
const DEFAULT_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// Transfer phase reported to progress observers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferPhase {
    /// Writing image bytes to the destination.
    ///
    /// During `Writing`, `done` counts bytes covered by a successful batch
    /// synchronisation, never merely bytes accepted by the kernel.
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

/// Chunk and batch sizing used by a transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferPolicy {
    /// Size of each sequential write or read-back chunk.
    pub chunk_bytes: usize,
    /// Maximum bytes submitted before a batch synchronisation.
    pub batch_bytes: usize,
}

impl Default for TransferPolicy {
    fn default() -> Self {
        Self {
            chunk_bytes: WRITE_CHUNK_BYTES,
            batch_bytes: DEFAULT_BATCH_BYTES,
        }
    }
}

impl TransferPolicy {
    /// Construct a policy with explicit chunk and batch sizes.
    pub const fn new(chunk_bytes: usize, batch_bytes: usize) -> Self {
        Self {
            chunk_bytes,
            batch_bytes,
        }
    }

    /// Construct a policy with the default chunk size and a custom batch size.
    pub const fn with_batch_bytes(batch_bytes: usize) -> Self {
        Self {
            chunk_bytes: WRITE_CHUNK_BYTES,
            batch_bytes,
        }
    }
}

/// Write and verify with a progress callback and the default batch policy.
pub fn transfer_with_progress<D: Read + Write + Seek>(
    disk: &mut D,
    bytes: &[u8],
    capacity: u64,
    check: impl Fn(&D) -> Result<()>,
    batch_sync: impl Fn(&mut D) -> Result<()>,
    sync: impl Fn(&mut D) -> Result<()>,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<()> {
    transfer_with_progress_and_policy(
        disk,
        bytes,
        capacity,
        check,
        batch_sync,
        sync,
        TransferPolicy::default(),
        progress,
    )
}

/// Write and verify with a progress callback and an explicit batch policy.
///
/// `batch_sync` makes submitted data durable and is called only once per
/// bounded batch, including the final partial batch. `sync` keeps the existing
/// final media cache flush and invalidation semantics after all batches.
/// `Writing.done` advances only after `batch_sync` succeeds.
#[allow(clippy::too_many_arguments)]
pub fn transfer_with_progress_and_policy<D: Read + Write + Seek>(
    disk: &mut D,
    bytes: &[u8],
    capacity: u64,
    check: impl Fn(&D) -> Result<()>,
    batch_sync: impl Fn(&mut D) -> Result<()>,
    sync: impl Fn(&mut D) -> Result<()>,
    policy: TransferPolicy,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<()> {
    transfer_with_progress_clocked(
        disk,
        bytes,
        capacity,
        check,
        batch_sync,
        sync,
        policy,
        progress,
        Instant::now,
    )
}

#[allow(clippy::too_many_arguments)]
fn transfer_with_progress_clocked<D: Read + Write + Seek, C: FnMut() -> Instant>(
    disk: &mut D,
    bytes: &[u8],
    capacity: u64,
    check: impl Fn(&D) -> Result<()>,
    batch_sync: impl Fn(&mut D) -> Result<()>,
    sync: impl Fn(&mut D) -> Result<()>,
    policy: TransferPolicy,
    progress: &mut dyn FnMut(TransferProgress),
    mut now: C,
) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= capacity,
        "insufficient destination capacity"
    );
    ensure!(
        policy.chunk_bytes > 0 && policy.batch_bytes > 0,
        "invalid transfer policy"
    );
    let total = bytes.len() as u64;
    let mut buffer = vec![0; policy.chunk_bytes];
    progress(TransferProgress {
        phase: TransferPhase::Writing,
        done: 0,
        total,
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });

    let start = now();
    disk.rewind()?;
    let mut offset = 0usize;
    let mut batch = 0usize;
    let mut synced = 0u64;
    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        let chunk_len = remaining.min(policy.chunk_bytes);
        if batch > 0 && batch + chunk_len > policy.batch_bytes {
            finish_batch(
                disk,
                &mut batch,
                &mut synced,
                total,
                start,
                &mut now,
                &batch_sync,
                &check,
                progress,
            )?;
        }
        check(disk)?;
        let chunk = &bytes[offset..offset + chunk_len];
        ensure!(
            disk.write(chunk).context("write failed")? == chunk.len(),
            "short write at offset {offset}"
        );
        offset += chunk_len;
        batch += chunk_len;
        if batch >= policy.batch_bytes || offset == bytes.len() {
            finish_batch(
                disk,
                &mut batch,
                &mut synced,
                total,
                start,
                &mut now,
                &batch_sync,
                &check,
                progress,
            )?;
        }
    }
    check(disk)?;

    progress(TransferProgress {
        phase: TransferPhase::Flushing,
        done: 0,
        total,
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });
    disk.flush()?;
    sync(disk).context("media flush failed")?;
    progress(TransferProgress {
        phase: TransferPhase::Flushing,
        done: total,
        total,
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });

    progress(TransferProgress {
        phase: TransferPhase::ReadingBack,
        done: 0,
        total,
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });
    let read_start = now();
    let mut last = read_start;
    let mut done = 0usize;
    disk.rewind()?;
    for chunk in bytes.chunks(policy.chunk_bytes) {
        check(disk)?;
        let part = &mut buffer[..chunk.len()];
        disk.read_exact(part).context("read-back failed")?;
        ensure!(part == chunk, "read-back mismatch at offset {done}");
        done += chunk.len();
        let sampled = now();
        if sampled.saturating_duration_since(last) >= Duration::from_millis(200)
            || done == bytes.len()
        {
            let speed = done as f64
                / sampled
                    .saturating_duration_since(read_start)
                    .as_secs_f64()
                    .max(0.001);
            progress(TransferProgress {
                phase: TransferPhase::ReadingBack,
                done: done as u64,
                total,
                bytes_per_second: speed,
                eta_seconds: (bytes.len() - done) as f64 / speed.max(0.001),
            });
            last = sampled;
        }
    }
    check(disk)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_batch<D: Read + Write + Seek, C: FnMut() -> Instant>(
    disk: &mut D,
    batch: &mut usize,
    synced: &mut u64,
    total: u64,
    start: Instant,
    now: &mut C,
    batch_sync: &impl Fn(&mut D) -> Result<()>,
    check: &impl Fn(&D) -> Result<()>,
    progress: &mut dyn FnMut(TransferProgress),
) -> Result<()> {
    batch_sync(disk).context("batch sync failed")?;
    check(disk)?;
    *synced += *batch as u64;
    *batch = 0;
    let elapsed = now()
        .saturating_duration_since(start)
        .as_secs_f64()
        .max(0.001);
    let speed = *synced as f64 / elapsed;
    progress(TransferProgress {
        phase: TransferPhase::Writing,
        done: *synced,
        total,
        bytes_per_second: speed,
        eta_seconds: (total - *synced) as f64 / speed.max(0.001),
    });
    Ok(())
}

/// Write and verify without a progress observer.
#[allow(dead_code)]
pub fn transfer<D: Read + Write + Seek>(
    disk: &mut D,
    bytes: &[u8],
    capacity: u64,
    check: impl Fn(&D) -> Result<()>,
    batch_sync: impl Fn(&mut D) -> Result<()>,
    sync: impl Fn(&mut D) -> Result<()>,
) -> Result<()> {
    transfer_with_progress(disk, bytes, capacity, check, batch_sync, sync, &mut |_| {})
}

#[cfg(test)]
#[path = "transfer_ut.rs"]
mod tests;
