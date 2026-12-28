// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Interactive terminal frontend. Presentation matches rtop via
//! ratatui-glamour, raven-theme and the shared visual helpers.

pub mod app;
pub mod render;
pub mod theme;

use app::App;
use crossterm::{
    event::{self, Event, KeyEventKind},
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use raven_flash_core::{
    DeployResult, PipelineProgress, device_inventory, prepare_refresh, run_deploy,
};
use std::io;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, channel},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use theme::DashboardTheme;

/// Options supplied by the command line.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Optional base image selected on startup.
    pub image: Option<PathBuf>,
    /// Optional overlays selected on startup.
    pub overlays: Vec<PathBuf>,
    /// ASCII border/glyph mode.
    pub ascii: bool,
}

enum WorkerMessage {
    Progress(PipelineProgress),
    Done(Result<DeployResult, String>),
}

struct Worker {
    receiver: Receiver<WorkerMessage>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn spawn_worker(request: raven_flash_core::DeployRequest, cancel: Arc<AtomicBool>) -> Worker {
    let (sender, receiver) = channel();
    let thread_cancel = cancel.clone();
    let handle = thread::spawn(move || {
        let result = run_deploy(&request, &thread_cancel, &mut |sample| {
            let _ = sender.send(WorkerMessage::Progress(sample));
        })
        .map_err(|error| error.to_string());
        let _ = sender.send(WorkerMessage::Done(result));
    });
    Worker {
        receiver,
        cancel,
        handle: Some(handle),
    }
}

/// Run the interactive TUI until the user quits or the terminal closes.
pub fn run(options: Options) -> io::Result<()> {
    let mut app = App::with_selections(
        options.ascii,
        DashboardTheme::load(),
        options.image,
        options.overlays,
    );
    let mut terminal = ratatui::try_init()?;
    let result = run_loop(&mut terminal, &mut app);
    ratatui::restore();
    result
}

fn terminal_hangup(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
    )
}

fn authorize_unmount(
    terminal: &mut ratatui::DefaultTerminal,
    path: &str,
    key: &str,
) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    // Return the terminal to sudo. Never read credentials into the TUI or
    // elevate image composition, the browser, or the interactive application.
    ratatui::restore();
    eprintln!("Raven Flash: authorization required to unmount {path}.");
    let result = std::process::Command::new("/usr/bin/sudo")
        .arg("--")
        .arg(exe)
        .args(["--unmount-identified-card", key])
        .status();
    *terminal = ratatui::try_init()?;
    anyhow::ensure!(result?.success(), "{path}: unmount denied or failed");
    Ok(())
}

fn run_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> io::Result<()> {
    let mut worker: Option<Worker> = None;
    let mut dirty = true;
    let mut last_theme_poll = Instant::now();
    let mut theme_stamp = theme::source_stamp();
    let result = (|| -> io::Result<()> {
        loop {
            if let Some((minimum, prepare)) = app.take_discovery_request() {
                if prepare {
                    let selected = app
                        .selected_device
                        .and_then(|i| app.devices.get(i))
                        .map(|d| (d.name.as_str(), d.disk_seq));
                    app.notice = Some(
                        match prepare_refresh(minimum, selected, |path, key| {
                            authorize_unmount(terminal, path, key)
                        }) {
                            Ok(Some(path)) => format!("{path} unmounted. Destinations refreshed."),
                            Ok(None) => "SD cards refreshed.".into(),
                            Err(error) => format!("Refresh: {error:#}"),
                        },
                    );
                }
                match device_inventory(minimum) {
                    Ok((devices, notes)) => {
                        let note = (!notes.is_empty()).then(|| notes.join("\n"));
                        app.set_devices(devices, note);
                    }
                    Err(error) => app.set_devices(
                        Vec::new(),
                        Some(format!("Device discovery failed: {error}")),
                    ),
                }
                dirty = true;
            }
            if let Some(request) = app.take_worker_request() {
                let cancel = app
                    .cancel_flag
                    .clone()
                    .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
                worker = Some(spawn_worker(request, cancel));
                dirty = true;
            }
            if let Some(active) = worker.as_ref() {
                loop {
                    match active.receiver.try_recv() {
                        Ok(WorkerMessage::Progress(sample)) => {
                            app.apply_progress(sample);
                            dirty = true;
                        }
                        Ok(WorkerMessage::Done(result)) => {
                            app.finish_deploy(result);
                            if let Some(mut finished) = worker.take()
                                && let Some(handle) = finished.handle.take()
                            {
                                let _ = handle.join();
                            }
                            dirty = true;
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            if worker.is_some() {
                                app.finish_deploy(Err(
                                    "worker terminated without reporting a result".into(),
                                ));
                                if let Some(mut finished) = worker.take()
                                    && let Some(handle) = finished.handle.take()
                                {
                                    let _ = handle.join();
                                }
                                dirty = true;
                            }
                            break;
                        }
                    }
                }
            }
            if app.should_quit {
                return Ok(());
            }
            if dirty {
                crossterm::queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
                let draw = terminal
                    .draw(|frame| render::render(frame, app))
                    .map(|_| ());
                let flush = crossterm::execute!(terminal.backend_mut(), EndSynchronizedUpdate);
                draw?;
                flush?;
                dirty = false;
            }
            let timeout = if worker.is_some() {
                Duration::from_millis(30)
            } else {
                Duration::from_millis(250)
            };
            match event::poll(timeout) {
                Ok(true) => match event::read() {
                    Ok(Event::Resize(_, _)) => dirty = true,
                    Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                        app.on_key(key);
                        dirty = true;
                    }
                    Ok(_) => {}
                    Err(error) if terminal_hangup(&error) => return Ok(()),
                    Err(error) => return Err(error),
                },
                Ok(false) => {}
                Err(error) if terminal_hangup(&error) => return Ok(()),
                Err(error) => return Err(error),
            }
            if last_theme_poll.elapsed() >= Duration::from_secs(1) {
                last_theme_poll = Instant::now();
                let stamp = theme::source_stamp();
                if stamp != theme_stamp {
                    theme_stamp = stamp;
                    app.theme = DashboardTheme::load();
                    dirty = true;
                }
            }
        }
    })();
    if result.is_err()
        && let Some(active) = worker.as_ref()
    {
        active.cancel.store(true, Ordering::Relaxed);
    }
    if let Some(mut finished) = worker.take() {
        finished.cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = finished.handle.take() {
            let _ = handle.join();
        }
    }
    result
}
