// SPDX-License-Identifier: BSD-3-Clause
//! One interactive, single-card transfer. Only the normal user process opens
//! image/overlay paths. The helper owns the terminal during confirmation.
use anyhow::{Context, Result, ensure};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal,
};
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

pub(crate) struct Session {
    child: Child,
    channel: BufReader<UnixStream>,
    identity: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.channel.get_ref().shutdown(std::net::Shutdown::Both);
        let _ = self.child.wait();
    }
}

impl Session {
    pub(crate) fn start(identity: &str) -> Result<Option<(Self, String)>> {
        let (parent, peer) = UnixStream::pair()?;
        // stdin stays attached to the terminal. The private socket on stdout
        // is the only channel for the verified snapshot and progress reports.
        let child = Command::new("/usr/bin/sudo")
            .arg("--")
            .arg(std::env::current_exe()?)
            .args(["--card-session", identity])
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .spawn()?;
        let mut session = Self {
            child,
            channel: BufReader::new(parent),
            identity: identity.into(),
        };
        let mut answer = String::new();
        ensure!(
            session.channel.read_line(&mut answer)? != 0,
            "device authorization cancelled or helper unavailable"
        );
        if let Some(reason) = answer.strip_prefix("error:") {
            anyhow::bail!("{}", reason.trim_end());
        }
        if answer == "\n" {
            return Ok(None);
        }
        Ok(Some((session, answer.trim_end_matches('\n').to_owned())))
    }

    pub(crate) fn transfer(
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
        receive_progress(&mut self.channel, image.info.size, cancel, report)?;
        ensure!(self.child.wait()?.success(), "device session failed");
        Ok(())
    }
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

pub(crate) fn confirm(device: &Device) -> Result<Option<String>> {
    eprintln!(
        "\n{}\nWriting will erase the selected card.",
        device.summary()
    );
    terminal::enable_raw_mode()?;
    eprint!("Type the exact device path, or press Enter or Esc to cancel:\r\n");
    let result = (|| {
        let mut text = String::new();
        loop {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Esc => return Ok(None),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(None);
                }
                KeyCode::Enter if text.is_empty() => return Ok(None),
                KeyCode::Enter if text == device.path => return Ok(Some(text)),
                KeyCode::Enter => {
                    eprint!("\r\nPath does not match the selected card. Try again: \r\n");
                    text.clear();
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(ch) if ch.is_ascii_graphic() && text.len() < 128 => text.push(ch),
                _ => continue,
            }
            eprint!("\r\x1b[2K{text}");
        }
    })();
    terminal::disable_raw_mode()?;
    eprintln!();
    result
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

pub(crate) fn serve(identity: &str) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "interactive terminal required"
    );
    let mut channel = UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
    channel
        .peer_addr()
        .context("missing private TUI connection")?;
    let confirmation = revalidate_identity(identity).and_then(|device| {
        let typed = confirm(&device)?;
        Ok((device, typed))
    });
    let (device, typed) = match confirmation {
        Ok(pair) => pair,
        Err(error) => {
            writeln!(channel, "error:{error:#}")?;
            return Ok(());
        }
    };
    let Some(typed) = typed else {
        writeln!(channel)?;
        return Ok(());
    };
    writeln!(channel, "{typed}")?;
    let result = (|| -> Result<()> {
        let bytes = snapshot(&channel, device.capacity)?;
        let current = revalidate_identity(identity)?;
        ensure!(current.path == typed, "confirmed card changed");
        let mut control = channel.try_clone()?;
        flash_bytes_checked(
            &current,
            &bytes,
            None,
            &mut |event| {
                // After writing begins, always finish verification even if the
                // frontend closes its progress channel.
                if let Ok(line) = serde_json::to_string(&event) {
                    let _ = writeln!(channel, "{line}");
                }
            },
            || {
                writeln!(control, "ready")?;
                let mut answer = [0; 9];
                control.read_exact(&mut answer)?;
                ensure!(&answer == b"continue\n", "transfer cancelled");
                Ok(())
            },
        )
    })();
    if let Err(error) = &result {
        writeln!(channel, "error:{error:#}")?;
        return Ok(());
    }
    result
}

#[cfg(test)]
#[path = "device_session_ut.rs"]
mod tests;
