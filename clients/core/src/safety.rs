//! Client-side safety: Esc twice stops everything, user input interrupts the
//! agent, the session mode gates every command, and confirmations default to
//! deny. Mirrors `KillSwitch` and `InputArbiter` in the Swift client.

use crate::protocol::Mode;

/// Tag put on every input event the agent posts, so the monitor can tell agent
/// input from the user's. Same value as the Python core and the Swift client.
pub const EVENT_TAG: i64 = 0x05C7_D1FE;

/// Why everything stopped when the user-input monitor is gone (its hooks or
/// its connection): nothing sees Esc twice any more.
pub const MONITOR_LOST: &str = "Freefall can no longer see Esc twice: quit and start it again";

#[derive(Debug, Clone, Default)]
pub struct KillSwitch {
    window_s: f64,
    last_escape: Option<f64>,
    reason: Option<String>,
}

impl KillSwitch {
    pub fn new() -> Self {
        KillSwitch {
            window_s: 1.0,
            last_escape: None,
            reason: None,
        }
    }
    pub fn stopped(&self) -> bool {
        self.reason.is_some()
    }
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
    /// Returns true when this Esc is the second within the window.
    pub fn on_escape(&mut self, t: f64) -> bool {
        if let Some(last) = self.last_escape
            && t - last >= 0.0
            && t - last <= self.window_s
        {
            self.trigger("Esc pressed twice");
            self.last_escape = None;
            return true;
        }
        self.last_escape = Some(t);
        false
    }
    pub fn trigger(&mut self, why: &str) {
        if self.reason.is_none() {
            self.reason = Some(why.to_string());
        }
    }
    pub fn reset(&mut self) {
        self.reason = None;
        self.last_escape = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserEventKind {
    KeyDown {
        escape: bool,
    },
    KeyUp,
    MouseDown,
    MouseUp,
    MouseMove,
    Scroll,
    /// Not the user's input: the monitor itself can no longer see it (its
    /// hooks or its connection are gone), so nothing sees Esc twice. Every
    /// poll reports it again while it lasts. Everything stops, and a session
    /// refuses to resume after it until the monitor reports itself back
    /// ([`UserEventKind::MonitorRestored`]).
    MonitorLost,
    /// Not the user's input either: a monitor that reported itself lost sees
    /// the user's input again (the app put its hooks back). The session
    /// stays stopped until the user resumes, as after Esc twice. Only the
    /// app's own monitor reports it; nothing the brain sends can.
    MonitorRestored,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UserEvent {
    pub kind: UserEventKind,
    /// The tag the OS reports for the event (`EVENT_TAG` for agent input).
    pub tag: i64,
    pub t: f64,
}

impl UserEvent {
    /// What a monitor that lost its hooks or its connection reports at `t`
    /// (its own clock), on every poll from then on.
    pub fn monitor_lost(t: f64) -> UserEvent {
        UserEvent {
            kind: UserEventKind::MonitorLost,
            tag: 0,
            t,
        }
    }

    /// What the app's monitor reports at `t` (its own clock) once it sees
    /// the user's input again after [`UserEvent::monitor_lost`]: its hooks
    /// are back.
    pub fn monitor_restored(t: f64) -> UserEvent {
        UserEvent {
            kind: UserEventKind::MonitorRestored,
            tag: 0,
            t,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Ignore,
    /// The user took over: NACK pending commands, release held input.
    Interrupt,
    /// Esc twice: stop everything, end Live, release everything.
    KillAll,
}

#[derive(Debug, Clone, Default)]
pub struct InputArbiter {
    pub kill: KillSwitch,
    moves: Vec<f64>,
}

impl InputArbiter {
    pub fn new() -> Self {
        InputArbiter {
            kill: KillSwitch::new(),
            moves: Vec::new(),
        }
    }
    pub fn observe(&mut self, e: UserEvent, agent_busy: bool) -> Decision {
        if e.kind == UserEventKind::MonitorLost {
            // Whatever its tag: nothing sees Esc twice any more.
            self.kill.trigger(MONITOR_LOST);
            return Decision::KillAll;
        }
        if e.tag == EVENT_TAG {
            return Decision::Ignore;
        }
        if let UserEventKind::KeyDown { escape: true } = e.kind {
            if self.kill.on_escape(e.t) {
                return Decision::KillAll;
            }
            return if agent_busy {
                Decision::Interrupt
            } else {
                Decision::Ignore
            };
        }
        if !agent_busy {
            return Decision::Ignore;
        }
        match e.kind {
            UserEventKind::KeyDown { .. } | UserEventKind::MouseDown | UserEventKind::Scroll => Decision::Interrupt,
            UserEventKind::MouseMove => {
                self.moves.retain(|t| e.t - t <= 0.25);
                self.moves.push(e.t);
                if self.moves.len() >= 3 {
                    Decision::Interrupt
                } else {
                    Decision::Ignore
                }
            }
            UserEventKind::KeyUp
            | UserEventKind::MouseUp
            | UserEventKind::MonitorLost
            | UserEventKind::MonitorRestored => Decision::Ignore,
        }
    }
}

/// What a client without UI answers to `confirm.request`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfirmPolicy {
    #[default]
    Deny,
    Approve,
}

/// May a command with `cmd_mode` run in a session in `session_mode`, and in
/// which mode? Ok is the mode it runs in: the session's, or dry-run for a
/// dry-run line in an acting session (Drive or Background), which is planned
/// and posts nothing, as the Swift client simulates it. The brain can then
/// switch such a session to dry-run (MCP `set_mode`). Every other mismatch is
/// refused. Err is the `bad_command` reason sent back.
pub fn check_mode(
    session_mode: Mode,
    cmd_mode: Option<Mode>,
    drive_consent: bool,
    bound: bool,
) -> Result<Mode, String> {
    if let Some(m) = cmd_mode
        && m != session_mode
    {
        if m == Mode::DryRun && matches!(session_mode, Mode::Drive | Mode::Background) {
            return Ok(Mode::DryRun);
        }
        return Err(format!(
            "bad_command: mode {} in a {} session",
            m.as_str(),
            session_mode.as_str()
        ));
    }
    match session_mode {
        Mode::DryRun => Ok(Mode::DryRun),
        // Defense in depth: the brain never sends acting lines in guide, and
        // the client refuses them anyway (like the Swift Executor).
        Mode::Guide => Err("bad_command: guide mode never acts".into()),
        Mode::Background if !bound => Err("no_target_app".into()),
        Mode::Background => Ok(Mode::Background),
        Mode::Drive if !drive_consent => Err("bad_command: drive needs consent".into()),
        Mode::Drive => Ok(Mode::Drive),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(escape: bool, t: f64) -> UserEvent {
        UserEvent {
            kind: UserEventKind::KeyDown { escape },
            tag: 0,
            t,
        }
    }

    #[test]
    fn escape_twice_within_a_second_kills() {
        let mut a = InputArbiter::new();
        assert_eq!(a.observe(key(true, 0.0), false), Decision::Ignore);
        assert_eq!(a.observe(key(true, 1.5), false), Decision::Ignore); // too slow: starts again
        assert_eq!(a.observe(key(true, 2.2), true), Decision::KillAll);
        assert!(a.kill.stopped());
    }

    #[test]
    fn agent_input_is_ignored_and_user_input_interrupts() {
        let mut a = InputArbiter::new();
        let ours = UserEvent {
            kind: UserEventKind::MouseDown,
            tag: EVENT_TAG,
            t: 0.0,
        };
        assert_eq!(a.observe(ours, true), Decision::Ignore);
        assert_eq!(
            a.observe(
                UserEvent {
                    kind: UserEventKind::MouseDown,
                    tag: 0,
                    t: 0.1
                },
                true
            ),
            Decision::Interrupt
        );
        assert_eq!(a.observe(key(false, 0.2), false), Decision::Ignore);
        let mv = |t| UserEvent {
            kind: UserEventKind::MouseMove,
            tag: 0,
            t,
        };
        assert_eq!(a.observe(mv(1.0), true), Decision::Ignore);
        assert_eq!(a.observe(mv(1.1), true), Decision::Ignore);
        assert_eq!(a.observe(mv(1.2), true), Decision::Interrupt);
    }

    #[test]
    fn a_lost_monitor_kills_whatever_its_tag_and_whether_the_agent_is_busy() {
        for (tag, busy) in [(0, false), (0, true), (EVENT_TAG, false)] {
            let mut a = InputArbiter::new();
            let lost = UserEvent {
                tag,
                ..UserEvent::monitor_lost(3.0)
            };
            assert_eq!(a.observe(lost, busy), Decision::KillAll, "tag {tag} busy {busy}");
            assert_eq!(a.kill.reason(), Some(MONITOR_LOST));
        }
        // Esc twice already stopped: its reason stays the first one.
        let mut a = InputArbiter::new();
        a.observe(key(true, 0.0), false);
        a.observe(key(true, 0.2), false);
        assert_eq!(a.observe(UserEvent::monitor_lost(1.0), false), Decision::KillAll);
        assert_eq!(a.kill.reason(), Some("Esc pressed twice"));
    }

    #[test]
    fn a_restored_monitor_is_no_input_and_lifts_no_stop() {
        for busy in [false, true] {
            let mut a = InputArbiter::new();
            assert_eq!(a.observe(UserEvent::monitor_lost(1.0), busy), Decision::KillAll);
            assert_eq!(a.observe(UserEvent::monitor_restored(2.0), busy), Decision::Ignore);
            assert!(a.kill.stopped(), "only the user's Resume lifts the stop");
        }
    }

    #[test]
    fn modes_gate_commands() {
        assert!(check_mode(Mode::DryRun, Some(Mode::DryRun), false, false).is_ok());
        assert!(check_mode(Mode::DryRun, Some(Mode::Drive), true, true).is_err());
        assert_eq!(
            check_mode(Mode::Background, None, false, false),
            Err("no_target_app".into())
        );
        assert!(check_mode(Mode::Drive, None, false, true).is_err());
        assert!(check_mode(Mode::Drive, None, true, false).is_ok());
        assert!(
            check_mode(Mode::Guide, None, true, true).is_err(),
            "guide never acts, even bound and consented"
        );
        assert!(check_mode(Mode::Guide, Some(Mode::Guide), true, true).is_err());
        assert_eq!(ConfirmPolicy::default(), ConfirmPolicy::Deny);
    }

    #[test]
    fn a_dry_run_line_in_an_acting_session_is_planned_and_other_mismatches_refused() {
        // Ok names the mode the line runs in.
        assert_eq!(check_mode(Mode::Drive, None, true, false), Ok(Mode::Drive));
        assert_eq!(
            check_mode(Mode::Background, Some(Mode::Background), false, true),
            Ok(Mode::Background)
        );
        assert_eq!(
            check_mode(Mode::DryRun, Some(Mode::DryRun), false, false),
            Ok(Mode::DryRun)
        );
        // The brain switched an acting session to dry-run: planned, nothing
        // posted, so neither consent nor a target is needed.
        assert_eq!(
            check_mode(Mode::Drive, Some(Mode::DryRun), false, false),
            Ok(Mode::DryRun)
        );
        assert_eq!(
            check_mode(Mode::Background, Some(Mode::DryRun), false, false),
            Ok(Mode::DryRun)
        );
        // Every other mismatch is still refused; guide never even plans a line.
        assert_eq!(
            check_mode(Mode::Guide, Some(Mode::DryRun), true, true),
            Err("bad_command: mode dry-run in a guide session".into())
        );
        assert_eq!(
            check_mode(Mode::Drive, Some(Mode::Background), true, true),
            Err("bad_command: mode background in a drive session".into())
        );
        assert!(check_mode(Mode::Background, Some(Mode::Drive), true, true).is_err());
        assert!(check_mode(Mode::DryRun, Some(Mode::Background), true, true).is_err());
    }
}
