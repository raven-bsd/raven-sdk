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

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConsentMedia {
    path: String,
    disk_seq: u64,
    identity: String,
    image_sha256: String,
    image_size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConsentIntent {
    token: u64,
    media: ConsentMedia,
    generation: u64,
    used: bool,
}

struct ConsentGate {
    interactive: bool,
    generation: u64,
    next_token: u64,
    presented: Option<ConsentMedia>,
    intent: Option<ConsentIntent>,
}

impl ConsentGate {
    fn new(interactive: bool) -> Self {
        Self {
            interactive,
            generation: 0,
            next_token: 1,
            presented: None,
            intent: None,
        }
    }

    fn present(&mut self, media: ConsentMedia) {
        self.generation += 1;
        // Any image or same-path media change invalidates pending intent.
        self.intent = None;
        self.presented = Some(media);
    }

    fn activate(&mut self, kind: KeyEventKind, generation: u64) -> Option<u64> {
        if !self.interactive
            || kind != KeyEventKind::Press
            || generation != self.generation
            || self.intent.is_some()
            || self.presented.is_none()
        {
            return None;
        }
        let token = self.next_token;
        self.next_token += 1;
        self.intent = Some(ConsentIntent {
            token,
            media: self.presented.clone().unwrap(),
            generation,
            used: false,
        });
        Some(token)
    }

    fn dismiss(&mut self) {
        self.intent = None;
    }

    fn authorize(
        &mut self,
        token: u64,
        observed: &ConsentMedia,
        helper_interactive: bool,
        generation: u64,
    ) -> bool {
        if !helper_interactive || !self.interactive || generation != self.generation {
            return false;
        }
        let Some(intent) = self.intent.as_mut() else {
            return false;
        };
        if intent.used
            || intent.token != token
            || intent.generation != generation
            || intent.media != *observed
            || self.presented.as_ref() != Some(observed)
        {
            return false;
        }
        intent.used = true;
        true
    }
}

#[test]
fn single_action_consent_denies_every_unsafe_transition() {
    let media = ConsentMedia {
        path: "/dev/testcard".into(),
        disk_seq: 7,
        identity: "reader:7:digest".into(),
        image_sha256: "a".repeat(64),
        image_size: 4096,
    };
    let mut gate = ConsentGate::new(true);
    gate.present(media.clone());
    let generation = gate.generation;
    let token = gate.activate(KeyEventKind::Press, generation).unwrap();
    assert_eq!(
        gate.activate(KeyEventKind::Press, generation),
        None,
        "repeated Enter cannot arm a second intent"
    );
    assert!(
        !gate.authorize(token, &media, false, generation),
        "noninteractive helper is insufficient"
    );
    assert!(
        !gate.authorize(token + 9, &media, true, generation),
        "forged request"
    );
    gate.dismiss();
    assert!(
        !gate.authorize(token, &media, true, generation),
        "popup dismiss cancels"
    );
    assert_eq!(gate.activate(KeyEventKind::Release, generation), None);
    assert_eq!(gate.activate(KeyEventKind::Repeat, generation), None);

    let token = gate.activate(KeyEventKind::Press, generation).unwrap();
    assert!(gate.authorize(token, &media, true, generation));
    assert!(
        !gate.authorize(token, &media, true, generation),
        "one-shot token cannot replay"
    );

    let mut swapped_gate = ConsentGate::new(true);
    swapped_gate.present(media.clone());
    let gen_old = swapped_gate.generation;
    let token = swapped_gate.activate(KeyEventKind::Press, gen_old).unwrap();
    let mut image_swap = media.clone();
    image_swap.image_sha256 = "b".repeat(64);
    swapped_gate.present(image_swap);
    assert!(!swapped_gate.authorize(token, &media, true, swapped_gate.generation));

    let mut replaced_gate = ConsentGate::new(true);
    replaced_gate.present(media.clone());
    let gen_old = replaced_gate.generation;
    let token = replaced_gate
        .activate(KeyEventKind::Press, gen_old)
        .unwrap();
    let mut replacement = media.clone();
    replacement.disk_seq += 1;
    replacement.identity = "reader:8:replacement".into();
    replaced_gate.present(replacement.clone());
    assert!(
        !replaced_gate.authorize(token, &media, true, replaced_gate.generation),
        "same path with new disk sequence cannot inherit consent"
    );
    assert!(!replaced_gate.authorize(token, &replacement, true, gen_old));
}

#[test]
fn progress_burst_preserves_intermediate_syncs_and_completion_order() {
    let total = 19 * 1024 * 1024 + 1;
    let (parent, mut peer) = UnixStream::pair().unwrap();
    let sender = std::thread::spawn(move || {
        writeln!(peer, "ready").unwrap();
        let mut continue_line = String::new();
        BufReader::new(peer.try_clone().unwrap())
            .read_line(&mut continue_line)
            .unwrap();
        assert_eq!(continue_line, "continue\n");
        for (stage, done) in [
            (FlashStage::Writing, 0),
            (FlashStage::Writing, 8 * 1024 * 1024),
            (FlashStage::Writing, 16 * 1024 * 1024),
            (FlashStage::Writing, total),
            (FlashStage::Flushing, 0),
            (FlashStage::ReadingBack, total),
            (FlashStage::Complete, total),
        ] {
            let event = FlashProgress {
                stage,
                done,
                total,
                bytes_per_second: 1.0,
                eta_seconds: 0.0,
                message: None,
            };
            writeln!(peer, "{}", serde_json::to_string(&event).unwrap()).unwrap();
        }
        peer.shutdown(std::net::Shutdown::Write).unwrap();
    });
    let mut input = BufReader::new(parent);
    let mut seen = Vec::new();
    receive_progress(&mut input, total, &AtomicBool::new(false), &mut |event| {
        seen.push((event.stage, event.done));
    })
    .unwrap();
    sender.join().unwrap();
    assert_eq!(
        seen,
        vec![
            (FlashStage::Writing, 0),
            (FlashStage::Writing, 8 * 1024 * 1024),
            (FlashStage::Writing, 16 * 1024 * 1024),
            (FlashStage::Writing, total),
            (FlashStage::Flushing, 0),
            (FlashStage::ReadingBack, total),
            (FlashStage::Complete, total),
        ]
    );
}

#[test]
fn helper_disconnect_before_completion_never_reports_success() {
    let total = 4096u64;
    let (parent, mut peer) = UnixStream::pair().unwrap();
    let sender = std::thread::spawn(move || {
        writeln!(peer, "ready").unwrap();
        let mut continue_line = String::new();
        BufReader::new(peer.try_clone().unwrap())
            .read_line(&mut continue_line)
            .unwrap();
        assert_eq!(continue_line, "continue\n");
        let event = FlashProgress {
            stage: FlashStage::ReadingBack,
            done: total,
            total,
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
            message: None,
        };
        writeln!(peer, "{}", serde_json::to_string(&event).unwrap()).unwrap();
        // Disconnect before Complete: read-back alone is not success.
        drop(peer);
    });
    let mut input = BufReader::new(parent);
    let error = receive_progress(&mut input, total, &AtomicBool::new(false), &mut |_| {})
        .unwrap_err()
        .to_string();
    sender.join().unwrap();
    assert!(error.contains("full read-back verification"));
}
