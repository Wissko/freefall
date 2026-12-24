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

/// When the hook thread dies, Esc twice can no longer be seen: the monitor
/// reports itself lost ([`UserEvent::monitor_lost`]) on every poll from
/// then on. The session stops as Esc twice stops it (fail-safe), for good:
/// the one-shot client's run ends, and the app's session refuses to resume
/// until Freefall starts again.
pub fn hooks_lost(t: f64) -> [UserEvent; 1] {
    [UserEvent::monitor_lost(t)]
}

/// How long the agent's own keys, buttons and wheels may take to come back
/// through the hooks (s). Windows calls a low-level hook within
/// LowLevelHooksTimeout (1 s at most) or removes it for good, without
/// telling anyone.
pub const HEARTBEAT_S: f64 = 2.0;

/// The most batches [`Heartbeat`] keeps waiting for.
const HEARTBEAT_KEEP: usize = 4096;

/// Watches for hooks Windows removed without notice. Every key, button and
/// wheel record the agent posts carries EVENT_TAG and comes back through
/// WH_KEYBOARD_LL or WH_MOUSE_LL while they work. A batch the agent posted
/// over [`HEARTBEAT_S`] ago, with none of its presses seen since (the
/// hooks never saw the agent press anything after it went out), means the
/// hooks are gone: Esc twice could no longer be seen. Times are taken
/// before a batch goes out, so a hook that answers before SendInput returns
/// still counts. A press another program swallows is forgiven by the next
/// one the hooks see.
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
