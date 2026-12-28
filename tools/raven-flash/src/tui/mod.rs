// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Interactive terminal frontend. Presentation matches rtop via
//! ratatui-glamour, raven-theme and the shared visual helpers.

pub mod app;
pub mod browser;
pub mod chrome;
pub mod customise;
pub mod flash_tab;
pub mod history;
pub mod progress;
pub mod render;
pub mod result;
pub mod theme;

use crate::device_session::Session;
use app::{App, ImageRequest, Modal, PlanRequest};
use crossterm::{
    event::{self, Event, KeyEventKind},
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use raven_flash_core::{
    DeployResult, PipelineProgress, device_inventory_with, prepare_refresh, run_deploy,
    run_deploy_with,
};
use raven_image::{OpenedImage, open_image};
use raven_overlay::{Plan, plan_image_with_deletions};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};
use std::collections::BTreeMap;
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
    owns_session: bool,
}

struct ImageWorker {
    receiver: Receiver<(ImageRequest, Result<OpenedImage, String>)>,
    handle: Option<JoinHandle<()>>,
}

enum ImageOutcome {
    Value(ImageRequest, Box<Result<OpenedImage, String>>),
    Disconnected,
}

fn spawn_image_worker(request: ImageRequest) -> ImageWorker {
    let (sender, receiver) = channel();
    let handle = thread::spawn(move || {
        let result = open_image(&request.path).map_err(|error| format!("{error:#}"));
        let _ = sender.send((request, result));
    });
    ImageWorker {
        receiver,
        handle: Some(handle),
    }
}

fn finish_image_worker(mut worker: ImageWorker) {
    if let Some(handle) = worker.handle.take() {
        let _ = handle.join();
    }
}

struct PlanWorker {
    receiver: Receiver<(PlanRequest, Result<Plan, String>)>,
    handle: Option<JoinHandle<()>>,
}

fn spawn_plan_worker(request: PlanRequest) -> PlanWorker {
    let (sender, receiver) = channel();
    let handle = thread::spawn(move || {
        let result =
            plan_image_with_deletions(&request.base, &request.overlays, &request.deletions)
                .map_err(|error| error.to_string());
        let _ = sender.send((request, result));
    });
    PlanWorker {
        receiver,
        handle: Some(handle),
    }
}

fn finish_plan_worker(mut worker: PlanWorker) {
    if let Some(handle) = worker.handle.take() {
        let _ = handle.join();
    }
}

fn spawn_worker(
    request: raven_flash_core::DeployRequest,
    cancel: Arc<AtomicBool>,
    session: Option<Session>,
) -> Worker {
    let (sender, receiver) = channel();
    let owns_session = session.is_some();
    let thread_cancel = cancel.clone();
    let handle = thread::spawn(move || {
        let mut report = |sample| {
            let _ = sender.send(WorkerMessage::Progress(sample));
        };
        let result = if let Some(mut session) = session {
            run_deploy_with(
                &request,
                &thread_cancel,
                &mut report,
                |device, image, progress| session.transfer(device, image, &thread_cancel, progress),
            )
        } else {
            run_deploy(&request, &thread_cancel, &mut report)
        }
        .map_err(|error| format!("{error:#}"));
        let _ = sender.send(WorkerMessage::Done(result));
    });
    Worker {
        receiver,
        cancel,
        handle: Some(handle),
        owns_session,
    }
}

// Crossterm caches the original shell mode. Keep that cache intact across
// helper handoffs; another process can change the real tty behind its back.
struct TerminalModes {
    shell: Termios,
    dashboard: Termios,
}

impl TerminalModes {
    fn handoff<T>(
        &self,
        terminal: &mut ratatui::DefaultTerminal,
        operation: impl FnOnce() -> T,
    ) -> io::Result<T> {
        terminal.show_cursor()?;
        crossterm::execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
        tcsetattr(io::stdin(), OptionalActions::Now, &self.shell)?;
        let result = operation();
        self.reclaim()?;
        crossterm::execute!(terminal.backend_mut(), EnterAlternateScreen)?;
        // A fresh screen needs a fresh diff buffer. Avoid Terminal::clear(),
        // which may block waiting for a cursor-position reply from the tty.
        *terminal = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout()))?;
        Ok(result)
    }

    fn reclaim(&self) -> io::Result<()> {
        tcsetattr(io::stdin(), OptionalActions::Now, &self.dashboard)?;
        Ok(())
    }
}

fn finish_worker(mut worker: Worker, modes: &TerminalModes) -> io::Result<()> {
    if let Some(handle) = worker.handle.take() {
        let _ = handle.join();
    }
    // The session waits for sudo on drop. Its final tty reset happens AFTER
    // the confirmation handoff, even on cancellation or a failed deployment.
    if worker.owns_session {
        modes.reclaim()?;
    }
    Ok(())
}

/// Run the interactive TUI until the user quits or the terminal closes.
pub fn run(options: Options) -> io::Result<()> {
    let mut app = App::with_selections(
        options.ascii,
        DashboardTheme::load(),
        options.image,
        options.overlays,
    );
    let shell = tcgetattr(io::stdin())?;
    let mut terminal = ratatui::try_init()?;
    let result = (|| {
        let modes = TerminalModes {
            shell,
            dashboard: tcgetattr(io::stdin())?,
        };
        run_loop(&mut terminal, &mut app, &modes)
    })();
    ratatui::restore();
    result
}

fn terminal_hangup(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
    )
}

fn authorize(
    terminal: &mut ratatui::DefaultTerminal,
    modes: &TerminalModes,
    path: &str,
    key: &str,
    probe: bool,
) -> anyhow::Result<String> {
    let exe = std::env::current_exe()?;
    // Return the terminal to sudo. Never read credentials into the TUI or
    // elevate image composition, the browser, or the interactive application.
    let (operation, flag) = if probe {
        ("inspect", "--probe-card")
    } else {
        ("unmount and inspect", "--unmount-identified-card")
    };
    let output = modes.handoff(terminal, || {
        eprintln!("Raven Flash: authorization required to {operation} {path}.");
        std::process::Command::new("/usr/bin/sudo")
            .arg("--")
            .arg(exe)
            .args([flag, key])
            .stdin(std::process::Stdio::inherit())
            .output()
    })??;
    anyhow::ensure!(
        output.status.success(),
        "{operation} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

// A cached probe can populate the dashboard only. The session independently
// probes the raw device before confirmation and again before exclusive access.
fn probe_token(
    previous: &BTreeMap<String, String>,
    prepared: Option<&(String, String)>,
    key: &str,
    prepare: bool,
    authorize: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    if let Some((prepared_key, token)) = prepared {
        anyhow::ensure!(key == prepared_key, "card changed after preparation");
        Ok(token.clone())
    } else if prepare {
        authorize()
    } else {
        previous
            .get(key)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("press r to authorize card access"))
    }
}

fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    modes: &TerminalModes,
) -> io::Result<()> {
    let mut worker: Option<Worker> = None;
    let mut image_worker: Option<ImageWorker> = None;
    let mut plan_worker: Option<PlanWorker> = None;
    let mut dirty = true;
    let mut last_theme_poll = Instant::now();
    let mut theme_stamp = theme::source_stamp();
    let mut probes = BTreeMap::new();
    let result = (|| -> io::Result<()> {
        loop {
            if let Some(request) = app.take_image_request() {
                drop(image_worker.take());
                image_worker = Some(spawn_image_worker(request));
                dirty = true;
            }
            let image_outcome =
                image_worker
                    .as_ref()
                    .and_then(|active| match active.receiver.try_recv() {
                        Ok((request, result)) => {
                            Some(ImageOutcome::Value(request, Box::new(result)))
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => None,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            Some(ImageOutcome::Disconnected)
                        }
                    });
            if let Some(outcome) = image_outcome {
                if let Some(finished) = image_worker.take() {
                    finish_image_worker(finished);
                }
                match outcome {
                    ImageOutcome::Value(request, result) => {
                        app.apply_image_result(request, *result);
                    }
                    ImageOutcome::Disconnected => {
                        if let Some(request) = app.pending_image_request() {
                            app.apply_image_result(
                                request,
                                Err("image verification worker terminated".into()),
                            );
                        }
                    }
                }
                dirty = true;
            }
            if let Some(request) = app.take_plan_request() {
                drop(plan_worker.take());
                plan_worker = Some(spawn_plan_worker(request));
                dirty = true;
            }
            let plan_outcome =
                plan_worker
                    .as_ref()
                    .and_then(|active| match active.receiver.try_recv() {
                        Ok((request, result)) => Some(Ok((request, result))),
                        Err(std::sync::mpsc::TryRecvError::Empty) => None,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(())),
                    });
            if let Some(outcome) = plan_outcome {
                if let Some(finished) = plan_worker.take() {
                    finish_plan_worker(finished);
                }
                match outcome {
                    Ok((request, result)) => app.apply_plan_result(request, result),
                    Err(()) => {
                        if let Some(request) = app.pending_plan_request() {
                            app.apply_plan_result(
                                request,
                                Err("overlay planning worker terminated".into()),
                            );
                        }
                    }
                }
                dirty = true;
            }
            if let Some((minimum, prepare)) = app.take_discovery_request() {
                let mut failed = false;
                let mut prepared = BTreeMap::new();
                if prepare {
                    let selected = app
                        .selected_device
                        .as_ref()
                        .map(|device| (device.name.as_str(), device.disk_seq));
                    app.notice = Some(
                        match prepare_refresh(minimum, selected, |path, key| {
                            authorize(terminal, modes, path, key, false)
                                .and_then(|output| {
                                    let (key, token) = output.split_once(':').ok_or_else(|| {
                                        anyhow::anyhow!("invalid preparation response")
                                    })?;
                                    prepared.insert(
                                        path.to_owned(),
                                        (key.to_owned(), token.to_owned()),
                                    );
                                    Ok(())
                                })
                                .inspect_err(|_| failed = true)
                        }) {
                            Ok(Some(path)) => format!("{path} unmounted. Destinations refreshed."),
                            Ok(None) => "SD cards refreshed.".into(),
                            Err(error) => format!("Refresh: {error:#}"),
                        },
                    );
                }
                let previous = std::mem::take(&mut probes);
                match device_inventory_with(minimum, |path, key| {
                    anyhow::ensure!(!failed, "authorization cancelled or failed");
                    let token = probe_token(&previous, prepared.get(path), key, prepare, || {
                        authorize(terminal, modes, path, key, true)
                    })
                    .inspect_err(|_| failed = prepare)?;
                    probes.insert(key.to_owned(), token.clone());
                    Ok(token)
                }) {
                    Ok((devices, notes)) => {
                        probes.retain(|_, token| {
                            devices.iter().any(|d| {
                                d.authorized_identity().and_then(|id| id.rsplit(':').next())
                                    == Some(token.as_str())
                            })
                        });
                        let note = (!notes.is_empty()).then(|| notes.join("\n"));
                        app.set_devices(devices, note);
                    }
                    Err(error) => {
                        probes.clear();
                        app.set_devices(
                            Vec::new(),
                            Some(format!("Device discovery failed: {error}")),
                        )
                    }
                }
                dirty = true;
            }
            let mut session = None;
            if let Some(Modal::ConfirmDevice { device, .. }) = &app.modal
                && let Some(identity) = app.devices.iter().find_map(|current| {
                    (current.path == device.path && device.same_snapshot(current))
                        .then(|| current.authorized_identity().map(str::to_owned))
                        .flatten()
                })
            {
                let result = modes.handoff(terminal, || Session::start(&identity))?;
                match result {
                    Ok(Some((authorized, typed))) => {
                        app.confirm_authorized(typed);
                        if app.progress.is_some() {
                            session = Some(authorized);
                        } else {
                            drop(authorized);
                            modes.reclaim()?;
                            app.card_session_failed(
                                "Confirmed destination no longer matches the selection.".into(),
                            );
                        }
                    }
                    Ok(None) => app.confirm_authorized(String::new()),
                    Err(error) => {
                        probes.clear();
                        app.card_session_failed(format!("{error:#}"));
                    }
                }
                dirty = true;
            }
            if let Some(request) = app.take_worker_request() {
                let cancel = app
                    .cancel_flag
                    .clone()
                    .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
                worker = Some(spawn_worker(request, cancel, session));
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
                            if app.progress.as_ref().is_some_and(|p| p.request.flash) {
                                probes.clear();
                            }
                            if let Some(finished) = worker.take() {
                                finish_worker(finished, modes)?;
                            }
                            app.finish_deploy(result);
                            dirty = true;
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            if let Some(finished) = worker.take() {
                                finish_worker(finished, modes)?;
                                probes.clear();
                                app.finish_deploy(Err(
                                    "worker terminated without reporting a result".into(),
                                ));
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
            if app.progress.is_some() {
                app.update_progress_clock();
                if worker.is_some() {
                    dirty = true;
                }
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
            let timeout = if worker.is_some()
                || image_worker.is_some()
                || plan_worker.is_some()
                || app.image_verification_pending()
                || app.plan_recalculation_pending()
            {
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
    let _ = image_worker.take();
    let _ = plan_worker.take();
    result
}
