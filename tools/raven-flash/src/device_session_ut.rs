// SPDX-License-Identifier: BSD-3-Clause
use super::*;

fn message(bytes: &[u8]) -> Vec<u8> {
    let mut wire = (bytes.len() as u64).to_be_bytes().to_vec();
    wire.extend(format!("{:x}", Sha256::digest(bytes)).as_bytes());
    wire.extend(bytes);
    wire.extend(b"verified\n");
    wire
}

#[test]
fn snapshot_requires_complete_matching_bytes_and_explicit_end() {
    let data = b"synthetic test data";
    let wire = message(data);
    assert_eq!(snapshot(&wire[..], 512).unwrap(), data);
    for len in 0..wire.len() {
        assert!(snapshot(&wire[..len], 512).is_err());
    }
    for offset in [8, 72, wire.len() - 1] {
        let mut bad = wire.clone();
        bad[offset] ^= 1;
        assert!(snapshot(&bad[..], 512).is_err());
    }
}

#[test]
fn rejected_sizes_are_checked_before_allocation() {
    for n in [0, raven_image::MAX_FLASH_IMAGE_BYTES + 1, u64::MAX] {
        assert!(snapshot(&n.to_be_bytes()[..], u64::MAX).is_err());
    }
    assert!(snapshot(&message(b"too large")[..], 2).is_err());
}

#[test]
fn session_requires_live_consent_and_full_readback() {
    for (cancelled, readback, complete) in [
        (true, false, false),
        (false, false, true),
        (false, true, false),
        (false, true, true),
    ] {
        let (parent, mut peer) = UnixStream::pair().unwrap();
        let mut input = BufReader::new(parent);
        writeln!(peer, "ready").unwrap();
        for (send, stage) in [
            (readback, FlashStage::ReadingBack),
            (complete, FlashStage::Complete),
        ] {
            if send {
                let event = FlashProgress {
                    stage,
                    done: 42,
                    total: 42,
                    bytes_per_second: 0.0,
                    eta_seconds: 0.0,
                    message: None,
                };
                writeln!(peer, "{}", serde_json::to_string(&event).unwrap()).unwrap();
            }
        }
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let result = receive_progress(&mut input, 42, &AtomicBool::new(cancelled), &mut |_| {});
        assert_eq!(result.is_ok(), !cancelled && readback && complete);
        drop(input);
        let mut answer = String::new();
        peer.read_to_string(&mut answer).unwrap();
        assert_eq!(answer, if cancelled { "" } else { "continue\n" });
    }
}
