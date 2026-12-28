// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Interactive terminal frontend. Presentation matches rtop via
//! ratatui-glamour, raven-theme and the shared visual helpers.

pub mod app;
pub mod browser;
pub mod changes;
pub mod chrome;
pub mod customise;
pub mod filesystem;
pub mod flash_tab;
pub mod history;
pub mod inspect_change;
pub mod progress;
pub mod render;
pub mod result;
pub mod theme;

use crate::device_session::{ActivationOutcome, ArmedSession, Session};
use app::{App, ImageRequest, PlanRequest};
use crossterm::{
    event::{self, Event, KeyEventKind},
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use raven_flash_core::{DeployResult, PipelineProgress, run_deploy, run_deploy_with};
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
    Done(Box<Result<DeployResult, String>>),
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
    session: Option<Box<dyn ArmedSession>>,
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
        let _ = sender.send(WorkerMessage::Done(Box::new(result)));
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
pub(crate) struct TerminalModes {
    pub(crate) shell: Termios,
    pub(crate) dashboard: Termios,
}

impl TerminalModes {
    pub(crate) fn handoff<T>(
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

    pub(crate) fn reclaim(&self) -> io::Result<()> {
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

// A cached probe can populate the dashboard only. The session independently
// probes the raw device before confirmation and again before exclusive access.
pub(crate) fn probe_token(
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
        previous.get(key).cloned().ok_or_else(|| {
            anyhow::anyhow!("card authorization required for explicit device access")
        })
    }
}

fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    modes: &TerminalModes,
) -> io::Result<()> {
    let mut backend = crate::linux_backend::LinuxBackend::default();
    run_loop_with_backend(terminal, app, modes, &mut backend)
}

pub(crate) fn run_loop_with_backend(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    modes: &TerminalModes,
    backend: &mut dyn crate::linux_backend::FrontendBackend,
) -> io::Result<()> {
    let watcher = backend.start_watcher();
    let mut armed: Option<Box<dyn ArmedSession>> = None;
    let mut armed_ready = false;
    let mut worker: Option<Worker> = None;
    let mut image_worker: Option<ImageWorker> = None;
    let mut plan_worker: Option<PlanWorker> = None;
    let mut dirty = true;
    let mut last_theme_poll = Instant::now();
    let mut theme_stamp = theme::source_stamp();
    let result = (|| -> io::Result<()> {
        loop {
            if let Some(receiver) = watcher.as_ref() {
                while let Ok(update) = receiver.try_recv() {
                    match update {
                        raven_flash_core::WatcherUpdate::Inventory { media, .. } => {
                            app.apply_media_snapshots(media, None);
                        }
                        raven_flash_core::WatcherUpdate::Removed { path, .. } => {
                            app.remove_device_path(&path);
                        }
                        raven_flash_core::WatcherUpdate::Notice { message, .. } => {
                            app.devices_note = Some(message);
                        }
                    }
                    dirty = true;
                }
            }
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
            if let Some((generation, snapshot, request)) = app.take_media_detail_request() {
                let path = snapshot.path.clone();
                let cancel = raven_flash_core::CancelToken::new();
                let outcome = backend.media_details(&snapshot, request, &cancel);
                app.apply_media_detail(generation, &path, outcome);
                dirty = true;
            }
            if let Some((minimum, prepare)) = app.take_discovery_request() {
                let selected = app
                    .selected_device
                    .as_ref()
                    .map(|device| (device.name.clone(), device.disk_seq));
                let mut authorize =
                    |path: &str, key: &str, probe: bool| -> anyhow::Result<String> {
                        modes.handoff(terminal, || {
                            crate::linux_backend::run_authorize_command(path, key, probe)
                        })?
                    };
                match backend.reconcile(minimum, prepare, selected, &mut authorize) {
                    Ok((devices, note)) => app.set_devices(devices, note),
                    Err(error) => app.set_devices(
                        Vec::new(),
                        Some(format!("Device discovery failed: {error:#}")),
                    ),
                }
                dirty = true;
            }
            if armed.is_none()
                && worker.is_none()
                && plan_worker.is_none()
                && image_worker.is_none()
                && app.ready_for_single_action()
                && let Some(device) = app.arm_single_action()
            {
                let current = app
                    .devices
                    .iter()
                    .find(|current| {
                        current.path == device.path
                            && current.disk_seq == device.disk_seq
                            && current.capacity == device.capacity
                    })
                    .cloned();
                if let Some(current) = current {
                    let minimum = app.image_info().map_or(0, |info| info.size);
                    let terminal_cell = std::cell::RefCell::new(&mut *terminal);
                    let mut authorize =
                        |path: &str, key: &str, probe: bool| -> anyhow::Result<String> {
                            let mut terminal = terminal_cell.borrow_mut();
                            modes.handoff(&mut terminal, || {
                                crate::linux_backend::run_authorize_command(path, key, probe)
                            })?
                        };
                    let mut handoff =
                        |flag: &str,
                         identity: &str|
                         -> anyhow::Result<Option<Box<dyn ArmedSession>>> {
                            anyhow::ensure!(
                                flag == "--card-activate",
                                "unexpected helper operation"
                            );
                            let mut terminal = terminal_cell.borrow_mut();
                            let started =
                                modes.handoff(&mut terminal, || Session::start_armed(identity))?;
                            Ok(started?.map(|session| Box::new(session) as Box<dyn ArmedSession>))
                        };
                    match backend.arm_activation(&current, minimum, &mut authorize, &mut handoff) {
                        Ok(Some(activation)) => {
                            app.apply_authorized_device(activation.device);
                            app.mark_flash_armed();
                            armed = Some(activation.session);
                            armed_ready = false;
                        }
                        Ok(None) => app.cancel_armed_flash(),
                        Err(error) => app.card_session_failed(format!("{error:#}")),
                    }
                    dirty = true;
                }
            }
            if let Some(request) = app.take_worker_request() {
                let cancel = app
                    .cancel_flag
                    .clone()
                    .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
                worker = Some(spawn_worker(request, cancel, None));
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
                            if let Some(finished) = worker.take() {
                                finish_worker(finished, modes)?;
                            }
                            app.finish_deploy(*result);
                            dirty = true;
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            if let Some(finished) = worker.take() {
                                finish_worker(finished, modes)?;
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
            backend
                .set_watcher_claimed(app.progress.is_some() || worker.is_some() || armed.is_some());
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
            if let Some(active) = armed.as_mut() {
                if !armed_ready {
                    if let Err(error) = active.send_ready() {
                        armed = None;
                        app.cancel_armed_flash();
                        app.notice = Some(format!("Flash activation failed: {error:#}"));
                        dirty = true;
                        continue;
                    }
                    armed_ready = true;
                }
                match active.wait_activation() {
                    Ok(ActivationOutcome::Activated) => {
                        let session = armed.take().expect("armed session");
                        armed_ready = false;
                        if app.activate_armed_flash() {
                            let request = app
                                .take_worker_request()
                                .expect("activation creates deployment request");
                            let cancel = app
                                .cancel_flag
                                .clone()
                                .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
                            worker = Some(spawn_worker(request, cancel, Some(session)));
                        } else {
                            drop(session);
                        }
                        dirty = true;
                    }
                    Ok(ActivationOutcome::Cancelled) => {
                        armed = None;
                        armed_ready = false;
                        app.cancel_armed_flash();
                        dirty = true;
                    }
                    Ok(ActivationOutcome::Key(key)) => {
                        armed = None;
                        armed_ready = false;
                        app.handle_forwarded_key(key);
                        dirty = true;
                    }
                    Err(error) => {
                        armed = None;
                        armed_ready = false;
                        app.cancel_armed_flash();
                        app.notice = Some(format!("Flash activation failed: {error:#}"));
                        dirty = true;
                    }
                }
                continue;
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
    drop(armed.take());
    let _ = image_worker.take();
    let _ = plan_worker.take();
    result
}
