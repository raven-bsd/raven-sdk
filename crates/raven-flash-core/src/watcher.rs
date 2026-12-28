// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Media event watching, coalescing and generation-tagged reconciliation.
//!
//! The watcher state machine is deterministic and driven by an injected
//! clock/event source. Blocking scans run only on the watcher worker, never in
//! a UI render callback.

use crate::media::{MediaEvent, MediaEventKind, MediaSnapshot};
use std::os::fd::RawFd;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default quiet period used to coalesce partition insertion bursts.
pub const DEFAULT_QUIET_MS: u64 = 250;
/// Default periodic reconciliation interval / polling fallback period.
pub const DEFAULT_RECONCILE_MS: u64 = 5_000;
/// Default bound of the worker-to-UI update queue.
pub const DEFAULT_QUEUE_CAPACITY: usize = 32;
/// Default maximum uninterrupted wait slice, bounding shutdown latency.
pub const DEFAULT_MAX_WAIT_MS: u64 = 100;

/// Injectable monotonic clock returning milliseconds.
pub trait WatchClock: Send + Sync {
    /// Current time in milliseconds.
    fn now_ms(&self) -> u64;
}

/// Real monotonic clock used by the production watcher worker.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl WatchClock for SystemClock {
    fn now_ms(&self) -> u64 {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        START
            .get_or_init(Instant::now)
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }
}

/// Wall-clock helper retained for deterministic tests and diagnostics.
pub fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().try_into().unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Result of one event-source poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventPoll {
    /// One or more events were collected.
    Events(Vec<MediaEvent>),
    /// No event arrived before the timeout.
    Timeout,
    /// The event source is unavailable; timed reconciliation takes over.
    Unavailable,
}

/// Injectable block/media event source.
pub trait MediaEventSource: Send {
    /// Poll for events, waiting at most `timeout_ms` and stopping promptly
    /// when `stop` becomes true.
    fn poll(&mut self, timeout_ms: u64, stop: &AtomicBool) -> EventPoll;
}

/// One generation-tagged scan request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanRequest {
    /// Generation assigned to the scan and its snapshots.
    pub generation: u64,
}

/// Update emitted by the watcher state machine or worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatcherUpdate {
    /// A fresh accepted inventory.
    Inventory {
        /// Generation of the inventory and snapshots.
        generation: u64,
        /// Presentable media snapshots.
        media: Vec<MediaSnapshot>,
    },
    /// A removal invalidated a path immediately.
    Removed {
        /// New generation after invalidation.
        generation: u64,
        /// Removed device path.
        path: String,
    },
    /// A non-fatal watcher notice.
    Notice {
        /// Current generation.
        generation: u64,
        /// Sanitised message.
        message: String,
    },
}

/// Deterministic watcher state machine.
#[derive(Clone, Debug)]
pub struct WatcherState {
    quiet_ms: u64,
    reconcile_ms: u64,
    generation: u64,
    inventory: Vec<MediaSnapshot>,
    in_flight: Option<ScanRequest>,
    dirty_since: Option<u64>,
    last_scan_started_ms: Option<u64>,
    source_available: bool,
    claimed: bool,
}

impl WatcherState {
    /// Create a new watcher state with quiet coalescing and reconcile periods.
    pub fn new(quiet_ms: u64, reconcile_ms: u64) -> Self {
        Self {
            quiet_ms,
            reconcile_ms: reconcile_ms.max(1),
            generation: 0,
            inventory: Vec::new(),
            in_flight: None,
            dirty_since: None,
            last_scan_started_ms: None,
            source_available: true,
            claimed: false,
        }
    }

    /// Latest accepted inventory.
    pub fn inventory(&self) -> &[MediaSnapshot] {
        &self.inventory
    }

    /// Latest generation, including invalidations.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// In-flight scan request, if any.
    pub fn in_flight(&self) -> Option<&ScanRequest> {
        self.in_flight.as_ref()
    }

    /// Whether events currently come from an available source.
    pub fn source_available(&self) -> bool {
        self.source_available
    }

    /// Pause or resume scanning while a destination is claimed.
    pub fn set_claimed(&mut self, claimed: bool) {
        self.claimed = claimed;
    }

    /// Whether scanning is paused for a claimed destination.
    pub fn is_claimed(&self) -> bool {
        self.claimed
    }

    /// Update event source availability (polling fallback still runs).
    pub fn set_source_available(&mut self, available: bool) {
        self.source_available = available;
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    /// Process one event at `now_ms`, returning immediate updates.
    pub fn event(&mut self, now_ms: u64, event: MediaEvent) -> Vec<WatcherUpdate> {
        match event.kind {
            MediaEventKind::Removed => {
                self.invalidate();
                let generation = self.generation;
                if let Some(path) = event.path.as_deref() {
                    self.inventory.retain(|item| item.path != path);
                    self.dirty_since = Some(now_ms);
                    return vec![WatcherUpdate::Removed {
                        generation,
                        path: path.to_owned(),
                    }];
                }
                self.dirty_since = Some(now_ms);
                Vec::new()
            }
            MediaEventKind::Inserted | MediaEventKind::Changed | MediaEventKind::Reordered => {
                self.invalidate();
                self.dirty_since = Some(now_ms);
                Vec::new()
            }
            MediaEventKind::LostEvents => {
                self.invalidate();
                self.dirty_since = Some(now_ms.saturating_sub(self.quiet_ms));
                Vec::new()
            }
            MediaEventKind::Error => {
                self.set_source_available(false);
                let generation = self.generation;
                vec![WatcherUpdate::Notice {
                    generation,
                    message: event
                        .detail
                        .unwrap_or_else(|| "media event source unavailable".into()),
                }]
            }
        }
    }

    /// Start at most one scan when a quiet deadline or reconciliation is due.
    pub fn tick(&mut self, now_ms: u64) -> Option<ScanRequest> {
        if self.in_flight.is_some() || self.claimed {
            return None;
        }
        if let Some(since) = self.dirty_since {
            if now_ms < since.saturating_add(self.quiet_ms) {
                return None;
            }
        } else {
            let due = match self.last_scan_started_ms {
                Some(last) => now_ms >= last.saturating_add(self.reconcile_ms),
                None => true,
            };
            if !due {
                return None;
            }
        }
        self.generation = self.generation.saturating_add(1);
        let request = ScanRequest {
            generation: self.generation,
        };
        self.in_flight = Some(request);
        self.dirty_since = None;
        self.last_scan_started_ms = Some(now_ms);
        Some(request)
    }

    /// Complete an in-flight scan, discarding stale or late results.
    pub fn scan_finished(
        &mut self,
        now_ms: u64,
        request: ScanRequest,
        result: Result<Vec<MediaSnapshot>, String>,
    ) -> Option<WatcherUpdate> {
        let _ = now_ms;
        if self.in_flight.as_ref() != Some(&request) {
            return None;
        }
        self.in_flight = None;
        if request.generation != self.generation {
            return None;
        }
        match result {
            Ok(mut media) => {
                for snapshot in &mut media {
                    snapshot.generation = request.generation;
                }
                self.inventory = media;
                Some(WatcherUpdate::Inventory {
                    generation: request.generation,
                    media: self.inventory.clone(),
                })
            }
            Err(message) => Some(WatcherUpdate::Notice {
                generation: self.generation,
                message,
            }),
        }
    }

    /// Next time the worker should wake, or `None` when waiting for events.
    pub fn next_deadline(&self, now_ms: u64) -> Option<u64> {
        if self.in_flight.is_some() || self.claimed {
            return None;
        }
        if let Some(since) = self.dirty_since {
            return Some(since.saturating_add(self.quiet_ms));
        }
        Some(match self.last_scan_started_ms {
            Some(last) => last.saturating_add(self.reconcile_ms),
            None => now_ms,
        })
    }
}

/// Configuration for the background media watcher worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatcherConfig {
    /// Quiet period in milliseconds for coalescing event bursts.
    pub quiet_ms: u64,
    /// Periodic reconciliation / polling fallback interval in milliseconds.
    pub reconcile_ms: u64,
    /// Maximum number of queued UI updates.
    pub queue_capacity: usize,
    /// Maximum wait slice for bounded shutdown latency.
    pub max_wait_ms: u64,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            quiet_ms: DEFAULT_QUIET_MS,
            reconcile_ms: DEFAULT_RECONCILE_MS,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            max_wait_ms: DEFAULT_MAX_WAIT_MS,
        }
    }
}

/// Background media watcher with a bounded update queue and joined shutdown.
pub struct MediaWatcher {
    stop: Arc<AtomicBool>,
    claimed: Arc<Mutex<bool>>,
    handle: Option<JoinHandle<()>>,
}

impl MediaWatcher {
    /// Start the watcher worker on a background thread.
    ///
    /// `scan` runs only on the worker thread. At most one scan is ever active.
    /// Updates are delivered through a bounded queue; excess updates are
    /// dropped rather than blocking the worker or UI.
    pub fn spawn<C, E, S>(
        clock: C,
        mut source: E,
        mut scan: S,
        config: WatcherConfig,
    ) -> (Self, Receiver<WatcherUpdate>)
    where
        C: WatchClock + 'static,
        E: MediaEventSource + 'static,
        S: FnMut() -> Vec<MediaSnapshot> + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let claimed = Arc::new(Mutex::new(false));
        let (sender, receiver) = sync_channel(config.queue_capacity.max(1));
        let thread_stop = stop.clone();
        let thread_claimed = claimed.clone();
        let handle = std::thread::Builder::new()
            .name("raven-media-watcher".into())
            .spawn(move || {
                watcher_loop(
                    &config,
                    &clock,
                    &mut source,
                    &mut scan,
                    &thread_stop,
                    &thread_claimed,
                    sender,
                );
            })
            .expect("spawn media watcher thread");
        (
            Self {
                stop,
                claimed,
                handle: Some(handle),
            },
            receiver,
        )
    }

    /// Pause or resume scans while a destination is claimed.
    pub fn set_claimed(&self, claimed: bool) {
        if let Ok(mut guard) = self.claimed.lock() {
            *guard = claimed;
        }
    }

    /// Stop the worker and wait for it to exit. Bounded by one wait slice and
    /// the current scan duration.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }

    /// Whether the worker thread has not yet been stopped/joined.
    pub fn is_running(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }
}

impl Drop for MediaWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wait_interruptible(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::park_timeout(deadline - now);
    }
}

fn watcher_loop<C, E, S>(
    config: &WatcherConfig,
    clock: &C,
    source: &mut E,
    scan: &mut S,
    stop: &AtomicBool,
    claimed: &Mutex<bool>,
    sender: SyncSender<WatcherUpdate>,
) where
    C: WatchClock,
    E: MediaEventSource,
    S: FnMut() -> Vec<MediaSnapshot>,
{
    let mut state = WatcherState::new(config.quiet_ms, config.reconcile_ms);
    let max_wait = config.max_wait_ms.max(1);
    while !stop.load(Ordering::SeqCst) {
        state.set_claimed(claimed.lock().map(|guard| *guard).unwrap_or(false));
        let now = clock.now_ms();
        let wait_ms = state
            .next_deadline(now)
            .map(|deadline| deadline.saturating_sub(now))
            .unwrap_or(config.reconcile_ms)
            .min(max_wait);
        let started = Instant::now();
        let poll = source.poll(wait_ms, stop);
        match poll {
            EventPoll::Events(events) => {
                state.set_source_available(true);
                let now = clock.now_ms();
                for event in events {
                    for update in state.event(now, event) {
                        let _ = sender.try_send(update);
                    }
                }
            }
            EventPoll::Timeout => {}
            EventPoll::Unavailable => {
                state.set_source_available(false);
                let elapsed = started.elapsed();
                let waited = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                if waited < wait_ms {
                    wait_interruptible(stop, Duration::from_millis(wait_ms - waited));
                }
            }
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let now = clock.now_ms();
        if let Some(request) = state.tick(now) {
            let media = scan();
            let finished = clock.now_ms();
            if let Some(update) = state.scan_finished(finished, request, Ok(media)) {
                let _ = sender.try_send(update);
            }
        }
    }
}

/// Linux block-topology event source backed by inotify on `/sys/class/block`.
///
/// When inotify is unavailable or loses events, the watcher falls back to
/// quiet timed reconciliation. The source never opens a block device.
pub struct LinuxBlockSource {
    fd: Option<RawFd>,
    unavailable: Option<String>,
}

impl LinuxBlockSource {
    /// Create a Linux block-topology event source.
    pub fn new() -> Self {
        // SAFETY: inotify_init1 takes flags and returns a new descriptor or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Self {
                fd: None,
                unavailable: Some(format!(
                    "inotify unavailable: {}",
                    std::io::Error::last_os_error()
                )),
            };
        }
        let path = b"/sys/class/block\0";
        // SAFETY: fd is live and path is a NUL-terminated static byte string.
        let watch = unsafe {
            libc::inotify_add_watch(
                fd,
                path.as_ptr().cast::<libc::c_char>(),
                libc::IN_CREATE
                    | libc::IN_DELETE
                    | libc::IN_MOVED_FROM
                    | libc::IN_MOVED_TO
                    | libc::IN_ATTRIB
                    | libc::IN_Q_OVERFLOW,
            )
        };
        if watch < 0 {
            let reason = format!(
                "cannot watch block topology: {}",
                std::io::Error::last_os_error()
            );
            // SAFETY: fd is a live descriptor created above and is closed once.
            unsafe {
                libc::close(fd);
            }
            return Self {
                fd: None,
                unavailable: Some(reason),
            };
        }
        Self {
            fd: Some(fd),
            unavailable: None,
        }
    }

    /// Why the source is unavailable, if inotify could not be initialized.
    pub fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }
}

impl Default for LinuxBlockSource {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LinuxBlockSource {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            // SAFETY: fd is a live inotify descriptor owned by this source.
            unsafe {
                libc::close(fd);
            }
        }
    }
}

impl MediaEventSource for LinuxBlockSource {
    fn poll(&mut self, timeout_ms: u64, stop: &AtomicBool) -> EventPoll {
        let Some(fd) = self.fd else {
            wait_interruptible(stop, Duration::from_millis(timeout_ms));
            return EventPoll::Unavailable;
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if stop.load(Ordering::SeqCst) {
                return EventPoll::Timeout;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let slice = timeout_ms
                .min(100)
                .min(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
            let mut pollfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pollfd points to one initialized poll structure.
            let ready = unsafe { libc::poll(&mut pollfd, 1, slice as i32) };
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return EventPoll::Unavailable;
            }
            if ready == 0 {
                if Instant::now() >= deadline {
                    return EventPoll::Timeout;
                }
                continue;
            }
            if pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return EventPoll::Unavailable;
            }
            let mut buffer = [0u8; 8192];
            // SAFETY: buffer is writable for its full length and fd is live.
            let read =
                unsafe { libc::read(fd, buffer.as_mut_ptr().cast::<libc::c_void>(), buffer.len()) };
            if read < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    if Instant::now() >= deadline {
                        return EventPoll::Timeout;
                    }
                    continue;
                }
                return EventPoll::Unavailable;
            }
            if read == 0 {
                return EventPoll::Timeout;
            }
            let bytes = usize::try_from(read).unwrap_or(0);
            let mut offset = 0usize;
            let mut overflow = false;
            while offset + std::mem::size_of::<libc::inotify_event>() <= bytes {
                // SAFETY: bounds were checked above and unaligned read is valid.
                let event = unsafe {
                    std::ptr::read_unaligned(
                        buffer.as_ptr().add(offset).cast::<libc::inotify_event>(),
                    )
                };
                if event.mask & libc::IN_Q_OVERFLOW != 0 {
                    overflow = true;
                }
                let length = std::mem::size_of::<libc::inotify_event>() + event.len as usize;
                if length == 0 {
                    break;
                }
                offset += length;
            }
            if overflow {
                return EventPoll::Events(vec![MediaEvent::lost_events()]);
            }
            return EventPoll::Events(vec![MediaEvent {
                kind: MediaEventKind::Changed,
                path: None,
                detail: Some("block topology event".into()),
            }]);
        }
    }
}

#[cfg(test)]
#[path = "watcher_ut.rs"]
mod tests;
