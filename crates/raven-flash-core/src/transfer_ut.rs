// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use anyhow::{Result, bail};
use std::cell::{Cell, RefCell};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
const TAIL: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncKind {
    Batch,
    Final,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Check,
    Write { offset: usize, len: usize },
    Sync { kind: SyncKind, ok: bool },
    Flush,
    Rewind { to: usize },
    Read { offset: usize, len: usize },
}

struct DiskState {
    data: Vec<u8>,
    pos: usize,
    accepted_bytes: u64,
    synchronised_bytes: u64,
    pending_bytes: u64,
    read_back_bytes: u64,
    ops: Vec<Op>,
    check_calls: usize,
    batch_sync_attempts: usize,
    final_sync_attempts: usize,
    removed: bool,
    fail_check_at: Option<usize>,
    fail_batch_sync_at: Option<usize>,
    fail_final_sync: bool,
    remove_after_accepted: Option<u64>,
    short_write_limit: Option<usize>,
    corrupt_read_at: Option<usize>,
}

/// Deterministic in-memory disk with separate accepted, synchronised and
/// read-back counters. Time advances only through explicit simulated delays;
/// no test sleeps.
struct MemDisk {
    state: Rc<RefCell<DiskState>>,
    clock: Rc<Cell<Duration>>,
    write_delay: Duration,
    sync_delay: Duration,
    read_delay: Duration,
}

impl MemDisk {
    fn new(capacity: usize, fill: u8) -> Self {
        Self {
            state: Rc::new(RefCell::new(DiskState {
                data: vec![fill; capacity],
                pos: 0,
                accepted_bytes: 0,
                synchronised_bytes: 0,
                pending_bytes: 0,
                read_back_bytes: 0,
                ops: Vec::new(),
                check_calls: 0,
                batch_sync_attempts: 0,
                final_sync_attempts: 0,
                removed: false,
                fail_check_at: None,
                fail_batch_sync_at: None,
                fail_final_sync: false,
                remove_after_accepted: None,
                short_write_limit: None,
                corrupt_read_at: None,
            })),
            clock: Rc::new(Cell::new(Duration::ZERO)),
            write_delay: Duration::ZERO,
            sync_delay: Duration::ZERO,
            read_delay: Duration::ZERO,
        }
    }

    fn with_delays(mut self, write: Duration, sync: Duration, read: Duration) -> Self {
        self.write_delay = write;
        self.sync_delay = sync;
        self.read_delay = read;
        self
    }

    fn with_failed_check(self, attempt: usize) -> Self {
        self.state.borrow_mut().fail_check_at = Some(attempt);
        self
    }

    fn with_failed_batch_sync(self, attempt: usize) -> Self {
        self.state.borrow_mut().fail_batch_sync_at = Some(attempt);
        self
    }

    fn with_failed_final_sync(self) -> Self {
        self.state.borrow_mut().fail_final_sync = true;
        self
    }

    fn with_removal_after(self, accepted_bytes: u64) -> Self {
        self.state.borrow_mut().remove_after_accepted = Some(accepted_bytes);
        self
    }

    fn with_short_writes(self, limit: usize) -> Self {
        self.state.borrow_mut().short_write_limit = Some(limit);
        self
    }

    fn with_read_mismatch(self, offset: usize) -> Self {
        self.state.borrow_mut().corrupt_read_at = Some(offset);
        self
    }

    fn state(&self) -> Rc<RefCell<DiskState>> {
        Rc::clone(&self.state)
    }

    fn clock(&self) -> Rc<Cell<Duration>> {
        Rc::clone(&self.clock)
    }

    fn advance(&self, delay: Duration) {
        self.clock.set(self.clock.get() + delay);
    }

    fn check(&self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        state.check_calls += 1;
        state.ops.push(Op::Check);
        if state.removed {
            bail!("card removed");
        }
        if state.fail_check_at == Some(state.check_calls) {
            bail!("injected check failure");
        }
        Ok(())
    }

    fn batch_sync(&mut self) -> Result<()> {
        let (ok, delay) = {
            let mut state = self.state.borrow_mut();
            state.batch_sync_attempts += 1;
            let ok = state.fail_batch_sync_at != Some(state.batch_sync_attempts);
            state.ops.push(Op::Sync {
                kind: SyncKind::Batch,
                ok,
            });
            if ok {
                state.synchronised_bytes += state.pending_bytes;
                state.pending_bytes = 0;
            }
            (ok, self.sync_delay)
        };
        self.advance(delay);
        if ok {
            Ok(())
        } else {
            bail!("injected batch sync failure")
        }
    }

    fn final_sync(&mut self) -> Result<()> {
        let (ok, delay) = {
            let mut state = self.state.borrow_mut();
            state.final_sync_attempts += 1;
            let ok = !state.fail_final_sync;
            state.ops.push(Op::Sync {
                kind: SyncKind::Final,
                ok,
            });
            if ok {
                state.synchronised_bytes += state.pending_bytes;
                state.pending_bytes = 0;
            }
            (ok, self.sync_delay)
        };
        self.advance(delay);
        if ok {
            Ok(())
        } else {
            bail!("injected final sync failure")
        }
    }
}

fn seek_from(base: usize, delta: i64) -> io::Result<usize> {
    let base = i64::try_from(base)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "position overflow"))?;
    let next = base
        .checked_add(delta)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?;
    usize::try_from(next)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "negative seek position"))
}

impl Write for MemDisk {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let accepted = {
            let mut state = self.state.borrow_mut();
            let limit = state.short_write_limit.unwrap_or(buf.len());
            let accepted = buf.len().min(limit);
            let offset = state.pos;
            if offset
                .checked_add(accepted)
                .is_none_or(|end| end > state.data.len())
            {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "fixture capacity exceeded",
                ));
            }
            state.data[offset..offset + accepted].copy_from_slice(&buf[..accepted]);
            state.pos += accepted;
            state.accepted_bytes += accepted as u64;
            state.pending_bytes += accepted as u64;
            state.ops.push(Op::Write {
                offset,
                len: accepted,
            });
            let remove_after = state.remove_after_accepted;
            if remove_after.is_some_and(|limit| state.accepted_bytes >= limit) {
                state.removed = true;
            }
            accepted
        };
        self.advance(self.write_delay);
        Ok(accepted)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.state.borrow_mut().ops.push(Op::Flush);
        Ok(())
    }
}

impl Read for MemDisk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = {
            let mut state = self.state.borrow_mut();
            let offset = state.pos;
            let len = buf.len().min(state.data.len().saturating_sub(offset));
            if len > 0 {
                buf[..len].copy_from_slice(&state.data[offset..offset + len]);
                if let Some(corrupt) = state.corrupt_read_at
                    && corrupt >= offset
                    && corrupt < offset + len
                {
                    buf[corrupt - offset] ^= 0xFF;
                }
                state.pos += len;
                state.read_back_bytes += len as u64;
            }
            state.ops.push(Op::Read { offset, len });
            len
        };
        self.advance(self.read_delay);
        Ok(read)
    }
}

impl Seek for MemDisk {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let mut state = self.state.borrow_mut();
        let next = match pos {
            SeekFrom::Start(offset) => usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?,
            SeekFrom::Current(delta) => seek_from(state.pos, delta)?,
            SeekFrom::End(delta) => seek_from(state.data.len(), delta)?,
        };
        state.pos = next;
        state.ops.push(Op::Rewind { to: next });
        Ok(next as u64)
    }
}

#[derive(Clone, Copy, Debug)]
struct Observed {
    progress: TransferProgress,
    synchronised_bytes: u64,
    accepted_bytes: u64,
    read_back_bytes: u64,
}

fn run_with_policy(
    disk: &mut MemDisk,
    image: &[u8],
    capacity: u64,
    policy: TransferPolicy,
) -> (Result<()>, Vec<Observed>) {
    let state = disk.state();
    let clock = disk.clock();
    let base = Instant::now();
    let mut observed = Vec::new();
    let result = transfer_with_progress_clocked(
        disk,
        image,
        capacity,
        |d| d.check(),
        |d| d.batch_sync(),
        |d| d.final_sync(),
        policy,
        &mut |progress| {
            let state = state.borrow();
            observed.push(Observed {
                progress,
                synchronised_bytes: state.synchronised_bytes,
                accepted_bytes: state.accepted_bytes,
                read_back_bytes: state.read_back_bytes,
            });
        },
        move || base + clock.get(),
    );
    (result, observed)
}

fn writing_done(observed: &[Observed]) -> Vec<u64> {
    observed
        .iter()
        .filter(|sample| sample.progress.phase == TransferPhase::Writing)
        .map(|sample| sample.progress.done)
        .collect()
}

#[test]
fn complete_copy_preserves_tail_and_detects_capacity_or_removal() {
    let mut disk = tempfile::tempfile().unwrap();
    disk.write_all(&[7; 8192]).unwrap();
    disk.rewind().unwrap();
    let image = vec![42; 4096];
    assert!(transfer(&mut disk, &image, 4095, |_| Ok(()), |_| Ok(()), |_| Ok(())).is_err());
    assert!(
        transfer(
            &mut disk,
            &image,
            8192,
            |_| bail!("removed"),
            |_| Ok(()),
            |_| Ok(())
        )
        .is_err()
    );
    transfer(
        &mut disk,
        &image,
        8192,
        |_| Ok(()),
        |d| Ok(d.sync_data()?),
        |d| Ok(d.sync_all()?),
    )
    .unwrap();
    disk.rewind().unwrap();
    let mut bytes = vec![];
    disk.read_to_end(&mut bytes).unwrap();
    assert_eq!(&bytes[..4096], image);
    assert_eq!(&bytes[4096..], &[7; 4096]);
}

#[test]
fn flush_failure_and_readback_mismatch_are_fatal() {
    let mut d = Cursor::new(vec![0; 4096]);
    assert!(
        transfer(
            &mut d,
            &[1; 4096],
            4096,
            |_| Ok(()),
            |_| Ok(()),
            |_| bail!("flush")
        )
        .is_err()
    );
    assert!(
        transfer(
            &mut d,
            &[1; 4096],
            4096,
            |_| Ok(()),
            |_| Ok(()),
            |d| {
                d.get_mut()[512] ^= 1;
                Ok(())
            }
        )
        .is_err()
    );
}

#[test]
fn short_or_interrupted_write_aborts() {
    struct Fault(Cursor<Vec<u8>>);
    impl Write for Fault {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.0.position() > 0 {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            self.0.write(&b[..b.len() / 2])
        }
        fn flush(&mut self) -> std::io::Result<()> {
            panic!("must abort")
        }
    }
    impl Read for Fault {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("must abort")
        }
    }
    impl Seek for Fault {
        fn seek(&mut self, p: std::io::SeekFrom) -> std::io::Result<u64> {
            self.0.seek(p)
        }
    }
    let mut d = Fault(Cursor::new(vec![]));
    for _ in 0..2 {
        assert!(transfer(&mut d, &[1; 4096], 4096, |_| Ok(()), |_| Ok(()), |_| Ok(())).is_err());
    }
}

#[test]
fn progress_orders_writing_flushing_and_readback() {
    let mut disk = Cursor::new(vec![0; 4096]);
    let mut phases = Vec::new();
    transfer_with_progress(
        &mut disk,
        &[9; 4096],
        4096,
        |_| Ok(()),
        |_| Ok(()),
        |_| Ok(()),
        &mut |sample| {
            if phases.last() != Some(&sample.phase) {
                phases.push(sample.phase);
            }
        },
    )
    .unwrap();
    assert_eq!(
        phases,
        [
            TransferPhase::Writing,
            TransferPhase::Flushing,
            TransferPhase::ReadingBack
        ]
    );
}

#[test]
fn evidence_delayed_sync_fixture_separates_accepted_and_synchronised_bytes() {
    // Characterises why a single final sync can make progress jump to 100%:
    // fast acceptance counts every written byte while synchronised stays zero.
    // This records fixture evidence without asserting that old defect in the
    // transfer implementation.
    const SIZE: usize = 4 * MIB;
    let capacity = SIZE + TAIL;
    let image = vec![0x5A; SIZE];
    let write_delay = Duration::from_micros(50);
    let sync_delay = Duration::from_millis(500);
    let mut disk =
        MemDisk::new(capacity, 0xA5).with_delays(write_delay, sync_delay, Duration::ZERO);
    let clock = disk.clock();
    let state = disk.state();
    for (index, chunk) in image.chunks(MIB).enumerate() {
        disk.check().unwrap();
        assert_eq!(disk.write(chunk).unwrap(), chunk.len());
        let state = state.borrow();
        assert_eq!(state.accepted_bytes, ((index + 1) * MIB) as u64);
        assert_eq!(state.synchronised_bytes, 0);
        assert_eq!(state.read_back_bytes, 0);
    }
    let accepted_before_sync = state.borrow().accepted_bytes;
    let synchronized_before_sync = state.borrow().synchronised_bytes;
    let elapsed_before_sync = clock.get();
    disk.final_sync().unwrap();
    let synchronized_after_sync = state.borrow().synchronised_bytes;
    let elapsed_after_sync = clock.get();
    assert_eq!(synchronized_after_sync, SIZE as u64);
    assert_eq!(state.borrow().read_back_bytes, 0);
    eprintln!(
        "delayed-sync evidence: accepted={accepted_before_sync} synchronised_before={synchronized_before_sync} elapsed_before={elapsed_before_sync:?} synchronised_after={synchronized_after_sync} elapsed_after={elapsed_after_sync:?}"
    );
}

#[test]
fn nineteen_mib_plus_one_at_eight_mib_reports_only_synced_batches() {
    const SIZE: usize = 19 * MIB + 1;
    let capacity = SIZE + TAIL;
    let image = vec![0x3C; SIZE];
    let mut disk = MemDisk::new(capacity, 0xA5).with_delays(
        Duration::from_micros(10),
        Duration::from_millis(250),
        Duration::ZERO,
    );
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    result.unwrap();
    assert_eq!(
        writing_done(&observed),
        vec![0, 8 * MIB as u64, 16 * MIB as u64, SIZE as u64]
    );
    for sample in &observed {
        assert_eq!(sample.progress.total, SIZE as u64);
        assert!(sample.progress.done <= sample.synchronised_bytes);
        assert!(sample.progress.done <= sample.accepted_bytes);
        assert!(sample.progress.eta_seconds >= 0.0);
        if sample.progress.phase == TransferPhase::Writing {
            assert_eq!(sample.progress.done, sample.synchronised_bytes);
        }
        if sample.progress.phase == TransferPhase::ReadingBack {
            assert!(sample.progress.done <= sample.read_back_bytes);
        }
    }
    let state = disk.state();
    let state = state.borrow();
    assert_eq!(state.accepted_bytes, SIZE as u64);
    assert_eq!(state.synchronised_bytes, SIZE as u64);
    assert_eq!(state.pending_bytes, 0);
    assert_eq!(state.read_back_bytes, SIZE as u64);
    assert_eq!(state.batch_sync_attempts, 3);
    assert_eq!(state.final_sync_attempts, 1);
    assert!(state.data[..SIZE].iter().all(|&byte| byte == 0x3C));
    assert!(state.data[SIZE..].iter().all(|&byte| byte == 0xA5));

    let flush = state
        .ops
        .iter()
        .position(|op| matches!(op, Op::Flush))
        .unwrap();
    let final_sync = state
        .ops
        .iter()
        .position(|op| {
            matches!(
                op,
                Op::Sync {
                    kind: SyncKind::Final,
                    ..
                }
            )
        })
        .unwrap();
    let last_batch_sync = state
        .ops
        .iter()
        .rposition(|op| {
            matches!(
                op,
                Op::Sync {
                    kind: SyncKind::Batch,
                    ..
                }
            )
        })
        .unwrap();
    let read_rewind = state
        .ops
        .iter()
        .enumerate()
        .skip(final_sync + 1)
        .find_map(|(index, op)| matches!(op, Op::Rewind { .. }).then_some(index))
        .unwrap();
    let first_read = state
        .ops
        .iter()
        .position(|op| matches!(op, Op::Read { .. }))
        .unwrap();
    assert!(last_batch_sync < flush);
    assert!(flush < final_sync);
    assert!(final_sync < read_rewind);
    assert!(read_rewind < first_read);
}

#[test]
fn four_eight_and_sixteen_mib_policies_bound_syncs_and_progress() {
    const SIZE: usize = 19 * MIB + 1;
    let capacity = SIZE + TAIL;
    let image = vec![0x33; SIZE];
    let cases: [(usize, Vec<u64>, usize); 3] = [
        (
            4 * MIB,
            vec![
                0,
                4 * MIB as u64,
                8 * MIB as u64,
                12 * MIB as u64,
                16 * MIB as u64,
                SIZE as u64,
            ],
            5,
        ),
        (
            8 * MIB,
            vec![0, 8 * MIB as u64, 16 * MIB as u64, SIZE as u64],
            3,
        ),
        (16 * MIB, vec![0, 16 * MIB as u64, SIZE as u64], 2),
    ];
    for (batch_bytes, expected_done, expected_batch_syncs) in cases {
        let mut disk = MemDisk::new(capacity, 0xA5).with_delays(
            Duration::from_micros(5),
            Duration::from_millis(200),
            Duration::ZERO,
        );
        let policy = TransferPolicy::with_batch_bytes(batch_bytes);
        assert_eq!(policy.chunk_bytes, MIB);
        let (result, observed) = run_with_policy(&mut disk, &image, capacity as u64, policy);
        result.unwrap();
        assert_eq!(writing_done(&observed), expected_done);
        let state = disk.state();
        let state = state.borrow();
        assert_eq!(state.batch_sync_attempts, expected_batch_syncs);
        assert_eq!(state.final_sync_attempts, 1);
        assert_eq!(state.accepted_bytes, SIZE as u64);
        assert_eq!(state.synchronised_bytes, SIZE as u64);
        assert_eq!(state.read_back_bytes, SIZE as u64);
        assert!(state.data[SIZE..].iter().all(|&byte| byte == 0xA5));
    }
}

#[test]
fn small_images_finish_with_one_partial_batch_and_preserve_tail() {
    for size in [1usize, 4097, MIB, 8 * MIB] {
        let capacity = size + TAIL;
        let image = vec![0x44; size];
        let mut disk = MemDisk::new(capacity, 0xA5).with_delays(
            Duration::from_micros(10),
            Duration::from_millis(100),
            Duration::ZERO,
        );
        let (result, observed) = run_with_policy(
            &mut disk,
            &image,
            capacity as u64,
            TransferPolicy::default(),
        );
        result.unwrap();
        assert_eq!(writing_done(&observed), vec![0, size as u64]);
        let state = disk.state();
        let state = state.borrow();
        assert_eq!(state.accepted_bytes, size as u64);
        assert_eq!(state.synchronised_bytes, size as u64);
        assert_eq!(state.read_back_bytes, size as u64);
        assert_eq!(state.batch_sync_attempts, 1);
        assert_eq!(state.final_sync_attempts, 1);
        assert!(state.data[..size].iter().all(|&byte| byte == 0x44));
        assert!(state.data[size..].iter().all(|&byte| byte == 0xA5));
    }
}

#[test]
fn speed_and_eta_measure_elapsed_time_including_batch_sync() {
    const SIZE: usize = 16 * MIB;
    let capacity = SIZE + TAIL;
    let image = vec![0x11; SIZE];
    let write_delay = Duration::from_millis(10);
    let sync_delay = Duration::from_millis(300);
    let mut disk =
        MemDisk::new(capacity, 0x7E).with_delays(write_delay, sync_delay, Duration::ZERO);
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    result.unwrap();
    let writing: Vec<_> = observed
        .iter()
        .filter(|sample| sample.progress.phase == TransferPhase::Writing)
        .collect();
    assert_eq!(writing.len(), 3);
    assert_eq!(writing[0].progress.done, 0);
    assert_eq!(writing[0].progress.bytes_per_second, 0.0);
    assert_eq!(writing[0].progress.eta_seconds, 0.0);

    let first_done = 8.0 * MIB as f64;
    let first_elapsed = Duration::from_millis(8 * 10 + 300).as_secs_f64();
    let first_speed = first_done / first_elapsed;
    assert!(
        (writing[1].progress.bytes_per_second - first_speed).abs() < 1e-6,
        "{} != {first_speed}",
        writing[1].progress.bytes_per_second
    );
    let first_eta = (SIZE as f64 - first_done) / first_speed;
    assert!(
        (writing[1].progress.eta_seconds - first_eta).abs() < 1e-6,
        "{} != {first_eta}",
        writing[1].progress.eta_seconds
    );

    let full_elapsed = Duration::from_millis(16 * 10 + 2 * 300).as_secs_f64();
    let full_speed = SIZE as f64 / full_elapsed;
    assert!(
        (writing[2].progress.bytes_per_second - full_speed).abs() < 1e-6,
        "{} != {full_speed}",
        writing[2].progress.bytes_per_second
    );
    assert!(writing[2].progress.eta_seconds.abs() < 1e-9);
}

#[test]
fn failed_batch_sync_never_advances_count_or_reaches_flush() {
    const SIZE: usize = 19 * MIB + 1;
    let capacity = SIZE + TAIL;
    let image = vec![0x22; SIZE];
    let mut disk = MemDisk::new(capacity, 0xA5)
        .with_delays(
            Duration::from_micros(10),
            Duration::from_millis(250),
            Duration::ZERO,
        )
        .with_failed_batch_sync(2);
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    assert!(result.is_err());
    assert_eq!(writing_done(&observed), vec![0, 8 * MIB as u64]);
    assert!(observed.iter().all(|sample| {
        !matches!(
            sample.progress.phase,
            TransferPhase::Flushing | TransferPhase::ReadingBack
        )
    }));
    for sample in &observed {
        assert!(sample.progress.done <= sample.synchronised_bytes);
    }
    let state = disk.state();
    let state = state.borrow();
    assert_eq!(state.accepted_bytes, 16 * MIB as u64);
    assert_eq!(state.synchronised_bytes, 8 * MIB as u64);
    assert_eq!(state.pending_bytes, 8 * MIB as u64);
    assert_eq!(state.batch_sync_attempts, 2);
    assert_eq!(state.final_sync_attempts, 0);
    assert_eq!(state.read_back_bytes, 0);
}

#[test]
fn failed_final_flush_prevents_readback() {
    const SIZE: usize = 2 * MIB + 17;
    let capacity = SIZE + TAIL;
    let image = vec![0x55; SIZE];
    let mut disk = MemDisk::new(capacity, 0xA5)
        .with_delays(
            Duration::from_micros(10),
            Duration::from_millis(250),
            Duration::ZERO,
        )
        .with_failed_final_sync();
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    assert!(result.is_err());
    assert_eq!(writing_done(&observed), vec![0, SIZE as u64]);
    assert!(
        observed
            .iter()
            .all(|sample| sample.progress.phase != TransferPhase::ReadingBack)
    );
    let flushing_done: Vec<u64> = observed
        .iter()
        .filter(|sample| sample.progress.phase == TransferPhase::Flushing)
        .map(|sample| sample.progress.done)
        .collect();
    assert_eq!(flushing_done, vec![0]);
    let state = disk.state();
    let state = state.borrow();
    assert_eq!(state.accepted_bytes, SIZE as u64);
    assert_eq!(state.synchronised_bytes, SIZE as u64);
    assert_eq!(state.final_sync_attempts, 1);
    assert_eq!(state.read_back_bytes, 0);
    assert!(state.ops.iter().any(|op| matches!(
        op,
        Op::Sync {
            kind: SyncKind::Final,
            ok: false
        }
    )));
    assert!(state.ops.iter().all(|op| !matches!(op, Op::Read { .. })));
}

#[test]
fn readback_mismatch_prevents_completion() {
    const SIZE: usize = 19 * MIB + 1;
    const MISMATCH: usize = 16 * MIB + 123;
    let capacity = SIZE + TAIL;
    let image = vec![0x66; SIZE];
    let mut disk = MemDisk::new(capacity, 0xA5)
        .with_delays(
            Duration::from_micros(10),
            Duration::from_millis(250),
            Duration::ZERO,
        )
        .with_read_mismatch(MISMATCH);
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("read-back mismatch"), "{error}");
    assert!(observed.iter().all(|sample| {
        !(sample.progress.phase == TransferPhase::ReadingBack
            && sample.progress.done == SIZE as u64)
    }));
    let state = disk.state();
    let state = state.borrow();
    assert_eq!(state.final_sync_attempts, 1);
    assert!(state.read_back_bytes > 0);
    assert!(state.read_back_bytes <= SIZE as u64);
    assert!(state.data[SIZE..].iter().all(|&byte| byte == 0xA5));
}

#[test]
fn short_write_is_rejected_without_sync_or_progress() {
    const SIZE: usize = 2 * MIB + 17;
    let capacity = SIZE + TAIL;
    let image = vec![0x77; SIZE];
    let mut disk = MemDisk::new(capacity, 0xA5).with_short_writes(512 * 1024);
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("short write"), "{error}");
    assert_eq!(writing_done(&observed), vec![0]);
    let state = disk.state();
    let state = state.borrow();
    assert_eq!(state.accepted_bytes, 512 * 1024);
    assert_eq!(state.synchronised_bytes, 0);
    assert_eq!(state.pending_bytes, 512 * 1024);
    assert_eq!(state.batch_sync_attempts, 0);
    assert_eq!(state.final_sync_attempts, 0);
    assert_eq!(state.read_back_bytes, 0);
}

#[test]
fn removal_during_batch_aborts_before_more_writes() {
    const SIZE: usize = 19 * MIB + 1;
    let capacity = SIZE + TAIL;
    let image = vec![0x88; SIZE];
    let mut disk = MemDisk::new(capacity, 0xA5)
        .with_delays(
            Duration::from_micros(10),
            Duration::from_millis(250),
            Duration::ZERO,
        )
        .with_removal_after(1);
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("removed"), "{error}");
    assert_eq!(writing_done(&observed), vec![0]);
    let state = disk.state();
    let state = state.borrow();
    assert_eq!(state.accepted_bytes, MIB as u64);
    assert_eq!(state.synchronised_bytes, 0);
    assert_eq!(state.batch_sync_attempts, 0);
    assert_eq!(state.read_back_bytes, 0);
}

#[test]
fn identity_loss_after_sync_is_checked_before_publishing_progress() {
    const SIZE: usize = 19 * MIB + 1;
    let capacity = SIZE + TAIL;
    let image = vec![0x99; SIZE];
    let mut disk = MemDisk::new(capacity, 0xA5)
        .with_delays(
            Duration::from_micros(10),
            Duration::from_millis(250),
            Duration::ZERO,
        )
        .with_removal_after(8 * MIB as u64);
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("removed"), "{error}");
    assert_eq!(writing_done(&observed), vec![0]);
    let state = disk.state();
    let state = state.borrow();
    assert_eq!(state.accepted_bytes, 8 * MIB as u64);
    assert_eq!(state.batch_sync_attempts, 1);
    assert_eq!(state.synchronised_bytes, 8 * MIB as u64);
    assert_eq!(state.final_sync_attempts, 0);
    assert_eq!(state.read_back_bytes, 0);
    assert!(matches!(state.ops.last(), Some(Op::Check)));
}

#[test]
fn failed_check_injection_aborts_before_the_next_write() {
    const SIZE: usize = 2 * MIB;
    let capacity = SIZE + TAIL;
    let image = vec![0xAA; SIZE];
    let mut disk = MemDisk::new(capacity, 0xA5).with_failed_check(2);
    let (result, observed) = run_with_policy(
        &mut disk,
        &image,
        capacity as u64,
        TransferPolicy::default(),
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("injected check failure"), "{error}");
    assert_eq!(writing_done(&observed), vec![0]);
    let state = disk.state();
    let state = state.borrow();
    assert_eq!(state.check_calls, 2);
    assert_eq!(state.accepted_bytes, MIB as u64);
    assert_eq!(state.synchronised_bytes, 0);
    assert_eq!(state.batch_sync_attempts, 0);
}
