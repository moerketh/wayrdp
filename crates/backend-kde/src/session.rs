//! The "kde-session" thread: one current-thread tokio runtime driving the
//! extras session for the whole connection (extras `tokio::spawn`s
//! containment-reattach tasks that need a live runtime for ~4 s after each
//! output create).
//!
//! Order matters and is fixed here:
//! 1. create the virtual output, connect PipeWire, kick EIS — frames can
//!    start flowing before the guard settles (first connect < 2 s);
//! 2. engage the layout guard (physical outputs off) — only after the
//!    output exists, as extras requires;
//! 3. loop: resize coalescing, health ticks, capture events;
//! 4. teardown: input off, capture off, guard.finish() (physical outputs
//!    back) BEFORE close_stream() — the reverse leaves a dead shell on the
//!    next connect.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use desk_backend::Size;
use hyperv_rdp_extras::session::{
    heal_output_layout, ModeChangeOutcome, OutputLayoutGuard, VirtualOutputConfig,
    VirtualOutputManager,
};
use tokio::sync::{mpsc::UnboundedReceiver, Notify};

use crate::capture::{self, Command, CommandTx, Offer};
use crate::health::{Action, Health, Observation, Sample};
use crate::input::Input;
use crate::recovery::KSCREEN_NAME;
use crate::resize::{sanitize, Coalescer};
use crate::{preflight, shell};

/// Name passed to zkde `stream_virtual_output` (kscreen: `Virtual-wayrdp`).
pub const OUTPUT_NAME: &str = "wayrdp";
/// extras re-adopts plasmashell containments 0.75 s and 3.25 s after each
/// create and normalizes the origin ~0.5 s later; uniform frames before
/// that are the expected relayout, not a fault.
const CREATE_SETTLE: Duration = Duration::from_millis(4_500);
const TICK: Duration = Duration::from_millis(500);
/// How long frames may arrive at a size other than the one we asked for
/// before it counts as the compositor ignoring the size (a resize's own
/// transition delivers a few old-size frames).
const SIZE_MISMATCH_GRACE: Duration = Duration::from_secs(1);
/// Re-applications of an ignored size per session; past this the session
/// keeps streaming (rdp-core drops the mismatched frames) and says so.
const MAX_SIZE_REASSERTS: u32 = 3;
/// Wait for a previous session's teardown (vmconnect reconnects arrive
/// while the old peer is still tearing down — the normal case).
const LEASE_WAIT: Duration = Duration::from_secs(20);

static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Process-wide: KWin has one `Virtual-wayrdp` identity and the layout
/// guard is global, so only one KDE session may run at a time.
struct Lease;

impl Drop for Lease {
    fn drop(&mut self) {
        SESSION_ACTIVE.store(false, Ordering::SeqCst);
        eprintln!("[backend-kde] teardown: session lease released");
    }
}

async fn claim_lease() -> Option<Lease> {
    let start = Instant::now();
    loop {
        if SESSION_ACTIVE
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Some(Lease);
        }
        if start.elapsed() > LEASE_WAIT {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Shared between the capture session (writer) and the session task.
#[derive(Default)]
pub struct Control {
    pub resize: Mutex<Option<Size>>,
    pub shutdown: AtomicBool,
    pub notify: Notify,
}

impl Control {
    pub fn request_resize(&self, size: Size) {
        *self.resize.lock().unwrap_or_else(|p| p.into_inner()) = Some(size);
        self.notify.notify_one();
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }
}

pub struct Session {
    pub initial: Size,
    pub control: Arc<Control>,
    pub capture: CommandTx,
    pub capture_events: UnboundedReceiver<capture::Event>,
    pub input: Arc<Input>,
}

/// Thread body. Returns when the session is over and torn down.
pub fn run(s: Session) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[backend-kde] session: no tokio runtime: {e}");
            let _ = s.capture.send(Command::Shutdown);
            return;
        }
    };
    rt.block_on(session(s));
}

/// Create (or swap to) the output at `size`, retrying once.
async fn create(mgr: &VirtualOutputManager, size: Size) -> Option<u32> {
    for attempt in 0..2 {
        match mgr
            .recreate_stream(size.width as u16, size.height as u16)
            .await
        {
            Ok(node) => return Some(node),
            Err(e) => {
                eprintln!(
                    "[backend-kde] session: virtual output {}x{} failed (attempt {}): {e:#}",
                    size.width,
                    size.height,
                    attempt + 1
                );
                if format!("{e:#}").contains("zkde_screencast") {
                    eprintln!(
                        "[backend-kde] session: KWin did not offer zkde_screencast_unstable_v1; on KWin builds that check X-KDE-Wayland-Interfaces the binary needs a desktop file granting it (see packaging/desktop/wayrdp.desktop)"
                    );
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
    None
}

struct Live {
    mgr: VirtualOutputManager,
    capture: CommandTx,
    health: Health,
    coalescer: Coalescer,
    /// `None` until the first in-place attempt says whether this KWin can.
    in_place: Option<bool>,
    /// Since when frames have arrived at a size other than the requested.
    mismatch_since: Option<Instant>,
    size_reasserts: u32,
}

impl Live {
    /// Point capture at the output's node. The offer prefers the client's
    /// size: KWin 6.8 resizes a virtual output to the negotiated stream size,
    /// while older KWin streams it at its own fixed size either way.
    fn connected(&mut self, node: u32, size: Size) {
        let now = Instant::now();
        let _ = self.capture.send(Command::Connect {
            node,
            offer: Offer::Prefer(size),
        });
        self.health.observe(Observation::Connected(now));
        self.health
            .observe(Observation::LayoutSettled(now + CREATE_SETTLE));
    }

    async fn recreate(&mut self, size: Size) -> bool {
        match create(&self.mgr, size).await {
            Some(node) => {
                self.connected(node, size);
                self.coalescer.applied(size);
                true
            }
            None => false,
        }
    }

    /// Apply a coalesced resize: in place when KWin can (≥ 6.7: same output
    /// and PipeWire node, no containment churn), else recreate.
    async fn resize(&mut self, size: Size) -> bool {
        eprintln!(
            "[backend-kde] session: resize to {}x{}",
            size.width, size.height
        );
        if self.in_place != Some(false) {
            let outcome = self
                .mgr
                .try_change_mode_in_place(size.width as u16, size.height as u16)
                .await;
            match outcome {
                ModeChangeOutcome::Applied => {
                    self.in_place = Some(true);
                    self.coalescer.applied(size);
                    // KWin 6.8 sizes the output from the stream, so the
                    // stream's preferred size has to move along with it
                    // (KWin <= 6.7 renegotiates on the mode change itself).
                    let _ = self.capture.send(Command::Resize(size));
                    // Same node: the stream renegotiates its format.
                    let now = Instant::now();
                    self.health.observe(Observation::Connected(now));
                    self.health.observe(Observation::LayoutSettled(now));
                    return true;
                }
                // Stable per KWin version: don't ask again.
                ModeChangeOutcome::NotAdvertised | ModeChangeOutcome::Unsupported(_) => {
                    eprintln!(
                        "[backend-kde] session: in-place mode change unavailable ({outcome:?}); resizes recreate the output"
                    );
                    self.in_place = Some(false);
                }
                other => {
                    eprintln!("[backend-kde] session: in-place mode change {other:?}; recreating");
                }
            }
        }
        self.recreate(size).await
    }

    /// Compare a delivered frame size with the requested one and re-apply
    /// the requested size when the compositor keeps ignoring it. `false` =
    /// end the session.
    async fn check_size(&mut self, size: Size, at: Instant) -> bool {
        let want = self.coalescer.current();
        if size == want {
            self.mismatch_since = None;
            return true;
        }
        // A resize is pending: its own transition, not a fault.
        if self.coalescer.deadline().is_some() || self.size_reasserts > MAX_SIZE_REASSERTS {
            return true;
        }
        let since = *self.mismatch_since.get_or_insert(at);
        if at.saturating_duration_since(since) < SIZE_MISMATCH_GRACE {
            return true;
        }
        self.mismatch_since = None;
        self.size_reasserts += 1;
        if self.size_reasserts > MAX_SIZE_REASSERTS {
            eprintln!(
                "[backend-kde] session: KWin still delivers {}x{} instead of {}x{} after {} attempts; giving up (frames of the wrong size are not sent: black screen)",
                size.width, size.height, want.width, want.height, MAX_SIZE_REASSERTS
            );
            return true;
        }
        eprintln!(
            "[backend-kde] session: KWin delivers {}x{} instead of the requested {}x{}; re-applying the size (attempt {}/{})",
            size.width, size.height, want.width, want.height, self.size_reasserts, MAX_SIZE_REASSERTS
        );
        self.resize(want).await
    }

    /// Run one health action. `false` = end the session.
    async fn act(&mut self, action: Action) -> bool {
        match action {
            Action::None => true,
            Action::Heal { escalate } => {
                eprintln!("[backend-kde] health: layout heal (escalate={escalate})");
                let ok = heal_output_layout(KSCREEN_NAME, escalate).await;
                eprintln!("[backend-kde] health: heal done, origin verified: {ok}");
                true
            }
            Action::Recreate => {
                eprintln!("[backend-kde] health: recreating the virtual output");
                let size = self.coalescer.current();
                self.recreate(size).await
            }
            Action::StopHealing => {
                eprintln!(
                    "[backend-kde] health: desktop still blank after healing; giving up on heals (streaming continues)"
                );
                true
            }
            Action::GiveUp => {
                eprintln!("[backend-kde] health: no usable stream; ending the session");
                false
            }
        }
    }
}

async fn session(s: Session) {
    let Session {
        initial,
        control,
        capture,
        mut capture_events,
        input,
    } = s;
    let Some(_lease) = claim_lease().await else {
        eprintln!(
            "[backend-kde] session: previous session did not release in {}s; refusing",
            LEASE_WAIT.as_secs()
        );
        let _ = capture.send(Command::Shutdown);
        return;
    };
    // The peer may have gone while we waited for the previous session.
    if control.shutdown.load(Ordering::SeqCst) {
        eprintln!("[backend-kde] session: client left before the output was created");
        let _ = capture.send(Command::Shutdown);
        return;
    }

    let cfg = VirtualOutputConfig::new(OUTPUT_NAME);
    let (initial, clamped) = sanitize(initial);
    if clamped {
        eprintln!(
            "[backend-kde] session: client size clamped to {}x{}",
            initial.width, initial.height
        );
    }
    let mut live = Live {
        mgr: VirtualOutputManager::with_config(cfg.clone()),
        capture: capture.clone(),
        health: Health::new(),
        coalescer: Coalescer::new(initial),
        in_place: None,
        mismatch_since: None,
        size_reasserts: 0,
    };
    let started = Instant::now();
    let Some(node) = create(&live.mgr, initial).await else {
        let _ = capture.send(Command::Shutdown);
        return;
    };
    live.connected(node, initial);
    input.set_size(initial.width, initial.height);
    input.connect();
    let mut guard = OutputLayoutGuard::engage_with(cfg).await;
    eprintln!(
        "[backend-kde] session: live at {}x{} on node {node} ({} ms)",
        initial.width,
        initial.height,
        started.elapsed().as_millis()
    );
    let settled = Instant::now().max(started + CREATE_SETTLE);
    live.health.observe(Observation::LayoutSettled(settled));
    // Plasma 6.7's folder view breaks on the containment move; one
    // plasmashell restart once the swap has settled rebuilds it (shell.rs).
    let kwin = preflight::kwin_version();
    let mut shell_restart_at = shell::Policy::from_env().restart(kwin).then_some(settled);
    if shell_restart_at.is_some() {
        eprintln!("[backend-kde] session: plasmashell restart scheduled after the swap ({kwin:?})");
    }

    let mut tick = tokio::time::interval(TICK);
    let mut input_noted = false;
    let mut first_frame = true;
    let mut last_sample: Option<Sample> = None;
    let mut input_size = initial;
    loop {
        // Keep input's region choice in step with resizes and recreates.
        let current = live.coalescer.current();
        if current != input_size {
            input_size = current;
            input.set_size(current.width, current.height);
        }
        let due = live.coalescer.deadline();
        tokio::select! {
            _ = control.notify.notified() => {
                if control.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let req = control.resize.lock().unwrap_or_else(|p| p.into_inner()).take();
                if let Some(size) = req {
                    live.coalescer.request(sanitize(size).0, Instant::now());
                }
            }
            ev = capture_events.recv() => {
                let action = match ev {
                    Some(capture::Event::Frame { sample, at, size }) => {
                        if first_frame {
                            first_frame = false;
                            eprintln!(
                                "[backend-kde] capture: first frame {} ms after create",
                                at.saturating_duration_since(started).as_millis()
                            );
                        }
                        // KWin 6.8 creates the virtual output at 1920x1080
                        // whatever size stream_virtual_output asked for, and
                        // rdp-core drops every frame that is not the
                        // negotiated size: a black screen. Its drift
                        // correction cannot help, because the coalescer
                        // already believes the output is at that size.
                        // Re-apply the size (in place on KWin >= 6.7).
                        if !live.check_size(size, at).await {
                            break;
                        }
                        // Transitions only (harness A7 greps "desktop content").
                        if sample != Sample::Skipped && Some(sample) != last_sample {
                            last_sample = Some(sample);
                            eprintln!("[backend-kde] health: desktop content {sample:?}");
                        }
                        live.health.observe(Observation::Frame { sample, at })
                    }
                    Some(capture::Event::StreamLost(at)) => {
                        live.health.observe(Observation::StreamLost(at))
                    }
                    None => Action::GiveUp, // capture thread gone
                };
                if !live.act(action).await {
                    break;
                }
            }
            _ = tick.tick() => {
                if !input_noted && input.input_seen.load(Ordering::Relaxed) {
                    input_noted = true;
                    live.health.observe(Observation::InputInjected);
                }
                let action = live.health.observe(Observation::Tick(Instant::now()));
                if !live.act(action).await {
                    break;
                }
            }
            _ = tokio::time::sleep_until(shell_restart_at.unwrap_or_else(Instant::now).into()),
                if shell_restart_at.is_some() =>
            {
                shell_restart_at = None;
                let t = Instant::now();
                eprintln!("[backend-kde] session: restarting plasmashell (folder view after the swap)");
                let ok = heal_output_layout(KSCREEN_NAME, true).await;
                eprintln!(
                    "[backend-kde] session: plasmashell restart done in {} ms, origin verified: {ok}",
                    t.elapsed().as_millis()
                );
                // The shell repaints over the next seconds: not a fault.
                live.health
                    .observe(Observation::LayoutSettled(Instant::now() + CREATE_SETTLE));
            }
            _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now).into()), if due.is_some() => {
                if let Some(size) = live.coalescer.due(Instant::now()) {
                    if !live.resize(size).await {
                        break;
                    }
                }
            }
        }
    }

    // Teardown, in this exact order.
    eprintln!("[backend-kde] teardown: begin");
    input.shutdown();
    let _ = capture.send(Command::Disconnect);
    guard.finish().await;
    live.mgr.close_stream().await;
    // close_stream only queues the command; give the extras Wayland thread
    // time to flush it before the manager (its sender) drops.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = capture.send(Command::Shutdown);
    eprintln!("[backend-kde] teardown: done");
}
