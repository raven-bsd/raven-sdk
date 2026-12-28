// SPDX-License-Identifier: BSD-3-Clause
//! One interactive, single-card transfer. Only the normal user process opens
//! image/overlay paths. The privileged helper independently observes the
//! displayed Flash activation on the terminal before accepting the snapshot.
use anyhow::{Context, Result, ensure};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use raven_flash_core::{
    Device, FlashImage, FlashProgress, FlashStage, flash_bytes_checked, revalidate_identity,
};
use sha2::{Digest, Sha256};
use std::{
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

/// Outcome of the helper independently observing a fresh terminal key while
/// the dashboard is frozen on the displayed Flash warning.
#[derive(Debug)]
pub(crate) enum ActivationOutcome {
    /// The trusted helper observed a fresh Enter on the displayed Flash action.
    Activated,
    /// The user pressed Escape before activation.
    Cancelled,
    /// A navigation key was consumed by the helper and should be applied by the TUI.
    Key(KeyEvent),
}

/// Scoped transfer session after the interactive activation protocol.
///
/// The production implementation owns the privileged helper process and its
/// private socket. Tests substitute deterministic in-memory sessions.
pub(crate) trait ArmedSession: Send {
    /// Signal that the warning and exact destination are rendered on screen.
    fn send_ready(&mut self) -> Result<()>;
    /// Block until the trusted interactive helper observes the user's key.
    fn wait_activation(&mut self) -> Result<ActivationOutcome>;
    /// Send the verified image snapshot and carry progress/read-back through
    /// the same single-use session.
    fn transfer(
        &mut self,
        device: &Device,
        image: &FlashImage,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(FlashProgress),
    ) -> Result<()>;
}

pub(crate) struct Session {
    child: Child,
    channel: BufReader<UnixStream>,
    identity: String,
    armed: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.channel.get_ref().shutdown(std::net::Shutdown::Both);
        if self.armed {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Session {
    /// Start the reviewed single-action helper. The helper revalidates the
    /// card, reports `armed`, and waits for the TUI to render the displayed
    /// warning before reading the actual Flash activation key from the tty.
    pub(crate) fn start_armed(identity: &str) -> Result<Option<Self>> {
        let (parent, peer) = UnixStream::pair()?;
        let child = Command::new("/usr/bin/sudo")
            .arg("--")
            .arg(std::env::current_exe()?)
            .args(["--card-activate", identity])
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .spawn()?;
        let mut session = Self {
            child,
            channel: BufReader::new(parent),
            identity: identity.into(),
            armed: true,
        };
        let mut answer = String::new();
        ensure!(
            session.channel.read_line(&mut answer)? != 0,
            "device authorization cancelled or helper unavailable"
        );
        if let Some(reason) = answer.strip_prefix("error:") {
            anyhow::bail!("{}", reason.trim_end());
        }
        if answer == "armed\n" {
            return Ok(Some(session));
        }
        if answer == "\n" {
            return Ok(None);
        }
        anyhow::bail!("unexpected activation helper response: {answer:?}");
    }

    /// Signal that the dashboard displaying the warning and exact path is on screen.
    pub(crate) fn send_ready(&mut self) -> Result<()> {
        let out = self.channel.get_mut();
        out.write_all(b"ready\n")?;
        out.flush()?;
        Ok(())
    }

    /// Block until the trusted helper observes the user's activation key.
    pub(crate) fn wait_activation(&mut self) -> Result<ActivationOutcome> {
        let mut line = String::new();
        ensure!(
            self.channel.read_line(&mut line)? != 0,
            "activation helper ended before observing a key"
        );
        if let Some(reason) = line.strip_prefix("error:") {
            self.armed = false;
            anyhow::bail!("{reason}");
        }
        if line == "activated\n" {
            self.armed = false;
            return Ok(ActivationOutcome::Activated);
        }
        if line == "cancelled\n" {
            self.armed = false;
            return Ok(ActivationOutcome::Cancelled);
        }
        if let Some(encoded) = line.strip_prefix("key:") {
            self.armed = false;
            let key = decode_key(encoded.trim_end()).context("invalid forwarded key event")?;
            return Ok(ActivationOutcome::Key(key));
        }
        self.armed = false;
        anyhow::bail!("unexpected activation response: {line:?}");
    }
}

impl ArmedSession for Session {
    fn send_ready(&mut self) -> Result<()> {
        Session::send_ready(self)
    }

    fn wait_activation(&mut self) -> Result<ActivationOutcome> {
        Session::wait_activation(self)
    }

    fn transfer(
        &mut self,
        device: &Device,
        image: &FlashImage,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(FlashProgress),
    ) -> Result<()> {
        ensure!(
            device.authorized_identity() == Some(self.identity.as_str()),
            "different card confirmed"
        );
        let out = self.channel.get_mut();
        out.write_all(&image.info.size.to_be_bytes())?;
        out.write_all(image.info.sha256.as_bytes())?;
        for chunk in image.bytes.chunks(1024 * 1024) {
            ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
            out.write_all(chunk)?;
        }
        ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
        out.write_all(b"verified\n")?;
        finish_session(
            &mut self.child,
            &mut self.channel,
            image.info.size,
            cancel,
            report,
        )
    }
}

/// Read the complete transfer stream, then require the helper to exit
/// successfully. Read-back progress alone is never success.
pub(crate) fn finish_session(
    child: &mut Child,
    channel: &mut BufReader<UnixStream>,
    size: u64,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(FlashProgress),
) -> Result<()> {
    receive_progress(channel, size, cancel, report)?;
    ensure!(child.wait()?.success(), "device session failed");
    Ok(())
}

fn receive_progress(
    channel: &mut BufReader<UnixStream>,
    size: u64,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(FlashProgress),
) -> Result<()> {
    let mut started = false;
    let mut verified = false;
    let mut complete = false;
    let mut line = String::new();
    while channel.read_line(&mut line)? != 0 {
        if line == "ready\n" {
            ensure!(!started, "duplicate transfer request");
            ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
            channel.get_mut().write_all(b"continue\n")?;
            started = true;
            line.clear();
            continue;
        }
        if let Some(reason) = line.strip_prefix("error:") {
            anyhow::bail!("{reason}");
        }
        let event: FlashProgress = serde_json::from_str(&line)?;
        ensure!(
            event.total == size && event.done <= size,
            "unexpected transfer size"
        );
        if started && event.stage == FlashStage::ReadingBack && event.done == size {
            verified = true;
        }
        complete = verified && event.stage == FlashStage::Complete && event.done == size;
        report(event);
        line.clear();
    }
    ensure!(
        complete,
        "device session ended without full read-back verification"
    );
    Ok(())
}

fn encode_key(key: &KeyEvent) -> String {
    let code = match key.code {
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Esc => "esc".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::BackTab => "backtab".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::PageUp => "pageup".to_string(),
        KeyCode::PageDown => "pagedown".to_string(),
        KeyCode::Insert => "insert".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::F(number) if (1..=12).contains(&number) => format!("f{number}"),
        KeyCode::Char(ch) => format!("char:{}", ch as u32),
        _ => "unknown".to_string(),
    };
    let mods = u8::from(key.modifiers.contains(KeyModifiers::SHIFT))
        | (u8::from(key.modifiers.contains(KeyModifiers::CONTROL)) << 1)
        | (u8::from(key.modifiers.contains(KeyModifiers::ALT)) << 2);
    format!("{code}:{mods}")
}

fn decode_key(encoded: &str) -> Option<KeyEvent> {
    let (code, mods) = encoded.rsplit_once(':')?;
    let mods: u8 = mods.parse().ok()?;
    let mut modifiers = KeyModifiers::empty();
    if mods & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if mods & 2 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if mods & 4 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    let code = match code {
        "enter" => KeyCode::Enter,
        "esc" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "insert" => KeyCode::Insert,
        "delete" => KeyCode::Delete,
        "backspace" => KeyCode::Backspace,
        code if code.starts_with('f') => code.strip_prefix('f')?.parse().ok().map(KeyCode::F)?,
        code if code.starts_with("char:") => {
            let scalar: u32 = code.strip_prefix("char:")?.parse().ok()?;
            KeyCode::Char(char::from_u32(scalar)?)
        }
        _ => return None,
    };
    Some(KeyEvent::new(code, modifiers))
}

/// Trusted interactive input source used by the privileged helper. The
/// production implementation flushes pending terminal bytes before and after
/// observing the activation key, then reads a fresh key event directly from
/// the terminal while the TUI event loop is blocked.
pub(crate) trait ActivationObserver {
    /// Discard queued input (held-key repeats, type-ahead or stale bytes).
    fn flush_pending(&mut self) -> Result<()>;
    /// Block until one fresh key press arrives on the terminal.
    fn read_key(&mut self) -> Result<KeyEvent>;
}

pub(crate) struct TerminalObserver;

impl ActivationObserver for TerminalObserver {
    fn flush_pending(&mut self) -> Result<()> {
        flush_terminal_input()
    }

    fn read_key(&mut self) -> Result<KeyEvent> {
        read_terminal_key()
    }
}

fn flush_terminal_input() -> Result<()> {
    rustix::termios::tcflush(io::stdin(), rustix::termios::QueueSelector::IFlush)
        .map_err(|error| anyhow::anyhow!("flush terminal input: {error}"))
}

fn read_terminal_key() -> Result<KeyEvent> {
    loop {
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => return Ok(key),
            _ => continue,
        }
    }
}

/// Device effects behind the helper activation protocol. Production invokes
/// `flash_bytes_checked` with root privileges; tests inject an in-memory fake.
pub(crate) trait ActivationFlash {
    fn flash(
        &mut self,
        device: &Device,
        bytes: &[u8],
        progress: &mut dyn FnMut(FlashProgress),
        before_write: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()>;
}

struct LiveFlash;

impl ActivationFlash for LiveFlash {
    fn flash(
        &mut self,
        device: &Device,
        bytes: &[u8],
        progress: &mut dyn FnMut(FlashProgress),
        before_write: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        flash_bytes_checked(device, bytes, None, progress, before_write)
    }
}

/// Validate that the helper was entered with an interactive terminal and a
/// private TUI channel. Exposed to unit tests as a pure entry gate.
pub(crate) fn validate_helper_entry(stdin_tty: bool, stderr_tty: bool) -> Result<()> {
    ensure!(stdin_tty && stderr_tty, "interactive terminal required");
    Ok(())
}

fn helper_channel() -> Result<UnixStream> {
    let channel = UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
    channel
        .peer_addr()
        .context("missing private TUI activation connection")?;
    Ok(channel)
}

/// Reviewed single-action activation protocol shared by production and tests.
///
/// The helper independently observes the actual Enter key from the terminal
/// after the TUI has drawn the warning, then accepts one SHA-256 bound image
/// snapshot, revalidates the card again and waits for an explicit pre-write
/// handshake before starting the transfer. The TUI cannot supply a boolean,
/// token or control message that activates the write.
pub(crate) fn run_activation(
    identity: &str,
    mut channel: UnixStream,
    observer: &mut dyn ActivationObserver,
    mut revalidate: impl FnMut(&str) -> Result<Device>,
    flash: &mut dyn ActivationFlash,
) -> Result<()> {
    let mut input = BufReader::new(channel.try_clone()?);
    let device = revalidate(identity)?;
    writeln!(channel, "armed")?;
    channel.flush()?;
    let mut ready = String::new();
    ensure!(
        input.read_line(&mut ready)? != 0 && ready == "ready\n",
        "TUI did not render the activation warning"
    );
    // A fresh key is required after the warning is on screen: discard queued
    // repeats from selection/navigation before the helper starts listening.
    observer.flush_pending()?;
    let key = observer.read_key()?;
    if key.code == KeyCode::Esc
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
    {
        writeln!(channel, "cancelled")?;
        channel.flush()?;
        return Ok(());
    }
    if key.code != KeyCode::Enter
        || key.modifiers.contains(KeyModifiers::CONTROL)
        || key.modifiers.contains(KeyModifiers::ALT)
    {
        writeln!(channel, "key:{}", encode_key(&key))?;
        channel.flush()?;
        return Ok(());
    }
    // Discard held-key repeats queued behind the single activation.
    observer.flush_pending()?;
    writeln!(channel, "activated")?;
    channel.flush()?;
    let bytes = snapshot(&mut input, device.capacity)?;
    let current = revalidate(identity)?;
    let mut writer = channel.try_clone()?;
    let mut progress = |event: FlashProgress| {
        if let Ok(line) = serde_json::to_string(&event) {
            let _ = writeln!(writer, "{line}");
            // A lost display must never interrupt an in-progress write.
            let _ = writer.flush();
        }
    };
    let mut control = channel.try_clone()?;
    let mut before_write = || -> Result<()> {
        writeln!(control, "ready")?;
        control.flush()?;
        let mut answer = [0u8; 9];
        input.read_exact(&mut answer)?;
        ensure!(&answer == b"continue\n", "transfer cancelled");
        Ok(())
    };
    flash
        .flash(&current, &bytes, &mut progress, &mut before_write)
        .context("privileged transfer failed")
}

/// Serve one reviewed single-action activation. The helper independently
/// observes the actual Flash Enter from the terminal after the TUI has
/// rendered the warning and exact path; no path typing or second confirmation
/// prompt exists.
pub(crate) fn serve_activate(identity: &str) -> Result<()> {
    validate_helper_entry(io::stdin().is_terminal(), io::stderr().is_terminal())?;
    let mut channel = helper_channel()?;
    let mut observer = TerminalObserver;
    let mut flash = LiveFlash;
    let outcome = run_activation(
        identity,
        channel.try_clone()?,
        &mut observer,
        revalidate_identity,
        &mut flash,
    );
    if let Err(error) = outcome {
        let _ = writeln!(channel, "error:{error:#}");
        let _ = channel.flush();
        return Err(error);
    }
    Ok(())
}

fn snapshot(mut input: impl Read, capacity: u64) -> Result<Vec<u8>> {
    let mut size = [0; 8];
    input.read_exact(&mut size)?;
    let n = u64::from_be_bytes(size);
    ensure!(
        n > 0 && n <= capacity && n <= raven_image::MAX_FLASH_IMAGE_BYTES,
        "invalid image size"
    );
    let mut digest = [0; 64];
    input.read_exact(&mut digest)?;
    let mut bytes = vec![0; n as usize];
    input.read_exact(&mut bytes)?;
    let mut end = [0; 9];
    input.read_exact(&mut end)?;
    ensure!(
        &end == b"verified\n" && format!("{:x}", Sha256::digest(&bytes)).as_bytes() == digest,
        "incomplete or changed snapshot"
    );
    Ok(bytes)
}

#[cfg(test)]
#[path = "device_session_ut.rs"]
mod tests;
