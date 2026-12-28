// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use crate::media::{MediaEvent, MediaKind, MediaSnapshot};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

fn snapshot(name: &str, serial: &str, seq: u64) -> MediaSnapshot {
    let mut snapshot = MediaSnapshot::synthetic(
        name,
        "Synthetic",
        "Card reader",
        16 << 30,
        MediaKind::UsbCardReader,
    );
    snapshot.identity.serial = Some(serial.into());
    snapshot.identity.disk_sequence = Some(seq);
    snapshot
}

fn prime(state: &mut WatcherState, inventory: Vec<MediaSnapshot>) {
    let request = state.tick(0).expect("initial scan is due");
    state
        .scan_finished(0, request, Ok(inventory))
        .expect("initial inventory accepted");
}

#[test]
fn burst_insertion_is_coalesced_into_one_scan() {
    let mut state = WatcherState::new(50, 5_000);
    prime(&mut state, Vec::new());

    for (at, event) in [
        (100, MediaEvent::inserted("/dev/sdc")),
        (105, MediaEvent::inserted("/dev/sdd")),
        (110, MediaEvent::changed("/dev/sdc")),
    ] {
        assert!(state.event(at, event).is_empty());
        assert!(state.in_flight().is_none());
    }
    assert_eq!(state.next_deadline(110), Some(160));
    assert!(state.tick(159).is_none());
    let request = state.tick(160).expect("quiet deadline starts one scan");
    assert!(state.tick(160).is_none(), "no nested scan while in flight");
    let update = state
        .scan_finished(
            170,
            request,
            Ok(vec![snapshot("sdc", "A", 1), snapshot("sdd", "B", 1)]),
        )
        .expect("fresh scan accepted");
    match update {
        WatcherUpdate::Inventory { generation, media } => {
            assert_eq!(generation, request.generation);
            assert_eq!(media.len(), 2);
            assert!(media.iter().all(|item| item.generation == generation));
        }
        other => panic!("unexpected update: {other:?}"),
    }
    assert_eq!(state.inventory().len(), 2);
}

#[test]
fn lost_events_and_polling_fallback_reconcile_quietly() {
    let mut state = WatcherState::new(50, 5_000);
    prime(&mut state, Vec::new());

    state.event(200, MediaEvent::lost_events());
    let request = state
        .tick(200)
        .expect("lost event must trigger prompt reconciliation");
    state
        .scan_finished(200, request, Ok(vec![snapshot("sdc", "A", 1)]))
        .unwrap();
    assert_eq!(state.inventory().len(), 1);

    state.set_source_available(false);
    assert!(state.tick(5_199).is_none());
    let periodic = state.tick(5_200).expect("polling fallback is due");
    assert_eq!(periodic.generation, request.generation + 1);
    assert!(state.tick(5_200).is_none());
}

#[test]
fn fast_unplug_replug_invalidates_and_discards_slow_stale_scan() {
    let mut state = WatcherState::new(50, 5_000);
    let old = snapshot("sdc", "OLD", 1);
    prime(&mut state, vec![old.clone()]);

    state.event(100, MediaEvent::changed("/dev/sdc"));
    let stale = state.tick(150).expect("changed event starts scan");
    let stale_generation = stale.generation;

    let removal = state.event(160, MediaEvent::removed("/dev/sdc"));
    assert_eq!(removal.len(), 1);
    match &removal[0] {
        WatcherUpdate::Removed { generation, path } => {
            assert_eq!(path, "/dev/sdc");
            assert!(*generation > stale_generation);
        }
        other => panic!("unexpected removal update: {other:?}"),
    }
    assert!(state.inventory().is_empty(), "removal is immediate");

    state.event(170, MediaEvent::inserted("/dev/sdc"));
    assert!(
        state.tick(180).is_none(),
        "slow scan still in flight and quiet period pending"
    );
    assert!(
        state.scan_finished(190, stale, Ok(vec![old])).is_none(),
        "late result from the old generation is discarded"
    );
    assert!(state.inventory().is_empty());

    assert!(state.tick(219).is_none());
    let fresh = state
        .tick(220)
        .expect("replacement scan starts after quiet");
    let replacement = snapshot("sdc", "NEW", 2);
    state
        .scan_finished(230, fresh, Ok(vec![replacement.clone()]))
        .unwrap();
    assert_eq!(state.inventory(), &[replacement]);
}

#[test]
fn claimed_destination_pauses_scans_and_resumes_with_pending_work() {
    let mut state = WatcherState::new(25, 5_000);
    prime(&mut state, Vec::new());
    state.set_claimed(true);
    state.event(100, MediaEvent::inserted("/dev/sdc"));
    assert!(state.tick(200).is_none());
    assert_eq!(state.next_deadline(200), None);
    state.set_claimed(false);
    let request = state.tick(200).expect("pending work resumes after release");
    state
        .scan_finished(205, request, Ok(vec![snapshot("sdc", "A", 1)]))
        .unwrap();
    assert_eq!(state.inventory().len(), 1);
}

struct CountingSource {
    polls: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
}

impl MediaEventSource for CountingSource {
    fn poll(&mut self, timeout_ms: u64, stop: &AtomicBool) -> EventPoll {
        self.polls.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.min(20));
        while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        EventPoll::Timeout
    }
}

impl Drop for CountingSource {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn worker_scans_off_thread_stops_cleanly_and_does_not_busy_loop() {
    let polls = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let scans = Arc::new(AtomicUsize::new(0));
    let source = CountingSource {
        polls: polls.clone(),
        drops: drops.clone(),
    };
    let scan_counter = scans.clone();
    let config = WatcherConfig {
        quiet_ms: 10,
        reconcile_ms: 10_000,
        queue_capacity: 1,
        max_wait_ms: 20,
    };
    let (mut watcher, receiver) = MediaWatcher::spawn(
        SystemClock,
        source,
        move || {
            scan_counter.fetch_add(1, Ordering::SeqCst);
            vec![snapshot("sdc", "A", 1)]
        },
        config,
    );
    let update = receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("worker produces initial inventory");
    assert!(matches!(update, WatcherUpdate::Inventory { .. }));
    assert!(watcher.is_running());
    let started = Instant::now();
    watcher.stop();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(!watcher.is_running());
    assert_eq!(drops.load(Ordering::SeqCst), 1, "worker and source exited");
    assert!(scans.load(Ordering::SeqCst) >= 1);
    assert!(polls.load(Ordering::SeqCst) < 100, "no polling busy loop");
    assert!(matches!(
        receiver.recv_timeout(Duration::from_millis(10)),
        Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout)
    ));
}
