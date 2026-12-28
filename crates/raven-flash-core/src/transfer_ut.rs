// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use anyhow::bail;
use std::io::{Cursor, Read, Seek, Write};

#[test]
fn complete_copy_preserves_tail_and_detects_capacity_or_removal() {
    let mut disk = tempfile::tempfile().unwrap();
    disk.write_all(&[7; 8192]).unwrap();
    disk.rewind().unwrap();
    let image = vec![42; 4096];
    assert!(transfer(&mut disk, &image, 4095, |_| Ok(()), |_| Ok(())).is_err());
    assert!(transfer(&mut disk, &image, 8192, |_| bail!("removed"), |_| Ok(())).is_err());
    transfer(&mut disk, &image, 8192, |_| Ok(()), |d| Ok(d.sync_all()?)).unwrap();
    disk.rewind().unwrap();
    let mut bytes = vec![];
    disk.read_to_end(&mut bytes).unwrap();
    assert_eq!(&bytes[..4096], image);
    assert_eq!(&bytes[4096..], &[7; 4096]);
}

#[test]
fn flush_failure_and_readback_mismatch_are_fatal() {
    let mut d = Cursor::new(vec![0; 4096]);
    assert!(transfer(&mut d, &[1; 4096], 4096, |_| Ok(()), |_| bail!("flush")).is_err());
    assert!(
        transfer(
            &mut d,
            &[1; 4096],
            4096,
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
        assert!(transfer(&mut d, &[1; 4096], 4096, |_| Ok(()), |_| Ok(())).is_err());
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
