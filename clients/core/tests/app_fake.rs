//! The app's session loop (`app::serve`) on this thread against a scripted
//! brain on another, with the fake OS backends: the app UI's commands go in
//! through the channel, its events come out of the callback. Nothing on this
//! machine is captured or touched.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use freefall_client_core::app::{self, AppCommand, AppExit, Cadence};
use freefall_client_core::fakes::{self, FakeHandles};
use freefall_client_core::media;
use freefall_client_core::protocol::Mode;
use freefall_client_core::safety::UserEvent;
use freefall_client_core::session::reasons;
use freefall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use freefall_client_core::{AppEvent, Client, ClientConfig};
use serde_json::{Value, json};

/// Long enough for a loaded machine, short enough to fail fast.
const WAIT: Duration = Duration::from_secs(5);

/// A cadence whose idle frames never come during a test: the only frames are
/// the first one and those right after a command batch.
const NO_IDLE_FRAMES: Cadence = Cadence {
    poll_ms: 5,
    frame_every_ms: 600_000,
};

/// The brain's end of the session, and the app UI's: its commands, and the
/// events `serve` handed to it.
struct Brain {
    t: Option<MemTransport>,
    app: Sender<AppCommand>,
    ui_events: Receiver<AppEvent>,
}

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.t.as_mut().expect("open").send_text(env.to_string()).unwrap();
    }

    /// The next message of `kind` from the client, past any other (frames,
    /// state). A frame reads as "media" with its header's ts and seq.
    fn until(&mut self, kind: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no {kind} from the client");
            match self.t.as_mut().expect("open").recv(left).unwrap() {
                Some(Incoming::Text(t)) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    if v["type"] == kind {
                        return v["data"].clone();
                    }
                }
                Some(Incoming::Binary(b)) if kind == "media" => {
                    let (_, ts, seq, _) = media::decode(&b).unwrap();
                    return json!({"ts": ts, "seq": seq});
                }
                Some(Incoming::Binary(_)) | None => {}
                Some(Incoming::Closed) => panic!("closed while waiting for {kind}"),
            }
        }
    }

    /// The first event the UI heard since the last call that `wanted` picks.
    fn heard(&mut self, wanted: impl Fn(&AppEvent) -> bool) -> AppEvent {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.ui_events.recv_timeout(left) {
                Ok(e) if wanted(&e) => return e,
                Ok(_) => {}
                Err(e) => panic!("the UI heard nothing wanted: {e}"),
            }
        }
    }

    /// The app UI's button or answer.
    fn app(&self, command: AppCommand) {
        self.app.send(command).unwrap();
    }

    /// The brain goes away.
    fn close(&mut self) {
        self.t = None;
    }
}

/// A started Drive session with the user's consent and an app UI for
/// confirmations, as the app opens it.
fn drive_client() -> (Client<MemTransport>, MemTransport, FakeHandles) {
    let (client_end, mut brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(None);
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Drive;
    cfg.drive_consent = true;
    cfg.confirm_ui = true;
    let created = json!({"type": "session.created", "id": "e", "session": "s_1", "ts": 0.0,
        "data": {"session": "s_1", "brain": "freefall/0.2"}});
    brain_end.send_text(created.to_string()).unwrap();
    let mut c = Client::new(cfg, client_end, backends);
    c.start(WAIT).unwrap();
    (c, brain_end, handles)
}

/// Run `serve` here against `script` on a brain thread. The brain's end stays
/// open until `serve` returned, so how the loop ended is up to the script.
/// Returns how it ended, every event the UI heard, and the script's result.
fn serve_with<R: Send + 'static>(
    c: &mut Client<MemTransport>,
    brain_end: MemTransport,
    cadence: Cadence,
    script: impl FnOnce(&mut Brain) -> R + Send + 'static,
) -> (Result<AppExit, String>, Vec<AppEvent>, R) {
    let (app_tx, app_rx) = channel();
    let (heard_tx, heard_rx) = channel();
    let (done_tx, done_rx) = channel::<()>();
    let brain = thread::spawn(move || {
        let mut b = Brain {
            t: Some(brain_end),
            app: app_tx,
            ui_events: heard_rx,
        };
        let result = script(&mut b);
        let _ = done_rx.recv_timeout(WAIT);
        result
    });
    let mut heard = Vec::new();
    let exit = app::serve(
        c,
        &app_rx,
        &mut |e: AppEvent| {
            let _ = heard_tx.send(e.clone());
            heard.push(e);
        },
        &cadence,
    );
    let _ = done_tx.send(());
    let result = brain.join().unwrap();
    (exit, heard, result)
}

fn drive(id: &str, line: &str) -> Value {
    json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "drive"})
}

fn posted(h: &FakeHandles) -> Vec<String> {
    h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect()
}

#[test]
fn serve_sends_idle_frames_on_its_cadence() {
    let (mut c, brain_end, h) = drive_client();
    let cadence = Cadence {
        poll_ms: 5,
        frame_every_ms: 50,
    };
    let (exit, _, ts) = serve_with(&mut c, brain_end, cadence, |b| {
        let ts: Vec<f64> = (0..3).map(|_| b.until("media")["ts"].as_f64().unwrap()).collect();
        b.app(AppCommand::Quit);
        ts
    });
    assert_eq!(exit, Ok(AppExit::Quit));
    // Frames come while nothing else happens, never closer than the cadence
    // (the header's ts is the client's clock when the frame went out).
    for pair in ts.windows(2) {
        assert!(pair[1] - pair[0] >= 0.049, "{ts:?}");
    }
    assert!(*h.grabs.borrow() >= 3);
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn serve_runs_what_the_brain_sends_while_idle_and_shows_it_a_frame_right_after() {
    let (mut c, brain_end, h) = drive_client();
    let (exit, _, results) = serve_with(&mut c, brain_end, NO_IDLE_FRAMES, |b| {
        assert_eq!(b.until("media.frame.meta")["seq"], json!(1), "a frame at once");
        thread::sleep(Duration::from_millis(50)); // idle a while
        b.say("computer.commands", json!({"cmds": [drive("c1", "click 10 10")]}));
        let results = b.until("computer.command.results");
        assert_eq!(b.until("media.frame.meta")["seq"], json!(2), "the batch's frame");
        b.app(AppCommand::Quit);
        results
    });
    assert_eq!(exit, Ok(AppExit::Quit));
    assert_eq!(results["results"][0]["ok"], json!(true), "{results}");
    assert_eq!(posted(&h), ["mouse_move 10.5 10.5", "mouse_down left", "mouse_up left"]);
    assert!(h.posted.borrow().iter().all(|(m, _)| *m == Mode::Drive));
    assert_eq!(*h.grabs.borrow(), 2, "no idle frame: its cadence is ten minutes");
}

#[test]
fn quit_leaves_the_loop_and_lets_go_of_what_the_agent_holds() {
    let (mut c, brain_end, h) = drive_client();
    let (exit, _, state) = serve_with(&mut c, brain_end, NO_IDLE_FRAMES, |b| {
        b.until("media.frame.meta");
        b.say("computer.commands", json!({"cmds": [drive("c1", "hold shift")]}));
        assert_eq!(b.until("computer.command.results")["results"][0]["ok"], json!(true));
        // The held key changed what the brain should know.
        let state = b.until("client.state");
        b.app(AppCommand::Quit);
        state
    });
    assert_eq!(exit, Ok(AppExit::Quit));
    assert_eq!(state["held"], json!(["shift"]));
    assert_eq!(state["drive_consent"], json!(true));
    assert!(h.held.borrow().is_empty(), "let go on the way out");
    assert_eq!(h.released.borrow().last().unwrap(), &vec!["shift".to_string()]);
}

#[test]
fn a_brain_that_goes_away_ends_the_loop_and_closes_what_the_ui_shows() {
    let (mut c, brain_end, h) = drive_client();
    let (exit, heard, ()) = serve_with(&mut c, brain_end, NO_IDLE_FRAMES, |b| {
        b.until("media.frame.meta");
        b.say("computer.commands", json!({"cmds": [drive("c1", "hold shift")]}));
        b.until("computer.command.results");
        b.say(
            "confirm.request",
            json!({"confirm_id": "k1", "summary": "press return (send)", "countdown_s": 60}),
        );
        b.heard(|e| matches!(e, AppEvent::Confirm(_)));
        b.close();
    });
    assert!(matches!(exit, Ok(AppExit::BrainClosed(_))), "{exit:?}");
    assert!(h.held.borrow().is_empty(), "let go on the way out");
    let closing = AppEvent::ConfirmClosed {
        confirm_id: "k1".into(),
        approved: false,
        reason: reasons::CLOSED.into(),
    };
    assert_eq!(heard.last(), Some(&closing), "the UI closes its question: {heard:?}");
}

#[test]
fn the_ui_answers_stops_resumes_and_withdraws_consent_through_its_commands() {
    let (mut c, brain_end, h) = drive_client();
    let (exit, heard, ()) = serve_with(&mut c, brain_end, NO_IDLE_FRAMES, |b| {
        b.until("media.frame.meta");
        // A question: the UI shows it and the user says yes.
        b.say(
            "confirm.request",
            json!({"confirm_id": "k1", "cmd_id": "c1", "summary": "press return (send)", "countdown_s": 60}),
        );
        let AppEvent::Confirm(p) = b.heard(|e| matches!(e, AppEvent::Confirm(_))) else {
            unreachable!()
        };
        assert_eq!(p.summary, "press return (send)");
        b.app(AppCommand::Confirm {
            confirm_id: p.confirm_id,
            approved: true,
        });
        assert_eq!(b.until("confirm.reply"), json!({"confirm_id": "k1", "approved": true}));
        // Stop: what Esc twice does; nothing runs until the user resumes.
        b.app(AppCommand::Stop);
        assert_eq!(b.until("computer.input.nack")["scope"], json!("escape"));
        b.say("computer.commands", json!({"cmds": [drive("c2", "click 10 10")]}));
        let r = b.until("computer.command.results");
        assert_eq!(r["results"][0]["error"], json!("bad_command: stopped by the user"));
        b.app(AppCommand::Resume);
        b.heard(|e| *e == AppEvent::Resumed);
        b.say("computer.commands", json!({"cmds": [drive("c3", "click 10 10")]}));
        assert_eq!(b.until("computer.command.results")["results"][0]["ok"], json!(true));
        // Consent off: the brain hears it at once and drive lines are refused.
        b.app(AppCommand::SetDriveConsent(false));
        assert_eq!(b.until("client.state")["drive_consent"], json!(false));
        b.say("computer.commands", json!({"cmds": [drive("c4", "click 10 10")]}));
        let r = b.until("computer.command.results");
        assert_eq!(r["results"][0]["error"], json!("bad_command: drive needs consent"));
        b.app(AppCommand::Quit);
    });
    assert_eq!(exit, Ok(AppExit::Quit));
    let approved = AppEvent::ConfirmClosed {
        confirm_id: "k1".into(),
        approved: true,
        reason: reasons::APPROVED.into(),
    };
    let stopped = AppEvent::Stopped {
        reason: reasons::STOP.into(),
    };
    assert!(heard.contains(&approved), "{heard:?}");
    assert!(heard.contains(&stopped), "{heard:?}");
    assert_eq!(
        posted(&h),
        ["mouse_move 10.5 10.5", "mouse_down left", "mouse_up left"],
        "only c3 ran"
    );
}

#[test]
fn a_question_nobody_answers_closes_when_its_time_is_up() {
    let (mut c, brain_end, _h) = drive_client();
    let (exit, heard, reply) = serve_with(&mut c, brain_end, NO_IDLE_FRAMES, |b| {
        b.until("media.frame.meta");
        b.say(
            "confirm.request",
            json!({"confirm_id": "k1", "summary": "press return (send)", "countdown_s": 0.05}),
        );
        let reply = b.until("confirm.reply");
        b.app(AppCommand::Quit);
        reply
    });
    assert_eq!(exit, Ok(AppExit::Quit));
    assert_eq!(reply, json!({"confirm_id": "k1", "approved": false}));
    let timed_out = AppEvent::ConfirmClosed {
        confirm_id: "k1".into(),
        approved: false,
        reason: reasons::TIMED_OUT.into(),
    };
    assert!(heard.contains(&timed_out), "{heard:?}");
}

#[test]
fn a_failure_ends_the_loop_but_still_lets_go() {
    let (mut c, brain_end, h) = drive_client();
    let (exit, _, ()) = serve_with(&mut c, brain_end, NO_IDLE_FRAMES, |b| {
        b.until("media.frame.meta");
        b.say("computer.commands", json!({"cmds": [drive("c1", "hold shift")]}));
        b.until("computer.command.results");
        b.say("no.such.event", json!({}));
    });
    let error = exit.unwrap_err();
    assert!(error.contains("unknown event"), "{error}");
    assert!(h.held.borrow().is_empty(), "let go on the way out");
}

#[test]
fn once_the_input_monitor_is_lost_resume_is_refused_and_the_ui_hears_why() {
    let (mut c, brain_end, h) = drive_client();
    // A monitor whose hooks are gone says so on every poll.
    c.set_user_monitor(Box::new(|| vec![UserEvent::monitor_lost(1.0)]));
    let lost = AppEvent::Stopped {
        reason: reasons::MONITOR_LOST.into(),
    };
    let wanted = lost.clone();
    let (exit, heard, ()) = serve_with(&mut c, brain_end, NO_IDLE_FRAMES, move |b| {
        b.heard(|e| *e == wanted);
        assert_eq!(b.until("computer.input.nack")["scope"], json!("escape"));
        b.app(AppCommand::Resume);
        b.heard(|e| *e == wanted);
        b.app(AppCommand::Quit);
    });
    assert_eq!(exit, Ok(AppExit::Quit));
    assert_eq!(heard.iter().filter(|e| **e == lost).count(), 2, "{heard:?}");
    assert!(!heard.contains(&AppEvent::Resumed), "{heard:?}");
    assert_eq!(*h.grabs.borrow(), 0, "no frame once nothing sees Esc twice");
}

#[test]
fn once_the_input_monitor_is_back_only_the_users_resume_lifts_the_stop() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};
    // rr2-heartbeat-latch-permanent: the app's monitor reports itself lost,
    // then back once the app put its hooks back. Resume is refused while it
    // is lost; back, nothing runs and no frame goes out until the user's
    // Resume, which then works.
    let (mut c, brain_end, h) = drive_client();
    // 0: fine, 1: lost, 2: back (said once), 3: fine again.
    let phase = Arc::new(AtomicU8::new(0));
    let polled = phase.clone();
    c.set_user_monitor(Box::new(move || match polled.load(Ordering::SeqCst) {
        1 => vec![UserEvent::monitor_lost(1.0)],
        2 => {
            polled.store(3, Ordering::SeqCst);
            vec![UserEvent::monitor_restored(2.0)]
        }
        _ => Vec::new(),
    }));
    let stopped = |why: &str| AppEvent::Stopped { reason: why.into() };
    let (lost, back) = (stopped(reasons::MONITOR_LOST), stopped(reasons::MONITOR_RESTORED));
    let (seen_lost, seen_back) = (lost.clone(), back.clone());
    let (exit, heard, ()) = serve_with(&mut c, brain_end, NO_IDLE_FRAMES, move |b| {
        b.until("media.frame.meta");
        phase.store(1, Ordering::SeqCst);
        b.heard(|e| *e == seen_lost);
        assert_eq!(b.until("computer.input.nack")["scope"], json!("escape"));
        b.app(AppCommand::Resume);
        b.heard(|e| *e == seen_lost);
        phase.store(2, Ordering::SeqCst);
        b.heard(|e| *e == seen_back);
        b.say("computer.commands", json!({"cmds": [drive("c1", "click 10 10")]}));
        let r = b.until("computer.command.results");
        assert_eq!(r["results"][0]["error"], json!("bad_command: stopped by the user"));
        b.app(AppCommand::Resume);
        b.heard(|e| *e == AppEvent::Resumed);
        b.say("computer.commands", json!({"cmds": [drive("c2", "click 10 10")]}));
        let r = b.until("computer.command.results");
        assert_eq!(r["results"][0]["ok"], json!(true), "{r}");
        b.until("media");
        b.app(AppCommand::Quit);
    });
    assert_eq!(exit, Ok(AppExit::Quit));
    let at = |wanted: &AppEvent| heard.iter().position(|e| e == wanted).expect("heard");
    assert!(at(&lost) < at(&back) && at(&back) < at(&AppEvent::Resumed), "{heard:?}");
    assert_eq!(
        heard.iter().filter(|e| **e == AppEvent::Resumed).count(),
        1,
        "{heard:?}"
    );
    assert_eq!(
        *h.grabs.borrow(),
        2,
        "the first frame, none while stopped, one after the batch"
    );
    assert!(posted(&h).contains(&"mouse_down left".to_string()), "{:?}", posted(&h));
}

#[test]
fn a_closed_command_channel_is_a_quit() {
    let (mut c, _brain_end, h) = drive_client();
    let (app_tx, app_rx) = channel::<AppCommand>();
    drop(app_tx);
    let exit = app::serve(&mut c, &app_rx, &mut |_| {}, &NO_IDLE_FRAMES);
    assert_eq!(exit, Ok(AppExit::Quit));
    assert_eq!(*h.grabs.borrow(), 0, "it left before the first frame");
}
