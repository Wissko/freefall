//! The persistent app's session: one session kept open while idle, so the
//! brain, and the MCP tools behind it, can act whenever asked, with the user
//! in charge through the app's own window.
//!
//! The UI runs on a thread of its own and talks to the session thread through
//! a channel of [`AppCommand`]s. [`serve`] applies them between brain messages
//! (the [`Client`] is single-threaded) and hands every [`AppEvent`] to a
//! callback. Only these commands resume a stop, change Drive consent or answer
//! a confirmation; nothing the brain sends can.
//!
//! The app connects with [`connect_app`] (`cfg.confirm_ui` on, so the user
//! answers confirmations), gives the client its user-input monitor
//! (`Client::set_user_monitor`), then runs [`serve`] on that thread until it
//! returns.

use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::protocol::SessionCreated;
use crate::session::{Client, ClientConfig, UserMonitor, reasons};
use crate::transport::{Transport, WsTransport};

pub use crate::session::{AppEvent, PendingConfirm};

/// What the app UI asks of the session.
#[derive(Clone, Debug, PartialEq)]
pub enum AppCommand {
    /// The Stop button: what Esc twice does.
    Stop,
    /// Resume after Esc twice or Stop. Refused while the user-input monitor
    /// is lost, until it is back: the UI hears [`AppEvent::Stopped`] with
    /// [`reasons::MONITOR_LOST`] again instead of [`AppEvent::Resumed`].
    Resume,
    /// The user's answer to a confirmation ([`AppEvent::Confirm`]).
    Confirm { confirm_id: String, approved: bool },
    /// The user turned Drive consent on or off.
    SetDriveConsent(bool),
    /// Leave the loop: the app is closing.
    Quit,
}

/// How often [`serve`] looks around.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cadence {
    /// The longest one turn waits for the brain (ms): the user's input, the
    /// UI's commands and countdowns are seen at least this often.
    pub poll_ms: u64,
    /// A frame at least this often while idle (ms): the brain's observe and
    /// act wait for a frame newer than their start.
    pub frame_every_ms: u64,
}

impl Default for Cadence {
    fn default() -> Self {
        Cadence {
            poll_ms: 100,
            frame_every_ms: 1000,
        }
    }
}

/// Why [`serve`] returned.
#[derive(Clone, Debug, PartialEq)]
pub enum AppExit {
    /// The app asked to quit, or its end of the command channel is gone.
    Quit,
    /// The brain closed the session or the connection broke: why.
    BrainClosed(String),
}

/// The local notes a session that runs for hours keeps: the newest of each kind.
const KEEP_NOTES: usize = 256;

/// Connect to the brain at `url` and start the session, with the owner
/// handshake when `cfg.owner_token` is set (nothing is shared with a program
/// that only holds the port). Returns the client and the brain's
/// `session.created`, whose recipients the app names before the first frame
/// (`disclosure::recipients`). The app sets `mode`, `drive_consent`,
/// `confirm_ui` and `owner_token` in `cfg`, then the user monitor on the
/// client.
pub fn connect_app(
    url: &str,
    cfg: ClientConfig,
    backends: Backends,
    timeout: Duration,
) -> Result<(Client<WsTransport>, SessionCreated), String> {
    connect(url, cfg, backends, None, timeout)
}

/// [`connect_app`] with the user monitor in place before the session starts,
/// as the one-shot runner has it.
pub(crate) fn connect(
    url: &str,
    cfg: ClientConfig,
    backends: Backends,
    monitor: Option<UserMonitor>,
    timeout: Duration,
) -> Result<(Client<WsTransport>, SessionCreated), String> {
    let t = WsTransport::connect(url, timeout)?;
    let mut c = Client::new(cfg, t, backends);
    if let Some(monitor) = monitor {
        c.set_user_monitor(monitor);
    }
    let created = c.start(timeout)?;
    Ok((c, created))
}

/// Keep the session open until the app quits or the brain goes away.
///
/// Each turn: poll the user's input (Esc twice, takeover); apply the UI's
/// commands in order (Stop, Resume, an answer, Drive consent, Quit); handle at
/// most one brain message, waiting at most `poll_ms`; deny the confirmations
/// whose time is up; send a frame at once, then every `frame_every_ms` and
/// right after a command batch, never while stopped; tell the brain when the
/// held keys or the consent changed; hand the new events to `on_event`.
///
/// `AppCommand::Quit` (or a closed command channel) returns `AppExit::Quit`,
/// a closed connection `AppExit::BrainClosed`; anything else that fails is an
/// error. Whatever ends the loop, what the agent holds is let go and every
/// waiting confirmation is a no (`on_event` hears it) before it returns. A
/// brain that stops reading ends the loop too, once a write to it has waited
/// [`crate::transport::WRITE_TIMEOUT`]: an app that waits for this thread to
/// end waits longer than that.
pub fn serve<T: Transport>(
    client: &mut Client<T>,
    commands: &Receiver<AppCommand>,
    on_event: &mut dyn FnMut(AppEvent),
    cadence: &Cadence,
) -> Result<AppExit, String> {
    let outcome = match turns(client, commands, on_event, cadence) {
        Err(e) => match client.closed_reason() {
            Some(why) => Ok(AppExit::BrainClosed(why.to_string())),
            None => Err(e),
        },
        done => done,
    };
    let released = client.release_input();
    if !released.is_empty() {
        client.log.push(format!("released on the way out: {released:?}"));
    }
    // Nobody answers once the loop is gone.
    let _ = client.deny_confirms(reasons::CLOSED);
    for e in client.take_app_events() {
        on_event(e);
    }
    outcome
}

fn turns<T: Transport>(
    c: &mut Client<T>,
    commands: &Receiver<AppCommand>,
    on_event: &mut dyn FnMut(AppEvent),
    cadence: &Cadence,
) -> Result<AppExit, String> {
    let wait = Duration::from_millis(cadence.poll_ms.max(1));
    let every = Duration::from_millis(cadence.frame_every_ms);
    let mut last_frame: Option<Instant> = None;
    let mut failing: Option<String> = None;
    loop {
        c.poll_user()?;
        if let Some(exit) = apply(c, commands)? {
            return Ok(exit);
        }
        c.pump(wait)?;
        c.expire_confirms()?;
        let due = last_frame.is_none_or(|t| t.elapsed() >= every);
        if (c.batch_finished() || due) && !c.is_stopped() {
            capture(c, &mut failing, on_event)?;
            last_frame = Some(Instant::now());
        }
        c.report_state(false)?;
        for e in c.take_app_events() {
            on_event(e);
        }
        trim(c);
    }
}

/// The UI's commands since the last turn, in order; Some to leave the loop.
fn apply<T: Transport>(c: &mut Client<T>, commands: &Receiver<AppCommand>) -> Result<Option<AppExit>, String> {
    loop {
        let command = match commands.try_recv() {
            Ok(command) => command,
            Err(TryRecvError::Empty) => return Ok(None),
            // The UI is gone: nobody can stop, answer or watch any more.
            Err(TryRecvError::Disconnected) => return Ok(Some(AppExit::Quit)),
        };
        match command {
            AppCommand::Stop => c.stop_by_user()?,
            AppCommand::Resume => {
                // Refused while the input monitor is lost; the UI hears why.
                c.resume_input();
            }
            AppCommand::Confirm { confirm_id, approved } => {
                c.answer_confirm(&confirm_id, approved)?;
            }
            AppCommand::SetDriveConsent(on) => c.set_drive_consent(on)?,
            AppCommand::Quit => return Ok(Some(AppExit::Quit)),
        }
    }
}

/// One frame for the brain. A capture that fails is noted, told to the UI
/// once, and tried again at the next beat; a closed connection ends the loop.
fn capture<T: Transport>(
    c: &mut Client<T>,
    failing: &mut Option<String>,
    on_event: &mut dyn FnMut(AppEvent),
) -> Result<(), String> {
    match c.capture_once() {
        Ok(_) => {
            *failing = None;
            Ok(())
        }
        Err(e) if c.closed_reason().is_some() => Err(e),
        Err(e) => {
            if failing.as_deref() != Some(e.as_str()) {
                c.log.push(format!("capture failed: {e}"));
                // What happened before comes first.
                for earlier in c.take_app_events() {
                    on_event(earlier);
                }
                on_event(AppEvent::Error(format!("screen capture failed: {e}")));
                *failing = Some(e);
            }
            Ok(())
        }
    }
}

/// A session that runs for hours keeps only its newest local notes.
fn trim<T: Transport>(c: &mut Client<T>) {
    keep_last(&mut c.log, KEEP_NOTES);
    keep_last(&mut c.labels, KEEP_NOTES);
    keep_last(&mut c.said, KEEP_NOTES);
    keep_last(&mut c.results, KEEP_NOTES);
}

fn keep_last<V>(v: &mut Vec<V>, n: usize) {
    if v.len() > n {
        v.drain(..v.len() - n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_cadence_polls_ten_times_a_second_and_frames_every_second() {
        assert_eq!(
            Cadence::default(),
            Cadence {
                poll_ms: 100,
                frame_every_ms: 1000
            }
        );
    }

    #[test]
    fn connect_app_starts_the_session_and_hands_back_what_the_brain_said() {
        use crate::protocol::{Mode, encode, ev};
        use serde_json::{Value, json};
        use tungstenite::Message;

        // A brain on a loopback port that answers session.create.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let brain = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let Ok(Message::Text(create)) = ws.read() else {
                panic!("no session.create");
            };
            let create: Value = serde_json::from_str(&create).unwrap();
            let created = json!({"session": "s_1", "brain": "freefall/0.2", "decider": "local"});
            let reply = encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created);
            ws.send(Message::text(reply)).unwrap();
            let _ = ws.read(); // until the client goes
            create
        });
        let mut cfg = ClientConfig::new("freefall-windows/0.3");
        cfg.mode = Mode::Drive;
        cfg.drive_consent = true;
        cfg.confirm_ui = true;
        let (c, created) = connect_app(&url, cfg, crate::fakes::backends(None).0, Duration::from_secs(5)).unwrap();
        assert_eq!(created.session, "s_1");
        assert_eq!(
            created.decider.as_deref(),
            Some("local"),
            "what the app names before a frame"
        );
        assert_eq!(c.session.as_deref(), Some("s_1"));
        drop(c);
        let create = brain.join().unwrap();
        assert_eq!(create["type"], "session.create");
        assert_eq!(create["data"]["mode"], "drive");
        assert_eq!(create["data"]["modes"], json!(["dry-run", "drive"]));
        assert_eq!(create["data"]["drive_consent"], json!(true));
        assert_eq!(create["data"]["platform"], "windows");
    }

    #[test]
    fn a_brain_that_stops_reading_ends_the_loop_and_the_agent_lets_go() {
        use crate::protocol::{Mode, encode, ev};
        use serde_json::json;
        use std::sync::mpsc::channel;
        use tungstenite::Message;

        // The brain starts the session, has the agent hold shift once the
        // first frame is in, then hangs with its socket open: it never reads
        // again.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let (hung_tx, hung_rx) = channel::<()>();
        let brain = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let _create = ws.read().unwrap();
            let created = json!({"session": "s_1", "brain": "freefall/0.2"});
            let say = |kind, data| Message::text(encode(kind, Some("s_1"), 0.0, 1, &data));
            ws.send(say(ev::SESSION_CREATED, created)).unwrap();
            while !matches!(ws.read().expect("the first frame"), Message::Binary(_)) {}
            let hold = json!({"cmds": [{"cmd_id": "c1", "line": "hold shift", "frame_seq": 1, "mode": "drive"}]});
            ws.send(say(ev::COMMANDS, hold)).unwrap();
            let _ = hung_rx.recv_timeout(Duration::from_secs(60));
        });
        // The session on a thread of its own, as in the app: a write that
        // blocked for good fails this test instead of hanging it.
        let (done_tx, done_rx) = channel();
        std::thread::spawn(move || {
            let mut t = WsTransport::connect(&url, Duration::from_secs(5)).unwrap();
            t.set_write_timeout(Duration::from_millis(300)).unwrap();
            let (backends, h) = crate::fakes::backends(None);
            let mut cfg = ClientConfig::new("freefall-windows/0.3");
            cfg.mode = Mode::Drive;
            cfg.drive_consent = true;
            cfg.confirm_ui = true;
            let mut c = Client::new(cfg, t, backends);
            c.start(Duration::from_secs(5)).unwrap();
            let (_ui, commands) = channel::<AppCommand>();
            let cadence = Cadence {
                poll_ms: 1,
                frame_every_ms: 1,
            };
            let exit = serve(&mut c, &commands, &mut |_| {}, &cadence);
            let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
            let held = h.held.borrow().names();
            let released = h.released.borrow().clone();
            let _ = done_tx.send((exit, posted, held, released));
        });
        let done = done_rx.recv_timeout(Duration::from_secs(30));
        hung_tx.send(()).unwrap();
        brain.join().unwrap();
        let (exit, posted, held, released) =
            done.expect("serve still blocked in a write to a brain that stopped reading");
        assert!(matches!(exit, Ok(AppExit::BrainClosed(_))), "{exit:?}");
        assert!(posted.iter().any(|e| e == "key_down shift"), "{posted:?}");
        assert!(held.is_empty(), "shift let go on the way out");
        assert_eq!(released.last(), Some(&vec!["shift".to_string()]));
    }

    #[test]
    fn a_long_session_keeps_its_newest_notes() {
        let mut v: Vec<u32> = (0..10).collect();
        keep_last(&mut v, 3);
        assert_eq!(v, [7, 8, 9]);
        keep_last(&mut v, 5);
        assert_eq!(v, [7, 8, 9]);
    }
}
