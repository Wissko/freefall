//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.
//!
//! A client with an app UI (`ClientConfig::confirm_ui`, the persistent app in
//! `app`) shows each confirmation to the user and answers it with
//! [`Client::answer_confirm`]; the UI learns what to show from
//! [`Client::take_app_events`]. Only the app's own controls resume a stop,
//! change Drive consent or answer a confirmation: nothing the brain sends can.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::owner;
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, UserEvent, UserEventKind};
use crate::transport::{Incoming, Transport};

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.2".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    /// What a client without UI answers to every confirmation.
    pub confirm: ConfirmPolicy,
    /// An app UI answers confirmations: each `confirm.request` waits as a
    /// [`PendingConfirm`] ([`AppEvent::Confirm`]) for [`Client::answer_confirm`]
    /// instead of the `confirm` policy's answer at once. Anything but the
    /// user's yes is a no: no answer in time, Esc twice, Stop, a takeover, the
    /// task's end, the client's end.
    pub confirm_ui: bool,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
    /// The token the launcher started the brain with. Set: `start` sends
    /// the owner proof and fails unless the brain proves the same token, so
    /// nothing is captured for a program that only holds the port.
    pub owner_token: Option<String>,
    /// After the user answers a confirmation in the app UI, their pointer
    /// moving away from it is no takeover for this long (s). Their clicks,
    /// keys and scrolls still are, and Esc twice still stops.
    /// [`TAKEOVER_GRACE_S`] by default.
    pub takeover_grace_s: f64,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            confirm_ui: false,
            platform: platform_of(client_name).map(str::to_string),
            owner_token: None,
            takeover_grace_s: TAKEOVER_GRACE_S,
        }
    }
}

/// `start` with an owner token, when the brain did not prove it holds it.
pub const NOT_OURS: &str = "brain not verified: the program at the brain's address did not prove it is the brain \
     this launch started, so nothing was sent. Another program may hold the port; close Freefall and start it again";

/// The brain's close reason when it serves only the app that started it
/// (in the brain's server/__init__.py).
const OWNER_ONLY_REASON: &str = "serves only the app that started it";

/// Said instead of a bare close when another Freefall's brain holds the port.
pub const ANOTHER_FREEFALL: &str = "another Freefall is running, and its brain serves only the Freefall that started it, \
     so this run sent nothing. Close that Freefall first (on Windows, the \"Freefall brain\" window on the taskbar), \
     then start Freefall again";

fn closed(reason: Option<String>) -> String {
    match reason {
        Some(r) => format!("brain closed the session: {r}"),
        None => "brain closed the session".into(),
    }
}

/// A session refused because another Freefall started the brain gets the
/// plain words; any other error stays as it is.
fn another_freefall(error: String) -> String {
    if error.contains(OWNER_ONLY_REASON) {
        ANOTHER_FREEFALL.into()
    } else {
        error
    }
}

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;

/// Where the OS pointer is now (global points), for `client.state`.
pub type PointerSource = Box<dyn FnMut() -> Option<Point>>;

/// The longest a confirmation waits for the user, as long as the brain itself
/// waits (it sends `countdown_s` 60): a shorter countdown wins.
pub const CONFIRM_WAIT_MAX_S: f64 = 60.0;

/// How much sooner than the brain a confirmation ends here (s). The brain
/// starts counting when it sends the question, a turn and the way here
/// earlier; the user's answer goes back the same way. A yes given in time
/// here is then one the brain still waits for.
pub const CONFIRM_MARGIN_S: f64 = 1.0;

/// How long after the user answers a question in the app UI their pointer
/// moves are no takeover (s): their hand leaves the question's window while
/// the agent already goes on.
pub const TAKEOVER_GRACE_S: f64 = 1.5;

/// The error a command gets when the brain sent it before it heard that the
/// user took over: it never runs.
pub const TOOK_OVER_ERROR: &str = "the user took over";

/// Why a stop latched or a confirmation closed, in the words the app UI shows.
pub mod reasons {
    pub const ESC_TWICE: &str = "Esc pressed twice";
    pub const STOP: &str = "Stop pressed";
    pub const TOOK_OVER: &str = "you took over";
    pub const TASK_ENDED: &str = "the task ended";
    pub const TIMED_OUT: &str = "no answer in time";
    pub const APPROVED: &str = "you approved";
    pub const DECLINED: &str = "you declined";
    /// A yes while stopped counts as a no.
    pub const STOPPED: &str = "Freefall is stopped";
    pub const CLOSED: &str = "the session ended";
    /// The user-input monitor is gone, so nothing sees Esc twice any more:
    /// the stop stays, and Resume is refused, until the monitor is back
    /// ([`MONITOR_RESTORED`]) or Freefall starts again.
    pub const MONITOR_LOST: &str = crate::safety::MONITOR_LOST;
    /// The user-input monitor is back after it was lost (the app put its
    /// hooks back): the stop stays until the user resumes, as after Esc twice.
    pub const MONITOR_RESTORED: &str = "Freefall watches for Esc twice again";
    /// Asked while the agent held a mouse button (a drag): the button is let
    /// go and the step denied at once, since it can no longer run as asked.
    /// The question never shows.
    pub const MID_DRAG: &str = "the agent held a mouse button when it asked";
    /// Asked while the agent held a key other than Shift, Ctrl, Alt or Win
    /// (Return, Backspace, a letter): let go for the question and pressed
    /// again after a yes, it would act a second time before the step ran.
    /// Every held key is let go and the step denied at once; the question
    /// never shows.
    pub const HELD_KEY: &str = "the agent held a key that acts when it goes down";
    /// The keys the agent held could not be let go before the question
    /// showed: nobody can tell what is still down, so the step is denied at
    /// once and the question never shows.
    pub const NOT_LET_GO: &str = "Freefall could not let go of the keys the agent held";
    /// The user's yes came after the question's time was up: it counts as no.
    pub const TOO_LATE: &str = "your answer came after the time was up";
}

/// A `confirm.request` the app UI shows until the user answers or it closes.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingConfirm {
    pub confirm_id: String,
    pub cmd_id: Option<String>,
    /// What the brain wants to do: the line, its target, the keys held.
    pub summary: String,
    /// Seconds the user has to answer: the brain's countdown, at most
    /// [`CONFIRM_WAIT_MAX_S`], less [`CONFIRM_MARGIN_S`] since the brain
    /// started counting first. No answer in time is a no.
    pub countdown_s: f64,
}

/// What the app UI shows, oldest first ([`Client::take_app_events`]).
#[derive(Clone, Debug, PartialEq)]
pub enum AppEvent {
    /// The brain's label: Thinking, Working, Waiting for you, Listening, Paused.
    Label(String),
    /// A `say` line for the user.
    Say(String),
    /// An error the brain reported, in its words.
    Error(String),
    /// The brain asks before an action: show it until it closes.
    Confirm(PendingConfirm),
    /// A confirmation was answered or ended; anything but the user's yes is a no.
    ConfirmClosed {
        confirm_id: String,
        approved: bool,
        reason: String,
    },
    /// Esc twice or Stop: nothing runs until the user resumes in the app.
    Stopped { reason: String },
    /// The user resumed after a stop.
    Resumed,
    /// The user's own input took over while the agent acted.
    TookOver,
}

/// A confirmation waiting for the user, and when no answer becomes a no.
struct Pending {
    confirm: PendingConfirm,
    /// On the session clock ([`Client::now`]).
    deadline: f64,
    /// Keys the agent held when the brain asked, let go of before the
    /// question showed: they go down again just before the line it asks
    /// about, if the user approves it. Modifiers only: a question asked while
    /// the agent held any other key is a no at once ([`reasons::HELD_KEY`]).
    parked: Vec<String>,
}

/// Frame mappings are kept by count, never by age. A line the user approves
/// arrives with the frame the brain planned it on, and one act plans every
/// line on its first frame: each line that asks may wait up to
/// [`CONFIRM_WAIT_MAX_S`] while idle frames go on, so a frame several
/// minutes old is still needed. A mapping is six numbers: the newest 4096
/// are over an hour of idle frames at one a second, and minutes at ten.
const KEEP_FRAMES: usize = 4096;
const KEEP_TABLES: usize = 8;
/// The questions that ran out of time lately: a yes for one of them still
/// tells the UI it came too late.
const KEEP_TIMED_OUT: usize = 16;

/// A frame that went out: its seq, and how its pixels map to global points.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SentFrame {
    seq: u32,
    mapping: Mapping,
}

/// Forget the mappings past the newest [`KEEP_FRAMES`], however recent.
fn evict_frames(frames: &mut VecDeque<SentFrame>) {
    while frames.len() > KEEP_FRAMES {
        frames.pop_front();
    }
}

/// The mapping a line planned on frame `seq` runs with. A line with
/// coordinates needs that very frame. One without (press, type, hold,
/// release) posts the same events whatever the frame, so when its frame is
/// gone (one of the `sent` frames, dropped since) it runs with the newest.
fn mapping_for(frames: &VecDeque<SentFrame>, sent: u32, seq: u32, coordinates: bool) -> Option<Mapping> {
    let own = frames.iter().rev().find(|f| f.seq == seq).map(|f| f.mapping);
    if own.is_some() || coordinates || !(1..=sent).contains(&seq) {
        return own;
    }
    frames.back().map(|f| f.mapping)
}

/// The agent holds a mouse button (`Input::held` names): the pointer drags.
fn holds_button(held: &[String]) -> bool {
    held.iter().any(|k| plan::mouse_button(k).is_some())
}

/// The agent holds a key that acts when it goes down (`Input::held` names):
/// anything but a mouse button or a modifier ([`plan::is_modifier`]).
fn holds_acting_key(held: &[String]) -> bool {
    held.iter()
        .any(|k| plan::mouse_button(k).is_none() && !plan::is_modifier(k))
}

const POINTER_REFUSAL_HINT: &str =
    "Background pointer input refused. Check that the requested point is inside the target window and unobstructed.";
const KEYBOARD_REFUSAL_HINT: &str = "Background keyboard/text input refused. Check that the target window is still open and the intended field is selected.";

struct InputRefusal {
    cmd_id: String,
    hint: &'static str,
}

/// Only attribute refusals when the plan identifies exactly one input family.
fn refusal_hint(events: &[plan::PlannedEvent]) -> Option<&'static str> {
    let (mut pointer, mut keys) = (false, false);
    for e in events {
        match e {
            plan::PlannedEvent::MouseMove { .. }
            | plan::PlannedEvent::MouseDown { .. }
            | plan::PlannedEvent::MouseUp { .. }
            | plan::PlannedEvent::Scroll { .. } => pointer = true,
            plan::PlannedEvent::KeyDown { .. }
            | plan::PlannedEvent::KeyUp { .. }
            | plan::PlannedEvent::Unicode { .. } => keys = true,
            plan::PlannedEvent::Sleep { .. } => {}
        }
    }
    match (pointer, keys) {
        (true, false) => Some(POINTER_REFUSAL_HINT),
        (false, true) => Some(KEYBOARD_REFUSAL_HINT),
        _ => None,
    }
}

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    frames: VecDeque<SentFrame>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    arbiter: InputArbiter,
    /// Commands not finished yet, the running one first.
    queue: VecDeque<WireCommand>,
    /// When the `wait` at the front of the queue is over.
    wake: Option<Instant>,
    /// Results not sent yet.
    finished: Vec<CommandResult>,
    stopped: bool,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    /// Local Windows diagnostics, kept separate from the session log and wire results.
    refusals: Vec<InputRefusal>,
    /// Confirmations the app UI shows (`confirm_ui`), oldest first.
    pending: Vec<Pending>,
    /// What the app UI has not taken yet.
    events: Vec<AppEvent>,
    /// The user took over (a `user-input` NACK went out). Until the brain says
    /// Paused or Listening, commands it sent before it heard fail without
    /// running and every confirmation is a no, as in the Mac app.
    takeover_pending: bool,
    /// The brain's label is Thinking or Working: in Drive the user's input
    /// takes over between commands too, as on macOS.
    planning: bool,
    /// The held keys and drive consent the brain last heard of.
    state_sent: (Vec<String>, bool),
    /// Where the agent last moved the pointer in Drive (global points).
    pointer: Option<Point>,
    pointer_source: Option<PointerSource>,
    /// Why the connection to the brain ended, once a send or receive failed.
    closed: Option<String>,
    /// A command batch finished (its results went out, nothing is queued)
    /// since the last `batch_finished`.
    batch_done: bool,
    /// The user-input monitor said it can no longer see the user's input:
    /// stopped, and `resume_input` refuses until it says it is back
    /// (`UserEventKind::MonitorRestored`).
    monitor_lost: bool,
    /// Until when (session clock) the user's pointer moves are no takeover:
    /// they answered a question in the app UI and their hand leaves it.
    grace_until: Option<f64>,
    /// The newest monitor time ([`UserEvent::t`]) seen before that answer.
    /// Moves the monitor timed up to the grace after it leave the question
    /// too, however late they are polled (a long line ran meanwhile).
    grace_after_t: Option<f64>,
    /// The newest monitor time seen so far.
    last_input_t: Option<f64>,
    /// Modifiers let go of before a question showed, and the cmd_id of the
    /// line it asked about, once the user approved it: they go down again
    /// just before that line runs. Any other command, a stop or a takeover,
    /// the task's end, or Drive consent turned off forgets them: they stay up.
    press_again: Option<(String, Vec<String>)>,
    /// The questions that ran out of time lately, newest last.
    timed_out: VecDeque<String>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        let consent = cfg.drive_consent;
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            arbiter: InputArbiter::new(),
            queue: VecDeque::new(),
            wake: None,
            finished: Vec::new(),
            stopped: false,
            monitor: None,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
            refusals: Vec::new(),
            pending: Vec::new(),
            events: Vec::new(),
            takeover_pending: false,
            planning: false,
            // What session.create tells the brain: nothing held yet.
            state_sent: (Vec::new(), consent),
            pointer: None,
            pointer_source: None,
            closed: None,
            batch_done: false,
            monitor_lost: false,
            grace_until: None,
            grace_after_t: None,
            last_input_t: None,
            press_again: None,
            timed_out: VecDeque::new(),
        }
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Esc twice or Stop latched and the user has not resumed: nothing runs,
    /// no frame goes out, every confirmation is a no.
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        // A connection that failed stays failed: a write that timed out must
        // not block again for each message still to go out.
        if let Some(why) = &self.closed {
            return Err(why.clone());
        }
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        let sent = self.t.send_text(text);
        self.note_transport(sent)
    }

    /// A send or receive that failed ends the connection: keep why, so the
    /// app loop can tell a closed brain from any other error.
    fn note_transport<V>(&mut self, r: Result<V, String>) -> Result<V, String> {
        if let Err(e) = &r
            && self.closed.is_none()
        {
            self.closed = Some(e.clone());
        }
        r
    }

    /// Why the connection to the brain ended, once it has.
    pub(crate) fn closed_reason(&self) -> Option<&str> {
        self.closed.as_deref()
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let mut capabilities = vec![CAPABILITIES[0].to_string()];
        if target_app.is_some() {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables need a bound target
        }
        // The brain uses the first display until the frame metadata arrives.
        let mut displays = self.b.capture.displays();
        if self.cfg.platform.as_deref() == Some("windows")
            && let CaptureScope::Private { display, .. } = self.cfg.scope
            && let Some(index) = displays.iter().position(|d| d.id == display)
        {
            displays[..=index].rotate_right(1);
        }
        let mut create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays,
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode.posts_nothing() {
                "dry-run".into()
            } else {
                self.b.input.name().into()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            platform: self.cfg.platform.clone(),
            owner_nonce: None,
            owner_proof: None,
        };
        let mut expected = None;
        if let Some(token) = &self.cfg.owner_token {
            let nonce = owner::random_hex()?;
            create.owner_proof = Some(owner::proof(token, owner::Role::App, &nonce));
            expected = Some(owner::proof(token, owner::Role::Brain, &nonce));
            create.owner_nonce = Some(nonce);
        }
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        let Some(expected) = expected else {
            while Instant::now() < deadline {
                let event = self.pump(deadline - Instant::now()).map_err(another_freefall)?;
                if let Some(BrainEvent::SessionCreated(c)) = event {
                    return Ok(c);
                }
            }
            return Err("no session.created from the brain".into());
        };
        // Until the brain proves the token, nothing it sends is acted on:
        // only session.created is read and every other event is dropped (no
        // command runs, no element table or confirmation reply goes out), as
        // in the Mac app. A brain started with a token closes a session that
        // does not prove it; one that does not answer is no more ours.
        while Instant::now() < deadline {
            let text = match self.t.recv(deadline - Instant::now()) {
                Ok(None) | Ok(Some(Incoming::Binary(_))) => continue,
                Ok(Some(Incoming::Text(t))) => t,
                Ok(Some(Incoming::Closed)) => {
                    let why = closed(self.t.close_reason());
                    return Err(another_freefall(format!("{NOT_OURS} ({why})")));
                }
                Err(e) => return Err(format!("{NOT_OURS} ({e})")),
            };
            let Ok(BrainEvent::SessionCreated(c)) = BrainEvent::parse(&text) else {
                continue;
            };
            if !c.owner_proof.as_deref().is_some_and(|p| owner::matches(p, &expected)) {
                return Err(NOT_OURS.into());
            }
            self.handle(&BrainEvent::SessionCreated(c.clone()))?;
            return Ok(c);
        }
        Err(format!("{NOT_OURS} (no session.created from the brain)"))
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if let Some(why) = &self.closed {
            return Err(why.clone()); // nobody would receive it
        }
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        // Live layout first (#748): bounds, windows and input must agree
        // with the OS right now, not with startup coordinates.
        self.b.capture.refresh();
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        // Commands run in this same loop, so every input acknowledged so far
        // was posted before this instant and none during the grab.
        let captured = self.now();
        let frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log
                .push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        let sent = self
            .t
            .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg));
        self.note_transport(sent)?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
            captured: Some(captured),
        };
        self.send(ev::FRAME_META, &meta)?;
        self.frames.push_back(SentFrame {
            seq,
            mapping: Mapping {
                region: plan.region,
                frame: size,
            },
        });
        evict_frames(&mut self.frames);
        if let Some(target) = self.binding() {
            self.send_table(target, seq, plan.region, size)?;
        }
        Ok(true)
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.b.ax.tree(target, region, size)?;
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref() == Some(&(elements.clone(), size))
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements {
                    table,
                    frame_seq: seq,
                    frame: size,
                    elements: None,
                    truncated: None,
                    unchanged: Some(true),
                },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), elements.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message, and carry on after a `wait`
    /// that is over. Returns early when a `wait` ends before `timeout`.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let left = |t: Instant| t.saturating_duration_since(Instant::now());
        let timeout = self.wake.map_or(timeout, |t| timeout.min(left(t)));
        let received = self.t.recv(timeout);
        let text = match self.note_transport(received)? {
            // Only when nothing has arrived: a stop already sent comes first.
            None => return self.run_queue().map(|_| None),
            Some(Incoming::Binary(_)) => return Ok(None), // agent voice: not in this skeleton
            Some(Incoming::Closed) => {
                let why = closed(self.t.close_reason());
                return self.note_transport(Err(why));
            }
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => self.session = Some(c.session.clone()),
            BrainEvent::Label(l) => {
                self.labels.push(l.label.clone());
                self.events.push(AppEvent::Label(l.label.clone()));
                self.planning = matches!(l.label.as_str(), "Thinking" | "Working");
                if matches!(l.label.as_str(), "Paused" | "Listening") {
                    // The task ended. As on macOS, what is left never runs and
                    // nothing stays held; the brain forgets its holds here too.
                    self.queue.clear();
                    self.wake = None;
                    self.release_input();
                    self.press_again = None;
                    // The brain stopped what the user took over from, and
                    // nothing it asked waits for an answer any more.
                    self.takeover_pending = false;
                    self.deny_confirms(reasons::TASK_ENDED)?;
                }
            }
            BrainEvent::Say(s) => {
                self.said.push(s.text.clone());
                self.events.push(AppEvent::Say(s.text.clone()));
            }
            BrainEvent::Error(e) => {
                self.log.push(format!("brain error {}: {}", e.code, e.message));
                let words = if e.message.is_empty() { &e.code } else { &e.message };
                self.events.push(AppEvent::Error(words.clone()));
            }
            BrainEvent::Commands(c) => {
                if self.takeover_pending && !self.stopped {
                    // Sent before the brain heard of the takeover: never run.
                    self.refuse(c.cmds.iter().map(|w| w.cmd_id.clone()), TOOK_OVER_ERROR);
                    return self.send_results();
                }
                self.queue.extend(c.cmds.iter().cloned());
                self.run_queue()?;
            }
            BrainEvent::ConfirmRequest(r) => self.ask_user(r)?,
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.binding(), self.frames.back().map(|f| f.mapping)) {
                    (Some(target), Some(m)) => {
                        let tree = self.b.ax.tree(target, m.region, m.frame)?;
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        query_id: q.query_id.clone(),
                        app,
                        elements,
                        frame,
                    },
                )?;
            }
            BrainEvent::TaskUpdated(_) | BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    /// Run queued commands up to a `wait` that is not over, and send their
    /// results. It never sleeps: frames, queries and stop go on meanwhile.
    fn run_queue(&mut self) -> Result<(), String> {
        while let Some(c) = self.queue.front().cloned() {
            // The user moves first: a takeover or Esc twice since the last
            // command NACKs the rest, which then never run.
            if self.poll_user()? != Decision::Ignore {
                break;
            }
            if let Ok(Line::Wait { ms }) = lines::parse(&c.line)
                && !self.stopped
            {
                let now = Instant::now();
                if now < *self.wake.get_or_insert(now + Duration::from_millis(ms)) {
                    break;
                }
                self.wake = None;
            }
            let result = self.execute(&c);
            self.finished.push(result);
            self.queue.pop_front();
        }
        self.send_results()
    }

    fn send_results(&mut self) -> Result<(), String> {
        if self.finished.is_empty() {
            return Ok(());
        }
        let results = std::mem::take(&mut self.finished);
        self.results.extend(results.iter().cloned());
        // The app loop sends a frame right after a batch: the brain sees what it did.
        self.batch_done |= self.queue.is_empty();
        self.send(ev::COMMAND_RESULTS, &CommandResults { results })
    }

    /// Fail `cmd_ids` with `error`; none of them runs.
    fn refuse(&mut self, cmd_ids: impl IntoIterator<Item = String>, error: &str) {
        let at = self.now();
        self.finished.extend(cmd_ids.into_iter().map(|cmd_id| CommandResult {
            cmd_id,
            ok: false,
            at,
            error: Some(error.into()),
            observed: None,
        }));
    }

    /// A command batch finished since the last call (its results went out and
    /// nothing is queued): the app loop sends a frame right after it.
    pub(crate) fn batch_finished(&mut self) -> bool {
        std::mem::take(&mut self.batch_done)
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        let outcome = self.run(c);
        let at = self.now();
        match outcome {
            Ok(observed) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: true,
                at,
                error: None,
                observed: Some(observed),
            },
            Err(error) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: false,
                at,
                error: Some(error),
                observed: None,
            },
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        // The modifiers let go of before the user approved this very line go
        // down again just before it; for any other command they stay up.
        let parked = self
            .press_again
            .take()
            .filter(|(cmd_id, _)| *cmd_id == c.cmd_id)
            .map(|(_, keys)| keys);
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        let target = self.binding();
        // The mode this line runs in: a dry-run line in an acting session is
        // planned and posts nothing, as the Mac client simulates it.
        let mode = safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if let Some(keys) = parked
            && mode == Mode::Drive
        {
            self.press_again(&keys, target)?;
        }
        if line.is_element() {
            return self.run_element(c, &line, mode);
        }
        if matches!(&line, Line::Release { key } if key == "all") {
            if mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["release all"] }));
            }
            // The brain's own `release all` ends a drag where the pointer is.
            let released = self.release(false);
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if let Line::Open { target } = &line {
            return self.open(target, mode);
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = mapping_for(&self.frames, self.seq, seq, line.point().is_some()).ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        if mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        match self.b.input.post(&events, mode, target) {
            Ok(via) => {
                if mode == Mode::Drive {
                    self.note_pointer(&events);
                }
                Ok(json!({ "via": via }))
            }
            Err(e) => {
                // Part of the events may have gone out: let go of anything
                // the agent still holds before reporting the failure.
                let released = self.release_input();
                if !released.is_empty() {
                    self.log.push(format!("released after a failed post: {released:?}"));
                }
                if self.cfg.platform.as_deref() == Some("windows")
                    && mode == Mode::Background
                    && e == "off_target_window"
                    && let Some(hint) = refusal_hint(&events)
                {
                    self.refusals.push(InputRefusal {
                        cmd_id: c.cmd_id.clone(),
                        hint,
                    });
                }
                Err(e)
            }
        }
    }

    /// The modifiers the agent held when the brain asked about the line that
    /// runs now, let go of while the user read the question: down again, in
    /// the order they first went down, before the line's own events. Any
    /// other key is never pressed again, should one still be parked: going
    /// down, it would act a second time (Return sends, Backspace erases), and
    /// `ask_user` says no at once to a question asked while one is held. A
    /// post that fails lets go of what it pressed, and the line does not run.
    fn press_again(&mut self, keys: &[String], target: Option<TargetBinding>) -> Result<(), String> {
        let keys: Vec<&String> = keys.iter().filter(|key| plan::is_modifier(key)).collect();
        let events: Vec<plan::PlannedEvent> = keys
            .iter()
            .map(|key| plan::PlannedEvent::KeyDown { key: (*key).clone() })
            .collect();
        if events.is_empty() {
            return Ok(());
        }
        match self.b.input.post(&events, Mode::Drive, target) {
            Ok(_) => {
                self.log.push(format!("pressed again for the approved line: {keys:?}"));
                Ok(())
            }
            Err(e) => {
                let released = self.release_input();
                if !released.is_empty() {
                    self.log.push(format!("released after a failed post: {released:?}"));
                }
                Err(e)
            }
        }
    }

    /// Let go of every key and button the agent holds (drive mode), as a stop
    /// does: a held mouse button goes back to where it went down first.
    /// Returns the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        self.release(true)
    }

    fn release(&mut self, back: bool) -> Vec<String> {
        if self.cfg.mode.posts_nothing() {
            return Vec::new();
        }
        let res = if back {
            self.b.input.let_go()
        } else {
            self.b.input.release_all()
        };
        match res {
            Ok(names) => names,
            Err(e) => {
                self.log.push(format!("release failed: {e}"));
                Vec::new()
            }
        }
    }

    /// The OS user-input monitor, polled between brain messages and before
    /// every command. A new monitor may keep a clock of its own: the times
    /// seen from the last one are forgotten.
    pub fn set_user_monitor(&mut self, monitor: UserMonitor) {
        self.monitor = Some(monitor);
        self.last_input_t = None;
        self.grace_after_t = None;
    }

    /// Feed everything the user did since the last poll to the session.
    /// Returns the strongest decision (KillAll over Interrupt over Ignore).
    pub fn poll_user(&mut self) -> Result<Decision, String> {
        let events = match self.monitor.as_mut() {
            Some(m) => m(),
            None => return Ok(Decision::Ignore),
        };
        let mut strongest = Decision::Ignore;
        for e in events {
            match self.on_user_event(e)? {
                Decision::KillAll => strongest = Decision::KillAll,
                Decision::Interrupt if strongest == Decision::Ignore => strongest = Decision::Interrupt,
                _ => {}
            }
        }
        Ok(strongest)
    }

    /// `open "name"`: no input events. A session with a target app opens only
    /// that app (`Notepad` is `notepad.exe`). Dry-run plans it; the clients
    /// have no launcher yet, so acting says so instead of acknowledging it.
    fn open(&self, name: &str, mode: Mode) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        if let CaptureScope::Private { name: target, .. } = &self.cfg.scope
            && app(name) != app(target)
        {
            return Err("off_target_app".into());
        }
        if mode == Mode::DryRun {
            return Ok(json!({ "via": "dry-run", "planned": ["open"] }));
        }
        Err("bad_command: this client cannot open apps or folders yet".into())
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line, mode: Mode) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let el = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|f| f.mapping).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table(&tree, target, m.frame);
        let same = |e: &AxElement| {
            e.role == el.role
                && (
                    e.title.as_ref(),
                    e.label.as_ref(),
                    e.placeholder.as_ref(),
                    e.id.as_ref(),
                ) == (
                    el.title.as_ref(),
                    el.label.as_ref(),
                    el.placeholder.as_ref(),
                    el.id.as_ref(),
                )
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let current = now.into_iter().find(same).ok_or("stale_target")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        // Background mode must not steal foreground focus (#747): a Focus
        // action (or Press on a text field, which focuses) is refused
        // recoverably so the planner can use coordinates or ask for Drive.
        // Dry-run above already planned it without posting anything.
        if mode == Mode::Background
            && (matches!(action, AxAction::Focus)
                || (matches!(action, AxAction::Press)
                    && matches!(current.role.as_str(), "field" | "combobox" | "document")))
        {
            return Err(
                "background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode"
                    .into(),
            );
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let via = self.b.ax.act(target, &current, &action)?;
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session until the user resumes in the app; other user input NACKs what
    /// is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button (in Drive also while the
    /// brain plans the next step: Thinking, Working), and not in background
    /// or guide mode (the user keeps working elsewhere there). Once the user
    /// took over or stopped, more of their input is no second takeover. Esc
    /// twice applies in every mode, always. Both let go of whatever the agent
    /// holds.
    ///
    /// While a question waits, nothing runs and the agent holds nothing: in
    /// Drive the modifiers it held went up before the question showed (they
    /// go down again only for the line the user approves), and a held button
    /// (a drag) or a held key that is not a modifier made the question a no
    /// at once. So the user's input while it waits is no takeover and carries
    /// none of the agent's keys. It can still change what the approved line
    /// does, which acts on whatever window and selection are current when it
    /// runs: the session does not tie the yes to a window. The app UI takes
    /// Allow only while the window that was in front when the question opened
    /// is still in front, and a click inside that window can still move its
    /// focus or selection. Right after an answer, the user's hand leaving the
    /// question is no takeover either: moves only, for
    /// `cfg.takeover_grace_s`.
    ///
    /// A monitor that reports itself lost ([`UserEventKind::MonitorLost`])
    /// stops the session until it reports itself back
    /// ([`UserEventKind::MonitorRestored`]) and the user resumes: nothing
    /// would see Esc twice meanwhile.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        if e.kind == UserEventKind::MonitorLost {
            return self.lose_monitor(e);
        }
        if e.kind == UserEventKind::MonitorRestored {
            return Ok(self.restore_monitor());
        }
        let leaving = e.kind == UserEventKind::MouseMove && self.leaving_question(e.t);
        self.last_input_t = Some(self.last_input_t.map_or(e.t, |t| t.max(e.t)));
        let interrupts = !matches!(self.cfg.mode, Mode::Background | Mode::Guide);
        let planning = self.planning && self.cfg.mode == Mode::Drive;
        let acting = planning || !self.queue.is_empty() || !self.b.input.held().is_empty();
        let busy = interrupts && !self.stopped && !self.takeover_pending && acting && !leaving;
        let d = self.arbiter.observe(e, busy);
        match d {
            Decision::Ignore => {}
            Decision::Interrupt => self.halt(NackScope::UserInput, reasons::TOOK_OVER)?,
            Decision::KillAll => self.halt(NackScope::Escape, reasons::ESC_TWICE)?,
        }
        Ok(d)
    }

    /// Just after the user answered a question in the app UI: a pointer move
    /// is their hand leaving it, polled in time or timed by the monitor
    /// within the grace after the input seen before the answer.
    fn leaving_question(&self, t: f64) -> bool {
        self.grace_until.is_some_and(|until| self.now() < until)
            || self
                .grace_after_t
                .is_some_and(|before| t <= before + self.cfg.takeover_grace_s)
    }

    /// The monitor can no longer see the user's input, so nothing would see
    /// Esc twice: stop as it does, and refuse Resume until the monitor is
    /// back (`restore_monitor`). The UI hears why once, also when it was
    /// stopped already, since Resume no longer lifts the stop. A monitor
    /// reports it on every poll while it lasts: once told and stopped, that
    /// is no news (Ignore), and lines go on failing as stopped.
    fn lose_monitor(&mut self, e: UserEvent) -> Result<Decision, String> {
        self.arbiter.observe(e, false);
        let first = !std::mem::replace(&mut self.monitor_lost, true);
        if !first && self.stopped {
            return Ok(Decision::Ignore);
        }
        if first {
            self.log
                .push("input monitor lost: stopped, and Resume refused until it is back".into());
            if self.stopped {
                self.events.push(AppEvent::Stopped {
                    reason: reasons::MONITOR_LOST.into(),
                });
            }
        }
        self.halt(NackScope::Escape, reasons::MONITOR_LOST)?;
        Ok(Decision::KillAll)
    }

    /// The monitor that reported itself lost sees the user's input again
    /// ([`UserEventKind::MonitorRestored`]: the app put its hooks back, and
    /// only the app's own monitor reports it). Resume works again, but the
    /// session stays stopped until the user resumes, as after Esc twice:
    /// losing the monitor stopped it, and nothing has lifted that since.
    /// The UI hears why ([`AppEvent::Stopped`] with
    /// [`reasons::MONITOR_RESTORED`]); the brain heard the stop already. A
    /// monitor that was not lost changes nothing.
    fn restore_monitor(&mut self) -> Decision {
        if !std::mem::replace(&mut self.monitor_lost, false) {
            return Decision::Ignore;
        }
        self.log
            .push("input monitor back: stopped until the user resumes".into());
        self.events.push(AppEvent::Stopped {
            reason: reasons::MONITOR_RESTORED.into(),
        });
        Decision::Ignore
    }

    /// The user-input monitor said it can no longer see the user's input:
    /// stopped, and [`Client::resume_input`] refuses, until it is back.
    pub fn input_monitor_lost(&self) -> bool {
        self.monitor_lost
    }

    /// Stop what is in flight: let go of held input, fail the queued commands,
    /// NACK them with `scope`, and deny every waiting confirmation. `Escape`
    /// (Esc twice, Stop) also latches the stop until [`Client::resume_input`];
    /// `UserInput` (a takeover) refuses what the brain still sends until it
    /// says Paused or Listening.
    fn halt(&mut self, scope: NackScope, why: &str) -> Result<(), String> {
        if scope == NackScope::Escape {
            if !self.stopped {
                self.events.push(AppEvent::Stopped { reason: why.into() });
            }
            self.stopped = true;
        } else {
            self.takeover_pending = true;
            self.events.push(AppEvent::TookOver);
        }
        self.planning = false;
        let released = self.release_input();
        // Keys let go of for a question stay up: nothing is pressed again.
        self.press_again = None;
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        self.refuse(cmd_ids.clone(), "bad_command: interrupted by the user");
        let nack = InputNack {
            scope,
            cmd_ids,
            released,
        };
        let mut sent = self.send(ev::INPUT_NACK, &nack);
        if sent.is_ok() {
            sent = self.send_results();
        }
        // Every waiting question is a no, also when the brain is gone: the UI closes it.
        let denied = self.deny_confirms(why);
        sent.and(denied)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
    ) -> Result<(), String> {
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }

    /// The app's Stop button: exactly what Esc twice does. Nothing runs until
    /// [`Client::resume_input`]; held input is let go, queued commands fail,
    /// the brain gets an `escape` NACK and every waiting confirmation is a no.
    pub fn stop_by_user(&mut self) -> Result<(), String> {
        self.arbiter.kill.trigger(reasons::STOP);
        self.halt(NackScope::Escape, reasons::STOP)
    }

    /// Lift the stop after Esc twice or Stop, and start the kill switch over.
    /// Only the user's own action in the app calls this, never anything the
    /// brain sends (as on macOS). Returns whether the session may act again:
    /// false while the user-input monitor is lost, since nothing would see
    /// Esc twice. The stop stays then, and the UI hears why again
    /// ([`AppEvent::Stopped`] with [`reasons::MONITOR_LOST`]).
    pub fn resume_input(&mut self) -> bool {
        if self.monitor_lost {
            self.log.push("resume refused: the input monitor is lost".into());
            self.events.push(AppEvent::Stopped {
                reason: reasons::MONITOR_LOST.into(),
            });
            return false;
        }
        self.arbiter.kill.reset();
        if std::mem::replace(&mut self.stopped, false) {
            self.events.push(AppEvent::Resumed);
        }
        true
    }

    /// The user turned Drive consent on or off in the app. From now on drive
    /// lines run only with it (`check_mode`), and turning it off lets go of
    /// what the agent holds. The brain hears it at once in `client.state`;
    /// off while it drives, it stops and drops to dry-run.
    pub fn set_drive_consent(&mut self, on: bool) -> Result<(), String> {
        self.cfg.drive_consent = on;
        if !on {
            self.press_again = None;
            let released = self.release_input();
            if !released.is_empty() {
                self.log
                    .push(format!("released when Drive consent ended: {released:?}"));
            }
        }
        self.report_state(true).map(|_| ())
    }

    /// The user's answer from the app UI. Ok(false): no such confirmation
    /// waits (unknown, answered, or out of time, which is a no). While stopped,
    /// or after a takeover, a yes counts as a no. Whatever the answer, the
    /// user's pointer then leaves the question: its moves are no takeover for
    /// `cfg.takeover_grace_s`. A yes that comes after the question's time is
    /// up closes it as [`reasons::TOO_LATE`], also when it already closed as
    /// timed out, so the UI can say why nothing runs. A yes to a question
    /// asked while the agent held modifiers has the line it asks about press
    /// them again first.
    pub fn answer_confirm(&mut self, confirm_id: &str, approved: bool) -> Result<bool, String> {
        self.grace_until = Some(self.now() + self.cfg.takeover_grace_s);
        self.grace_after_t = self.last_input_t;
        let Some(i) = self.pending.iter().position(|p| p.confirm.confirm_id == confirm_id) else {
            if let Some(late) = self.timed_out.iter().position(|id| id == confirm_id)
                && approved
            {
                // The brain already heard no; only the UI hears why.
                self.timed_out.remove(late);
                self.events.push(AppEvent::ConfirmClosed {
                    confirm_id: confirm_id.to_string(),
                    approved: false,
                    reason: reasons::TOO_LATE.into(),
                });
            }
            return Ok(false);
        };
        if self.pending[i].deadline <= self.now() {
            let p = self.pending.remove(i);
            let why = if approved {
                reasons::TOO_LATE
            } else {
                reasons::TIMED_OUT
            };
            self.close_confirm(p.confirm.confirm_id, false, why)?;
            self.expire_confirms()?;
            return Ok(false);
        }
        let (yes, why) = if !approved {
            (false, reasons::DECLINED)
        } else if self.stopped {
            (false, reasons::STOPPED)
        } else if self.takeover_pending {
            (false, reasons::TOOK_OVER)
        } else {
            (true, reasons::APPROVED)
        };
        let p = self.pending.remove(i);
        if yes
            && !p.parked.is_empty()
            && let Some(cmd_id) = p.confirm.cmd_id.clone()
        {
            self.press_again = Some((cmd_id, p.parked));
        }
        self.close_confirm(p.confirm.confirm_id, yes, why)?;
        Ok(true)
    }

    /// Confirmations whose time is up are a no, as the brain counts no answer.
    pub fn expire_confirms(&mut self) -> Result<(), String> {
        let now = self.now();
        let pending = std::mem::take(&mut self.pending);
        let (over, waiting): (Vec<Pending>, Vec<Pending>) = pending.into_iter().partition(|p| p.deadline <= now);
        self.pending = waiting;
        let mut result = Ok(());
        for p in over {
            self.timed_out.push_back(p.confirm.confirm_id.clone());
            while self.timed_out.len() > KEEP_TIMED_OUT {
                self.timed_out.pop_front();
            }
            result = result.and(self.close_confirm(p.confirm.confirm_id, false, reasons::TIMED_OUT));
        }
        result
    }

    /// Everything the app UI has not shown yet, oldest first.
    pub fn take_app_events(&mut self) -> Vec<AppEvent> {
        std::mem::take(&mut self.events)
    }

    /// Where the OS pointer is, for `client.state`. Without one the state
    /// names where the agent last moved the pointer.
    pub fn set_pointer_source(&mut self, source: PointerSource) {
        self.pointer_source = Some(source);
    }

    /// A `confirm.request`. Without a UI the policy answers at once (deny by
    /// default). With one it waits for the user: the brain's countdown, never
    /// over a minute, ending [`CONFIRM_MARGIN_S`] before the brain's. While
    /// stopped or after a takeover it is a no at once. In Drive, modifiers
    /// the agent holds go up before the question shows, so nothing the user
    /// does meanwhile carries them, and go down again just before the line it
    /// asks about if the user approves it. A held mouse button (a drag), or a
    /// held key that is not a modifier, is let go and the question is a no at
    /// once, which the UI hears ([`reasons::MID_DRAG`], [`reasons::HELD_KEY`]):
    /// pressed again, a key such as Return would act a second time.
    fn ask_user(&mut self, r: &ConfirmRequest) -> Result<(), String> {
        let held_back = self.stopped || self.takeover_pending;
        if !self.cfg.confirm_ui || held_back {
            let approved = !self.cfg.confirm_ui && self.cfg.confirm == ConfirmPolicy::Approve && !held_back;
            self.log.push(format!("confirm {:?}: {}", approved, r.summary));
            return self.send(
                ev::CONFIRM_REPLY,
                &ConfirmReply {
                    confirm_id: r.confirm_id.clone(),
                    approved,
                },
            );
        }
        if self.pending.iter().any(|p| p.confirm.confirm_id == r.confirm_id) {
            return Ok(()); // asked again: the first question stands
        }
        let mut parked = Vec::new();
        let held = self.b.input.held();
        if self.cfg.mode == Mode::Drive && holds_button(&held) {
            // Mid-drag, the user's pointer on its way to the question would
            // move what the agent drags. Let go as a stop does (where the
            // button went down) and say no at once, to the UI too: the line
            // asked about can no longer run as summarized.
            let released = self.release_input();
            self.log.push(format!(
                "confirm false: asked mid-drag, released {released:?}: {}",
                r.summary
            ));
            return self.close_confirm(r.confirm_id.clone(), false, reasons::MID_DRAG);
        }
        if self.cfg.mode == Mode::Drive && holds_acting_key(&held) {
            // A key other than a modifier acts the moment it goes down
            // (Return sends, Backspace erases, a letter types). Let go for
            // the question and pressed again after a yes, it would act a
            // second time before the line asked about. Let go of every key
            // and say no at once, to the UI too. Nothing is parked and no
            // earlier yes is kept, so no later line, stop or exit presses or
            // releases these keys again.
            self.press_again = None;
            return match self.b.input.let_go() {
                Ok(released) => {
                    self.log.push(format!(
                        "confirm false: asked holding a key that acts, released {released:?}: {}",
                        r.summary
                    ));
                    self.close_confirm(r.confirm_id.clone(), false, reasons::HELD_KEY)
                }
                Err(e) => {
                    // What is still down is unknown: the user hears that.
                    self.log.push(format!("confirm false: letting go failed: {e}"));
                    self.close_confirm(r.confirm_id.clone(), false, reasons::NOT_LET_GO)
                }
            };
        }
        if self.cfg.mode == Mode::Drive && !held.is_empty() {
            // The modifiers the agent holds go up before the question shows:
            // the user's clicks, scrolls and keys while it waits must not
            // carry them (a click becomes Ctrl+click). The line asked about
            // gets them back once the user approves it (`press_again`).
            match self.b.input.let_go() {
                Ok(released) => {
                    self.log.push(format!("let go before a question: {released:?}"));
                    parked = released;
                }
                Err(e) => {
                    // What is still down is unknown: no question can show.
                    self.log.push(format!("confirm false: letting go failed: {e}"));
                    return self.close_confirm(r.confirm_id.clone(), false, reasons::NOT_LET_GO);
                }
            }
        }
        // No usable countdown (NaN) waits the longest; one already over is a
        // no. Not a plain clamp, which would keep a NaN. The brain started
        // counting first: this wait ends CONFIRM_MARGIN_S before its own.
        let brain_wait = if r.countdown_s.is_nan() {
            CONFIRM_WAIT_MAX_S
        } else {
            r.countdown_s.clamp(0.0, CONFIRM_WAIT_MAX_S)
        };
        let wait = (brain_wait - CONFIRM_MARGIN_S).max(0.0);
        let confirm = PendingConfirm {
            confirm_id: r.confirm_id.clone(),
            cmd_id: r.cmd_id.clone(),
            summary: r.summary.clone(),
            countdown_s: wait,
        };
        self.log.push(format!("confirm asked: {}", r.summary));
        self.pending.push(Pending {
            confirm: confirm.clone(),
            deadline: self.now() + wait,
            parked,
        });
        self.events.push(AppEvent::Confirm(confirm));
        Ok(())
    }

    /// Tell the UI and the brain the confirmation is closed. The UI hears of
    /// it even when the reply cannot go out (the brain is gone).
    fn close_confirm(&mut self, confirm_id: String, approved: bool, why: &str) -> Result<(), String> {
        self.log.push(format!("confirm {approved:?}: {why}"));
        self.events.push(AppEvent::ConfirmClosed {
            confirm_id: confirm_id.clone(),
            approved,
            reason: why.into(),
        });
        self.send(ev::CONFIRM_REPLY, &ConfirmReply { confirm_id, approved })
    }

    /// Every confirmation still waiting is a no.
    pub(crate) fn deny_confirms(&mut self, why: &str) -> Result<(), String> {
        let mut result = Ok(());
        for p in std::mem::take(&mut self.pending) {
            result = result.and(self.close_confirm(p.confirm.confirm_id, false, why));
        }
        result
    }

    /// `client.state` with the held keys and drive consent when either changed
    /// since the brain last heard of them (always with `force`); returns
    /// whether one went out. The front app stays unnamed: only the target's
    /// name may ever be sent, and the app does not read which app is in front.
    pub(crate) fn report_state(&mut self, force: bool) -> Result<bool, String> {
        let now = (self.b.input.held(), self.cfg.drive_consent);
        if !force && now == self.state_sent {
            return Ok(false);
        }
        let read = self.pointer_source.as_mut().and_then(|source| source());
        let state = ClientState {
            held: now.0.clone(),
            frontmost_app: None,
            pointer: read.or(self.pointer).unwrap_or(Point { x: 0.0, y: 0.0 }),
            drive_consent: Some(now.1),
        };
        self.send(ev::CLIENT_STATE, &state)?;
        self.state_sent = now;
        Ok(true)
    }

    /// In Drive the agent's moves move the real pointer: keep the last one.
    fn note_pointer(&mut self, events: &[plan::PlannedEvent]) {
        let moved = events.iter().rev().find_map(|e| match e {
            plan::PlannedEvent::MouseMove { x, y } => Some(Point { x: *x, y: *y }),
            _ => None,
        });
        self.pointer = moved.or(self.pointer);
    }

    /// The CLI prints these once at exit, after releasing input.
    pub fn refusal_hints(&self) -> impl Iterator<Item = String> + '_ {
        self.refusals.iter().map(|r| format!("{}: {}", r.cmd_id, r.hint))
    }
}

/// Exit, an error or a panic: never leave a key or button down, nor the
/// brain waiting on a question nobody can answer any more.
impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        let _ = self.release_input();
        let _ = self.deny_confirms(reasons::CLOSED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_hint_needs_one_unambiguous_input_family() {
        use crate::lines::parse;
        use crate::plan::plan;
        let m = Mapping {
            region: [0.0, 0.0, 10.0, 10.0],
            frame: [10, 10],
        };
        let planned = |l: &str| plan(&parse(l).unwrap(), &m).unwrap();
        assert_eq!(refusal_hint(&planned("click 1 1")), Some(POINTER_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned(r#"type "x""#)), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("press a")), Some(KEYBOARD_REFUSAL_HINT));
        assert_eq!(refusal_hint(&planned("wait 10")), None, "sleeps only");
        assert_eq!(refusal_hint(&[]), None, "nothing to post");
        let mixed = [planned("click 1 1"), planned("press a")].concat();
        assert_eq!(refusal_hint(&mixed), None, "both families: no guess");
    }

    fn mapping(w: u32) -> Mapping {
        Mapping {
            region: [0.0, 0.0, w as f64, 10.0],
            frame: [w, 10],
        }
    }

    /// Frames 1..=n, frame `seq` mapping a region `seq` wide.
    fn frames(n: u32) -> VecDeque<SentFrame> {
        (1..=n)
            .map(|seq| SentFrame {
                seq,
                mapping: mapping(seq),
            })
            .collect()
    }

    #[test]
    fn a_frame_minutes_old_still_maps_the_line_planned_on_it() {
        // CC-1: one act plans every line on its first frame, and each line
        // that asks may wait a minute while idle frames go on, one a second.
        // From 0 to 200 s old, every frame stays, and a click planned on the
        // frame of 120 s ago runs on that frame.
        let mut f = VecDeque::new();
        for sent in frames(201) {
            f.push_back(sent);
            evict_frames(&mut f);
        }
        assert_eq!(f.len(), 201, "no frame is too old");
        let old = 201 - 120;
        assert_eq!(mapping_for(&f, 201, old, true), Some(mapping(old)), "120 s old");
        assert_eq!(mapping_for(&f, 201, 1, true), Some(mapping(1)), "200 s old");
        // Only the count is bounded: past the newest KEEP_FRAMES, however recent.
        let mut f = frames(KEEP_FRAMES as u32 + 100);
        evict_frames(&mut f);
        assert_eq!(f.len(), KEEP_FRAMES);
        assert_eq!(f.front().map(|s| s.seq), Some(101));
        assert_eq!(mapping_for(&f, KEEP_FRAMES as u32 + 100, 100, true), None, "gone");
    }

    #[test]
    fn a_line_without_coordinates_runs_on_the_newest_frame_once_its_own_is_gone() {
        // Frames 1 to 4 went out; only 3 and 4 are still kept.
        let kept: VecDeque<SentFrame> = frames(4).into_iter().skip(2).collect();
        assert_eq!(mapping_for(&kept, 4, 3, true), Some(mapping(3)), "its own frame");
        assert_eq!(mapping_for(&kept, 4, 3, false), Some(mapping(3)));
        assert_eq!(mapping_for(&kept, 4, 1, true), None, "coordinates need their frame");
        assert_eq!(mapping_for(&kept, 4, 1, false), Some(mapping(4)), "keys: the newest");
        // A frame that never went out is no frame at all.
        assert_eq!(mapping_for(&kept, 4, 0, false), None);
        assert_eq!(mapping_for(&kept, 4, 5, false), None);
        assert_eq!(mapping_for(&VecDeque::new(), 4, 1, false), None, "nothing kept");
    }

    #[test]
    fn only_a_held_mouse_button_is_a_drag() {
        let held = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(!holds_button(&held(&[])));
        assert!(!holds_button(&held(&["shift", "control"])));
        assert!(holds_button(&held(&["shift", "mouse_left"])));
        assert!(holds_button(&held(&["mouse_right"])));
        assert!(holds_button(&held(&["mouse_middle"])));
    }

    #[test]
    fn a_held_key_acts_when_it_goes_down_unless_it_is_a_modifier() {
        let held = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(!holds_acting_key(&held(&[])));
        assert!(!holds_acting_key(&held(&["ctrl", "shift", "alt", "win"])));
        assert!(!holds_acting_key(&held(&["rightcontrol", "rightoption"])));
        assert!(!holds_acting_key(&held(&["mouse_left"])), "a button is a drag");
        assert!(holds_acting_key(&held(&["ctrl", "return"])));
        assert!(holds_acting_key(&held(&["backspace"])));
        assert!(holds_acting_key(&held(&["shift", "a"])));
        assert!(holds_acting_key(&held(&["capslock"])), "it toggles going down");
    }

    #[test]
    fn an_approved_line_presses_again_only_the_modifiers_parked_for_it() {
        // cx2-1, second guard: a key that acts, or a button, still parked
        // for the line is never pressed again; the modifiers are, in order.
        let (end, _brain) = crate::transport::mem_pair();
        let (backends, h) = crate::fakes::backends(None);
        let mut cfg = ClientConfig::new("freefall-test/0.1");
        cfg.mode = Mode::Drive;
        cfg.drive_consent = true;
        let mut c = Client::new(cfg, end, backends);
        assert!(c.capture_once().unwrap());
        let parked = ["control", "return", "mouse_left", "shift"].map(String::from).to_vec();
        c.press_again = Some(("c2".into(), parked));
        let result = c.execute(&WireCommand {
            cmd_id: "c2".into(),
            line: "press w".into(),
            seq: None,
            frame_seq: Some(1),
            mode: Some(Mode::Drive),
            target: None,
            element: None,
        });
        assert!(result.ok, "{result:?}");
        let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
        assert_eq!(posted, ["key_down control", "key_down shift", "key_down w", "key_up w"]);
        assert_eq!(h.held.borrow().names(), ["control", "shift"]);
    }
}
