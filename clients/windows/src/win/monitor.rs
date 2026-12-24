//! The user-input monitor: WH_KEYBOARD_LL and WH_MOUSE_LL on a thread of its
//! own with a message loop. Every event is passed on (CallNextHookEx); a copy
//! goes to the session through a channel, via [`crate::hooks`]. Esc twice
//! stops everything; other user input while the agent works takes over.
//!
//! Losing the hooks is latched ([`hooks_lost`]): from then on every
//! [`Monitor::drain`] reports the loss ([`hooks::hooks_lost`]). The session
//! stops on it as on Esc twice, but for good and with its own reason: it
//! refuses Resume (`Client::resume_input`), and so does the persistent app.
//! Typing stops at once ([`user_input_count`]).
//!
//! The hooks are lost when their thread's loop ends unasked, and also when
//! Windows removes them without notice, which it does to a hook that once
//! answers later than LowLevelHooksTimeout (a busy PC): the agent's own
//! keys, buttons and wheels then stop coming back through them
//! ([`hooks::Heartbeat`], fed by [`note_posted`]).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::hooks::Heartbeat;

use freefall_client_core::safety::UserEvent;
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_QUIT,
};

use crate::hooks::{self, Pumped};

static SINK: OnceLock<Mutex<Option<Sender<UserEvent>>>> = OnceLock::new();
/// Set when the hook thread's loop ends without [`Monitor`]'s drop asking:
/// GetMessageW failed, or a WM_QUIT came from elsewhere (any program running
/// as the user can post one to that thread). The hooks are gone with the
/// loop. It stays set until a new monitor has its hooks in place.
static LOST: AtomicBool = AtomicBool::new(false);
static CLOCK: OnceLock<Instant> = OnceLock::new();
/// Set while a monitor's hooks are in place: only then must the agent's
/// presses come back through them.
static ARMED: AtomicBool = AtomicBool::new(false);
/// When the hooks last saw one of the agent's presses ([`now`], as f64
/// bits; [`NEVER`] before the first).
static AGENT_SEEN: AtomicU64 = AtomicU64::new(NEVER);
const NEVER: u64 = u64::MAX;
/// The agent's batches still waiting to come back through the hooks.
static HEARTBEAT: Mutex<Heartbeat> = Mutex::new(Heartbeat::new());

fn now() -> f64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Key or button presses and scrolls by the user (not the agent's own
/// tagged input), counted on the hook thread. Drive mode reads it between
/// typed characters to stop a long line at once (`keys::TypingWatch`); the
/// events still go to the session, which decides Esc twice or a takeover.
static USER_INPUT: AtomicU64 = AtomicU64::new(0);

/// The user-input count; `u64::MAX` while the hooks are lost (Esc twice can
/// no longer be seen, so typing stops).
pub fn user_input_count() -> u64 {
    if hooks_lost() {
        return u64::MAX;
    }
    USER_INPUT.load(Ordering::SeqCst)
}

/// The input hooks are gone: Esc twice can no longer be seen. Latched until
/// a new monitor installs them again, which the app never does: it keeps
/// Drive stopped and asks the user to start Freefall again. Also latched
/// here once the agent's own presses stopped coming back through them
/// ([`hooks::Heartbeat`]): Windows removed them without notice.
pub fn hooks_lost() -> bool {
    if LOST.load(Ordering::SeqCst) {
        return true;
    }
    if ARMED.load(Ordering::SeqCst) && heartbeat_lost() {
        LOST.store(true, Ordering::SeqCst);
        return true;
    }
    false
}

fn heartbeat_lost() -> bool {
    let seen = match AGENT_SEEN.load(Ordering::SeqCst) {
        NEVER => None,
        bits => Some(f64::from_bits(bits)),
    };
    let now = now();
    HEARTBEAT.lock().is_ok_and(|mut beat| beat.lost(seen, now))
}

/// The agent's input is about to go out with `presses` keys, buttons and
/// wheels (`keys::presses`): while a monitor runs, the hooks must see them
/// come back. Call it with the time taken before the batch was sent.
pub fn note_posted(presses: usize, sent_at: f64) {
    if presses > 0
        && ARMED.load(Ordering::SeqCst)
        && let Ok(mut beat) = HEARTBEAT.lock()
    {
        beat.posted(sent_at);
    }
}

/// The monitor's clock, for [`note_posted`].
pub fn clock() -> f64 {
    now()
}

/// Whether the hook thread's loop ending this way loses the hooks: an
/// error, or a WM_QUIT that no [`Monitor`]'s drop asked for.
fn lost_at_end(end: Pumped, quit_asked: bool) -> bool {
    match end {
        Pumped::Failed => true,
        Pumped::Quit => !quit_asked,
        Pumped::Message => false,
    }
}

/// What [`Monitor::drain`] returns: the user's events and, on every call
/// while the hooks are lost, the loss ([`hooks::hooks_lost`]), so the
/// session stays stopped rather than stopping once.
fn with_loss(mut events: Vec<UserEvent>, lost: bool, t: f64) -> Vec<UserEvent> {
    if lost {
        events.extend(hooks::hooks_lost(t));
    }
    events
}

fn forward(e: Option<UserEvent>) {
    if let Some(e) = &e
        && hooks::counts_as_user_input(e)
    {
        USER_INPUT.fetch_add(1, Ordering::SeqCst);
    }
    if let Some(e) = &e
        && hooks::agent_press(e)
    {
        AGENT_SEEN.store(e.t.to_bits(), Ordering::SeqCst);
    }
    if let (Some(e), Some(sink)) = (e, SINK.get())
        && let Ok(guard) = sink.lock()
        && let Some(tx) = guard.as_ref()
    {
        let _ = tx.send(e);
    }
}

unsafe extern "system" fn keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        forward(hooks::keyboard(wparam.0 as u32, k.vkCode, k.dwExtraInfo, now()));
    }
    // SAFETY: always pass the event on; the monitor never swallows input.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT.
        let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        forward(hooks::mouse(wparam.0 as u32, m.dwExtraInfo, now()));
    }
    // SAFETY: as above.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub struct Monitor {
    rx: Receiver<UserEvent>,
    thread: u32,
    /// Set by drop before it posts WM_QUIT: that quit loses nothing.
    quit_asked: Arc<AtomicBool>,
}

impl Monitor {
    /// Install both hooks. One monitor per process.
    pub fn start() -> Result<Monitor, String> {
        let (tx, rx) = channel();
        let sink = SINK.get_or_init(|| Mutex::new(None));
        *sink.lock().map_err(|_| "monitor: poisoned")? = Some(tx);
        now();
        let quit_asked = Arc::new(AtomicBool::new(false));
        let asked = quit_asked.clone();
        let (ready_tx, ready_rx) = channel::<Result<u32, String>>();
        std::thread::Builder::new()
            .name("freefall-input-monitor".into())
            .spawn(move || {
                // SAFETY: hooks are installed and removed on this thread, which
                // runs the message loop they need.
                unsafe {
                    let module = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                    let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), module, 0);
                    let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), module, 0);
                    let (kb, ms) = match (kb, ms) {
                        (Ok(kb), Ok(ms)) => (kb, ms),
                        (kb, ms) => {
                            if let Ok(h) = kb {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            if let Ok(h) = ms {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            let _ = ready_tx.send(Err("monitor: cannot install the low-level hooks".into()));
                            return;
                        }
                    };
                    // The hooks are in place again: Esc twice can be seen,
                    // and the agent's presses must come back through them.
                    if let Ok(mut beat) = HEARTBEAT.lock() {
                        beat.clear();
                    }
                    AGENT_SEEN.store(NEVER, Ordering::SeqCst);
                    ARMED.store(true, Ordering::SeqCst);
                    LOST.store(false, Ordering::SeqCst);
                    let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                    let mut msg = MSG::default();
                    let end = loop {
                        match hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                            Pumped::Message => {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            // Never spin on -1: the loop ends either way.
                            end => break end,
                        }
                    };
                    if lost_at_end(end, asked.load(Ordering::SeqCst)) {
                        // The session stops, and stays stopped.
                        LOST.store(true, Ordering::SeqCst);
                    }
                    let _ = UnhookWindowsHookEx(kb);
                    let _ = UnhookWindowsHookEx(ms);
                }
            })
            .map_err(|e| format!("monitor: {e}"))?;
        let thread = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "monitor: hook thread did not start")??;
        Ok(Monitor { rx, thread, quit_asked })
    }

    /// Everything the user did since the last call. While the hooks are
    /// lost, Esc twice can no longer be seen: the loss is reported on every
    /// call (fail-safe), not once.
    pub fn drain(&self) -> Vec<UserEvent> {
        with_loss(self.rx.try_iter().collect(), hooks_lost(), now())
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(sink) = SINK.get()
            && let Ok(mut g) = sink.lock()
        {
            *g = None;
        }
        // This WM_QUIT is ours: the hook thread ends without a loss.
        self.quit_asked.store(true, Ordering::SeqCst);
        ARMED.store(false, Ordering::SeqCst);
        // SAFETY: ends the hook thread's message loop; it unhooks itself.
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::safety::{Decision, InputArbiter};

    #[test]
    fn a_quit_nobody_asked_for_loses_the_hooks() {
        assert!(lost_at_end(Pumped::Failed, false));
        assert!(
            lost_at_end(Pumped::Failed, true),
            "an error is a loss even on the way out"
        );
        assert!(
            lost_at_end(Pumped::Quit, false),
            "a WM_QUIT another program posted to the hook thread"
        );
        assert!(!lost_at_end(Pumped::Quit, true), "the monitor's own drop asked for it");
        assert!(!lost_at_end(Pumped::Message, false));
    }

    #[test]
    fn lost_hooks_stop_the_session_again_after_every_resume() {
        // The session's arbiter, fed what drain returns; reset is what a
        // Resume would do, which the session refuses anyway once it heard
        // the loss (Client::resume_input).
        assert_eq!(with_loss(Vec::new(), true, 1.0), [UserEvent::monitor_lost(1.0)]);
        let mut arbiter = InputArbiter::new();
        for poll in 0..3 {
            let t = 10.0 + f64::from(poll) * 0.1;
            let decisions: Vec<Decision> = with_loss(Vec::new(), true, t)
                .into_iter()
                .map(|e| arbiter.observe(e, false))
                .collect();
            assert_eq!(decisions.last(), Some(&Decision::KillAll), "poll {poll}");
            arbiter.kill.reset();
        }
        // The user's own events come first, untouched.
        let click = UserEvent {
            kind: freefall_client_core::safety::UserEventKind::MouseDown,
            tag: 0,
            t: 1.0,
        };
        assert_eq!(with_loss(vec![click], true, 2.0)[0], click);
        assert_eq!(
            with_loss(vec![click], false, 2.0),
            [click],
            "hooks alive: nothing added"
        );
    }
}
