use super::*;
use std::sync::Arc;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

// A provisional ceiling for the development preview, not a measured hardware limit.
const REFRESH: Duration = Duration::from_millis(125);
const INPUT_QUEUE: usize = 16;
const INPUT_MAX_AGE: Duration = Duration::from_millis(400);
type Pixels = [u8; WIDTH * HEIGHT];
type RenderFrame = (Pixels, bool); // Pixels, and whether a modeset is authorized for this frame.

struct DisplayWorker {
    pixels: watch::Sender<RenderFrame>,
    ready: oneshot::Receiver<bool>,
    ended: oneshot::Receiver<io::Result<()>>,
}
fn display_worker(card: PathBuf, first: Pixels) -> io::Result<DisplayWorker> {
    let (pixels, mut output) = watch::channel((first, true));
    let (initial, ready) = oneshot::channel();
    let (done, ended) = oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("hub-drm".into())
        .spawn(move || {
            let result = (|| {
                let mut display = drm_backend::Display::open(&card)?;
                let mut scratch = output.borrow_and_update().0;
                display.show(&scratch, true)?;
                let _ = initial.send(display.uses_modeset());
                let mut stats_since = Instant::now();
                let mut total_us = 0u128;
                let mut peak_us = 0u128;
                let mut count = 0u32;
                while runtime.block_on(output.changed()).is_ok() {
                    let allow_modeset = {
                        let latest = output.borrow_and_update();
                        scratch.copy_from_slice(&latest.0);
                        latest.1
                    };
                    let begin = Instant::now();
                    display.show(&scratch, allow_modeset)?;
                    let micros = begin.elapsed().as_micros();
                    peak_us = peak_us.max(micros);
                    total_us += micros;
                    count += 1;
                    if stats_since.elapsed() >= Duration::from_secs(5) {
                        let uses_modeset = display.uses_modeset();
                        tracing::debug!(
                            count,
                            mean_us = total_us / u128::from(count),
                            peak_us,
                            modeset = uses_modeset,
                            "DRM output interval"
                        );
                        count = 0;
                        total_us = 0;
                        peak_us = 0;
                        stats_since = Instant::now();
                    }
                }
                Ok(())
            })();
            let _ = done.send(result);
        })?;
    Ok(DisplayWorker {
        pixels,
        ready,
        ended,
    })
}

struct InputRequest {
    action: HubAction,
    posted: Instant,
}
struct InputWorker {
    generation: u64,
    queue: mpsc::Sender<InputRequest>,
    stop: watch::Sender<bool>,
    work: JoinHandle<Result<(), DispatchError>>,
}
impl Drop for InputWorker {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}
impl InputWorker {
    fn start(bus: Arc<ActionDispatcher>, generation: u64) -> Self {
        let (queue, mut rx) = mpsc::channel::<InputRequest>(INPUT_QUEUE);
        let (stop, mut stopped) = watch::channel(false);
        let work = tokio::spawn(async move {
            let mut failure = None;
            loop {
                let message = tokio::select! {
                    biased;
                    _ = stopped.wait_for(|v| *v) => break,
                    message = rx.recv() => match message { Some(message) => message, None => break },
                };
                let expendable = matches!(
                    message.action,
                    HubAction::Input {
                        kind: InputType::Repeat,
                        ..
                    }
                );
                let expired = message.posted.elapsed() >= INPUT_MAX_AGE;
                if expired && expendable {
                    continue;
                }
                if expired
                    && !matches!(
                        message.action,
                        HubAction::Input {
                            kind: InputType::Release,
                            ..
                        }
                    )
                {
                    failure = Some(DispatchError::ExecutionFailed(
                        "Input deadline expired; mirroring stopped".into(),
                    ));
                    break;
                }
                let result = bus
                    .dispatch_at(ActionSource::FlipCtlUi, message.action, generation)
                    .await;
                if let Err(error) = result {
                    failure = Some(error);
                    break; // Don't consume more input after state was lost.
                }
            }
            // Drops queued input and releases every acknowledged Press, even if Release could not be queued.
            drop(rx);
            let cleanup = bus
                .dispatch_at(ActionSource::FlipCtlUi, HubAction::StopMirror, generation)
                .await;
            match failure {
                Some(error) => Err(error),
                None => cleanup.map(|_| ()),
            }
        });
        Self {
            generation,
            queue,
            stop,
            work,
        }
    }
    fn enqueue(&self, action: HubAction) -> bool {
        let expendable = matches!(
            action,
            HubAction::Input {
                kind: InputType::Repeat,
                ..
            }
        );
        self.queue
            .try_send(InputRequest {
                action,
                posted: Instant::now(),
            })
            .is_ok()
            || expendable
    }
}

async fn menu_done(job: &mut Option<JoinHandle<Ui>>) -> Option<Ui> {
    match job {
        Some(job) => job.await.ok(),
        None => std::future::pending().await,
    }
}
async fn input_done(job: &mut Option<InputWorker>) -> Option<Result<(), DispatchError>> {
    match job {
        Some(job) => (&mut job.work).await.ok(),
        None => std::future::pending().await,
    }
}
fn leave(ui: &mut Ui) {
    ui.held.clear();
    ui.mirror = false;
}

pub(super) async fn run(
    bus: Arc<ActionDispatcher>,
    mut frames: watch::Receiver<Option<ScreenFrame128x64>>,
    mut opts: PanelOptions<'_>,
) -> io::Result<()> {
    let back = KeyCode(opts.back_code);
    let escape = KeyCode(opts.esc_code);
    let mut input = open_buttons(opts.event, opts.back_code, opts.esc_code)?;
    let mut ui = Ui::new();
    let mut screen = [0; WIDTH * HEIGHT];
    ui.draw(&mut screen, None);
    let DisplayWorker {
        pixels,
        ready,
        mut ended,
    } = display_worker(opts.card.to_owned(), screen)?;
    ui.mirror_allowed = tokio::select! {
        _ = opts.stop.wait_for(|v| *v) => { drop(pixels); let _ = tokio::time::timeout(Duration::from_millis(400), ended).await; return Ok(()); },
        init = ready => match init {
            Ok(modeset) => !modeset || opts.experimental_drm_mirror,
            Err(_) => return ended.await.unwrap_or_else(|_| Err(io::Error::other("DRM worker exited during setup"))),
        },
    };
    input.grab()?;
    let mut events = input.into_event_stream()?;
    let mut tick = tokio::time::interval(REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut repeat_tick = tokio::time::interval(Duration::from_millis(25));
    repeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = false;
    let mut menu_job = None;
    let mut skip_menu_result = false;
    let mut mirror_job = None::<InputWorker>;
    let mut display_ended = false;
    let outcome = async {
    loop {
        tokio::select! {
            _ = opts.stop.wait_for(|v| *v) => return Ok(()),
            result = &mut ended => {
                display_ended = true;
                return result.unwrap_or_else(|_| Err(io::Error::other("DRM worker exited")));
            },
            updated = menu_done(&mut menu_job) => {
                menu_job = None;
                if let Some(mut updated) = updated {
                    if updated.mirror {
                        let worker = InputWorker::start(bus.clone(), updated.request_generation);
                        if skip_menu_result {
                            worker.stop.send_replace(true);
                            leave(&mut updated);
                        }
                        mirror_job = Some(worker);
                    }
                    if !skip_menu_result { ui = updated; }
                }
                dirty = true;
            }
            result = input_done(&mut mirror_job) => {
                mirror_job = None;
                leave(&mut ui);
                if let Some(Err(error)) = result { ui.result("Mirror ended", &error.to_string()); }
                dirty = true;
            }
            _ = tick.tick(), if dirty || ui.mirror => {
                if ui.mirror && mirror_job.as_ref().is_some_and(|job| job.generation != bus.revision()) {
                    if let Some(worker) = &mirror_job { worker.stop.send_replace(true); }
                    leave(&mut ui);
                    ui.note = "Connection changed".into();
                    dirty = true;
                }
                let frame_dirty = ui.mirror && frames.has_changed().unwrap_or(false);
                if dirty || frame_dirty {
                    let frame = if ui.mirror { frames.borrow_and_update().clone() } else { None };
                    ui.draw(&mut screen, frame.as_ref());
                    pixels.send_if_modified(|previous| {
                        let allow_modeset = !ui.mirror || opts.experimental_drm_mirror;
                        if previous.0 == screen && previous.1 == allow_modeset { return false; }
                        previous.0.copy_from_slice(&screen);
                        previous.1 = allow_modeset;
                        true
                    });
                    dirty = false;
                }
            }
            _ = repeat_tick.tick(), if ui.mirror && !ui.held.is_empty() => {
                if let Some(worker) = &mirror_job {
                    for (key, kind) in repeat(&mut ui.held, Instant::now()) {
                        if !worker.enqueue(HubAction::Input {key, kind}) {
                            worker.stop.send_replace(true);
                            leave(&mut ui);
                            ui.note = "Input busy: releasing keys".into();
                            dirty = true;
                            break;
                        }
                    }
                }
            }
            event = events.next_event() => {
                let EventSummary::Key(_, code, value) = event?.destructure() else { continue; };
                let Some(key) = key(code, back, escape) else { continue; };
                if !ui.mirror {
                    if value != 1 && !(value == 2 && matches!(key, Key::Zero(FlipperKey::Up | FlipperKey::Down))) { continue; }
                    if menu_job.is_some() || mirror_job.is_some() {
                        if key == Key::Esc {
                            skip_menu_result = true;
                            ui.confirm = None;
                            if ui.stack.len() > 1 { ui.stack.pop(); }
                            ui.note = "Leaving view; check operation status".into();
                            dirty = true;
                        }
                        continue;
                    }
                    if matches!(key, Key::Zero(FlipperKey::Up | FlipperKey::Down | FlipperKey::Left | FlipperKey::Back)) {
                        // These paths only mutate local navigation and never call RPC.
                        ui.menu_input(&bus, key, opts.data).await;
                    } else {
                        let mut next = ui.clone();
                        next.request_generation = bus.revision();
                        let data = opts.data.to_owned();
                        let bus = bus.clone();
                        skip_menu_result = false;
                        ui.note = next.working_message(key).into();
                        menu_job = Some(tokio::spawn(async move {
                            next.menu_input(&bus, key, &data).await;
                            next
                        }));
                    }
                    dirty = true;
                } else if let Some(worker) = &mirror_job {
                    let accepted = match (key, value) {
                        (Key::Esc, 1) => {
                            worker.stop.send_replace(true);
                            leave(&mut ui);
                            dirty = true;
                            true
                        }
                        (Key::View, 1) => { ui.two = !ui.two; dirty = true; true }
                        (Key::Edit, 1) => worker.enqueue(HubAction::Screenshot),
                        (Key::Run, 1) => worker.enqueue(HubAction::Record),
                        (Key::Zero(key), 1) => press(&mut ui.held, key, Instant::now())
                            .is_none_or(|kind| worker.enqueue(HubAction::Input {key, kind})),
                        (Key::Zero(key), 0) => release(&mut ui.held, key, Instant::now()).into_iter()
                            .all(|kind| worker.enqueue(HubAction::Input {key, kind})),
                        _ => true,
                    };
                    if !accepted {
                        worker.stop.send_replace(true);
                        leave(&mut ui);
                        ui.note = "Input busy: releasing keys".into();
                        dirty = true;
                    }
                }
            }
        }
    }
    }.await;
    drop(events); // Release evdev grab before waiting for DRM shutdown.
    if let Some(worker) = mirror_job {
        drop(worker);
    }
    if let Some(job) = menu_job {
        // If a StartMirror was already sent, close the stream when the pending operation completes.
        tokio::spawn(async move {
            if let Ok(ui) = job.await {
                if ui.mirror {
                    let _ = bus
                        .dispatch_at(
                            ActionSource::FlipCtlUi,
                            HubAction::StopMirror,
                            ui.request_generation,
                        )
                        .await;
                }
            }
        });
    }
    drop(pixels);
    if !display_ended
        && tokio::time::timeout(Duration::from_millis(400), ended)
            .await
            .is_err()
    {
        tracing::warn!("DRM worker did not restore the display before shutdown deadline");
    }
    outcome
}
