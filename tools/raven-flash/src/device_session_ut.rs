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

use std::collections::VecDeque;
use std::process::Command;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering as AtomicOrdering},
    mpsc,
};

struct ScriptedObserver {
    keys: VecDeque<KeyEvent>,
    flushes: usize,
    read_before_flush: bool,
    events: Vec<&'static str>,
}

impl ScriptedObserver {
    fn new(keys: impl IntoIterator<Item = KeyEvent>) -> Self {
        Self {
            keys: keys.into_iter().collect(),
            flushes: 0,
            read_before_flush: false,
            events: Vec::new(),
        }
    }
}

impl ActivationObserver for ScriptedObserver {
    fn flush_pending(&mut self) -> Result<()> {
        self.flushes += 1;
        self.events.push("flush");
        Ok(())
    }

    fn read_key(&mut self) -> Result<KeyEvent> {
        if self.flushes == 0 {
            self.read_before_flush = true;
        }
        self.events.push("read");
        self.keys
            .pop_front()
            .context("scripted observer has no key")
    }
}

#[derive(Default)]
struct FakeFlash {
    calls: usize,
    writes: usize,
    device: Option<String>,
    bytes: Vec<u8>,
    progress: Vec<FlashStage>,
    before_write_seen: bool,
    authorize: Option<Arc<AtomicUsize>>,
}

impl ActivationFlash for FakeFlash {
    fn flash(
        &mut self,
        device: &Device,
        bytes: &[u8],
        progress: &mut dyn FnMut(FlashProgress),
        before_write: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        self.calls += 1;
        self.device = Some(device.path.clone());
        self.bytes = bytes.to_vec();
        if let Some(authorize) = &self.authorize {
            authorize.fetch_add(1, AtomicOrdering::SeqCst);
        }
        before_write()?;
        self.before_write_seen = true;
        self.writes += 1;
        for stage in [
            FlashStage::Writing,
            FlashStage::Flushing,
            FlashStage::ReadingBack,
            FlashStage::Complete,
        ] {
            progress(FlashProgress {
                stage,
                done: bytes.len() as u64,
                total: bytes.len() as u64,
                bytes_per_second: 1.0,
                eta_seconds: 0.0,
                message: None,
            });
            self.progress.push(stage);
        }
        Ok(())
    }
}

struct TuiPeer {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl TuiPeer {
    fn new(stream: UnixStream) -> Self {
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
        }
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        assert_ne!(
            self.reader.read_line(&mut line).unwrap(),
            0,
            "unexpected EOF"
        );
        line
    }

    fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).unwrap();
        self.stream.flush().unwrap();
    }

    fn read_remaining(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut line = String::new();
        while self.reader.read_line(&mut line).unwrap() != 0 {
            lines.push(line.clone());
            line.clear();
        }
        lines
    }
}

fn synthetic_device() -> Device {
    Device::synthetic("sdc", "Generic", "Reader", 16 << 30, &[])
}

fn test_key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn successful_snapshot(peer: &mut TuiPeer, data: &[u8]) -> Vec<String> {
    peer.send(&message(data));
    assert_eq!(peer.line(), "ready\n");
    peer.send(b"continue\n");
    peer.read_remaining()
}

#[test]
fn helper_entry_rejects_noninteractive_invocation() {
    assert!(validate_helper_entry(false, true).is_err());
    assert!(validate_helper_entry(true, false).is_err());
    assert!(validate_helper_entry(false, false).is_err());
    validate_helper_entry(true, true).unwrap();
}

#[test]
fn helper_activation_protocol_observes_fresh_enter_and_transfers_once() {
    let (parent, peer) = UnixStream::pair().unwrap();
    let revalidations = Arc::new(AtomicUsize::new(0));
    let counter = revalidations.clone();
    let identity_seen = Arc::new(Mutex::new(Vec::new()));
    let identities = identity_seen.clone();
    let handle = std::thread::spawn(move || {
        let mut observer =
            ScriptedObserver::new([test_key(KeyCode::Enter), test_key(KeyCode::Enter)]);
        let mut flash = FakeFlash::default();
        let result = run_activation(
            "sdc:7:fingerprint",
            peer,
            &mut observer,
            move |identity| {
                counter.fetch_add(1, AtomicOrdering::SeqCst);
                identities.lock().unwrap().push(identity.to_owned());
                Ok(synthetic_device())
            },
            &mut flash,
        );
        (result, observer, flash)
    });
    let mut tui = TuiPeer::new(parent);
    assert_eq!(tui.line(), "armed\n");
    tui.send(b"ready\n");
    assert_eq!(tui.line(), "activated\n");
    let data = b"synthetic activation image";
    let progress = successful_snapshot(&mut tui, data);
    let (result, observer, flash) = handle.join().unwrap();
    result.unwrap();
    assert_eq!(observer.flushes, 2, "flush before key and after activation");
    assert!(!observer.read_before_flush);
    assert_eq!(observer.events, ["flush", "read", "flush"]);
    assert_eq!(revalidations.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(
        identity_seen.lock().unwrap().as_slice(),
        ["sdc:7:fingerprint", "sdc:7:fingerprint"]
    );
    assert_eq!(flash.calls, 1, "exactly one transfer session");
    assert_eq!(flash.writes, 1);
    assert_eq!(
        observer.keys.len(),
        1,
        "extra replay keys are never consumed"
    );
    assert_eq!(flash.device.as_deref(), Some("/dev/sdc"));
    assert_eq!(flash.bytes, data);
    assert_eq!(
        flash.progress,
        [
            FlashStage::Writing,
            FlashStage::Flushing,
            FlashStage::ReadingBack,
            FlashStage::Complete
        ]
    );
    let events: Vec<FlashProgress> = progress
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        events.iter().map(|event| event.stage).collect::<Vec<_>>(),
        [
            FlashStage::Writing,
            FlashStage::Flushing,
            FlashStage::ReadingBack,
            FlashStage::Complete
        ]
    );
    assert!(events.iter().all(|event| event.total == data.len() as u64));
}

#[test]
fn helper_cancel_and_navigation_keys_perform_zero_writes() {
    for (key, expected) in [
        (test_key(KeyCode::Esc), "cancelled\n".to_owned()),
        (
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            "cancelled\n".to_owned(),
        ),
        (test_key(KeyCode::Tab), "key:tab:0\n".to_owned()),
        (test_key(KeyCode::Down), "key:down:0\n".to_owned()),
        (
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            "key:enter:4\n".to_owned(),
        ),
    ] {
        let (parent, peer) = UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            let mut observer = ScriptedObserver::new([key]);
            let mut flash = FakeFlash::default();
            let result = run_activation(
                "sdc:7:fingerprint",
                peer,
                &mut observer,
                |_| Ok(synthetic_device()),
                &mut flash,
            );
            (result, observer, flash)
        });
        let mut tui = TuiPeer::new(parent);
        assert_eq!(tui.line(), "armed\n");
        tui.send(b"ready\n");
        assert_eq!(tui.line(), expected);
        let (result, observer, flash) = handle.join().unwrap();
        result.unwrap();
        assert_eq!(observer.flushes, 1);
        assert_eq!(flash.calls, 0);
        assert_eq!(flash.writes, 0);
    }
}

#[test]
fn forwarded_key_encoding_round_trips_navigation_events() {
    let cases = [
        test_key(KeyCode::Enter),
        test_key(KeyCode::Esc),
        test_key(KeyCode::Tab),
        test_key(KeyCode::BackTab),
        test_key(KeyCode::Left),
        test_key(KeyCode::Right),
        test_key(KeyCode::Up),
        test_key(KeyCode::Down),
        test_key(KeyCode::Home),
        test_key(KeyCode::End),
        test_key(KeyCode::PageUp),
        test_key(KeyCode::PageDown),
        test_key(KeyCode::Insert),
        test_key(KeyCode::Delete),
        test_key(KeyCode::Backspace),
        test_key(KeyCode::F(1)),
        test_key(KeyCode::F(12)),
        KeyEvent::new(
            KeyCode::Char('r'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
    ];
    for key in cases {
        let decoded = decode_key(&encode_key(&key)).unwrap();
        assert_eq!(decoded.code, key.code);
        assert_eq!(decoded.modifiers, key.modifiers);
    }
    assert!(decode_key("unknown:0").is_none());
    assert!(decode_key("enter:not-mods").is_none());
}

#[test]
fn pipe_messages_cannot_activate_and_stale_media_fails_before_write() {
    // A forged "activated" line over the pipe is data, not a terminal key:
    // the helper remains blocked until its independent observer returns.
    let (parent, peer) = UnixStream::pair().unwrap();
    let (key_tx, key_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    struct GateObserver {
        rx: mpsc::Receiver<KeyEvent>,
        entered: mpsc::Sender<()>,
        flushes: usize,
    }
    impl ActivationObserver for GateObserver {
        fn flush_pending(&mut self) -> Result<()> {
            self.flushes += 1;
            Ok(())
        }
        fn read_key(&mut self) -> Result<KeyEvent> {
            self.entered.send(()).unwrap();
            self.rx.recv().map_err(anyhow::Error::from)
        }
    }
    let handle = std::thread::spawn(move || {
        let mut observer = GateObserver {
            rx: key_rx,
            entered: entered_tx,
            flushes: 0,
        };
        let mut flash = FakeFlash::default();
        let result = run_activation(
            "sdc:7:fingerprint",
            peer,
            &mut observer,
            |_| Ok(synthetic_device()),
            &mut flash,
        );
        (result, flash)
    });
    let mut tui = TuiPeer::new(parent);
    assert_eq!(tui.line(), "armed\n");
    tui.send(b"ready\nactivate\nactivated\n");
    entered_rx.recv().unwrap();
    assert!(key_tx.send(test_key(KeyCode::Enter)).is_ok());
    let (result, flash) = handle.join().unwrap();
    assert!(
        result.is_err(),
        "forged pipe bytes must not form a snapshot"
    );
    assert_eq!(flash.calls, 0);
    assert_eq!(flash.writes, 0);

    // Media replacement between arming and post-snapshot revalidation aborts
    // before the pre-write handshake.
    let (parent, peer) = UnixStream::pair().unwrap();
    let revalidations = Arc::new(AtomicUsize::new(0));
    let counter = revalidations.clone();
    let handle = std::thread::spawn(move || {
        let mut observer = ScriptedObserver::new([test_key(KeyCode::Enter)]);
        let mut flash = FakeFlash::default();
        let result = run_activation(
            "sdc:7:fingerprint",
            peer,
            &mut observer,
            move |_| {
                if counter.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                    Ok(synthetic_device())
                } else {
                    anyhow::bail!("media changed before write")
                }
            },
            &mut flash,
        );
        (result, flash)
    });
    let mut tui = TuiPeer::new(parent);
    assert_eq!(tui.line(), "armed\n");
    tui.send(b"ready\n");
    assert_eq!(tui.line(), "activated\n");
    tui.send(&message(b"snapshot"));
    assert_eq!(tui.read_remaining(), Vec::<String>::new());
    let (result, flash) = handle.join().unwrap();
    assert!(format!("{:#}", result.unwrap_err()).contains("media changed before write"));
    assert_eq!(flash.calls, 0);
    assert_eq!(flash.writes, 0);
    assert_eq!(revalidations.load(AtomicOrdering::SeqCst), 2);
}

#[test]
fn tampered_or_incomplete_snapshots_cancel_before_write() {
    for tamper in ["digest", "truncated"] {
        let (parent, peer) = UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            let mut observer = ScriptedObserver::new([test_key(KeyCode::Enter)]);
            let mut flash = FakeFlash::default();
            let result = run_activation(
                "sdc:7:fingerprint",
                peer,
                &mut observer,
                |_| Ok(synthetic_device()),
                &mut flash,
            );
            (result, flash)
        });
        let mut tui = TuiPeer::new(parent);
        assert_eq!(tui.line(), "armed\n");
        tui.send(b"ready\n");
        assert_eq!(tui.line(), "activated\n");
        let mut wire = message(b"tampered");
        match tamper {
            "digest" => wire[10] ^= 1,
            "truncated" => {
                wire.truncate(wire.len() - 3);
            }
            _ => unreachable!(),
        }
        tui.send(&wire);
        if tamper == "truncated" {
            tui.stream.shutdown(std::net::Shutdown::Write).unwrap();
        }
        let _ = tui.read_remaining();
        let (result, flash) = handle.join().unwrap();
        assert!(result.is_err(), "{tamper}");
        assert_eq!(flash.calls, 0, "{tamper}");
        assert_eq!(flash.writes, 0, "{tamper}");
    }
}

#[test]
fn cancellation_before_first_write_and_lost_display_have_distinct_safety() {
    // Closing the connection before sending `continue` refuses the write.
    let (parent, peer) = UnixStream::pair().unwrap();
    let handle = std::thread::spawn(move || {
        let mut observer = ScriptedObserver::new([test_key(KeyCode::Enter)]);
        let mut flash = FakeFlash::default();
        let result = run_activation(
            "sdc:7:fingerprint",
            peer,
            &mut observer,
            |_| Ok(synthetic_device()),
            &mut flash,
        );
        (result, flash)
    });
    let mut tui = TuiPeer::new(parent);
    assert_eq!(tui.line(), "armed\n");
    tui.send(b"ready\n");
    assert_eq!(tui.line(), "activated\n");
    tui.send(&message(b"cancelled snapshot"));
    assert_eq!(tui.line(), "ready\n");
    drop(tui);
    let (result, flash) = handle.join().unwrap();
    assert!(result.is_err());
    assert_eq!(flash.calls, 1);
    assert_eq!(flash.writes, 0, "zero bytes written before pre-write gate");
    assert!(!flash.before_write_seen);

    // Once `continue` passes the final gate, losing the display does not stop
    // flush or read-back verification.
    let (parent, peer) = UnixStream::pair().unwrap();
    let handle = std::thread::spawn(move || {
        let mut observer = ScriptedObserver::new([test_key(KeyCode::Enter)]);
        let mut flash = FakeFlash::default();
        let result = run_activation(
            "sdc:7:fingerprint",
            peer,
            &mut observer,
            |_| Ok(synthetic_device()),
            &mut flash,
        );
        (result, flash)
    });
    let mut tui = TuiPeer::new(parent);
    assert_eq!(tui.line(), "armed\n");
    tui.send(b"ready\n");
    assert_eq!(tui.line(), "activated\n");
    tui.send(&message(b"verified snapshot"));
    assert_eq!(tui.line(), "ready\n");
    tui.send(b"continue\n");
    drop(tui); // display gone before progress or read-back completes
    let (result, flash) = handle.join().unwrap();
    result.unwrap();
    assert_eq!(flash.calls, 1);
    assert_eq!(flash.writes, 1);
    assert!(flash.before_write_seen);
    assert_eq!(
        flash.progress,
        [
            FlashStage::Writing,
            FlashStage::Flushing,
            FlashStage::ReadingBack,
            FlashStage::Complete
        ]
    );
}

#[test]
fn helper_exit_must_succeed_after_complete_readback() {
    fn run_finish(command: &str) -> Result<()> {
        let (parent, mut peer) = UnixStream::pair().unwrap();
        let sender = std::thread::spawn(move || {
            writeln!(peer, "ready").unwrap();
            let mut line = String::new();
            BufReader::new(peer.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line, "continue\n");
            for stage in [FlashStage::ReadingBack, FlashStage::Complete] {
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
            peer.shutdown(std::net::Shutdown::Write).unwrap();
        });
        let mut child = Command::new(command).spawn().unwrap();
        let mut input = BufReader::new(parent);
        let result = finish_session(
            &mut child,
            &mut input,
            42,
            &AtomicBool::new(false),
            &mut |_| {},
        );
        sender.join().unwrap();
        result
    }
    assert!(run_finish("true").is_ok());
    let error = run_finish("false").unwrap_err().to_string();
    assert!(error.contains("device session failed"));
}

#[test]
fn mock_trace_binds_one_authorization_session_to_ordered_checks() {
    for mounted in [true, false] {
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let authorizations = Arc::new(AtomicUsize::new(0));
        let device = Device::synthetic(
            "sdc",
            "Generic",
            "Reader",
            16 << 30,
            if mounted { &["/media/user/CARD"] } else { &[] },
        );
        // Mock of the Linux backend arm step: exactly one read-only probe
        // authorization precedes helper revalidation and session start.
        authorizations.fetch_add(1, AtomicOrdering::SeqCst);
        events
            .lock()
            .unwrap()
            .push("authorize-readonly-probe".into());
        let (parent, peer) = UnixStream::pair().unwrap();
        let trace = events.clone();
        let handle = std::thread::spawn(move || {
            let mut observer = ScriptedObserver::new([test_key(KeyCode::Enter)]);
            struct TraceFlash {
                trace: Arc<Mutex<Vec<String>>>,
            }
            impl TraceFlash {
                fn record(&self, event: impl Into<String>) {
                    self.trace.lock().unwrap().push(event.into());
                }
            }
            impl ActivationFlash for TraceFlash {
                fn flash(
                    &mut self,
                    device: &Device,
                    bytes: &[u8],
                    progress: &mut dyn FnMut(FlashProgress),
                    before_write: &mut dyn FnMut() -> Result<()>,
                ) -> Result<()> {
                    if device.mounted.is_empty() {
                        self.record("no-mounts:skip-detach");
                    } else {
                        for mount in &device.mounted {
                            self.record(format!("prepare-validate-unmount:{mount}"));
                        }
                    }
                    self.record("exclusive-open-and-recheck");
                    self.record("final-handshake");
                    before_write()?;
                    self.record("write-batches");
                    self.record("final-flush");
                    self.record("full-readback");
                    self.record("complete");
                    for stage in [
                        FlashStage::Writing,
                        FlashStage::Flushing,
                        FlashStage::ReadingBack,
                        FlashStage::Complete,
                    ] {
                        progress(FlashProgress {
                            stage,
                            done: bytes.len() as u64,
                            total: bytes.len() as u64,
                            bytes_per_second: 1.0,
                            eta_seconds: 0.0,
                            message: None,
                        });
                    }
                    Ok(())
                }
            }
            let mut flash = TraceFlash {
                trace: trace.clone(),
            };
            let ready_trace = trace.clone();
            run_activation(
                "sdc:7:fingerprint",
                peer,
                &mut observer,
                move |_| {
                    ready_trace
                        .lock()
                        .unwrap()
                        .push("revalidate-identity".into());
                    Ok(device.clone())
                },
                &mut flash,
            )?;
            // The TUI thread records the displayed-warning ready step when
            // it sends `ready`; verify server reached its observed key.
            Ok::<(), anyhow::Error>(())
        });
        let mut tui = TuiPeer::new(parent);
        assert_eq!(tui.line(), "armed\n");
        events
            .lock()
            .unwrap()
            .push("display-warning-and-ready".into());
        tui.send(b"ready\n");
        assert_eq!(tui.line(), "activated\n");
        let mut wire = (b"trace image".len() as u64).to_be_bytes().to_vec();
        wire.extend(format!("{:x}", Sha256::digest(b"trace image")).as_bytes());
        wire.extend(b"trace image");
        wire.extend(b"verified\n");
        tui.send(&wire);
        assert_eq!(tui.line(), "ready\n");
        tui.send(b"continue\n");
        let _ = tui.read_remaining();
        handle.join().unwrap().unwrap();
        let locked = events.lock().unwrap().clone();
        let expected = if mounted {
            vec![
                "authorize-readonly-probe",
                "revalidate-identity",
                "display-warning-and-ready",
                "revalidate-identity",
                "prepare-validate-unmount:/media/user/CARD",
                "exclusive-open-and-recheck",
                "final-handshake",
                "write-batches",
                "final-flush",
                "full-readback",
                "complete",
            ]
        } else {
            vec![
                "authorize-readonly-probe",
                "revalidate-identity",
                "display-warning-and-ready",
                "revalidate-identity",
                "no-mounts:skip-detach",
                "exclusive-open-and-recheck",
                "final-handshake",
                "write-batches",
                "final-flush",
                "full-readback",
                "complete",
            ]
        };
        assert_eq!(locked, expected);
        assert_eq!(authorizations.load(AtomicOrdering::SeqCst), 1);
    }
}
