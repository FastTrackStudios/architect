//! The app's side (feature `host`), without a UI: process views' sessions
//! and their frames as textures of the device that paints them.
//!
//! - [`Session`] is one running view program: started with a socket
//!   pair, read by a thread of its own, its liveness ([`Status`]) and its
//!   latest frames kept for whichever widget shows it. Sessions live in
//!   [`sessions`] by key (a pane id), not in a component, so a pane that
//!   moves (a new tab group, a split, another window) shows the same
//!   program without restarting it.
//! - [`Importer`] is what the app's widget calls from its paint: it says
//!   hello with the pane's size and the window's GPU adapter, imports the
//!   program's frames into the painting window's own wgpu device
//!   (dma-bufs or `IOSurface`s in place, or uploads from shared memory),
//!   hands back the newest as a texture of that device, and releases each
//!   frame when it no longer needs it. Its imports are kept per device:
//!   two windows are two devices, and a texture of one is never handed to
//!   the other.
//!
//! On architect `main` the widget and the pane around it are here too
//! (Blitz, Dioxus); lean has no UI, so a session asks for a redraw
//! through a plain callback ([`Session::attach_wake`]) instead of a
//! window.
//!
//! The app never waits for the program: every send is a message on a
//! socket, every receive happens on the session's thread. A program that
//! hangs leaves its last frame up; one that dies leaves its session
//! [`Status::Stopped`] with why.

use std::collections::{HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::gpu;
use crate::shm;
use crate::sock::Socket;
use crate::view::{ThemeTokens, ViewInput};
use crate::wire::{self, ToGuest, ToHost, Transport};

/// What a session calls to ask the window showing it to draw again.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

// ── Frame times ──────────────────────────────────────────────────────

/// How long the last frames took: the last [`FrameStats::KEPT`]. Cheap
/// to clone; every clone is the same record.
#[derive(Clone, Default)]
pub struct FrameStats(Arc<Mutex<Times>>);

#[derive(Default)]
struct Times {
    last: VecDeque<Duration>,
    frames: u64,
}

/// [`FrameStats`] now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameSummary {
    /// Frames ever recorded.
    pub frames: u64,
    /// Of the last ones kept: the median, the 99th percentile and the
    /// slowest.
    pub p50: Duration,
    pub p99: Duration,
    pub max: Duration,
}

impl std::fmt::Debug for FrameStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FrameStats").field(&self.summary()).finish()
    }
}

impl FrameStats {
    /// Frames kept for the percentiles.
    pub const KEPT: usize = 1024;

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, took: Duration) {
        let mut t = lock(&self.0);
        if t.last.len() == Self::KEPT {
            t.last.pop_front();
        }
        t.last.push_back(took);
        t.frames = t.frames.saturating_add(1);
    }

    #[must_use]
    pub fn summary(&self) -> FrameSummary {
        let t = lock(&self.0);
        let mut sorted: Vec<Duration> = t.last.iter().copied().collect();
        sorted.sort_unstable();
        FrameSummary {
            frames: t.frames,
            p50: percentile(&sorted, 50),
            p99: percentile(&sorted, 99),
            max: sorted.last().copied().unwrap_or_default(),
        }
    }
}

/// The nearest-rank `p`th percentile of `sorted`.
fn percentile(sorted: &[Duration], p: usize) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let rank = sorted.len().saturating_mul(p).div_ceil(100).max(1);
    sorted
        .get(rank.saturating_sub(1))
        .copied()
        .unwrap_or_default()
}

// ── Sessions ─────────────────────────────────────────────────────────

/// A view program: what to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub path: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Its working directory (an extension's package); the app's when
    /// `None`.
    pub dir: Option<PathBuf>,
    /// What it is now (an extension's: its file's size and time and the
    /// copy loaded): [`session`] with another stamp starts it again.
    pub stamp: String,
    /// How it is started again when it dies.
    pub restart: Restart,
}

impl Program {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            args: Vec::new(),
            env: Vec::new(),
            dir: None,
            stamp: String::new(),
            restart: Restart::never(),
        }
    }

    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }

    #[must_use]
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.dir = Some(dir.into());
        self
    }

    #[must_use]
    pub fn stamp(mut self, stamp: impl Into<String>) -> Self {
        self.stamp = stamp.into();
        self
    }

    #[must_use]
    pub const fn restart(mut self, restart: Restart) -> Self {
        self.restart = restart;
        self
    }
}

/// How a program that died is started again: as a process extension's
/// (`architect-extensions`' `process::Restart`, the same numbers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restart {
    /// How many times in a row; then it waits for [`Session::restart`]
    /// (the pane's Restart button).
    pub attempts: u32,
    /// The first wait, doubled each attempt up to `max_backoff`.
    pub backoff: Duration,
    pub max_backoff: Duration,
    /// Running this long counts as having started well: the attempts
    /// start over.
    pub stable: Duration,
}

impl Default for Restart {
    fn default() -> Self {
        Self {
            attempts: 3,
            backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(10),
            stable: Duration::from_secs(30),
        }
    }
}

impl Restart {
    /// Never on its own: only [`Session::restart`] starts it again.
    #[must_use]
    pub fn never() -> Self {
        Self {
            attempts: 0,
            ..Self::default()
        }
    }

    fn wait(&self, attempt: u32) -> Duration {
        self.backoff
            .saturating_mul(1_u32 << attempt.saturating_sub(1).min(16))
            .min(self.max_backoff)
    }
}

/// A view program's liveness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Started, no frame yet.
    Starting,
    Running,
    /// Gone, and why (its exit, a signal, a broken message).
    Stopped(String),
}

/// The last frame's buffers the program announced, with their
/// descriptors or surfaces (kept so a new widget can import them again).
struct Announced {
    message: ToHost,
    fds: Vec<OwnedFd>,
    /// macOS: the slots' `IOSurface`s ([`Transport::IoSurface`]).
    #[cfg(target_os = "macos")]
    surfaces: Vec<crate::surface::IoSurface>,
}

/// What came beside a message: descriptors, and on macOS the surfaces
/// the program sent the rendezvous for it.
#[derive(Default)]
struct Beside {
    fds: Vec<OwnedFd>,
    #[cfg(target_os = "macos")]
    surfaces: Vec<crate::surface::IoSurface>,
}

/// How long the session waits for a program's surfaces once it has read
/// the message announcing them (they travel on another channel).
#[cfg(target_os = "macos")]
const SURFACES_WITHIN: Duration = Duration::from_secs(2);

/// Whether a window's `device` can take frames the GPU shares: a dma-buf
/// importer on Linux; a Metal device on macOS, with this process's
/// `IOSurface` rendezvous registered.
fn zero_copy(device: &wgpu::Device) -> bool {
    #[cfg(target_os = "macos")]
    let reachable = crate::surface::Rendezvous::get().is_some();
    #[cfg(target_os = "linux")]
    let reachable = true;
    reachable && gpu::can_share(device)
}

/// The rendezvous stops taking surfaces from `pid` (its program ended).
// On Linux there is no rendezvous and the body is empty, which clippy
// would make `const`; the macOS body can't be.
#[cfg_attr(target_os = "linux", allow(clippy::missing_const_for_fn))]
fn forget_pid(pid: Option<u32>) {
    #[cfg(target_os = "macos")]
    if let (Some(pid), Some(r)) = (pid, crate::surface::Rendezvous::get()) {
        r.forget(pid);
    }
    #[cfg(target_os = "linux")]
    let _ = pid;
}

#[derive(Debug, Clone, Copy)]
struct Arrived {
    buffers: u64,
    slot: u8,
    /// The frame's number, as the program counts them.
    seq: u64,
    /// When the input event this frame shows was sent.
    sent: Option<Instant>,
}

struct State {
    status: Status,
    /// Starts so far: a widget that saw an older one starts over.
    generation: u64,
    socket: Option<Arc<Socket>>,
    child: Option<Child>,
    pid: Option<u32>,
    buffers: Option<Announced>,
    frames: VecDeque<Arrived>,
    /// The generation the program was said hello to.
    hello: Option<u64>,
    /// The last size it was told.
    size: Option<(u32, u32, f32)>,
    theme: ThemeTokens,
    /// When each input event was sent, by number, until a frame shows it.
    sent: VecDeque<(u64, Instant)>,
    input_seq: u64,
    /// When the oldest input with no frame since was sent.
    unanswered: Option<Instant>,
    transport: Option<Transport>,
    frames_shown: u64,
    /// The window's GPU adapter, as told to the program.
    adapter: Option<String>,
    /// When it was last started, and the restarts in a row since it last
    /// ran well.
    started: Option<Instant>,
    attempts: u32,
    /// Stopped by the app ([`Session::stop`]): not started again.
    ended: bool,
    /// Ended for good ([`retire`]), and why: its Restart answers that
    /// instead of starting it (a grant taken back, its extension gone).
    retired: Option<String>,
}

/// What a session measured.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    /// The program's frame times: recording, Vello, its GPU's wait.
    pub render: FrameStats,
    /// From an input event's send to the arrival of the frame that
    /// shows it.
    pub input_to_frame: FrameStats,
    /// From an input event's send to the paint that draws that frame.
    pub input_to_paint: FrameStats,
    /// The widget's own paint (imports, uploads, the scene).
    pub host_paint: FrameStats,
}

/// One view program and what it showed last.
pub struct Session {
    key: String,
    program: Mutex<Program>,
    /// Since when no pane shows it ([`park`]).
    parked: Mutex<Option<Instant>>,
    state: Mutex<State>,
    wake: Mutex<Option<Wake>>,
    stats: Stats,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("key", &self.key)
            .field("program", &*lock(&self.program))
            .finish_non_exhaustive()
    }
}

/// A snapshot of a session, for a status line or an action.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub status: Status,
    pub pid: Option<u32>,
    pub generation: u64,
    pub transport: Option<Transport>,
    pub size: Option<(u32, u32)>,
    pub frames: u64,
    pub render: FrameSummary,
    pub input_to_frame: FrameSummary,
    pub input_to_paint: FrameSummary,
    pub host_paint: FrameSummary,
    /// An input event has waited this long for a frame.
    pub waiting: Option<Duration>,
    /// The GPU adapter both sides draw on.
    pub adapter: Option<String>,
}

/// Past this, a program that hasn't answered input is "not responding".
pub const HANG: Duration = Duration::from_secs(1);

/// The sessions by key.
pub fn sessions() -> &'static Mutex<HashMap<String, Arc<Session>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<Session>>>> = OnceLock::new();
    SESSIONS.get_or_init(Mutex::default)
}

/// The session for `key`, started with `program` if there is none, and
/// started again with it if it ran another (a new stamp: a development
/// copy rebuilt, another copy loaded).
pub fn session(key: &str, program: &Program) -> Arc<Session> {
    let mut all = sessions().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(s) = all.get(key) {
        let s = s.clone();
        drop(all);
        let changed = {
            let mut have = lock(&s.program);
            let changed = *have != *program;
            if changed {
                *have = program.clone();
            }
            changed
        };
        if changed {
            s.restart();
        }
        return s;
    }
    let s = Session::start(key, program.clone());
    all.insert(key.to_owned(), s.clone());
    s
}

/// The session for `key`, if there is one.
#[must_use]
pub fn find(key: &str) -> Option<Arc<Session>> {
    lock(sessions()).get(key).cloned()
}

/// Every session's key.
#[must_use]
pub fn keys() -> Vec<String> {
    lock(sessions()).keys().cloned().collect()
}

/// How long no pane has shown `key`'s session ([`park`]); `None` while
/// one does, or when there is no such session.
#[must_use]
pub fn away(key: &str) -> Option<Duration> {
    find(key).and_then(|s| lock(&s.parked).map(|at| at.elapsed()))
}

/// Says no pane shows `key`'s session now (its pane closed, or is moving
/// to another tab group or window): [`reap`] stops it once it has been so
/// for longer than it allows.
pub fn park(key: &str) {
    if let Some(s) = find(key) {
        lock(&s.parked).get_or_insert_with(Instant::now);
    }
}

/// Says a pane shows `key`'s session again.
pub fn unpark(key: &str) {
    if let Some(s) = find(key) {
        *lock(&s.parked) = None;
    }
}

/// Stops `key`'s program and forgets its session.
pub fn end(key: &str) {
    retire(key, "stopped by the app");
}

/// Stops `key`'s program for good and forgets its session: a pane still
/// holding it says `why`, and its Restart starts nothing (the pane that
/// opens next asks again).
pub fn retire(key: &str, why: &str) {
    let gone = lock(sessions()).remove(key);
    if let Some(s) = gone {
        s.stop();
        lock(&s.state).status = Status::Stopped(why.to_owned());
        lock(&s.state).retired = Some(why.to_owned());
        s.wake();
    }
}

/// Stops and forgets each session `keep` says no to (given its key), and
/// each no pane has shown for longer than `parked` (the pane closed).
/// Returns the keys ended.
pub fn reap(parked: Duration, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let all: Vec<(String, Arc<Session>)> = lock(sessions())
        .iter()
        .map(|(k, s)| (k.clone(), s.clone()))
        .collect();
    let mut ended = Vec::new();
    for (key, s) in all {
        let away = lock(&s.parked).is_some_and(|at| at.elapsed() > parked);
        if away || !keep(&key) {
            end(&key);
            ended.push(key);
        }
    }
    ended
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    /// `program` started for `key`.
    #[must_use]
    pub fn start(key: &str, program: Program) -> Arc<Self> {
        let session = Arc::new(Self {
            key: key.to_owned(),
            program: Mutex::new(program),
            parked: Mutex::new(None),
            state: Mutex::new(State {
                status: Status::Starting,
                generation: 0,
                socket: None,
                child: None,
                pid: None,
                buffers: None,
                frames: VecDeque::new(),
                hello: None,
                size: None,
                theme: ThemeTokens::default(),
                sent: VecDeque::new(),
                input_seq: 0,
                unanswered: None,
                transport: None,
                frames_shown: 0,
                adapter: None,
                started: None,
                attempts: 0,
                ended: false,
                retired: None,
            }),
            wake: Mutex::new(None),
            stats: Stats::default(),
        });
        session.restart();
        session
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    #[must_use]
    pub const fn stats(&self) -> &Stats {
        &self.stats
    }

    /// The program it runs.
    #[must_use]
    pub fn program(&self) -> Program {
        lock(&self.program).clone()
    }

    /// Stops the program if it runs, and starts it again (its restarts in
    /// a row start over).
    pub fn restart(self: &Arc<Self>) {
        lock(&self.state).attempts = 0;
        self.start_again();
    }

    fn start_again(self: &Arc<Self>) {
        let program = self.program();
        let mut state = lock(&self.state);
        if let Some(why) = state.retired.clone() {
            state.status = Status::Stopped(why);
            drop(state);
            self.wake();
            return;
        }
        state.ended = false;
        if let Some(mut child) = state.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        forget_pid(state.pid);
        state.generation = state.generation.saturating_add(1);
        state.socket = None;
        state.buffers = None;
        state.frames.clear();
        state.hello = None;
        state.size = None;
        state.sent.clear();
        state.unanswered = None;
        state.transport = None;
        state.pid = None;
        let generation = state.generation;
        match spawn(&program) {
            Ok((child, socket)) => {
                state.status = Status::Starting;
                state.started = Some(Instant::now());
                state.pid = Some(child.id());
                state.child = Some(child);
                state.socket = Some(socket.clone());
                drop(state);
                let session = self.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("process-view {}", self.key))
                    .spawn(move || session.read(&socket, generation));
            }
            Err(e) => {
                state.status =
                    Status::Stopped(format!("could not start {}: {e}", program.path.display()));
            }
        }
        self.wake();
    }

    /// Stops the program; the session stays, stopped.
    pub fn stop(&self) {
        let mut state = lock(&self.state);
        if let Some(mut child) = state.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        forget_pid(state.pid);
        state.socket = None;
        state.ended = true;
        // Its reader sees an older generation and says nothing more.
        state.generation = state.generation.saturating_add(1);
        state.status = Status::Stopped("stopped by the app".into());
        drop(state);
        self.wake();
    }

    /// The session's thread: every message from the program until it
    /// closes its end.
    fn read(self: &Arc<Self>, socket: &Socket, generation: u64) {
        let reason = loop {
            match socket.recv() {
                Ok(Some((bytes, fds))) => match ToHost::decode(&bytes) {
                    Ok(message) => {
                        let beside = Beside {
                            #[cfg(target_os = "macos")]
                            surfaces: self.surfaces(&message),
                            fds,
                        };
                        if !self.arrived(generation, message, beside) {
                            return;
                        }
                    }
                    Err(e) => break format!("a broken message: {e}"),
                },
                Ok(None) => break String::new(),
                Err(e) => break format!("its socket failed: {e}"),
            }
        };
        let mut state = lock(&self.state);
        if state.generation != generation {
            return;
        }
        let exit = state.child.as_mut().and_then(wait_briefly);
        state.child = None;
        state.socket = None;
        forget_pid(state.pid);
        let why = match (exit, reason.is_empty()) {
            (Some(exit), true) => exit,
            (Some(exit), false) => format!("{reason}; {exit}"),
            (None, _) if reason.is_empty() => "it closed the view".into(),
            (None, _) => reason,
        };
        let policy = lock(&self.program).restart;
        if state
            .started
            .is_some_and(|at| at.elapsed() >= policy.stable)
        {
            state.attempts = 0;
        }
        let again = !state.ended && state.attempts < policy.attempts;
        if again {
            state.attempts = state.attempts.saturating_add(1);
        }
        let attempt = state.attempts;
        state.status = Status::Stopped(if again {
            format!(
                "{why}; starting it again ({attempt} of {})",
                policy.attempts
            )
        } else {
            why
        });
        drop(state);
        self.wake();
        if again {
            std::thread::sleep(policy.wait(attempt));
            let current = {
                let state = lock(&self.state);
                state.generation == generation && !state.ended
            };
            if current {
                self.start_again();
            }
        }
    }

    /// The surfaces the program sent for buffers `message` announces
    /// (macOS, [`Transport::IoSurface`]); none for any other message. Waits
    /// for them without holding the session's state.
    #[cfg(target_os = "macos")]
    fn surfaces(&self, message: &ToHost) -> Vec<crate::surface::IoSurface> {
        let ToHost::Buffers {
            id,
            transport: Transport::IoSurface,
            ..
        } = *message
        else {
            return Vec::new();
        };
        let pid = lock(&self.state).pid;
        pid.zip(crate::surface::Rendezvous::get())
            .and_then(|(pid, r)| r.take(pid, id, SURFACES_WITHIN))
            .unwrap_or_default()
    }

    /// One message from the program; false once this generation is over.
    fn arrived(&self, generation: u64, message: ToHost, beside: Beside) -> bool {
        let mut state = lock(&self.state);
        if state.generation != generation {
            return false;
        }
        match message {
            ToHost::Buffers { transport, .. } => {
                state.transport = Some(transport);
                state.frames.clear();
                state.buffers = Some(Announced {
                    message,
                    fds: beside.fds,
                    #[cfg(target_os = "macos")]
                    surfaces: beside.surfaces,
                });
            }
            ToHost::Frame {
                buffers,
                slot,
                seq,
                input,
                render_us,
            } => {
                state.status = Status::Running;
                self.stats
                    .render
                    .record(Duration::from_micros(u64::from(render_us)));
                let sent = sent_at(&mut state.sent, input);
                if let Some(at) = sent {
                    self.stats.input_to_frame.record(at.elapsed());
                }
                if input >= state.input_seq {
                    state.unanswered = None;
                }
                state.frames.push_back(Arrived {
                    buffers,
                    slot,
                    seq,
                    sent,
                });
            }
        }
        drop(state);
        self.wake();
        true
    }

    /// Asks the window to draw again.
    fn wake(&self) {
        let wake = lock(&self.wake).clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    /// What asks the window the session's widget is in to draw again,
    /// called when a frame arrives or the session's status changes (on
    /// the session's thread, or whichever thread changed it).
    pub fn attach_wake(&self, wake: Option<Wake>) {
        *lock(&self.wake) = wake;
    }

    /// Whether frames arrived that no paint has taken yet: the window
    /// should draw again.
    #[must_use]
    pub fn has_frames(&self) -> bool {
        !lock(&self.state).frames.is_empty()
    }

    fn send(&self, message: &ToGuest) {
        let socket = lock(&self.state).socket.clone();
        if let (Some(socket), Ok(bytes)) = (socket, message.encode()) {
            // A program that stopped reading: the reader thread notices
            // when it exits; nothing here waits for it.
            let _ = socket.send(&bytes, &[]);
        }
    }

    /// One input event for the program.
    pub fn input(&self, input: ViewInput) {
        let seq = {
            let mut state = lock(&self.state);
            state.input_seq = state.input_seq.saturating_add(1);
            let seq = state.input_seq;
            let now = Instant::now();
            state.sent.push_back((seq, now));
            while state.sent.len() > 256 {
                state.sent.pop_front();
            }
            state.unanswered.get_or_insert(now);
            seq
        };
        self.send(&ToGuest::Input { seq, input });
    }

    /// The app's theme, sent when it changed.
    pub fn theme(&self, theme: ThemeTokens) {
        let changed = {
            let mut state = lock(&self.state);
            let changed = state.theme != theme;
            state.theme = theme.clone();
            changed && state.hello.is_some()
        };
        if changed {
            self.send(&ToGuest::Theme(theme));
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let state = lock(&self.state);
        let size = state.buffers.as_ref().and_then(|b| match b.message {
            ToHost::Buffers { width, height, .. } => Some((width, height)),
            ToHost::Frame { .. } => None,
        });
        Snapshot {
            status: state.status.clone(),
            pid: state.pid,
            generation: state.generation,
            transport: state.transport,
            size,
            frames: state.frames_shown,
            render: self.stats.render.summary(),
            input_to_frame: self.stats.input_to_frame.summary(),
            input_to_paint: self.stats.input_to_paint.summary(),
            host_paint: self.stats.host_paint.summary(),
            waiting: state.unanswered.map(|at| at.elapsed()),
            adapter: state.adapter.clone(),
        }
    }
}

/// Starts `program` with its end of a socket pair.
fn spawn(program: &Program) -> std::io::Result<(Child, Arc<Socket>)> {
    let (host, guest) = Socket::pair()?;
    let mut command = Command::new(&program.path);
    command
        .args(&program.args)
        .envs(program.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null());
    crate::sock::hand_to(&mut command, &guest);
    if let Some(dir) = &program.dir {
        command.current_dir(dir);
    }
    let child = command.spawn()?;
    // Only the program holds its end now: its exit closes the socket.
    drop(guest);
    // macOS: its surfaces are taken, and no one else's in its name.
    #[cfg(target_os = "macos")]
    if let Some(r) = crate::surface::Rendezvous::get() {
        r.expect(child.id());
    }
    Ok((child, Arc::new(host)))
}

impl Session {
    /// Says hello to the program with no window: `width` × `height`, the
    /// GPU `adapter` to draw on, frames over shared memory. What a host
    /// with no window does (a test, a headless check); a pane's widget
    /// says hello itself. Again after a restart.
    pub fn greet_without_window(&self, width: u32, height: u32, adapter: wire::Adapter) {
        let theme = {
            let mut state = lock(&self.state);
            if state.hello == Some(state.generation) || state.socket.is_none() {
                return;
            }
            state.hello = Some(state.generation);
            state.size = Some((width, height, 1.0));
            state.adapter = Some(adapter.name.clone());
            state.theme.clone()
        };
        self.send(&ToGuest::Hello {
            version: wire::VERSION,
            width,
            height,
            scale: 1.0,
            adapter,
            zero_copy: false,
            theme,
        });
    }

    /// With no window: takes every frame that arrived, gives each slot
    /// back and asks for the next (as a pane's paint does). How many.
    pub fn take_frames_without_window(&self) -> usize {
        let taken: Vec<Arrived> = {
            let mut state = lock(&self.state);
            let taken: Vec<Arrived> = state.frames.drain(..).collect();
            state.frames_shown = state
                .frames_shown
                .saturating_add(u64::try_from(taken.len()).unwrap_or(u64::MAX));
            taken
        };
        for f in &taken {
            self.send(&ToGuest::Release {
                buffers: f.buffers,
                slot: f.slot,
            });
        }
        if !taken.is_empty() {
            self.send(&ToGuest::Tick);
        }
        taken.len()
    }
}

/// When input `seq` was sent, forgetting it and every one before it.
fn sent_at(sent: &mut VecDeque<(u64, Instant)>, seq: u64) -> Option<Instant> {
    let mut at = None;
    while let Some(&(s, t)) = sent.front() {
        if s > seq {
            break;
        }
        if s == seq {
            at = Some(t);
        }
        sent.pop_front();
    }
    at
}

/// How `child` ended, if it did within a moment.
fn wait_briefly(child: &mut Child) -> Option<String> {
    use std::os::unix::process::ExitStatusExt as _;
    for _ in 0..50 {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(match (status.code(), status.signal()) {
                (Some(code), _) => format!("it exited with status {code}"),
                (None, Some(signal)) => format!("it was killed (signal {signal})"),
                (None, None) => "it exited".into(),
            });
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

// ── The frames, per device ───────────────────────────────────────────

/// The newest frame, as a texture of the device that asked for it.
#[derive(Debug, Clone)]
pub struct Frame {
    /// The texture to draw (RGBA8, [`gpu::FORMAT`]), of the device given
    /// to [`Importer::paint`]. Draw it at its own size, clipped to the
    /// pane: while a resize is under way the old frame stays sharp.
    pub texture: wgpu::Texture,
    /// The frame's number, as the program counts them.
    pub seq: u64,
    pub width: u32,
    pub height: u32,
}

/// The set of buffers the program announced last, as imported.
struct Buffers {
    id: u64,
    size: (u32, u32),
    memory: Memory,
}

enum Memory {
    /// Textures the GPU shares (a dma-buf, an `IOSurface` per slot):
    /// each device makes its own over the same memory.
    Gpu,
    /// The program's shared memory, which each device uploads from.
    Shm {
        map: shm::Shared,
        stride: u32,
        /// With more than one device: the newest frame's bytes, kept so a
        /// device that didn't paint it can upload it after its slot was
        /// released.
        last: Option<(u64, Vec<u8>)>,
    },
}

/// One device's textures of the buffers `buffers`.
struct OnDevice {
    /// The device (kept alive while its textures are, so its key is not
    /// reused).
    _device: wgpu::Device,
    buffers: u64,
    textures: Textures,
}

/// A device's identity across wgpu instances.
///
/// `wgpu::Device`'s own `Eq`/`Hash` compare its id, which is unique only
/// within one `wgpu::Instance`: two windows with an instance each can
/// have devices that compare equal, and a texture of one must never be
/// handed to the other. The address of the device's backend object is
/// unique among live devices, whichever instance made them; the importer
/// keeps each device it caches alive, so an address is not reused under
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DeviceKey {
    /// The platform backend's device object (Metal on macOS, Vulkan on
    /// Linux), by address.
    Hal(usize),
    /// Any other backend: wgpu's own identity.
    Wgpu(wgpu::Device),
}

impl DeviceKey {
    fn of(device: &wgpu::Device) -> Self {
        #[cfg(target_os = "macos")]
        // SAFETY: only the address of the backend's device is read; the
        // guard is dropped before anything else uses the device.
        let raw = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }
            .map(|d| std::ptr::from_ref::<wgpu::hal::metal::Device>(&d).addr());
        #[cfg(target_os = "linux")]
        // SAFETY: as above.
        let raw = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }
            .map(|d| std::ptr::from_ref::<wgpu::hal::vulkan::Device>(&d).addr());
        raw.map_or_else(|| Self::Wgpu(device.clone()), Self::Hal)
    }
}

enum Textures {
    /// One per slot, the program's own memory.
    Slots(Vec<wgpu::Texture>),
    /// One that frames are uploaded into, and which frame it holds.
    Upload {
        texture: wgpu::Texture,
        seq: Option<u64>,
    },
}

/// A session's frames for a widget: what the app's widget calls from its
/// paint, with the device (and queue) of the window painting.
///
/// It does what main's Blitz widget does without drawing: hello (once
/// per start, with the painting device's adapter and whether it can
/// import GPU-shared frames), the size when it changes, an expose for a
/// new widget; the announced buffers imported into the device (asking
/// for shared memory again if the device can't import them); the newest
/// frame taken, the others released, the one before the shown one
/// released a frame later (the GPU may still read it), a shared-memory
/// slot released as soon as it is uploaded; and a tick once a frame is
/// shown, so the program draws the next one.
///
/// Imports are kept per device (its backend device object, so devices of
/// two `wgpu::Instance`s never mix): a pane moved to another window, or
/// two windows painting, each get textures of their own device.
pub struct Importer {
    session: Arc<Session>,
    generation: u64,
    buffers: Option<Buffers>,
    devices: HashMap<DeviceKey, OnDevice>,
    /// The slot drawn before the current one (the GPU may still read it).
    shown: VecDeque<(u64, u8)>,
    /// The slot drawn, and its frame's number.
    current: Option<(u64, u8, u64)>,
    fresh: bool,
}

impl std::fmt::Debug for Importer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Importer")
            .field("session", &self.session)
            .field("devices", &self.devices.len())
            .finish_non_exhaustive()
    }
}

impl Importer {
    #[must_use]
    pub fn new(session: Arc<Session>) -> Self {
        Self {
            session,
            generation: 0,
            buffers: None,
            devices: HashMap::new(),
            shown: VecDeque::new(),
            current: None,
            fresh: true,
        }
    }

    /// The session it shows.
    #[must_use]
    pub const fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// Whether a frame arrived that no paint has taken: draw again.
    #[must_use]
    pub fn wants_paint(&self) -> bool {
        self.session.has_frames()
    }

    /// Forgets `device`'s textures (its window closed, or its surfaces
    /// were destroyed). The frames held stay held.
    pub fn forget_device(&mut self, device: &wgpu::Device) {
        self.devices.remove(&DeviceKey::of(device));
    }

    /// One paint of the pane on `device` (with its `queue` and the
    /// `adapter` it is on, [`gpu::adapter_info`]), `size` its physical
    /// pixels and scale: the newest frame as a texture of `device`, or
    /// `None` while there is none to draw (draw the pane's background).
    pub fn paint(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        adapter: &wire::Adapter,
        (width, height, scale): (u32, u32, f32),
    ) -> Option<Frame> {
        let began = Instant::now();
        let generation = lock(&self.session.state).generation;
        if generation != self.generation {
            self.forget_all();
            self.generation = generation;
            self.fresh = true;
        }
        if width > 0 && height > 0 {
            self.greet(device, adapter, (width, height, scale));
        }
        self.import(device, adapter);
        self.take_frame(device, queue);
        let frame = self.frame(device, queue);
        self.session.stats.host_paint.record(began.elapsed());
        frame
    }

    fn release(&self, (buffers, slot): (u64, u8)) {
        self.session.send(&ToGuest::Release { buffers, slot });
    }

    /// Every device's textures and the buffers, as for a new program.
    fn forget_all(&mut self) {
        self.buffers = None;
        self.devices.clear();
        self.shown.clear();
        self.current = None;
    }

    /// Hello (once per start), or an expose (a new widget for a running
    /// program), and the size when it changed.
    fn greet(
        &mut self,
        device: &wgpu::Device,
        adapter: &wire::Adapter,
        (width, height, scale): (u32, u32, f32),
    ) {
        let (hello, resize, theme) = {
            let mut state = lock(&self.session.state);
            let hello = state.hello != Some(state.generation) && state.socket.is_some();
            if hello {
                state.hello = Some(state.generation);
                state.size = Some((width, height, scale));
                state.adapter = Some(adapter.name.clone());
            }
            let resize = !hello && state.size != Some((width, height, scale));
            if resize {
                state.size = Some((width, height, scale));
            }
            (hello, resize, state.theme.clone())
        };
        if hello {
            self.session.send(&ToGuest::Hello {
                version: wire::VERSION,
                width,
                height,
                scale,
                adapter: adapter.clone(),
                zero_copy: zero_copy(device),
                theme,
            });
        } else if resize {
            self.session.send(&ToGuest::Resize {
                width,
                height,
                scale,
            });
        } else if self.fresh {
            self.session.send(&ToGuest::Expose);
        }
        self.fresh = false;
    }

    /// The announced buffers in `device`, if they are new to it.
    fn import(&mut self, device: &wgpu::Device, adapter: &wire::Adapter) {
        let key = DeviceKey::of(device);
        let state = lock(&self.session.state);
        let Some(announced) = &state.buffers else {
            return;
        };
        let (message, fds) = (&announced.message, &announced.fds);
        #[cfg(target_os = "macos")]
        let surfaces = announced.surfaces.clone();
        let ToHost::Buffers {
            id,
            transport,
            width,
            height,
            slots,
            stride,
            offset,
            modifier,
        } = *message
        else {
            return;
        };
        let new_set = self.buffers.as_ref().is_none_or(|b| b.id != id);
        if !new_set && self.devices.get(&key).is_some_and(|d| d.buffers == id) {
            return;
        }
        let dup: Vec<OwnedFd> = fds.iter().filter_map(|fd| fd.try_clone().ok()).collect();
        drop(state);
        if new_set {
            self.forget_all();
        } else {
            self.devices.remove(&key);
        }
        let textures = match transport {
            Transport::Dmabuf | Transport::IoSurface => {
                // Each slot's texture of this device, in place.
                #[cfg(target_os = "linux")]
                let textures = (transport == Transport::Dmabuf).then(|| {
                    dup.into_iter()
                        .take(usize::from(slots))
                        .map(|fd| {
                            gpu::import_dmabuf(
                                device,
                                fd,
                                (width, height),
                                (stride, offset, modifier),
                            )
                        })
                        .collect::<Vec<_>>()
                });
                #[cfg(target_os = "macos")]
                let textures = (transport == Transport::IoSurface).then(|| {
                    let _ = (dup, stride, offset, modifier);
                    surfaces
                        .iter()
                        .take(usize::from(slots))
                        .map(|surface| gpu::import_surface(device, surface))
                        .collect::<Vec<_>>()
                });
                let textures: Vec<wgpu::Texture> = textures
                    .into_iter()
                    .flatten()
                    .map_while(Result::ok)
                    .collect();
                if textures.len() != usize::from(slots) {
                    // This device can't import them: ask for shared memory.
                    self.fallback(adapter, (width, height));
                    return;
                }
                if new_set {
                    self.buffers = Some(Buffers {
                        id,
                        size: (width, height),
                        memory: Memory::Gpu,
                    });
                }
                Textures::Slots(textures)
            }
            Transport::Shm => {
                if new_set {
                    let Some(fd) = dup.into_iter().next() else {
                        return;
                    };
                    let Some(len) = u64::from(stride)
                        .checked_mul(u64::from(height))
                        .and_then(|l| l.checked_mul(u64::from(slots)))
                        .and_then(|l| usize::try_from(l).ok())
                    else {
                        return;
                    };
                    // A read-only mapping of the program's frames, `len`
                    // long as it announced (a shorter file is refused).
                    let Ok(map) = shm::Shared::map(fd, len, false) else {
                        return;
                    };
                    self.buffers = Some(Buffers {
                        id,
                        size: (width, height),
                        memory: Memory::Shm {
                            map,
                            stride,
                            last: None,
                        },
                    });
                }
                Textures::Upload {
                    texture: gpu::upload_texture(device, width, height),
                    seq: None,
                }
            }
        };
        let joined = !new_set;
        self.devices.insert(
            key,
            OnDevice {
                _device: device.clone(),
                buffers: id,
                textures,
            },
        );
        // Another device for frames already shared in memory: it has no
        // picture until the next frame, so ask for one now.
        if joined
            && self
                .buffers
                .as_ref()
                .is_some_and(|b| matches!(b.memory, Memory::Shm { .. }))
        {
            self.session.send(&ToGuest::Expose);
        }
    }

    /// Says hello again without GPU-shared frames: the program switches
    /// to shared memory.
    fn fallback(&self, adapter: &wire::Adapter, (width, height): (u32, u32)) {
        let (scale, theme) = {
            let state = lock(&self.session.state);
            (state.size.map_or(1.0, |s| s.2), state.theme.clone())
        };
        self.session.send(&ToGuest::Hello {
            version: wire::VERSION,
            width,
            height,
            scale,
            adapter: adapter.clone(),
            zero_copy: false,
            theme,
        });
    }

    /// The newest frame of the imported buffers: shown (uploaded first
    /// from shared memory into `device`'s texture), the others released.
    fn take_frame(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let Some(buffers) = &mut self.buffers else {
            return;
        };
        let (id, (width, height)) = (buffers.id, buffers.size);
        let arrived: Vec<Arrived> = {
            let mut state = lock(&self.session.state);
            state.frames.drain(..).collect()
        };
        let Some(newest) = arrived.iter().rev().find(|f| f.buffers == id).copied() else {
            return;
        };
        for f in &arrived {
            if f.buffers == id && f.slot != newest.slot {
                self.session.send(&ToGuest::Release {
                    buffers: f.buffers,
                    slot: f.slot,
                });
            }
        }
        let several = self.devices.len() > 1;
        match &mut buffers.memory {
            Memory::Gpu => {
                if let Some((b, s, _)) =
                    self.current
                        .replace((newest.buffers, newest.slot, newest.seq))
                {
                    self.shown.push_back((b, s));
                }
                while self.shown.len() > 1 {
                    if let Some((buffers, slot)) = self.shown.pop_front() {
                        self.session.send(&ToGuest::Release { buffers, slot });
                    }
                }
            }
            Memory::Shm { map, stride, last } => {
                let slot_len = u64::from(*stride).saturating_mul(u64::from(height));
                let start = usize::try_from(slot_len.saturating_mul(u64::from(newest.slot)))
                    .unwrap_or(usize::MAX);
                let len = usize::try_from(slot_len).unwrap_or(usize::MAX);
                // SAFETY: the program doesn't write this slot until it is
                // released below.
                if let Some(bytes) = unsafe { map.bytes(start, len) } {
                    if let Some(OnDevice {
                        buffers: on,
                        textures: Textures::Upload { texture, seq },
                        ..
                    }) = self.devices.get_mut(&DeviceKey::of(device))
                        && *on == id
                    {
                        upload(queue, texture, bytes, *stride, (width, height));
                        *seq = Some(newest.seq);
                    }
                    *last = several.then(|| (newest.seq, bytes.to_vec()));
                }
                // `write_texture` copied it: the slot is free again.
                self.session.send(&ToGuest::Release {
                    buffers: newest.buffers,
                    slot: newest.slot,
                });
                self.current = Some((newest.buffers, newest.slot, newest.seq));
            }
        }
        let mut state = lock(&self.session.state);
        state.frames_shown = state.frames_shown.saturating_add(1);
        drop(state);
        // Shown: the program may draw the next one.
        self.session.send(&ToGuest::Tick);
        // The frames skipped since count too: the paint shows them.
        if let Some(at) = arrived.iter().filter_map(|f| f.sent).min() {
            self.session.stats.input_to_paint.record(at.elapsed());
        }
    }

    /// The current frame as a texture of `device`.
    fn frame(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) -> Option<Frame> {
        let (buffers_id, slot, seq) = self.current?;
        let buffers = self.buffers.as_ref()?;
        if buffers.id != buffers_id {
            return None;
        }
        let (width, height) = buffers.size;
        let on = self.devices.get_mut(&DeviceKey::of(device))?;
        if on.buffers != buffers_id {
            return None;
        }
        let texture = match &mut on.textures {
            Textures::Slots(slots) => slots.get(usize::from(slot))?.clone(),
            Textures::Upload { texture, seq: have } => {
                if *have != Some(seq)
                    && let Memory::Shm {
                        stride,
                        last: Some((kept, bytes)),
                        ..
                    } = &buffers.memory
                    && *kept == seq
                {
                    upload(queue, texture, bytes, *stride, (width, height));
                    *have = Some(seq);
                }
                // An older frame of this device's is still a picture;
                // none yet is not.
                have.as_ref()?;
                texture.clone()
            }
        };
        let seq = match &on.textures {
            Textures::Upload { seq: Some(s), .. } => *s,
            _ => seq,
        };
        Some(Frame {
            texture,
            seq,
            width,
            height,
        })
    }
}

/// One frame's bytes (`stride` apart) into `texture`.
fn upload(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    bytes: &[u8],
    stride: u32,
    (width, height): (u32, u32),
) {
    queue.write_texture(
        texture.as_image_copy(),
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

impl Drop for Importer {
    fn drop(&mut self) {
        // The pane went (or moved): the program may draw into these again.
        let held: Vec<(u64, u8)> = self
            .shown
            .drain(..)
            .chain(self.current.take().map(|(b, s, _)| (b, s)))
            .collect();
        for held in held {
            self.release(held);
        }
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// The pane's line: the program, its frames and its latency.
#[must_use]
pub fn status_line(s: &Snapshot) -> String {
    let transport = match s.transport {
        Some(Transport::Dmabuf) => "dma-buf",
        Some(Transport::IoSurface) => "IOSurface",
        Some(Transport::Shm) => "shared memory",
        None => "–",
    };
    let size = s
        .size
        .map_or_else(|| "–".into(), |(w, h)| format!("{w}×{h}"));
    let state = match &s.status {
        Status::Starting => "starting",
        Status::Running => "running",
        Status::Stopped(_) => "stopped",
    };
    format!(
        "{state} · pid {} · {transport} {size} · {} frames · guest p50 {:.2} ms · input→frame p50 {:.2} / p99 {:.2} ms · input→paint p50 {:.2} ms · host paint p50 {:.3} ms",
        s.pid.map_or_else(|| "–".into(), |p| p.to_string()),
        s.frames,
        ms(s.render.p50),
        ms(s.input_to_frame.p50),
        ms(s.input_to_frame.p99),
        ms(s.input_to_paint.p50),
        ms(s.host_paint.p50),
    )
}
