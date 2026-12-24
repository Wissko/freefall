//! Low-level keyboard and mouse hook data to the core's user events, pure.
//! The real monitor (`win::monitor`) installs WH_KEYBOARD_LL and WH_MOUSE_LL
//! on a thread of its own, never swallows an event (always CallNextHookEx),
//! and feeds these to the session: Esc twice stops everything, other user
//! input while the agent works takes over.
//!
//! The agent's own SendInput records carry `EVENT_TAG` in dwExtraInfo, so the
//! arbiter ignores them. Input injected by any other program has another tag
//! and counts as the user's, which is the safe side. Background mode posts
//! window messages that never pass through these hooks.
//!
//! The agent's presses coming back through each hook tell that the hook is
//! still there ([`Heartbeats`]). Why the hooks are lost ([`Loss`]) decides
//! what the app does: it puts them back when only their heartbeat stopped,
//! a few times at most ([`Reinstalls`]).

use std::collections::VecDeque;

use freefall_client_core::safety::{EVENT_TAG, UserEvent, UserEventKind};

pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MBUTTONDOWN: u32 = 0x0207;
pub const WM_MBUTTONUP: u32 = 0x0208;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_XBUTTONDOWN: u32 = 0x020B;
pub const WM_XBUTTONUP: u32 = 0x020C;
pub const WM_MOUSEHWHEEL: u32 = 0x020E;
pub const VK_ESCAPE: u32 = 0x1B;

/// What a GetMessageW return value means for a message loop: a message to
/// dispatch (non-zero), WM_QUIT (0), or an error (-1). Treating -1 as a
/// message, as `BOOL::as_bool` does, spins the loop forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pumped {
    Message,
    Quit,
    Failed,
}

pub fn pumped(get_message: i32) -> Pumped {
    match get_message {
        0 => Pumped::Quit,
        -1 => Pumped::Failed,
        _ => Pumped::Message,
    }
}

/// While the input hooks are lost ([`Loss`]), Esc twice can no longer be
/// seen: the monitor reports itself lost ([`UserEvent::monitor_lost`]) on
/// every poll. The session stops as Esc twice stops it (fail-safe) and
/// refuses to resume: the one-shot client's run ends, and the app's session
/// stays stopped until the app puts the hooks back and tells it
/// ([`UserEvent::monitor_restored`]), then until the user's Resume.
pub fn hooks_lost(t: f64) -> [UserEvent; 1] {
    [UserEvent::monitor_lost(t)]
}

/// Why the input hooks are lost (`win::monitor::loss`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loss {
    /// The agent's own presses stopped coming back through a hook
    /// ([`Heartbeats`]): Windows removed it on a busy PC, or a program
    /// swallowed the agent's last presses. A new monitor puts the hooks back.
    Heartbeat,
    /// The hook thread's message loop ended unasked (an error, or a WM_QUIT
    /// another program posted): the hooks went with it.
    Thread,
}

/// How many times the app puts the input hooks back after their heartbeat
/// stopped, within [`REINSTALL_WINDOW_S`]. A PC too busy to keep them loses
/// them again and again: past this, Drive stays stopped until Freefall
/// starts again.
pub const MAX_REINSTALLS: usize = 3;
/// The time [`MAX_REINSTALLS`] counts over: 10 minutes (s).
pub const REINSTALL_WINDOW_S: f64 = 600.0;

/// When the app put the input hooks back lately, oldest first.
#[derive(Debug, Default)]
pub struct Reinstalls {
    at: VecDeque<f64>,
}

impl Reinstalls {
    /// Whether the hooks may go back at `now` (s, a monotonic clock): fewer
    /// than [`MAX_REINSTALLS`] reinstalls in the last [`REINSTALL_WINDOW_S`].
    /// A yes counts as one.
    pub fn allow(&mut self, now: f64) -> bool {
        while self.at.front().is_some_and(|&t| now - t >= REINSTALL_WINDOW_S) {
            self.at.pop_front();
        }
        if self.at.len() >= MAX_REINSTALLS {
            return false;
        }
        self.at.push_back(now);
        true
    }
}

/// How long the agent's own keys, buttons and wheels may take to come back
/// through the hooks (s). Windows calls a low-level hook within
/// LowLevelHooksTimeout (1 s at most) or removes it for good, without
/// telling anyone.
pub const HEARTBEAT_S: f64 = 2.0;

/// The most batches [`Heartbeat`] keeps waiting for.
const HEARTBEAT_KEEP: usize = 4096;

/// Watches one hook for its removal without notice ([`Heartbeats`] keep
/// one per hook). Every key, button and wheel record the agent posts
/// carries EVENT_TAG and comes back through its hook while that works. A
/// batch the agent posted over [`HEARTBEAT_S`] ago, with none of the
/// agent's presses seen by that hook since, means the hook is gone: for
/// the keyboard hook, Esc twice could no longer be seen. Times are taken
/// before a batch goes out, so a hook that answers before SendInput returns
/// still counts. A press another program swallows is forgiven by the next
/// one the hook sees.
#[derive(Debug, Default)]
pub struct Heartbeat {
    /// When each batch with presses went out, oldest first, until the
    /// hooks see one of the agent's presses after it.
    waiting: VecDeque<f64>,
}

impl Heartbeat {
    pub const fn new() -> Heartbeat {
        Heartbeat {
            waiting: VecDeque::new(),
        }
    }

    /// A batch with key, button or wheel records went out; `t` was taken
    /// before it was sent.
    pub fn posted(&mut self, t: f64) {
        if self.waiting.len() < HEARTBEAT_KEEP {
            self.waiting.push_back(t);
        }
    }

    /// Whether the hooks are gone at `now`: a batch went out more than
    /// [`HEARTBEAT_S`] ago and they saw none of the agent's presses since
    /// (`seen`: when they last saw one).
    pub fn lost(&mut self, seen: Option<f64>, now: f64) -> bool {
        while let (Some(&t), Some(seen)) = (self.waiting.front(), seen)
            && t <= seen
        {
            self.waiting.pop_front();
        }
        self.waiting.front().is_some_and(|&t| now - t > HEARTBEAT_S)
    }

    /// A new monitor: nothing waits.
    pub fn clear(&mut self) {
        self.waiting.clear();
    }
}

/// One [`Heartbeat`] per hook. WH_KEYBOARD_LL sees the agent's keys come
/// back and WH_MOUSE_LL its buttons and wheels, and Windows removes each
/// hook on its own: a click the mouse hook still sees says nothing of the
/// keyboard hook, which Esc twice needs, nor a key of the mouse hook, which
/// the user's pointer needs to take over. Either one lost means the hooks
/// are lost.
#[derive(Debug, Default)]
pub struct Heartbeats {
    /// The agent's batches with keys, for the keyboard hook.
    pub keys: Heartbeat,
    /// Its batches with buttons or wheels, for the mouse hook.
    pub mouse: Heartbeat,
}

impl Heartbeats {
    pub const fn new() -> Heartbeats {
        Heartbeats {
            keys: Heartbeat::new(),
            mouse: Heartbeat::new(),
        }
    }

    /// A batch went out with `keys` key presses and `mouse` button and wheel
    /// presses (`keys::presses`); `t` was taken before it was sent.
    pub fn posted(&mut self, keys: usize, mouse: usize, t: f64) {
        if keys > 0 {
            self.keys.posted(t);
        }
        if mouse > 0 {
            self.mouse.posted(t);
        }
    }

    /// Whether a hook is gone at `now`: `key_seen` and `mouse_seen` are when
    /// the keyboard hook and the mouse hook last saw one of the agent's
    /// presses, each its own.
    pub fn lost(&mut self, key_seen: Option<f64>, mouse_seen: Option<f64>, now: f64) -> bool {
        let keys = self.keys.lost(key_seen, now);
        let mouse = self.mouse.lost(mouse_seen, now);
        keys || mouse
    }

    /// A new monitor: nothing waits.
    pub fn clear(&mut self) {
        self.keys.clear();
        self.mouse.clear();
    }
}

/// One of the agent's own presses coming back through the hooks: its tag,
/// and a key, a button or a wheel, not a pointer move (a move to where the
/// pointer already is may never reach them).
pub fn agent_press(e: &UserEvent) -> bool {
    e.tag == EVENT_TAG && e.kind != UserEventKind::MouseMove
}

/// Input that stops a typed line in drive mode: a key or button press or a
/// scroll by the user, not the agent's own tagged input. Releases and plain
/// pointer moves do not count.
pub fn counts_as_user_input(e: &UserEvent) -> bool {
    e.tag != EVENT_TAG
        && matches!(
            e.kind,
            UserEventKind::KeyDown { .. } | UserEventKind::MouseDown | UserEventKind::Scroll
        )
}

/// KBDLLHOOKSTRUCT fields to an event. `extra` is dwExtraInfo.
pub fn keyboard(wparam: u32, vk: u32, extra: usize, t: f64) -> Option<UserEvent> {
    let kind = match wparam {
        WM_KEYDOWN | WM_SYSKEYDOWN => UserEventKind::KeyDown {
            escape: vk == VK_ESCAPE,
        },
        WM_KEYUP | WM_SYSKEYUP => UserEventKind::KeyUp,
        _ => return None,
    };
    Some(UserEvent {
        kind,
        tag: extra as i64,
        t,
    })
}

/// MSLLHOOKSTRUCT fields to an event. `extra` is dwExtraInfo.
pub fn mouse(wparam: u32, extra: usize, t: f64) -> Option<UserEvent> {
    let kind = match wparam {
        WM_MOUSEMOVE => UserEventKind::MouseMove,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => UserEventKind::MouseDown,
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => UserEventKind::MouseUp,
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => UserEventKind::Scroll,
        _ => return None,
    };
    Some(UserEvent {
        kind,
        tag: extra as i64,
        t,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::EXTRA_INFO;
    use freefall_client_core::safety::{Decision, InputArbiter};

    #[test]
    fn user_escape_twice_kills_and_agent_input_is_ignored() {
        let mut a = InputArbiter::new();
        let esc = |t| keyboard(WM_KEYDOWN, VK_ESCAPE, 0, t).unwrap();
        assert_eq!(a.observe(esc(0.0), true), Decision::Interrupt);
        assert_eq!(a.observe(esc(0.4), true), Decision::KillAll);
        // The agent's own Esc (tagged) never counts toward Esc twice.
        let mut a = InputArbiter::new();
        let ours = |t| keyboard(WM_KEYDOWN, VK_ESCAPE, EXTRA_INFO, t).unwrap();
        assert_eq!(a.observe(ours(0.0), true), Decision::Ignore);
        assert_eq!(a.observe(ours(0.1), true), Decision::Ignore);
        assert!(!a.kill.stopped());
    }

    #[test]
    fn a_failed_message_loop_stops_instead_of_spinning() {
        assert_eq!(pumped(1), Pumped::Message);
        assert_eq!(pumped(0), Pumped::Quit);
        assert_eq!(pumped(-1), Pumped::Failed, "-1 is an error, not a message");
        let mut a = InputArbiter::new();
        let d: Vec<Decision> = hooks_lost(5.0).into_iter().map(|e| a.observe(e, false)).collect();
        assert_eq!(d.last(), Some(&Decision::KillAll), "losing the hooks stops the session");
        assert_eq!(
            hooks_lost(5.0),
            [UserEvent::monitor_lost(5.0)],
            "a lost monitor, which no Resume lifts, not an Esc twice the user never pressed"
        );
    }

    #[test]
    fn user_clicks_take_over_and_unknown_messages_are_skipped() {
        let mut a = InputArbiter::new();
        assert_eq!(
            a.observe(mouse(WM_LBUTTONDOWN, 0, 1.0).unwrap(), true),
            Decision::Interrupt
        );
        assert_eq!(
            a.observe(mouse(WM_LBUTTONDOWN, EXTRA_INFO, 1.1).unwrap(), true),
            Decision::Ignore
        );
        assert_eq!(
            keyboard(WM_SYSKEYDOWN, 0x12, 0, 0.0).unwrap().kind,
            UserEventKind::KeyDown { escape: false }
        );
        assert_eq!(mouse(WM_MOUSEHWHEEL, 0, 0.0).unwrap().kind, UserEventKind::Scroll);
        assert!(mouse(0x0999, 0, 0.0).is_none());
        assert!(keyboard(0x0999, VK_ESCAPE, 0, 0.0).is_none());
    }

    #[test]
    fn presses_the_hooks_never_see_again_mean_windows_removed_them() {
        // rr-safety-silent-hook-removal-undetected: a batch posted at 10 s.
        let mut beat = Heartbeat::new();
        assert!(!beat.lost(None, 100.0), "nothing posted, nothing to miss");
        beat.posted(10.0);
        assert!(!beat.lost(None, 10.5), "still on its way");
        assert!(!beat.lost(None, 10.0 + HEARTBEAT_S), "just in time");
        assert!(beat.lost(None, 12.5), "never seen: the hooks are gone");
        assert!(
            beat.lost(Some(9.9), 12.5),
            "a press seen before it went out says nothing"
        );
        // Seen after it went out, even before SendInput returned: alive.
        assert!(!beat.lost(Some(10.0), 12.5));
        assert!(!beat.lost(None, 50.0), "and forgotten");
        // A press another program swallowed is forgiven by the next one seen.
        beat.posted(20.0);
        beat.posted(20.3);
        assert!(!beat.lost(Some(20.4), 30.0));
        // Typing goes on while the hooks are gone: the first unseen batch counts.
        beat.posted(40.0);
        beat.posted(41.0);
        beat.posted(42.5);
        assert!(beat.lost(Some(20.4), 42.6));
        beat.clear();
        assert!(!beat.lost(None, 99.0), "a new monitor starts over");
        // Only the agent's tagged keys, buttons and wheels come back as presses.
        let tagged = |kind| UserEvent {
            kind,
            tag: EVENT_TAG,
            t: 0.0,
        };
        assert!(agent_press(&tagged(UserEventKind::KeyDown { escape: false })));
        assert!(agent_press(&tagged(UserEventKind::KeyUp)));
        assert!(agent_press(&tagged(UserEventKind::MouseDown)));
        assert!(agent_press(&tagged(UserEventKind::MouseUp)));
        assert!(agent_press(&tagged(UserEventKind::Scroll)));
        assert!(
            !agent_press(&tagged(UserEventKind::MouseMove)),
            "a move may not come back"
        );
        assert!(
            !agent_press(&mouse(WM_LBUTTONDOWN, 0, 0.0).unwrap()),
            "the user's own click"
        );
    }

    #[test]
    fn each_hook_has_a_heartbeat_of_its_own() {
        // rr2-heartbeat-one-seen-time: Windows removes WH_KEYBOARD_LL and
        // WH_MOUSE_LL each on its own. A key batch at 10.0 that the keyboard
        // hook never sees is not forgiven by a tagged click the mouse hook
        // sees at 10.55, and the reverse.
        let click = mouse(WM_LBUTTONDOWN, EXTRA_INFO, 10.55).unwrap();
        let key = keyboard(WM_KEYDOWN, 0x41, EXTRA_INFO, 10.55).unwrap();
        assert!(agent_press(&click) && agent_press(&key));
        let mut beats = Heartbeats::new();
        beats.posted(1, 0, 10.0);
        assert!(!beats.lost(None, Some(click.t), 11.0), "still on its way");
        assert!(beats.lost(None, Some(click.t), 12.1), "the keyboard hook is gone");
        let mut beats = Heartbeats::new();
        beats.posted(0, 1, 10.0);
        assert!(!beats.lost(Some(key.t), None, 11.0));
        assert!(beats.lost(Some(key.t), None, 12.1), "the mouse hook is gone");
        // Each seen by its own hook: both alive.
        let mut beats = Heartbeats::new();
        beats.posted(1, 0, 10.0);
        beats.posted(0, 1, 10.2);
        assert!(!beats.lost(Some(10.1), Some(10.3), 30.0));
        // A batch with both waits for both hooks.
        let both = |key_seen, mouse_seen| {
            let mut beats = Heartbeats::new();
            beats.posted(2, 1, 40.0);
            beats.lost(key_seen, mouse_seen, 42.1)
        };
        assert!(both(Some(40.1), None));
        assert!(both(None, Some(40.1)));
        assert!(!both(Some(40.1), Some(40.2)));
        // Nothing pressed: nothing to wait for. A new monitor starts over.
        beats.posted(0, 0, 50.0);
        assert!(!beats.lost(None, None, 99.0));
        beats.posted(1, 1, 60.0);
        beats.clear();
        assert!(!beats.lost(None, None, 99.0));
    }

    #[test]
    fn the_hooks_go_back_three_times_in_ten_minutes_at_most() {
        // rr2-heartbeat-latch-permanent: past the third reinstall within 10
        // minutes, the PC is too busy to keep them and Drive stays stopped.
        let mut r = Reinstalls::default();
        assert!(r.allow(100.0));
        assert!(r.allow(200.0));
        assert!(r.allow(650.0));
        assert!(!r.allow(699.9), "a fourth within 10 minutes of the first");
        assert!(r.allow(700.0), "10 minutes after the first, two are left in the window");
        assert!(!r.allow(799.0));
        assert!(r.allow(800.0));
        // Spread out, they never run out; three close together do.
        let mut r = Reinstalls::default();
        for k in 0..12 {
            assert!(r.allow(f64::from(k) * 250.0), "reinstall {k}");
        }
        let mut r = Reinstalls::default();
        assert!(r.allow(0.0) && r.allow(199.0) && r.allow(398.0));
        assert!(!r.allow(597.0));
        assert_eq!((MAX_REINSTALLS, REINSTALL_WINDOW_S), (3, 600.0));
    }

    #[test]
    fn only_the_users_presses_and_scrolls_stop_a_typed_line() {
        let user = |e: Option<UserEvent>| counts_as_user_input(&e.unwrap());
        assert!(user(keyboard(WM_KEYDOWN, VK_ESCAPE, 0, 0.0)));
        assert!(user(keyboard(WM_SYSKEYDOWN, 0x12, 0, 0.0)));
        assert!(user(mouse(WM_RBUTTONDOWN, 0, 0.0)));
        assert!(user(mouse(WM_MOUSEWHEEL, 0, 0.0)));
        // The agent's own typing is tagged and never stops itself.
        assert!(!user(keyboard(WM_KEYDOWN, 0x41, EXTRA_INFO, 0.0)));
        assert!(!user(mouse(WM_LBUTTONDOWN, EXTRA_INFO, 0.0)));
        // Releases and a bumped mouse do not count.
        assert!(!user(keyboard(WM_KEYUP, 0x10, 0, 0.0)));
        assert!(!user(mouse(WM_LBUTTONUP, 0, 0.0)));
        assert!(!user(mouse(WM_MOUSEMOVE, 0, 0.0)));
    }
}
