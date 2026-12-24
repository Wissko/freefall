//! A whole client session against a scripted brain in memory, with the fake
//! OS backends. Nothing on this machine is captured or touched.

use std::time::{Duration, Instant};

use freefall_client_core::backend::{AxAction, Input};
use freefall_client_core::fakes::{self, FakeHandles};
use freefall_client_core::media;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::{AxNode, CaptureScope, TargetBinding};
use freefall_client_core::protocol::*;
use freefall_client_core::safety::{ConfirmPolicy, Decision, UserEvent, UserEventKind};
use freefall_client_core::session::{TAKEOVER_GRACE_S, TOOK_OVER_ERROR, reasons};
use freefall_client_core::transport::{Incoming, MemTransport, Transport, mem_pair};
use freefall_client_core::{AppEvent, Client, ClientConfig, PendingConfirm};
use serde_json::{Value, json};

const APP: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const T: Duration = Duration::from_millis(200);

struct Brain(MemTransport);

impl Brain {
    fn say(&mut self, kind: &str, data: Value) {
        let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
        self.0.send_text(env.to_string()).unwrap();
    }
    /// The next text event from the client (binary frames are returned as `media`).
    fn next(&mut self) -> (String, Value) {
        match self.0.recv(T).unwrap().expect("client sent nothing") {
            Incoming::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                (v["type"].as_str().unwrap().to_string(), v["data"].clone())
            }
            Incoming::Binary(b) => {
                let (kind, ts, seq, _) = media::decode(&b).unwrap();
                ("media".into(), json!({"kind": kind as u8, "ts": ts, "seq": seq}))
            }
            Incoming::Closed => panic!("closed"),
        }
    }
    fn expect(&mut self, kind: &str) -> Value {
        let (k, d) = self.next();
        assert_eq!(k, kind, "{d}");
        d
    }
    fn idle(&mut self) -> bool {
        self.0.recv(Duration::from_millis(20)).unwrap().is_none()
    }
}

fn session(mode: Mode, private: bool) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(private.then_some(APP));
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = mode;
    if private {
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "FixtureApp".into(),
        };
    }
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    let create = brain.expect("session.create");
    assert_eq!(create["mode"], json!(mode.as_str()));
    (c, brain, handles)
}

fn command(brain: &mut Brain, c: &mut Client<MemTransport>, cmds: Value) -> Vec<Value> {
    brain.say("computer.commands", json!({ "cmds": cmds }));
    c.pump(T).unwrap();
    brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone()
}

fn button(title: &str, rect: [i64; 4], enabled: bool) -> AxNode {
    AxNode {
        role: "button".into(),
        title: Some(title.into()),
        enabled,
        owner: Some(APP),
        rect,
        ..Default::default()
    }
}

#[test]
fn frames_say_they_were_captured_after_the_inputs_before_them() {
    // The brain's settle counts a frame captured after a command's `at` as
    // showing that command, even when the frame beats the acknowledgement.
    let (mut c, mut brain, _h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let first = brain.expect("media.frame.meta")["captured"].as_f64().unwrap();
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "click 640 360", "frame_seq": 1, "mode": "dry-run"}]),
    );
    let at = r[0]["at"].as_f64().unwrap();
    assert!(first <= at);
    std::thread::sleep(Duration::from_millis(2));
    assert!(c.capture_once().unwrap());
    let ts = brain.expect("media")["ts"].as_f64().unwrap();
    let captured = brain.expect("media.frame.meta")["captured"].as_f64().unwrap();
    assert!(at < captured && captured <= ts, "{at} < {captured} <= {ts}");
}

#[test]
fn commands_inherit_the_batch_frame_unless_they_name_their_own() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    assert_eq!(brain.expect("media")["seq"], 1);
    brain.expect(ev::FRAME_META);
    let mut send = |batch| {
        brain.say(ev::COMMANDS, batch);
        c.pump(T).unwrap();
        brain.expect(ev::COMMAND_RESULTS)["results"].take()
    };

    let results = send(json!({"frame_seq": 1, "cmds": [
        {"cmd_id": "batch", "line": "click 10 20"},
        {"cmd_id": "legacy", "line": "click 10 20", "seq": 99},
        {"cmd_id": "own", "line": "click 10 20", "frame_seq": 0, "seq": 1}
    ]}));
    assert_eq!(results[0]["ok"], true, "{results}");
    assert_eq!(results[0]["observed"]["planned"][0], "mouse_move 10.5 20.5");
    assert_eq!(results[1]["ok"], true);
    assert_eq!(results[2]["error"], "no_frame_mapping");

    let results = send(json!({"frame_seq": 99, "cmds": [
        {"cmd_id": "override", "line": "click 10 20", "frame_seq": 1},
        {"cmd_id": "unavailable", "line": "click 10 20", "seq": 1}
    ]}));
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["error"], "no_frame_mapping");

    let results = send(json!({"cmds": [
        {"cmd_id": "legacy", "line": "click 10 20", "seq": 1},
        {"cmd_id": "missing", "line": "click 10 20"}
    ]}));
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["error"], "no_frame_mapping");
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn full_screen_dry_run_plans_and_posts_nothing() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert!(c.capture_once().unwrap());
    assert_eq!(brain.expect("media")["seq"], json!(1));
    let meta = brain.expect("media.frame.meta");
    assert_eq!((meta["width"].clone(), meta.get("region")), (json!(1280), None));
    assert!(brain.idle(), "no element table without a bound target");
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 640 360", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c2", "line": "type \"hello\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c3", "line": "say \"hi\"", "frame_seq": 1, "mode": "dry-run"},
            {"cmd_id": "c4", "line": "click 640 360", "frame_seq": 99, "mode": "dry-run"},
            {"cmd_id": "c5", "line": "click 640 360", "frame_seq": 1, "mode": "drive"},
            {"cmd_id": "c6", "line": "press #1", "frame_seq": 1, "mode": "dry-run", "element": {"table": "t1", "n": 1}},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"));
    assert_eq!(
        r[0]["observed"]["planned"],
        json!(["mouse_move 640.5 360.5", "mouse_down left", "mouse_up left"])
    );
    assert_eq!(r[1]["observed"]["planned"], json!(["unicode 5 chars"]));
    assert_eq!(r[2]["observed"]["via"], json!("noop"));
    assert_eq!(r[3]["error"], json!("no_frame_mapping"));
    assert!(r[4]["error"].as_str().unwrap().starts_with("bad_command: mode drive"));
    assert_eq!(r[5]["error"], json!("no_target_app"));
    assert!(h.posted.borrow().is_empty(), "dry-run never posts");
    assert!(h.ax_reads.borrow().is_empty(), "no app is read without a target");
}

#[test]
fn confirmations_are_denied_and_queries_never_read_other_apps() {
    let (mut c, mut brain, h) = session(Mode::DryRun, false);
    assert_eq!(c.cfg.confirm, ConfirmPolicy::Deny);
    brain.say(
        "confirm.request",
        json!({"confirm_id": "k1", "cmd_id": "c1", "summary": "press return (send)", "countdown_s": 60}),
    );
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("confirm.reply"),
        json!({"confirm_id": "k1", "approved": false})
    );
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("ax.result"),
        json!({"query_id": "q1", "app": null, "elements": []})
    );
    assert!(h.ax_reads.borrow().is_empty());
}

#[test]
fn private_background_session_acts_on_the_target_without_the_pointer() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    h.tree.borrow_mut().extend([
        button("Search", [600, 300, 80, 30], true),
        button("Later", [100, 100, 80, 30], false),
    ]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["region"], json!([92.0, 92.0, 816.0, 516.0]));
    assert_eq!(meta["windows"], json!(1));
    let table = brain.expect("ax.elements");
    assert_eq!(table["table"], json!("t1"));
    assert_eq!(table["elements"][0]["title"], json!("Search"));
    assert_eq!(table["elements"][1]["enabled"], json!(false));
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    assert_eq!(brain.expect("ax.elements")["unchanged"], json!(true));

    let el = |n| json!({"table": "t1", "n": n});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)},
            {"cmd_id": "c2", "line": "type #1 \"Jev\"", "frame_seq": 2, "mode": "background", "element": el(1)},
            {"cmd_id": "c3", "line": "press #2", "frame_seq": 2, "mode": "background", "element": el(2)},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 2, "mode": "background", "element": {"table": "t9", "n": 1}},
            {"cmd_id": "c5", "line": "click 10 10", "frame_seq": 2, "mode": "background"},
        ]),
    );
    assert_eq!(r[0]["observed"]["via"], json!("ax-press"));
    assert_eq!(r[1]["observed"]["via"], json!("ax-insert"));
    assert_eq!(r[2]["error"], json!("element_disabled"));
    assert_eq!(r[3]["error"], json!("stale_target"));
    assert_eq!(r[4]["observed"]["via"], json!("pid-events"));
    assert_eq!(h.acted.borrow().len(), 2);
    assert!(h.posted.borrow().iter().all(|(m, _)| *m == Mode::Background));

    // The element moved: the old table no longer holds.
    h.tree.borrow_mut()[0].rect = [10, 10, 80, 30];
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c6", "line": "press #1", "frame_seq": 2, "mode": "background", "element": el(1)}]),
    );
    assert_eq!(r[0]["error"], json!("stale_target"));
    // Queries answer with the target's elements only.
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    let res = brain.expect("ax.result");
    assert_eq!(res["app"], json!("FixtureApp"));
    assert_eq!(res["elements"].as_array().unwrap().len(), 2);
    assert!(h.ax_reads.borrow().iter().all(|b| *b == APP));
}

#[test]
fn background_refuses_focus_stealing_element_lines_and_says_why() {
    // #747: in Background mode a focus line, or a press on a text field (which
    // focuses it), would pull the target to the front. The client refuses it
    // before the backend is called, and the refusal goes back to the brain as
    // a failed result with a reason, never dropped.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    let field = AxNode {
        role: "field".into(),
        title: Some("Name".into()),
        enabled: true,
        owner: Some(APP),
        rect: [300, 400, 200, 30],
        ..Default::default()
    };
    h.tree
        .borrow_mut()
        .extend([button("Search", [600, 300, 80, 30], true), field]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    let table = brain.expect("ax.elements");
    assert_eq!(table["elements"][0]["title"], json!("Search"));
    assert_eq!(table["elements"][1]["role"], json!("field"));

    let el = |n| json!({"table": "t1", "n": n});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "focus #1", "frame_seq": 1, "mode": "background", "element": el(1)},
            {"cmd_id": "c2", "line": "press #2", "frame_seq": 1, "mode": "background", "element": el(2)},
            {"cmd_id": "c3", "line": "focus #2", "frame_seq": 1, "mode": "background", "element": el(2)},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 1, "mode": "background", "element": el(1)},
            {"cmd_id": "c5", "line": "type #2 \"Ada\"", "frame_seq": 1, "mode": "background", "element": el(2)},
        ]),
    );
    assert_eq!(r.len(), 5, "every line gets a result: {r:?}");
    for (i, id) in ["c1", "c2", "c3"].iter().enumerate() {
        assert_eq!(r[i]["cmd_id"], json!(id));
        assert_eq!(r[i]["ok"], json!(false), "{id} is refused: {}", r[i]);
        let why = r[i]["error"].as_str().expect("a refusal carries its reason");
        assert!(why.starts_with("background_focus: "), "{why}");
        assert!(why.contains("Drive mode"), "the reason says what to do instead: {why}");
    }
    // Pressing a button and typing into a field still run in Background.
    assert_eq!(r[3]["observed"]["via"], json!("ax-press"));
    assert_eq!(r[4]["observed"]["via"], json!("ax-insert"));
    let acted = h.acted.borrow();
    assert_eq!(acted.len(), 2, "the refused lines never reached the backend: {acted:?}");
    assert!(acted.iter().all(|(_, a)| *a != AxAction::Focus));
}

#[test]
fn private_capture_stops_for_good_when_the_pid_is_reused() {
    let (mut c, mut brain, h) = session(Mode::DryRun, true);
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    h.alive.borrow_mut().insert(APP.pid, 999); // same pid, another process
    assert!(!c.capture_once().unwrap());
    h.alive.borrow_mut().insert(APP.pid, APP.start_time);
    assert!(!c.capture_once().unwrap(), "latched");
    assert!(brain.idle(), "nothing sent after the guard tripped");
    assert_eq!(*h.grabs.borrow(), 2);
    assert!(c.log.iter().any(|l| l.contains("pid was reused")));
}

#[test]
fn escape_twice_nacks_and_stops_every_later_command() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    let esc = |t| UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    };
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.4)).unwrap(), Decision::KillAll);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": [], "released": []})
    );
    assert!(c.stopped());
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "background"}]),
    );
    assert_eq!(r[0]["ok"], json!(false));
    assert!(h.posted.borrow().is_empty());
    assert!(!c.capture_once().unwrap());
}

#[test]
fn guide_mode_refuses_every_acting_command_and_posts_nothing() {
    let (mut c, mut brain, h) = session(Mode::Guide, true);
    h.tree.borrow_mut().push(button("Search", [600, 300, 80, 30], true));
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    let el = json!({"table": "t1", "n": 1});
    // A brain (buggy or compromised) sending acting lines in guide: every one refused here.
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c2", "line": "press return", "frame_seq": 1},
            {"cmd_id": "c3", "line": "type \"hi\"", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c4", "line": "press #1", "frame_seq": 1, "mode": "guide", "element": el},
            {"cmd_id": "c5", "line": "focus #1", "frame_seq": 1, "mode": "guide", "element": el},
            {"cmd_id": "c6", "line": "scroll 10 10 0 3", "frame_seq": 1, "mode": "guide"},
            {"cmd_id": "c7", "line": "say \"It is the blue button\"", "frame_seq": 1, "mode": "guide"},
        ]),
    );
    for res in &r[..6] {
        assert_eq!(res["ok"], json!(false), "{res}");
        assert_eq!(res["error"], json!("bad_command: guide mode never acts"), "{res}");
    }
    assert_eq!(r[6]["observed"]["via"], json!("noop"), "say is not input");
    assert!(h.posted.borrow().is_empty(), "nothing posted in guide");
    assert!(h.acted.borrow().is_empty(), "no accessibility action in guide");
}

#[test]
fn windows_private_session_announces_the_selected_display_before_the_first_frame() {
    use freefall_client_core::backend::{Capture, Frame};
    use freefall_client_core::privacy::{CapturePlan, WindowInfo};

    struct Screens(fakes::FakeCapture);

    impl Capture for Screens {
        fn displays(&self) -> Vec<DisplayInfo> {
            let screen = |id, origin| DisplayInfo {
                id,
                origin,
                ..self.0.display.clone()
            };
            vec![
                screen(1, [0.0, 0.0]),
                screen(3, [1280.0, 0.0]),
                screen(7, [-1280.0, -200.0]),
            ]
        }
        fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
            let d = self.displays().into_iter().find(|d| d.id == display)?;
            Some([d.origin[0], d.origin[1], d.width_pt, d.height_pt])
        }
        fn windows(&self) -> Vec<WindowInfo> {
            vec![WindowInfo {
                owner: APP,
                rect: [-1280.0, -200.0, 1280.0, 800.0],
                on_screen: true,
            }]
        }
        fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
            self.0.grab(display, plan)
        }
    }

    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "test"}));
    let (mut backends, h) = fakes::backends(Some(APP));
    backends.capture = Box::new(Screens(fakes::FakeCapture {
        owner: Some(APP),
        ..Default::default()
    }));
    let mut cfg = ClientConfig::new("freefall-windows/0.1");
    cfg.scope = CaptureScope::Private {
        display: 7,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    let create: SessionCreate = serde_json::from_value(brain.expect("session.create")).unwrap();
    assert_eq!(create.displays.iter().map(|d| d.id).collect::<Vec<_>>(), [7, 1, 3]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    let meta = brain.expect("media.frame.meta");
    assert_eq!(meta["display"], 7);
    assert_eq!(meta["region"], json!([-1280.0, -200.0, 1280.0, 800.0]));
    brain.expect("ax.elements");
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "p", "line": "click 10 10", "frame_seq": 1, "mode": "dry-run"}]),
    );
    assert_eq!(r[0]["observed"]["planned"][0], "mouse_move -1269.5 -189.5");
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn each_capture_cycle_reads_the_live_display_layout() {
    // Public #748: a monitor moved after startup. The session refreshes the
    // layout before it reads bounds, so the frame's region follows the
    // monitor instead of the startup coordinates (Private mode found no
    // target window there before).
    use freefall_client_core::backend::{Capture, Frame};
    use freefall_client_core::privacy::{CapturePlan, WindowInfo};
    use std::cell::Cell;
    use std::rc::Rc;

    struct Moving {
        inner: fakes::FakeCapture,
        /// Where the OS has the monitor now; `live` catches up on refresh.
        os: Rc<Cell<[f64; 2]>>,
        live: [f64; 2],
    }

    impl Capture for Moving {
        fn refresh(&mut self) {
            self.live = self.os.get();
        }
        fn displays(&self) -> Vec<DisplayInfo> {
            vec![DisplayInfo {
                origin: self.live,
                ..self.inner.display.clone()
            }]
        }
        fn display_bounds(&self, _display: u32) -> Option<[f64; 4]> {
            let d = &self.inner.display;
            Some([self.live[0], self.live[1], d.width_pt, d.height_pt])
        }
        fn windows(&self) -> Vec<WindowInfo> {
            // Windows are always read live, as on Windows.
            let o = self.os.get();
            vec![WindowInfo {
                owner: APP,
                rect: [o[0] + 10.0, o[1] + 10.0, 400.0, 300.0],
                on_screen: true,
            }]
        }
        fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
            self.inner.grab(display, plan)
        }
    }

    let os = Rc::new(Cell::new([0.0, 0.0]));
    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "test"}));
    let (mut backends, _h) = fakes::backends(Some(APP));
    backends.capture = Box::new(Moving {
        inner: fakes::FakeCapture {
            owner: Some(APP),
            ..Default::default()
        },
        os: os.clone(),
        live: [0.0, 0.0],
    });
    let mut cfg = ClientConfig::new("freefall-windows/0.1");
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(
        brain.expect("media.frame.meta")["region"],
        json!([2.0, 2.0, 416.0, 316.0])
    );
    brain.expect("ax.elements");

    // The user moves the monitor 1280 points right and 200 down. The
    // window keeps its place on it; the region (8 points of padding)
    // follows.
    os.set([1280.0, 200.0]);
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    assert_eq!(
        brain.expect("media.frame.meta")["region"],
        json!([1282.0, 202.0, 416.0, 316.0])
    );
}

#[test]
fn session_create_carries_the_platform() {
    let (client_end, brain_end) = mem_pair();
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(
        ClientConfig::new("freefall-windows/0.1"),
        client_end,
        fakes::backends(None).0,
    );
    c.start(Duration::from_secs(1)).unwrap();
    assert_eq!(brain.expect("session.create")["platform"], json!("windows"));
    let (_, mut brain2) = {
        let (client_end, brain_end) = mem_pair();
        let mut b = Brain(brain_end);
        b.say("session.created", json!({"session": "s_2", "brain": "freefall/0.2"}));
        let mut c = Client::new(
            ClientConfig::new("freefall-test/0.1"),
            client_end,
            fakes::backends(None).0,
        );
        c.start(Duration::from_secs(1)).unwrap();
        (c, b)
    };
    assert_eq!(
        brain2.expect("session.create").get("platform"),
        None,
        "absent means macos"
    );
}

fn drive_session() -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (backends, handles) = fakes::backends(None);
    let mut cfg = ClientConfig::new("freefall-test/0.1");
    cfg.mode = Mode::Drive;
    cfg.drive_consent = true;
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(Duration::from_secs(1)).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    (c, brain, handles)
}

fn cmd(id: &str, line: &str) -> Value {
    json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "drive"})
}

/// A monitor that hands out one batch of user events per poll, in order.
fn monitor(polls: Vec<Vec<UserEvent>>) -> Box<dyn FnMut() -> Vec<UserEvent>> {
    let mut polls = polls.into_iter();
    Box::new(move || polls.next().unwrap_or_default())
}

const CLICK: UserEvent = UserEvent {
    kind: UserEventKind::MouseDown,
    tag: 0,
    t: 1.0,
};

fn esc(t: f64) -> UserEvent {
    UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    }
}

/// The user's own input of `kind` at `t` (the monitor's clock).
fn user(kind: UserEventKind, t: f64) -> UserEvent {
    UserEvent { kind, tag: 0, t }
}

fn mv(t: f64) -> UserEvent {
    user(UserEventKind::MouseMove, t)
}

const KEY: UserEvent = UserEvent {
    kind: UserEventKind::KeyDown { escape: false },
    tag: 0,
    t: 1.0,
};

/// The brain's label, handled.
fn label(brain: &mut Brain, c: &mut Client<MemTransport>, label: &str) {
    brain.say("computer.label.updated", json!({ "label": label }));
    c.pump(T).unwrap();
}

fn posted_lines(h: &FakeHandles) -> Vec<String> {
    h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect()
}

#[test]
fn escape_twice_releases_what_the_agent_holds() {
    let (mut c, mut brain, h) = drive_session();
    let r = command(
        &mut brain,
        &mut c,
        json!([cmd("c1", "hold control"), cmd("c2", "hold mouse")]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    assert_eq!(h.held.borrow().names(), ["control", "mouse_left"]);
    c.on_user_event(esc(1.0)).unwrap();
    // The first Esc while the agent holds keys is already a takeover: it lets go.
    let first = brain.expect("computer.input.nack");
    assert_eq!(first["scope"], json!("user-input"));
    assert_eq!(first["released"], json!(["control", "mouse_left"]));
    assert_eq!(c.on_user_event(esc(1.3)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    assert!(h.held.borrow().is_empty());
    let posted = h.posted.borrow();
    let tail: Vec<String> = posted.iter().rev().take(2).map(|(_, e)| e.to_string()).collect();
    assert_eq!(
        tail,
        ["key_up control", "mouse_up left"],
        "button up, then the key, actually posted"
    );
}

#[test]
fn a_stop_mid_drag_lets_go_where_the_button_went_down() {
    // Esc twice, a takeover or exit while the agent drags: letting go over
    // whatever the pointer was dragged onto would fire it.
    let lines = ["move 10 72", "hold mouse", "move 640 360"];
    for stop in ["esc", "exit"] {
        let (mut c, mut brain, h) = drive_session();
        let batch: Vec<Value> = lines
            .iter()
            .enumerate()
            .map(|(i, l)| cmd(&format!("c{i}"), l))
            .collect();
        let r = command(&mut brain, &mut c, json!(batch));
        assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
        let down = h.posted.borrow()[0].1.to_string(); // the move before the button went down
        if stop == "esc" {
            c.on_user_event(esc(1.0)).unwrap();
        } else {
            drop(c);
        }
        let posted = h.posted.borrow();
        let tail: Vec<String> = posted.iter().rev().take(2).rev().map(|(_, e)| e.to_string()).collect();
        assert_eq!(tail, [down.as_str(), "mouse_up left"], "{stop}");
        assert!(h.held.borrow().is_empty());
    }
    // The brain's own `release all` ends the drag where the pointer is.
    let (mut c, mut brain, h) = drive_session();
    let mut batch: Vec<Value> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| cmd(&format!("c{i}"), l))
        .collect();
    batch.push(cmd("c9", "release all"));
    command(&mut brain, &mut c, json!(batch));
    let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    assert_eq!(posted.len(), 4, "{posted:?}"); // no move back
    assert_eq!(posted[3], "mouse_up left");
}

#[test]
fn takeover_fires_while_a_batch_runs_and_the_rest_never_runs() {
    let (mut c, mut brain, h) = drive_session();
    // Nothing before c1; the user clicks before c2.
    c.set_user_monitor(monitor(vec![vec![], vec![CLICK]]));
    brain.say(
        "computer.commands",
        json!({"cmds": [cmd("c1", "hold shift"), cmd("c2", "press a"), cmd("c3", "press b")]}),
    );
    c.pump(T).unwrap();
    let nack = brain.expect("computer.input.nack");
    assert_eq!(
        nack,
        json!({"scope": "user-input", "cmd_ids": ["c2", "c3"], "released": ["shift"]})
    );
    let results = brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(results[0]["ok"], json!(true));
    for r in &results[1..] {
        assert_eq!(r["error"], json!("bad_command: interrupted by the user"));
    }
    let keys: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    assert_eq!(
        keys,
        ["key_down shift", "key_up shift"],
        "c2 and c3 never posted, shift let go"
    );
}

#[test]
fn escape_twice_mid_batch_stops_before_the_next_command_in_any_mode() {
    // Background: takeover is off, Esc twice still stops the batch at once.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    c.set_user_monitor(monitor(vec![vec![], vec![esc(1.0), esc(1.2)]]));
    let bg = |id: &str, n: u32| json!({"cmd_id": id, "line": format!("click {n} {n}"), "frame_seq": 1, "mode": "background"});
    brain.say(
        "computer.commands",
        json!({"cmds": [bg("c1", 10), bg("c2", 20), bg("c3", 30)]}),
    );
    c.pump(T).unwrap();
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": ["c2", "c3"], "released": []})
    );
    let results = brain.expect("computer.command.results")["results"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        results.iter().map(|r| r["ok"].as_bool().unwrap()).collect::<Vec<_>>(),
        [true, false, false]
    );
    assert!(c.stopped());
    assert_eq!(h.posted.borrow().len(), 3, "only c1's move, down and up");
    // Every later batch is refused.
    let r = command(&mut brain, &mut c, json!([bg("c4", 40)]));
    assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
    assert_eq!(h.posted.borrow().len(), 3);
}

#[test]
fn the_runner_loop_sees_takeover_while_the_agent_holds_a_key() {
    // Between brain messages nothing is in flight; a held key still makes the agent busy.
    let (mut c, mut brain, h) = drive_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold control")]));
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
    assert_eq!(brain.expect("computer.input.nack")["released"], json!(["control"]));
    assert!(h.held.borrow().is_empty());
    // Nothing held, nothing in flight: a click is the user's own business.
    c.set_user_monitor(monitor(vec![vec![CLICK]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
}

#[test]
fn background_mode_never_takes_over_but_esc_twice_still_stops() {
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    c.set_user_monitor(monitor(vec![vec![], vec![CLICK], vec![CLICK]]));
    let bg = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "background"});
    let r = command(
        &mut brain,
        &mut c,
        json!([bg("c1", "click 10 10"), bg("c2", "click 20 20")]),
    );
    assert!(
        r.iter().all(|r| r["ok"] == json!(true)),
        "the user keeps working elsewhere: {r:?}"
    );
    assert_eq!(h.posted.borrow().len(), 6);
    c.set_user_monitor(monitor(vec![vec![esc(2.0), esc(2.2)]]));
    assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
    assert!(c.stopped());
}

#[test]
fn a_failed_post_releases_and_so_do_release_all_and_exit() {
    let (mut c, mut brain, h) = drive_session();
    // Windows cuts the post short after the first event of `press control+c`.
    *h.fail_after.borrow_mut() = Some(1);
    let r = command(&mut brain, &mut c, json!([cmd("c1", "press control+c")]));
    assert_eq!(r[0]["ok"], json!(false));
    assert!(h.held.borrow().is_empty(), "control was let go");
    assert!(
        h.released.borrow().contains(&vec!["control".to_string()]),
        "{:?}",
        h.released.borrow()
    );
    assert_eq!(h.posted.borrow().last().unwrap().1.to_string(), "key_up control");
    // `release all` lets go of everything.
    command(&mut brain, &mut c, json!([cmd("c2", "hold shift")]));
    let r = command(&mut brain, &mut c, json!([cmd("c3", "release all")]));
    assert_eq!(r[0]["observed"]["released"], json!(["shift"]));
    // Exit (or an error unwinding the client) lets go too.
    command(&mut brain, &mut c, json!([cmd("c4", "hold option")]));
    drop(c);
    assert_eq!(h.released.borrow().last().unwrap(), &vec!["option".to_string()]);
    assert!(h.held.borrow().is_empty());
}

#[test]
fn open_is_planned_in_dry_run_and_never_leaves_the_target() {
    let open = |name: &str, mode: &str| json!([{"cmd_id": "c1", "line": format!("open \"{name}\""), "frame_seq": 1, "mode": mode}]);
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    let r = command(&mut brain, &mut c, open("Notepad", "dry-run"));
    assert_eq!(r[0]["observed"], json!({"via": "dry-run", "planned": ["open"]}));
    let (mut c, mut brain, h) = session(Mode::Background, true);
    let r = command(&mut brain, &mut c, open("Notepad", "background"));
    assert_eq!(r[0]["error"], json!("off_target_app"));
    let r = command(&mut brain, &mut c, open("fixtureapp.exe", "background"));
    assert_eq!(
        r[0]["error"],
        json!("bad_command: this client cannot open apps or folders yet")
    );
    assert!(h.posted.borrow().is_empty());
}

#[test]
fn client_state_never_names_another_app() {
    let (mut c, mut brain, _) = session(Mode::DryRun, true);
    let other = TargetBinding { pid: 7, start_time: 7 };
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(other)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], Value::Null);
    c.send_state(vec![], Point { x: 1.0, y: 2.0 }, Some(APP)).unwrap();
    assert_eq!(brain.expect("client.state")["frontmost_app"], json!("FixtureApp"));
}

#[test]
fn a_wait_holds_back_later_commands_and_the_session_stays_responsive() {
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    let ids = |v: Value| -> Vec<Value> {
        let results = v["results"].as_array().unwrap();
        results.iter().map(|r| r["cmd_id"].clone()).collect()
    };
    let start = Instant::now();
    let line = |id: &str, line: &str| json!({"cmd_id": id, "line": line});
    brain.say(
        "computer.commands",
        json!({"cmds": [line("c1", "say \"a\""), line("c2", "wait 150"), line("c3", "say \"b\"")]}),
    );
    c.pump(T).unwrap();
    assert_eq!(ids(brain.expect("computer.command.results")), ["c1"]);
    // Frames, queries and more commands are handled while it waits.
    assert!(c.capture_once().unwrap());
    brain.expect("media");
    brain.expect("media.frame.meta");
    brain.say("ax.query", json!({"query_id": "q1"}));
    c.pump(T).unwrap();
    brain.expect("ax.result");
    brain.say("computer.commands", json!({"cmds": [line("c4", "say \"c\"")]}));
    c.pump(T).unwrap();
    assert!(brain.idle(), "c4 keeps its place in the queue");
    while c.results.len() < 4 {
        c.pump(Duration::from_secs(5)).unwrap(); // returns when the wait is over, not after 5 s
    }
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(150) && took < Duration::from_secs(3),
        "{took:?}"
    );
    assert_eq!(ids(brain.expect("computer.command.results")), ["c2", "c3", "c4"]);
}

#[test]
fn stop_cuts_a_wait_short_and_drops_what_follows() {
    let batch = json!({"cmds": [cmd("c1", "hold shift"), cmd("c2", "wait 60"), cmd("c3", "press a")]});
    let (mut c, mut brain, h) = drive_session();
    brain.say("computer.commands", batch.clone());
    c.pump(T).unwrap();
    brain.expect("computer.command.results");
    assert_eq!(c.on_user_event(CLICK).unwrap(), Decision::Interrupt);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "user-input", "cmd_ids": ["c2", "c3"], "released": ["shift"]})
    );
    let refused = brain.expect("computer.command.results")["results"].clone();
    assert_eq!(refused[1]["error"], json!("bad_command: interrupted by the user"));

    // The brain heard the takeover and listens again; until then nothing it
    // sends would run.
    brain.say("computer.label.updated", json!({"label": "Listening"}));
    c.pump(T).unwrap();
    // The brain ends the task: nothing is sent back, and Shift comes up.
    brain.say("computer.commands", batch);
    c.pump(T).unwrap();
    brain.expect("computer.command.results");
    brain.say("computer.label.updated", json!({"label": "Paused"}));
    std::thread::sleep(Duration::from_millis(80)); // the wait is over too, but the task ended first
    c.pump(T).unwrap();
    c.pump(Duration::ZERO).unwrap();
    assert!(brain.idle());
    let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    let once = ["key_down shift", "key_up shift"];
    assert_eq!(posted, [once, once].concat(), "never `press a`");
}

/// Accept a move between refusals. Leave input classification to the session.
struct OffTargetInput {
    inner: Box<dyn Input>,
    error: &'static str,
}

impl Input for OffTargetInput {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        if matches!(events, [PlannedEvent::MouseMove { .. }]) {
            self.inner.post(events, mode, target)
        } else {
            Err(self.error.into())
        }
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        self.inner.release_all()
    }
}

fn off_target_session(client: &str, mode: Mode, error: &'static str) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (client_end, brain_end) = mem_pair();
    let (mut backends, h) = fakes::backends(Some(APP));
    backends.input = Box::new(OffTargetInput {
        inner: backends.input,
        error,
    });
    let mut cfg = ClientConfig::new(client);
    cfg.mode = mode;
    cfg.drive_consent = mode == Mode::Drive;
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: APP,
        name: "FixtureApp".into(),
    };
    let mut brain = Brain(brain_end);
    brain.say("session.created", json!({"session": "s_1", "brain": "freefall/0.2"}));
    let mut c = Client::new(cfg, client_end, backends);
    c.start(T).unwrap();
    brain.expect("session.create");
    assert!(c.capture_once().unwrap());
    while !brain.idle() {}
    (c, brain, h)
}

#[test]
fn background_off_target_window_refusals_get_distinct_local_hints() {
    let (mut c, mut brain, h) = off_target_session("freefall-windows/0.1", Mode::Background, "off_target_window");
    let bg = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "background"});
    let r = command(
        &mut brain,
        &mut c,
        json!([
            bg("p1", "click 10 20"),
            bg("ok", "move 30 40"),
            bg("k1", r#"type "search words""#),
            bg("k2", "press return"),
            bg("p2", "scroll 20 30 0 1"),
        ]),
    );
    assert_eq!(r.len(), 5);
    for (res, id) in r.iter().zip(["p1", "ok", "k1", "k2", "p2"]) {
        assert_eq!(res["cmd_id"], id);
        assert_eq!(res["ok"], id == "ok");
        if id == "ok" {
            assert_eq!(res["observed"]["via"], "pid-events");
        } else {
            assert_eq!(res["error"], "off_target_window");
            assert!(res.get("observed").is_none());
        }
    }
    let pointer = "Background pointer input refused. Check that the requested point is inside the target window and unobstructed.";
    let keyboard = "Background keyboard/text input refused. Check that the target window is still open and the intended field is selected.";
    assert_eq!(
        c.refusal_hints().collect::<Vec<_>>(),
        [
            format!("p1: {pointer}"),
            format!("k1: {keyboard}"),
            format!("k2: {keyboard}"),
            format!("p2: {pointer}")
        ]
    );
    assert!(c.log.is_empty() && c.said.is_empty());
    assert_eq!(h.posted.borrow().len(), 1);
    assert_eq!(h.released.borrow().len(), 4);
}

#[test]
fn off_target_window_hints_stay_gated_to_exact_windows_background_post_failures() {
    let windows = "freefall-windows/0.1";
    for (client, mode, error) in [
        ("freefall-linux/0.1", Mode::Background, "off_target_window"),
        (windows, Mode::Drive, "off_target_window"),
        (
            windows,
            Mode::Background,
            "off_target_window: the target app is not in front",
        ),
        (windows, Mode::Background, "input: blocked part way (fake)"),
    ] {
        let (mut c, mut brain, _) = off_target_session(client, mode, error);
        let r = command(
            &mut brain,
            &mut c,
            json!([{"cmd_id": "c1", "line": "click 10 10", "frame_seq": 1}]),
        );
        assert_eq!(r[0]["error"], error);
        assert!(c.refusal_hints().next().is_none());
    }

    let (mut c, mut brain, _) = off_target_session(windows, Mode::Background, "off_target_window");
    let r = command(
        &mut brain,
        &mut c,
        json!([
            {"cmd_id": "c1", "line": "click 10 10", "frame_seq": 99},
            {"cmd_id": "c2", "line": "press #1", "frame_seq": 1, "element": {"table": "t9", "n": 1}},
        ]),
    );
    assert_eq!(r[0]["error"], "no_frame_mapping");
    assert_eq!(r[1]["error"], "stale_target");
    assert!(c.refusal_hints().next().is_none());

    c.cfg.scope = CaptureScope::FullScreen { display: 1 };
    let r = command(
        &mut brain,
        &mut c,
        json!([{"cmd_id": "c3", "line": "press return", "frame_seq": 1}]),
    );
    assert_eq!(r[0]["error"], "no_target_app");
    assert!(c.refusal_hints().next().is_none());
}

// ------------------------------------------------------------------ app UI

/// A Drive session whose app UI answers confirmations.
fn app_session() -> (Client<MemTransport>, Brain, FakeHandles) {
    let (mut c, brain, h) = drive_session();
    c.cfg.confirm_ui = true;
    (c, brain, h)
}

/// The brain asks before an action, with `countdown_s` seconds to answer.
fn ask(brain: &mut Brain, c: &mut Client<MemTransport>, id: &str, countdown_s: f64) {
    brain.say(
        "confirm.request",
        json!({"confirm_id": id, "cmd_id": "c9", "summary": "press return (send)", "countdown_s": countdown_s}),
    );
    c.pump(T).unwrap();
}

/// The brain asks about the line `cmd_id` before it sends it, as its gate
/// does: the line comes later with that same cmd_id, if the user says yes.
fn ask_about(brain: &mut Brain, c: &mut Client<MemTransport>, id: &str, cmd_id: &str, summary: &str) {
    brain.say(
        "confirm.request",
        json!({"confirm_id": id, "cmd_id": cmd_id, "summary": summary, "countdown_s": 60.0}),
    );
    c.pump(T).unwrap();
}

fn reply(id: &str, approved: bool) -> Value {
    json!({"confirm_id": id, "approved": approved})
}

fn closed(id: &str, approved: bool, reason: &str) -> AppEvent {
    AppEvent::ConfirmClosed {
        confirm_id: id.into(),
        approved,
        reason: reason.into(),
    }
}

#[test]
fn a_confirmation_waits_for_the_app_and_only_the_users_yes_approves() {
    let (mut c, mut brain, _h) = app_session();
    ask(&mut brain, &mut c, "k1", 30.0);
    assert!(brain.idle(), "no answer before the user gives one");
    // A second less than the brain's: it started counting first.
    let asked = PendingConfirm {
        confirm_id: "k1".into(),
        cmd_id: Some("c9".into()),
        summary: "press return (send)".into(),
        countdown_s: 29.0,
    };
    assert_eq!(c.take_app_events(), [AppEvent::Confirm(asked)]);
    assert_eq!(c.answer_confirm("k1", true), Ok(true));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", true));
    assert_eq!(c.take_app_events(), [closed("k1", true, reasons::APPROVED)]);
    assert_eq!(c.answer_confirm("k1", true), Ok(false), "answered already");
    assert_eq!(c.answer_confirm("k0", true), Ok(false), "never asked");
    assert!(brain.idle());

    ask(&mut brain, &mut c, "k2", 30.0);
    assert_eq!(c.answer_confirm("k2", false), Ok(true));
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
    assert_eq!(
        c.take_app_events().last(),
        Some(&closed("k2", false, reasons::DECLINED))
    );

    // Never longer than the brain itself waits.
    ask(&mut brain, &mut c, "k3", 3600.0);
    let shown = c.take_app_events();
    assert!(
        matches!(&shown[..], [AppEvent::Confirm(p)] if p.countdown_s == 59.0),
        "{shown:?}"
    );
}

#[test]
fn a_question_closes_here_a_second_before_the_brain_gives_up() {
    // The brain counts from when it sent the question: a yes this side took
    // after its own time is up would reach a brain that no longer waits.
    let (mut c, mut brain, _h) = app_session();
    ask(&mut brain, &mut c, "k1", 1.25);
    let shown = c.take_app_events();
    let [AppEvent::Confirm(p)] = &shown[..] else {
        panic!("{shown:?}")
    };
    assert_eq!(p.countdown_s, 0.25, "what the UI counts down");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        c.answer_confirm("k1", true),
        Ok(false),
        "within the brain's time, not ours"
    );
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(c.take_app_events(), [closed("k1", false, reasons::TOO_LATE)]);
    // A second or less leaves no time here at all.
    ask(&mut brain, &mut c, "k2", 1.0);
    c.expire_confirms().unwrap();
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
}

#[test]
fn a_line_approved_after_a_long_read_runs_on_the_frame_it_was_planned_on() {
    // The brain planned on frame 1, then asked. The user reads for a while,
    // with an idle frame every second: far more than the 16 kept before.
    let (mut c, mut brain, h) = app_session();
    ask(&mut brain, &mut c, "k1", 60.0);
    for _ in 0..40 {
        assert!(c.capture_once().unwrap());
    }
    while !brain.idle() {}
    assert_eq!(c.answer_confirm("k1", true), Ok(true));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", true));
    let r = command(
        &mut brain,
        &mut c,
        json!([cmd("c1", "press return"), cmd("c2", "click 10 10")]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    assert_eq!(
        posted_lines(&h),
        [
            "key_down return",
            "key_up return",
            "mouse_move 10.5 10.5",
            "mouse_down left",
            "mouse_up left"
        ]
    );
}

#[test]
fn past_the_frames_kept_only_lines_without_coordinates_still_run() {
    let (mut c, mut brain, h) = drive_session();
    // More frames than are ever kept (4096, by count): frame 1 is gone.
    for n in 0..4200 {
        assert!(c.capture_once().unwrap());
        if n % 100 == 0 {
            while !brain.idle() {}
        }
    }
    while !brain.idle() {}
    let r = command(
        &mut brain,
        &mut c,
        json!([
            cmd("c1", "press return"),
            cmd("c2", "type \"x\""),
            cmd("c3", "hold shift"),
            cmd("c4", "release shift"),
            cmd("c5", "click 10 10"),
            {"cmd_id": "c6", "line": "press return", "frame_seq": 5000, "mode": "drive"},
        ]),
    );
    for res in &r[..4] {
        assert_eq!(res["ok"], json!(true), "{res}");
    }
    assert_eq!(
        r[4]["error"],
        json!("no_frame_mapping"),
        "coordinates need their own frame"
    );
    assert_eq!(r[5]["error"], json!("no_frame_mapping"), "a frame never sent");
    assert_eq!(
        posted_lines(&h),
        [
            "key_down return",
            "key_up return",
            "unicode 1 chars",
            "key_down shift",
            "key_up shift"
        ]
    );
}

#[test]
fn a_question_lets_go_of_held_keys_and_the_approved_line_presses_them_again() {
    // rr-safety-held-keys-under-user-pointer-during-question: the act is
    // `hold ctrl`, `click A`, `click B`, `press delete`, and the gate asks
    // "press delete (held: control)". While it waits, the user clicks file C
    // and scrolls to check: none of it may be a Ctrl+click or a Ctrl+wheel.
    let (mut c, mut brain, h) = app_session();
    let r = command(
        &mut brain,
        &mut c,
        json!([
            cmd("c1", "hold ctrl"),
            cmd("c2", "click 10 10"),
            cmd("c3", "click 20 10")
        ]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    assert_eq!(h.held.borrow().names(), ["ctrl"]);
    label(&mut brain, &mut c, "Waiting for you");
    c.take_app_events();
    ask_about(&mut brain, &mut c, "k1", "c4", "press delete (held: control)");
    assert!(h.held.borrow().is_empty(), "ctrl went up before the question showed");
    assert_eq!(posted_lines(&h).last().map(String::as_str), Some("key_up ctrl"));
    assert!(
        matches!(&c.take_app_events()[..], [AppEvent::Confirm(p)] if p.cmd_id.as_deref() == Some("c4")),
        "the question shows"
    );
    // The user's own clicks and scrolls elsewhere: no takeover, nothing held.
    let elsewhere = vec![
        mv(2.0),
        user(UserEventKind::MouseDown, 2.1),
        user(UserEventKind::MouseUp, 2.15),
        user(UserEventKind::Scroll, 2.3),
        user(UserEventKind::Scroll, 2.35),
        mv(2.4),
        mv(2.45),
        mv(2.5),
        user(UserEventKind::MouseDown, 2.6),
        user(UserEventKind::MouseUp, 2.65),
    ];
    c.set_user_monitor(monitor(vec![elsewhere]));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
    assert!(brain.idle(), "no NACK and no answer yet");
    assert!(h.held.borrow().is_empty(), "nothing held during the wait");
    // Allow: the line asked about runs as summarized, ctrl first.
    assert_eq!(c.answer_confirm("k1", true), Ok(true));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", true));
    label(&mut brain, &mut c, "Working");
    let before = posted_lines(&h).len();
    let r = command(&mut brain, &mut c, json!([cmd("c4", "press delete")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert_eq!(
        posted_lines(&h)[before..],
        ["key_down ctrl", "key_down delete", "key_up delete"]
    );
    assert_eq!(h.held.borrow().names(), ["ctrl"], "held again, as the brain expects");
}

#[test]
fn keys_let_go_for_a_question_stay_up_unless_the_user_approves() {
    // A no, no answer in time, a stop, the task's end, or another line: the
    // keys the agent held stay up.
    let hold_and_ask = |id: &str, countdown_s: f64| {
        let (mut c, mut brain, h) = app_session();
        command(&mut brain, &mut c, json!([cmd("c1", "hold shift")]));
        let asked = json!({"confirm_id": id, "cmd_id": "c2", "summary": "press delete (held: shift)",
            "countdown_s": countdown_s});
        brain.say("confirm.request", asked);
        c.pump(T).unwrap();
        assert!(h.held.borrow().is_empty());
        assert!(matches!(&c.take_app_events()[..], [AppEvent::Confirm(_)]));
        (c, brain, h)
    };
    let pressed_after = |c: &mut Client<MemTransport>, brain: &mut Brain, h: &FakeHandles, line: Value| {
        let before = posted_lines(h).len();
        command(brain, c, json!([line]));
        posted_lines(h)[before..].to_vec()
    };
    // Deny.
    let (mut c, mut brain, h) = hold_and_ask("k1", 60.0);
    assert_eq!(c.answer_confirm("k1", false), Ok(true));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(
        pressed_after(&mut c, &mut brain, &h, cmd("c2", "press delete")),
        ["key_down delete", "key_up delete"]
    );
    // No answer in time.
    let (mut c, mut brain, h) = hold_and_ask("k2", 1.05);
    std::thread::sleep(Duration::from_millis(80));
    c.expire_confirms().unwrap();
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
    assert_eq!(
        pressed_after(&mut c, &mut brain, &h, cmd("c2", "press delete")),
        ["key_down delete", "key_up delete"]
    );
    // Approved, then Esc twice before the line comes: it never runs, and
    // after Resume the next line has no shift either.
    let (mut c, mut brain, h) = hold_and_ask("k4", 60.0);
    assert_eq!(c.answer_confirm("k4", true), Ok(true));
    brain.expect("confirm.reply");
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.2)).unwrap(), Decision::KillAll);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": [], "released": []})
    );
    assert!(c.resume_input());
    assert_eq!(
        pressed_after(&mut c, &mut brain, &h, cmd("c2", "press delete")),
        ["key_down delete", "key_up delete"]
    );
    // Approved, but the task ends first.
    let (mut c, mut brain, h) = hold_and_ask("k5", 60.0);
    assert_eq!(c.answer_confirm("k5", true), Ok(true));
    brain.expect("confirm.reply");
    label(&mut brain, &mut c, "Listening");
    assert_eq!(
        pressed_after(&mut c, &mut brain, &h, cmd("c2", "press delete")),
        ["key_down delete", "key_up delete"]
    );
    // Approved, but another line comes first: the brain gave up on it.
    let (mut c, mut brain, h) = hold_and_ask("k6", 60.0);
    assert_eq!(c.answer_confirm("k6", true), Ok(true));
    brain.expect("confirm.reply");
    assert_eq!(
        pressed_after(&mut c, &mut brain, &h, cmd("c3", "press a")),
        ["key_down a", "key_up a"]
    );
    assert_eq!(
        pressed_after(&mut c, &mut brain, &h, cmd("c2", "press delete")),
        ["key_down delete", "key_up delete"]
    );
}

#[test]
fn a_question_whose_keys_cannot_be_let_go_is_a_no_at_once() {
    // What is still down is unknown: the user's clicks could carry it, so
    // the question never shows.
    let (mut c, mut brain, h) = app_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold shift")]));
    *h.fail_release.borrow_mut() = true;
    ask_about(&mut brain, &mut c, "k1", "c2", "press delete (held: shift)");
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(c.take_app_events(), [closed("k1", false, reasons::NOT_LET_GO)]);
    assert_eq!(c.answer_confirm("k1", true), Ok(false), "nothing waits");
}

#[test]
fn a_yes_after_the_time_is_up_tells_the_ui_it_came_too_late() {
    // claude-correctness-CC-9: the window still showed a second or so when
    // the user clicked Allow, but the session's time was up. Nothing runs,
    // and the UI hears why, whether the question was still waiting or had
    // already closed as timed out.
    let (mut c, mut brain, _h) = app_session();
    ask(&mut brain, &mut c, "k1", 1.05);
    c.take_app_events();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(c.answer_confirm("k1", true), Ok(false));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(c.take_app_events(), [closed("k1", false, reasons::TOO_LATE)]);
    // Closed as timed out first, then the yes: the brain hears nothing more.
    ask(&mut brain, &mut c, "k2", 1.05);
    c.take_app_events();
    std::thread::sleep(Duration::from_millis(80));
    c.expire_confirms().unwrap();
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
    assert_eq!(c.take_app_events(), [closed("k2", false, reasons::TIMED_OUT)]);
    assert_eq!(c.answer_confirm("k2", true), Ok(false));
    assert_eq!(c.take_app_events(), [closed("k2", false, reasons::TOO_LATE)]);
    assert!(brain.idle(), "one reply per question");
    // A late no is just a time-out; an answer to a question never asked is nothing.
    ask(&mut brain, &mut c, "k3", 1.05);
    c.take_app_events();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(c.answer_confirm("k3", false), Ok(false));
    assert_eq!(c.take_app_events(), [closed("k3", false, reasons::TIMED_OUT)]);
    brain.expect("confirm.reply");
    assert_eq!(c.answer_confirm("k9", true), Ok(false));
    assert!(c.take_app_events().is_empty());
}

#[test]
fn a_question_asked_mid_drag_is_a_no_at_once_and_the_drag_lets_go() {
    // The user's pointer on its way to the question would move what the
    // agent drags.
    let (mut c, mut brain, h) = app_session();
    let r = command(
        &mut brain,
        &mut c,
        json!([
            cmd("c1", "move 10 72"),
            cmd("c2", "hold mouse"),
            cmd("c3", "move 640 360")
        ]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    ask(&mut brain, &mut c, "k1", 60.0);
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    // rr-win32-mid-drag-denial-silent: no question shows, but the UI hears
    // why the step was denied.
    assert_eq!(c.take_app_events(), [closed("k1", false, reasons::MID_DRAG)]);
    assert!(h.held.borrow().is_empty());
    let posted = posted_lines(&h);
    assert_eq!(
        posted[posted.len() - 2..],
        ["mouse_move 10.5 72.5", "mouse_up left"],
        "let go where the button went down"
    );
    assert_eq!(c.answer_confirm("k1", true), Ok(false), "nothing waits");
    assert!(brain.idle());
}

#[test]
fn a_question_asked_while_the_agent_holds_a_key_that_acts_is_a_no_at_once() {
    // cx2-1: a prompt-injected agent sends `hold return` (the user allows
    // that one Return), then a line that asks. Let go for the question and
    // pressed again after a yes, Return would send the draft a second time,
    // Backspace would erase one more character, a letter would type again.
    for key in ["return", "backspace", "x"] {
        let (mut c, mut brain, h) = app_session();
        let r = command(&mut brain, &mut c, json!([cmd("c1", &format!("hold {key}"))]));
        assert_eq!(r[0]["ok"], json!(true), "{r:?}");
        label(&mut brain, &mut c, "Waiting for you");
        c.take_app_events();
        ask_about(&mut brain, &mut c, "k1", "c2", &format!("type \"ok\" (held: {key})"));
        assert_eq!(brain.expect("confirm.reply"), reply("k1", false), "{key}");
        // The question never shows; the UI hears why the step was denied.
        assert_eq!(c.take_app_events(), [closed("k1", false, reasons::HELD_KEY)], "{key}");
        assert!(h.held.borrow().is_empty(), "{key}");
        assert_eq!(*h.released.borrow(), [vec![key.to_string()]], "let go of once");
        assert_eq!(c.answer_confirm("k1", true), Ok(false), "nothing waits");
        assert!(brain.idle(), "one reply, and nothing typed");
        // The next lines run with nothing held: the key never goes down again.
        label(&mut brain, &mut c, "Working");
        let r = command(
            &mut brain,
            &mut c,
            json!([cmd("c3", "press a"), cmd("c4", "type \"ok\"")]),
        );
        assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
        assert_eq!(
            posted_lines(&h),
            [
                format!("key_down {key}"),
                format!("key_up {key}"),
                "key_down a".into(),
                "key_up a".into(),
                "unicode 2 chars".into(),
            ]
        );
        assert!(h.held.borrow().is_empty(), "{key}");
    }

    // With a modifier held too, both go up and neither goes down again, even
    // for a line with the cmd_id the question was about.
    let (mut c, mut brain, h) = app_session();
    command(
        &mut brain,
        &mut c,
        json!([cmd("c1", "hold ctrl"), cmd("c2", "hold return")]),
    );
    ask_about(&mut brain, &mut c, "k1", "c3", "press w (held: control, return)");
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(c.take_app_events(), [closed("k1", false, reasons::HELD_KEY)]);
    assert_eq!(*h.released.borrow(), [vec!["ctrl".to_string(), "return".to_string()]]);
    let before = posted_lines(&h).len();
    command(&mut brain, &mut c, json!([cmd("c3", "press w")]));
    assert_eq!(posted_lines(&h)[before..], ["key_down w", "key_up w"]);

    // Keys that cannot be let go: nobody can tell what is still down.
    let (mut c, mut brain, h) = app_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold return")]));
    *h.fail_release.borrow_mut() = true;
    ask_about(&mut brain, &mut c, "k1", "c2", "type \"ok\" (held: return)");
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(c.take_app_events(), [closed("k1", false, reasons::NOT_LET_GO)]);
    assert_eq!(c.answer_confirm("k1", true), Ok(false), "nothing waits");
}

#[test]
fn an_approved_line_presses_only_the_held_modifier_again_then_its_own_keys() {
    // cx2-1: `hold ctrl`, then "press w (held: control)". Ctrl goes up for
    // the question; on Allow only Ctrl goes down again, then W.
    let (mut c, mut brain, h) = app_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold ctrl")]));
    label(&mut brain, &mut c, "Waiting for you");
    c.take_app_events();
    ask_about(&mut brain, &mut c, "k1", "c2", "press w (held: control)");
    assert!(h.held.borrow().is_empty(), "ctrl went up before the question showed");
    assert!(
        matches!(&c.take_app_events()[..], [AppEvent::Confirm(p)] if p.cmd_id.as_deref() == Some("c2")),
        "the question shows"
    );
    assert_eq!(c.answer_confirm("k1", true), Ok(true));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", true));
    label(&mut brain, &mut c, "Working");
    let before = posted_lines(&h).len();
    let r = command(&mut brain, &mut c, json!([cmd("c2", "press w")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert_eq!(posted_lines(&h)[before..], ["key_down ctrl", "key_down w", "key_up w"]);
    assert_eq!(h.held.borrow().names(), ["ctrl"], "held again, as the brain expects");
}

#[test]
fn a_held_mouse_button_still_makes_the_question_a_no_as_a_drag() {
    // A key that acts is held as well: the drag decides. The button goes
    // back to where it went down and up, then the key goes up, once.
    let (mut c, mut brain, h) = app_session();
    let r = command(
        &mut brain,
        &mut c,
        json!([
            cmd("c1", "hold return"),
            cmd("c2", "move 10 72"),
            cmd("c3", "hold mouse"),
            cmd("c4", "move 640 360")
        ]),
    );
    assert!(r.iter().all(|r| r["ok"] == json!(true)), "{r:?}");
    ask(&mut brain, &mut c, "k1", 60.0);
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(c.take_app_events(), [closed("k1", false, reasons::MID_DRAG)]);
    assert!(h.held.borrow().is_empty());
    let posted = posted_lines(&h);
    assert_eq!(
        posted[posted.len() - 3..],
        ["mouse_move 10.5 72.5", "mouse_up left", "key_up return"]
    );
    assert_eq!(posted.iter().filter(|e| *e == "key_down return").count(), 1);
}

/// A Drive session whose user just answered a question (`k1`) with a click
/// at 1.1 s on the monitor's clock, the brain working again; the user's
/// grace after an answer lasts `grace_s`. The monitor's later polls hand out
/// `after`, one batch each.
fn answered(grace_s: f64, approved: bool, after: Vec<Vec<UserEvent>>) -> (Client<MemTransport>, Brain, FakeHandles) {
    let (mut c, mut brain, h) = app_session();
    c.cfg.takeover_grace_s = grace_s;
    label(&mut brain, &mut c, "Waiting for you");
    ask(&mut brain, &mut c, "k1", 60.0);
    // The click on Allow or Deny.
    let click = vec![
        mv(1.0),
        user(UserEventKind::MouseDown, 1.05),
        user(UserEventKind::MouseUp, 1.1),
    ];
    c.set_user_monitor(monitor([vec![click], after].concat()));
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
    assert_eq!(c.answer_confirm("k1", approved), Ok(true));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", approved));
    // The brain goes on at once: the agent is busy.
    label(&mut brain, &mut c, "Working");
    c.take_app_events();
    (c, brain, h)
}

#[test]
fn the_users_hand_leaving_an_answered_question_is_no_takeover() {
    for approved in [true, false] {
        // As many moves as it takes, three within a quarter second and more.
        let away: Vec<UserEvent> = (0..12).map(|i| mv(1.15 + 0.02 * i as f64)).collect();
        let (mut c, mut brain, _) = answered(TAKEOVER_GRACE_S, approved, vec![away]);
        assert_eq!(c.poll_user().unwrap(), Decision::Ignore, "approved {approved}");
        assert!(brain.idle(), "no NACK");
        assert!(c.take_app_events().is_empty());
    }
}

#[test]
fn the_grace_after_an_answer_covers_moves_only_and_ends() {
    // A click, a key or a scroll still takes over at once.
    for kind in [
        UserEventKind::MouseDown,
        UserEventKind::KeyDown { escape: false },
        UserEventKind::Scroll,
    ] {
        let (mut c, mut brain, _) = answered(TAKEOVER_GRACE_S, true, vec![]);
        assert_eq!(
            c.on_user_event(user(kind, 1.2)).unwrap(),
            Decision::Interrupt,
            "{kind:?}"
        );
        assert_eq!(brain.expect("computer.input.nack")["scope"], json!("user-input"));
    }
    // Esc twice still stops at once.
    let both = vec![vec![mv(1.15), esc(1.2), mv(1.25), esc(1.4)]];
    let (mut c, mut brain, _) = answered(TAKEOVER_GRACE_S, true, both);
    assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
    assert!(c.is_stopped());
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("user-input"));
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    // Over: moves take over again.
    let (mut c, mut brain, _) = answered(0.05, true, vec![vec![mv(5.0), mv(5.05), mv(5.1)]]);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("user-input"));
    // A new monitor may start its clock again: the answer's time on the
    // old one says nothing about its moves.
    let (mut c, mut brain, _) = answered(0.05, true, vec![]);
    std::thread::sleep(Duration::from_millis(100));
    c.set_user_monitor(monitor(vec![vec![mv(0.1), mv(0.15), mv(0.2)]]));
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("user-input"));
}

#[test]
fn moves_timed_within_the_grace_but_polled_after_it_are_no_takeover_either() {
    // A long line ran right after the answer: what the monitor saw meanwhile
    // is polled only once the grace is over on this side's clock.
    let polled_late = vec![vec![mv(1.15), mv(1.2), mv(1.25)], vec![mv(1.4), mv(1.45), mv(1.5)]];
    let (mut c, mut brain, _) = answered(0.2, true, polled_late);
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        c.poll_user().unwrap(),
        Decision::Ignore,
        "timed within 0.2 s of the click"
    );
    assert!(brain.idle());
    assert_eq!(c.poll_user().unwrap(), Decision::Interrupt, "timed after it");
}

#[test]
fn a_lost_input_monitor_stops_for_good_and_resume_is_refused() {
    let (mut c, mut brain, h) = app_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold shift")]));
    ask(&mut brain, &mut c, "k1", 60.0);
    c.take_app_events();
    assert!(h.held.borrow().is_empty(), "shift went up before the question");
    // The monitor reports itself lost on every poll from then on.
    c.set_user_monitor(Box::new(|| vec![UserEvent::monitor_lost(3.0)]));
    assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": [], "released": []})
    );
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    let lost = AppEvent::Stopped {
        reason: reasons::MONITOR_LOST.into(),
    };
    assert_eq!(
        c.take_app_events(),
        [lost.clone(), closed("k1", false, reasons::MONITOR_LOST)]
    );
    assert!(c.input_monitor_lost());
    // Still lost at the next poll: no news, nothing more goes out.
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
    assert!(brain.idle());
    assert!(c.take_app_events().is_empty());
    // Resume is refused: the stop stays, and the UI hears why again.
    assert!(!c.resume_input());
    assert!(c.is_stopped());
    assert_eq!(c.take_app_events(), [lost]);
    let r = command(&mut brain, &mut c, json!([cmd("c2", "click 10 10")]));
    assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
    ask(&mut brain, &mut c, "k2", 60.0);
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
    assert!(!c.capture_once().unwrap());
    assert!(h.held.borrow().is_empty());
}

#[test]
fn a_monitor_lost_while_stopped_tells_the_ui_that_resume_no_longer_works() {
    let (mut c, mut brain, _) = app_session();
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.2)).unwrap(), Decision::KillAll);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    let stopped = |why: &str| AppEvent::Stopped { reason: why.into() };
    assert_eq!(c.take_app_events(), [stopped(reasons::ESC_TWICE)]);
    assert_eq!(
        c.on_user_event(UserEvent::monitor_lost(2.0)).unwrap(),
        Decision::KillAll
    );
    assert_eq!(c.take_app_events(), [stopped(reasons::MONITOR_LOST)]);
    assert!(!c.resume_input());
    assert!(c.is_stopped());
    assert_eq!(c.take_app_events(), [stopped(reasons::MONITOR_LOST)]);
    // Esc twice and Resume work as before in a session whose monitor is fine.
    let (mut c, _brain, _) = app_session();
    c.stop_by_user().unwrap();
    assert!(c.resume_input());
    assert!(!c.is_stopped());
}

#[test]
fn a_monitor_put_back_leaves_the_stop_to_the_users_resume() {
    // rr2-heartbeat-latch-permanent: the app put its input hooks back after
    // their heartbeat stopped. Lost: Resume is refused. Back: still stopped,
    // nothing runs, nothing is asked, no frame. The user's Resume then works,
    // as after Esc twice.
    let (mut c, mut brain, h) = app_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold shift")]));
    ask(&mut brain, &mut c, "k1", 60.0);
    c.take_app_events();
    let stopped = |why: &str| AppEvent::Stopped { reason: why.into() };
    // The app's monitor: lost on two polls, then back.
    c.set_user_monitor(monitor(vec![
        vec![UserEvent::monitor_lost(3.0)],
        vec![UserEvent::monitor_lost(3.1)],
        vec![UserEvent::monitor_restored(3.2)],
    ]));
    assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
    assert_eq!(brain.expect("computer.input.nack")["scope"], json!("escape"));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(
        c.take_app_events(),
        [
            stopped(reasons::MONITOR_LOST),
            closed("k1", false, reasons::MONITOR_LOST)
        ]
    );
    assert!(h.held.borrow().is_empty());
    assert!(!c.resume_input(), "lost: Resume is refused");
    assert_eq!(c.take_app_events(), [stopped(reasons::MONITOR_LOST)]);
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore, "still lost: no news");
    // Back: stopped all the same, the UI hears why and the brain nothing.
    assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
    assert!(!c.input_monitor_lost());
    assert!(c.is_stopped());
    assert_eq!(c.take_app_events(), [stopped(reasons::MONITOR_RESTORED)]);
    assert!(brain.idle());
    let r = command(&mut brain, &mut c, json!([cmd("c2", "click 10 10")]));
    assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
    ask(&mut brain, &mut c, "k2", 60.0);
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
    assert!(!c.capture_once().unwrap(), "no frame until the user resumes");
    assert!(c.take_app_events().is_empty());
    // The user's Resume then works, and Esc twice stops again.
    assert!(c.resume_input());
    assert!(!c.is_stopped());
    assert_eq!(c.take_app_events(), [AppEvent::Resumed]);
    let r = command(&mut brain, &mut c, json!([cmd("c3", "click 10 10")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert_eq!(c.on_user_event(esc(5.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(5.2)).unwrap(), Decision::KillAll);
    assert!(c.is_stopped());

    // Stopped by Esc twice before the monitor was lost: back, it still
    // waits for the user's Resume.
    let (mut c, _brain, _) = app_session();
    c.on_user_event(esc(1.0)).unwrap();
    assert_eq!(c.on_user_event(esc(1.2)).unwrap(), Decision::KillAll);
    c.on_user_event(UserEvent::monitor_lost(2.0)).unwrap();
    c.take_app_events();
    assert_eq!(
        c.on_user_event(UserEvent::monitor_restored(2.5)).unwrap(),
        Decision::Ignore
    );
    assert!(c.is_stopped());
    assert_eq!(c.take_app_events(), [stopped(reasons::MONITOR_RESTORED)]);
    assert!(c.resume_input());
    assert_eq!(c.take_app_events(), [AppEvent::Resumed]);

    // A monitor that was never lost changes nothing.
    let (mut c, mut brain, _) = app_session();
    assert_eq!(
        c.on_user_event(UserEvent::monitor_restored(1.0)).unwrap(),
        Decision::Ignore
    );
    assert!(!c.is_stopped());
    assert!(c.take_app_events().is_empty());
    assert!(brain.idle());
}

#[test]
fn a_confirmation_nobody_answers_in_time_is_a_no() {
    let (mut c, mut brain, _h) = app_session();
    ask(&mut brain, &mut c, "k1", 60.0);
    ask(&mut brain, &mut c, "k2", 0.0);
    ask(&mut brain, &mut c, "k3", -5.0);
    c.take_app_events();
    assert!(brain.idle());
    c.expire_confirms().unwrap();
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
    assert_eq!(brain.expect("confirm.reply"), reply("k3", false));
    assert!(brain.idle(), "k1 still has time");
    assert_eq!(
        c.take_app_events(),
        [
            closed("k2", false, reasons::TIMED_OUT),
            closed("k3", false, reasons::TIMED_OUT)
        ]
    );
    assert_eq!(c.answer_confirm("k2", true), Ok(false), "too late");
    assert!(brain.idle());
    // An answer that comes after the time is up is a no too, swept or not.
    ask(&mut brain, &mut c, "k4", 0.0);
    assert_eq!(c.answer_confirm("k4", true), Ok(false));
    assert_eq!(brain.expect("confirm.reply"), reply("k4", false));
    assert_eq!(c.answer_confirm("k1", true), Ok(true));
    assert_eq!(brain.expect("confirm.reply"), reply("k1", true));
}

#[test]
fn escape_twice_denies_what_waits_and_holds_everything_until_the_user_resumes() {
    let (mut c, mut brain, h) = app_session();
    ask(&mut brain, &mut c, "k1", 60.0);
    c.take_app_events();
    assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(1.4)).unwrap(), Decision::KillAll);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "escape", "cmd_ids": [], "released": []})
    );
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(
        c.take_app_events(),
        [
            AppEvent::Stopped {
                reason: reasons::ESC_TWICE.into()
            },
            closed("k1", false, reasons::ESC_TWICE)
        ]
    );
    assert!(c.is_stopped());

    // Nothing runs, nothing is asked and no frame goes out until the user resumes.
    let r = command(&mut brain, &mut c, json!([cmd("c1", "click 10 10")]));
    assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
    ask(&mut brain, &mut c, "k2", 60.0);
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
    assert!(c.take_app_events().is_empty(), "a no at once: nothing to show");
    assert_eq!(c.answer_confirm("k2", true), Ok(false));
    assert!(!c.capture_once().unwrap());
    assert!(brain.idle());
    assert!(h.posted.borrow().is_empty());

    c.resume_input();
    assert!(!c.is_stopped());
    assert_eq!(c.take_app_events(), [AppEvent::Resumed]);
    c.resume_input();
    assert!(c.take_app_events().is_empty(), "only a real resume is told");
    let r = command(&mut brain, &mut c, json!([cmd("c2", "click 10 10")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    assert_eq!(h.posted.borrow().len(), 3);
    // The kill switch started over: Esc twice stops again.
    assert_eq!(c.on_user_event(esc(5.0)).unwrap(), Decision::Ignore);
    assert_eq!(c.on_user_event(esc(5.2)).unwrap(), Decision::KillAll);
    assert!(c.is_stopped());
}

#[test]
fn the_apps_stop_button_is_exactly_esc_twice() {
    // Background never takes over, so a first Esc is no takeover and both
    // stops start from the same place: shift held, a wait in flight with a key
    // after it, a confirmation waiting.
    let stop = |how: &str| {
        let (mut c, mut brain, h) = session(Mode::Background, true);
        c.cfg.confirm_ui = true;
        c.capture_once().unwrap();
        while !brain.idle() {}
        let bg = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "background"});
        brain.say(
            "computer.commands",
            json!({"cmds": [bg("c1", "hold shift"), bg("c2", "wait 5000"), bg("c3", "press a")]}),
        );
        c.pump(T).unwrap();
        assert_eq!(
            brain.expect("computer.command.results")["results"][0]["ok"],
            json!(true)
        );
        ask(&mut brain, &mut c, "k1", 60.0);
        c.take_app_events();
        if how == "esc" {
            assert_eq!(c.on_user_event(esc(1.0)).unwrap(), Decision::Ignore);
            assert_eq!(c.on_user_event(esc(1.3)).unwrap(), Decision::KillAll);
        } else {
            c.stop_by_user().unwrap();
        }
        assert!(c.is_stopped());
        let mut sent = Vec::new();
        while let Ok(Some(Incoming::Text(t))) = brain.0.recv(Duration::from_millis(20)) {
            let v: Value = serde_json::from_str(&t).unwrap();
            let mut data = v["data"].clone();
            if let Some(results) = data.get_mut("results").and_then(Value::as_array_mut) {
                for r in results {
                    r.as_object_mut().unwrap().remove("at"); // the clock differs
                }
            }
            sent.push((v["type"].as_str().unwrap().to_string(), data));
        }
        let r = command(&mut brain, &mut c, json!([bg("c4", "click 10 10")]));
        assert_eq!(r[0]["error"], json!("bad_command: stopped by the user"));
        let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
        (sent, c.take_app_events(), posted)
    };
    let (esc_sent, esc_events, esc_posted) = stop("esc");
    let (button_sent, button_events, button_posted) = stop("button");
    assert_eq!(esc_sent, button_sent);
    assert_eq!(esc_posted, button_posted);
    assert_eq!(esc_posted, ["key_down shift", "key_up shift"]);
    let kinds: Vec<&str> = esc_sent.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        kinds,
        ["computer.input.nack", "computer.command.results", "confirm.reply"]
    );
    assert_eq!(
        esc_sent[0].1,
        json!({"scope": "escape", "cmd_ids": ["c2", "c3"], "released": ["shift"]})
    );
    assert_eq!(esc_sent[2].1, reply("k1", false));
    let stopped = |why: &str| vec![AppEvent::Stopped { reason: why.into() }, closed("k1", false, why)];
    assert_eq!(esc_events, stopped(reasons::ESC_TWICE));
    assert_eq!(button_events, stopped(reasons::STOP));
}

#[test]
fn turning_drive_consent_off_tells_the_brain_lets_go_and_refuses_drive_lines() {
    let (mut c, mut brain, h) = drive_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold shift")]));
    c.set_drive_consent(false).unwrap();
    let state = brain.expect("client.state");
    assert_eq!(state["drive_consent"], json!(false));
    assert_eq!(state["held"], json!([]), "shift was let go first");
    assert!(h.held.borrow().is_empty());
    let dry = json!({"cmd_id": "c3", "line": "click 10 10", "frame_seq": 1, "mode": "dry-run"});
    let r = command(&mut brain, &mut c, json!([cmd("c2", "click 10 10"), dry]));
    assert_eq!(r[0]["error"], json!("bad_command: drive needs consent"));
    assert_eq!(
        r[1]["observed"]["via"],
        json!("dry-run"),
        "the brain drops to dry-run, which still plans"
    );
    c.set_drive_consent(true).unwrap();
    assert_eq!(brain.expect("client.state")["drive_consent"], json!(true));
    let r = command(&mut brain, &mut c, json!([cmd("c4", "click 10 10")]));
    assert_eq!(r[0]["ok"], json!(true));
    let posted: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    assert_eq!(
        posted,
        [
            "key_down shift",
            "key_up shift",
            "mouse_move 10.5 10.5",
            "mouse_down left",
            "mouse_up left"
        ]
    );
}

#[test]
fn a_dry_run_line_in_an_acting_session_is_planned_and_posts_nothing() {
    // The brain switched the session to dry-run (MCP set_mode): its lines are
    // planned, as the Mac client simulates them. Other mismatches stay refused.
    let dry = |id: &str, line: &str| json!({"cmd_id": id, "line": line, "frame_seq": 1, "mode": "dry-run"});
    let (mut c, mut brain, h) = drive_session();
    let r = command(
        &mut brain,
        &mut c,
        json!([
            dry("d1", "click 640 360"),
            dry("d2", "hold shift"),
            dry("d3", "release all"),
            dry("d4", "open \"Notepad\""),
            {"cmd_id": "b1", "line": "click 10 10", "frame_seq": 1, "mode": "background"},
            {"cmd_id": "g1", "line": "click 10 10", "frame_seq": 1, "mode": "guide"},
        ]),
    );
    assert_eq!(
        r[0]["observed"],
        json!({"via": "dry-run", "planned": ["mouse_move 640.5 360.5", "mouse_down left", "mouse_up left"]})
    );
    assert_eq!(
        r[1]["observed"],
        json!({"via": "dry-run", "planned": ["key_down shift"]})
    );
    assert_eq!(r[2]["observed"], json!({"via": "dry-run", "planned": ["release all"]}));
    assert_eq!(r[3]["observed"], json!({"via": "dry-run", "planned": ["open"]}));
    assert_eq!(r[4]["error"], json!("bad_command: mode background in a drive session"));
    assert_eq!(r[5]["error"], json!("bad_command: mode guide in a drive session"));
    assert!(h.posted.borrow().is_empty(), "nothing posted");
    assert!(h.held.borrow().is_empty());

    // Background too; guide never even plans an acting line.
    let (mut c, mut brain, h) = session(Mode::Background, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    let r = command(&mut brain, &mut c, json!([dry("d1", "click 10 10")]));
    assert_eq!(r[0]["observed"]["via"], json!("dry-run"));
    assert!(h.posted.borrow().is_empty());
    let (mut c, mut brain, _) = session(Mode::Guide, true);
    c.capture_once().unwrap();
    while !brain.idle() {}
    let r = command(&mut brain, &mut c, json!([dry("d1", "click 10 10")]));
    assert_eq!(r[0]["error"], json!("bad_command: mode dry-run in a guide session"));
}

#[test]
fn after_a_takeover_what_the_brain_sent_before_it_heard_never_runs() {
    let (mut c, mut brain, h) = app_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold shift")]));
    ask(&mut brain, &mut c, "k1", 60.0);
    assert!(h.held.borrow().is_empty(), "shift went up before the question");
    // The brain plans on meanwhile, so the user's key takes over, and the
    // question waiting is a no.
    label(&mut brain, &mut c, "Working");
    c.take_app_events();
    assert_eq!(c.on_user_event(KEY).unwrap(), Decision::Interrupt);
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "user-input", "cmd_ids": [], "released": []})
    );
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert_eq!(
        c.take_app_events(),
        [AppEvent::TookOver, closed("k1", false, reasons::TOOK_OVER)]
    );

    // Lines still in flight fail without running; a question is a no at once.
    let r = command(
        &mut brain,
        &mut c,
        json!([cmd("c2", "press a"), cmd("c3", "click 10 10")]),
    );
    for res in &r {
        assert_eq!(res["ok"], json!(false), "{res}");
        assert_eq!(res["error"], json!(TOOK_OVER_ERROR), "{res}");
    }
    ask(&mut brain, &mut c, "k2", 60.0);
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
    assert!(c.take_app_events().is_empty());
    // More of the user's input is no second takeover, and no stop.
    assert_eq!(c.on_user_event(CLICK).unwrap(), Decision::Ignore);
    assert!(brain.idle());
    assert!(!c.is_stopped());

    // The brain stopped and listens again: its lines run.
    brain.say("computer.label.updated", json!({"label": "Listening"}));
    c.pump(T).unwrap();
    let r = command(&mut brain, &mut c, json!([cmd("c4", "press a")]));
    assert_eq!(r[0]["ok"], json!(true), "{r:?}");
    let keys: Vec<String> = h.posted.borrow().iter().map(|(_, e)| e.to_string()).collect();
    assert_eq!(keys, ["key_down shift", "key_up shift", "key_down a", "key_up a"]);
}

#[test]
fn in_drive_the_user_takes_over_while_the_brain_plans_the_next_step() {
    let label = |brain: &mut Brain, c: &mut Client<MemTransport>, label: &str| {
        brain.say("computer.label.updated", json!({ "label": label }));
        c.pump(T).unwrap();
    };
    let (mut c, mut brain, _) = drive_session();
    label(&mut brain, &mut c, "Working");
    assert_eq!(
        c.on_user_event(CLICK).unwrap(),
        Decision::Interrupt,
        "between two commands"
    );
    assert_eq!(
        brain.expect("computer.input.nack"),
        json!({"scope": "user-input", "cmd_ids": [], "released": []})
    );
    label(&mut brain, &mut c, "Paused");
    assert_eq!(
        c.on_user_event(CLICK).unwrap(),
        Decision::Ignore,
        "idle: the user's own click"
    );
    label(&mut brain, &mut c, "Thinking");
    label(&mut brain, &mut c, "Waiting for you");
    assert_eq!(
        c.on_user_event(CLICK).unwrap(),
        Decision::Ignore,
        "answering a question is no takeover"
    );
    // Dry-run keeps its rule: planning alone is not busy.
    let (mut c, mut brain, _) = session(Mode::DryRun, false);
    label(&mut brain, &mut c, "Thinking");
    assert_eq!(c.on_user_event(CLICK).unwrap(), Decision::Ignore);
}

#[test]
fn the_app_hears_labels_say_lines_and_errors_and_a_task_end_closes_its_questions() {
    let (mut c, mut brain, _) = app_session();
    for (kind, data) in [
        ("computer.label.updated", json!({"label": "Working"})),
        ("say", json!({"text": "Opening Drive"})),
        (
            "error",
            json!({"code": "busy", "message": "busy, stop the active task first"}),
        ),
        ("error", json!({"code": "insert", "message": ""})),
    ] {
        brain.say(kind, data);
        c.pump(T).unwrap();
    }
    ask(&mut brain, &mut c, "k1", 60.0);
    brain.say("computer.label.updated", json!({"label": "Paused"}));
    c.pump(T).unwrap();
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    let events = c.take_app_events();
    assert_eq!(
        events[..4],
        [
            AppEvent::Label("Working".into()),
            AppEvent::Say("Opening Drive".into()),
            AppEvent::Error("busy, stop the active task first".into()),
            AppEvent::Error("insert".into()),
        ]
    );
    assert!(
        matches!(&events[4], AppEvent::Confirm(p) if p.confirm_id == "k1"),
        "{events:?}"
    );
    assert_eq!(
        events[5..],
        [
            AppEvent::Label("Paused".into()),
            closed("k1", false, reasons::TASK_ENDED)
        ]
    );
}

#[test]
fn a_client_that_ends_lets_go_and_says_no_to_what_waits() {
    let (mut c, mut brain, h) = app_session();
    command(&mut brain, &mut c, json!([cmd("c1", "hold shift")]));
    ask(&mut brain, &mut c, "k1", 60.0);
    command(&mut brain, &mut c, json!([cmd("c2", "hold control")]));
    drop(c);
    assert_eq!(brain.expect("confirm.reply"), reply("k1", false));
    assert!(h.held.borrow().is_empty());
    assert_eq!(h.released.borrow().last().unwrap(), &vec!["control".to_string()]);
    assert!(
        h.released.borrow().contains(&vec!["shift".to_string()]),
        "before the question"
    );
}

#[test]
fn without_an_app_ui_the_policy_still_answers_at_once() {
    // A headless client is as before: no question waits, the policy answers.
    let (mut c, mut brain, _) = drive_session();
    c.cfg.confirm = ConfirmPolicy::Approve;
    ask(&mut brain, &mut c, "k1", 60.0);
    assert_eq!(brain.expect("confirm.reply"), reply("k1", true));
    assert!(
        !c.take_app_events().iter().any(|e| matches!(e, AppEvent::Confirm(_))),
        "nothing for a UI to show"
    );
    // A takeover makes even an approving policy say no until the brain listens.
    command(&mut brain, &mut c, json!([cmd("c1", "hold shift")]));
    assert_eq!(c.on_user_event(CLICK).unwrap(), Decision::Interrupt);
    brain.expect("computer.input.nack");
    ask(&mut brain, &mut c, "k2", 60.0);
    assert_eq!(brain.expect("confirm.reply"), reply("k2", false));
}
