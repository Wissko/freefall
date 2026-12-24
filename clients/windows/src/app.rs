//! The persistent Windows app, `freefall-app`: Drive mode for the agent that
//! uses Freefall's MCP tools, with the user in charge.
//!
//! - It owns its brain: the bundled one, started on the brain port with a
//!   fresh owner token and stopped with the app, or a launcher's that it can
//!   prove; never a brain someone else runs (`brain::ensure_owned`).
//! - It asks for Drive consent in a window the agent cannot answer
//!   (`win::ui::ask_drive_consent`) and, before the first frame, who
//!   receives the screen (`consent::Gate`, once per set of recipients).
//! - It keeps one Drive session open (`freefall_client_core::app::serve`): a
//!   frame every second while idle, the brain's commands as they come. The
//!   MCP servers find its brain on the port they already watch.
//! - The status window, the "Drive on" pill and one small window per
//!   confirmation run on the main thread (`win::ui`). The session runs on a
//!   thread of its own, where the client and its backends are built (they
//!   are not Send). Esc twice or Stop stops everything until the user clicks
//!   Resume; Quit, or closing the status window, ends the app.
//! - While a question waits for the user nothing is posted
//!   (`win::input::INPUT_BLOCKED`, the windows' `PROMPT_OPEN`), and what the
//!   agent holds is let go before the question shows.
//!
//! Its steps and the session's events go to `%USERPROFILE%\.freefall\app.log`:
//! never a frame, a typed text, a say line or what a confirmation asks (only
//! its id).
//!
//! The command line, the `--check` report and the log are OS-neutral and
//! tested anywhere; the app itself runs on Windows only.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use freefall_client_core::AppEvent;
use freefall_client_core::consent;
use freefall_client_core::owner::{self, Listener};
use freefall_client_core::protocol::DEFAULT_BRAIN_URL;
use freefall_client_core::transport;

use crate::brain;

/// The app's command line.
#[derive(Debug, Clone, PartialEq)]
pub struct AppArgs {
    /// The brain's session URL, a loopback `ws://` address: where the app
    /// starts its brain, and where the MCP servers look for it.
    pub brain: String,
    /// A frame at least this often while idle (ms).
    pub frame_ms: u64,
    /// Quit by itself this many seconds after the user allowed Drive.
    pub seconds: Option<u64>,
    /// Print the [`check_report`] and exit: no window, no capture, no hook,
    /// no brain started.
    pub check: bool,
}

pub const USAGE: &str =
    "usage: freefall-app [--brain URL] [--frame-ms N] [--seconds N]\n       freefall-app --check [--brain URL]";

/// A frame at least this often while idle (ms): the brain's observe and act
/// wait for a frame newer than their start.
pub const FRAME_MS: u64 = 1000;
/// The shortest `--frame-ms`: the session looks around every 100 ms anyway.
pub const MIN_FRAME_MS: u64 = 100;

/// Read the command line, without the program name.
pub fn parse_args(args: &[String]) -> Result<AppArgs, String> {
    let mut a = AppArgs {
        brain: DEFAULT_BRAIN_URL.into(),
        frame_ms: FRAME_MS,
        seconds: None,
        check: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--frame-ms" => {
                let ms = value()?.parse::<u64>().ok().filter(|ms| *ms >= MIN_FRAME_MS);
                a.frame_ms = ms.ok_or(format!(
                    "--frame-ms is a whole number of milliseconds, at least {MIN_FRAME_MS}"
                ))?;
            }
            "--seconds" => {
                let seconds = value()?.parse::<u64>().ok().filter(|s| *s > 0);
                a.seconds = Some(seconds.ok_or("--seconds is a whole number of seconds, at least 1")?);
            }
            "--check" => a.check = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    Ok(a)
}

/// The `freefall-app` binary. `args`: the whole command line, the program
/// first (`std::env::args`). The exit code: 0 once the windows close or the
/// user says no, 1 when Freefall cannot start, 2 for a bad command line, 3
/// when another Freefall's brain holds the brain port.
pub fn run_app(args: Vec<String>) -> i32 {
    let a = match parse_args(args.get(1..).unwrap_or_default()) {
        Ok(a) => a,
        Err(e) => {
            bad_command_line(&e);
            return 2;
        }
    };
    if a.check {
        return check(&a.brain);
    }
    run(&a)
}

#[cfg(windows)]
fn bad_command_line(e: &str) {
    crate::win::ui::error_box("Freefall", e);
}

#[cfg(not(windows))]
fn bad_command_line(e: &str) {
    eprintln!("{e}");
}

#[cfg(windows)]
fn run(a: &AppArgs) -> i32 {
    drive::run(a)
}

#[cfg(not(windows))]
fn run(_: &AppArgs) -> i32 {
    eprintln!("freefall-app runs on Windows only (--check works anywhere)");
    2
}

/// How long `--check` waits for what holds the brain port to answer.
const CHECK_WAIT: Duration = Duration::from_secs(1);

/// `--check`: the [`check_report`] on stdout, exit 0. Nothing is started,
/// captured or shown, and no hook is installed.
fn check(url: &str) -> i32 {
    let exe = std::env::current_exe().unwrap_or_default();
    let python = brain::bundled_brain_python(&exe);
    let port = transport::loopback_addr(url).map(|addr| (addr, owner::listener(addr, CHECK_WAIT)));
    let report = check_report(&exe, url, python.as_deref(), port, owner::from_env(url).is_some());
    // A GUI program has no console: the report goes where stdout was
    // redirected, if anywhere.
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(report.as_bytes()).and_then(|()| out.flush());
    0
}

/// The `--check` report: this program, the bundled brain's Python and what
/// holds the brain port, as the app would find them at its start. `port`:
/// the brain's address and what answers there (an error for a URL the app
/// does not take). `launcher`: a launcher's owner token is set for `url`.
pub fn check_report(
    exe: &Path,
    url: &str,
    python: Option<&Path>,
    port: Result<(SocketAddr, Listener), String>,
    launcher: bool,
) -> String {
    let installed = python.is_some();
    let python = match python {
        Some(python) => format!("bundled brain: found, {}", python.display()),
        None => format!(
            "bundled brain: not found (no {}), so the app cannot start its brain from here",
            expected_python(exe)
        ),
    };
    let port = match port {
        Err(e) => format!("brain port: none, {e}"),
        Ok((addr, Listener::Nothing)) if installed => {
            format!("brain port {addr}: free, the app starts its own brain there")
        }
        Ok((addr, Listener::Nothing)) => format!("brain port {addr}: free"),
        Ok((addr, _)) if launcher => format!(
            "brain port {addr}: in use, and a launcher's owner token is set for this URL: the app connects only if \
             that brain proves the token"
        ),
        Ok((addr, Listener::Freefall)) => format!(
            "brain port {addr}: a Freefall brain answers there (another Freefall is running): the app does not start \
             until it is closed"
        ),
        Ok((addr, Listener::Other)) => format!(
            "brain port {addr}: another program (not a Freefall brain) holds it: the app cannot start its brain there"
        ),
    };
    let lines = [
        format!("Freefall app check ({})", crate::CLIENT_NAME),
        format!("app: {}", exe.display()),
        format!("brain URL: {url}"),
        python,
        port,
        "Nothing was started, captured or shown, and no input hook was installed.".into(),
    ];
    lines.join("\n") + "\n"
}

/// Where the app looks for the bundled brain's Python (`brain::bundled_python`).
fn expected_python(exe: &Path) -> String {
    match exe.parent().and_then(Path::parent) {
        Some(root) => root
            .join("brain")
            .join("python")
            .join("python.exe")
            .display()
            .to_string(),
        None => "brain\\python\\python.exe one folder above the app's".into(),
    }
}

/// The app's log file, in `~/.freefall` (USERPROFILE first on Windows).
pub const LOG_FILE: &str = "app.log";
/// A log over this size when the app starts is moved to `app.log.1` (the
/// one before goes) and a new one begins.
pub const LOG_KEEP_BYTES: u64 = 1 << 20;

/// `~/.freefall/app.log`, next to the consent file; None without a home.
pub fn log_path() -> Option<PathBuf> {
    consent::default_path().map(|p| p.with_file_name(LOG_FILE))
}

/// The app's log: one line per step or event, with the time (UTC) and the
/// thread, appended from any thread. Logging never fails the app: a log
/// that cannot open writes nothing.
#[derive(Clone, Default)]
pub struct AppLog {
    file: Option<Arc<Mutex<File>>>,
}

impl AppLog {
    /// The log at `path`, created with its folder when missing; one over
    /// [`LOG_KEEP_BYTES`] is moved aside first. None: a log that writes
    /// nothing.
    pub fn open(path: Option<&Path>) -> AppLog {
        let Some(path) = path else {
            return AppLog::default();
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_KEEP_BYTES) {
            let mut old = path.as_os_str().to_owned();
            old.push(".1");
            let _ = std::fs::rename(path, old);
        }
        let file = OpenOptions::new().create(true).append(true).open(path).ok();
        AppLog {
            file: file.map(|f| Arc::new(Mutex::new(f))),
        }
    }

    /// One line, `<time> [<thread>] <text>`, the text kept on one line.
    pub fn line(&self, text: &str) {
        if let Some(file) = &self.file {
            let mut file = file.lock().unwrap_or_else(|e| e.into_inner());
            let _ = file.write_all(stamped(text).as_bytes());
        }
    }

    /// [`AppLog::line`] that gives up rather than waits: for a panic, which
    /// may strike while the log is being written.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn try_line(&self, text: &str) {
        if let Some(file) = &self.file
            && let Ok(mut file) = file.try_lock()
        {
            let _ = file.write_all(stamped(text).as_bytes());
        }
    }
}

fn stamped(text: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let thread = std::thread::current();
    format!("{} [{}] {text}\n", utc_stamp(now), thread.name().unwrap_or("-"))
}

/// `2026-12-24T08:34:56.789Z` for a time since the Unix epoch.
pub fn utc_stamp(since_epoch: Duration) -> String {
    let secs = since_epoch.as_secs();
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let time = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60,
        since_epoch.subsec_millis()
    )
}

/// The date of a day count since 1970-01-01, proleptic Gregorian (the
/// well-known civil_from_days date algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// The labels the brain shows (its server's session and dispatch); any
/// other label goes in the log by its length only.
const LABELS: [&str; 5] = ["Listening", "Thinking", "Working", "Waiting for you", "Paused"];

/// The log line for a session event. A say line, an error or a
/// confirmation's summary can quote what was typed: a say line goes in by
/// its length, an error as [`redacted`], a confirmation by its id.
pub fn event_line(e: &AppEvent) -> String {
    match e {
        AppEvent::Label(label) if LABELS.contains(&label.as_str()) => format!("event: label {label}"),
        AppEvent::Label(label) => format!("event: label ({} characters)", label.chars().count()),
        AppEvent::Say(text) => format!("event: say ({} characters)", text.chars().count()),
        AppEvent::Error(text) => format!("event: error {}", redacted(text)),
        AppEvent::Confirm(p) => format!(
            "event: confirmation {} asked, {:.0} s to answer",
            p.confirm_id, p.countdown_s
        ),
        AppEvent::ConfirmClosed {
            confirm_id,
            approved,
            reason,
        } => format!(
            "event: confirmation {confirm_id} closed, {} ({reason})",
            if *approved { "approved" } else { "denied" }
        ),
        AppEvent::Stopped { reason } => format!("event: stopped ({reason})"),
        AppEvent::Resumed => "event: resumed".into(),
        AppEvent::TookOver => "event: the user took over".into(),
    }
}

/// Free text from the brain or the session, for the log: the lead-in before
/// its first colon when that is a few plain words ("cannot reach the
/// brain", "bad envelope"), and how long the rest is. Never the rest: it
/// can quote what was typed.
pub fn redacted(text: &str) -> String {
    let total = text.chars().count();
    match text.split_once(':') {
        Some((lead, _)) if is_plain(lead) => format!("{lead}: ({} more characters)", total - lead.chars().count() - 1),
        _ => format!("({total} characters)"),
    }
}

/// A few plain words: letters, digits, spaces and . _ - / ( ).
fn is_plain(lead: &str) -> bool {
    !lead.trim().is_empty()
        && lead.len() <= 48
        && lead.chars().all(|c| c.is_ascii_alphanumeric() || " ._-/()".contains(c))
}

/// Where the core's consent question turns to the terminal ("Press Enter
/// to accept, or type n and Enter to stop"); the app asks with buttons.
const TERMINAL_PROMPT: &str = "Press Enter to accept";

/// The recipients question for a Yes/No box: the core's question
/// (`consent::Gate`) without its terminal prompt, then what each button does.
pub fn recipients_question(question: &str) -> String {
    let asked = question
        .split_once(TERMINAL_PROMPT)
        .map_or(question, |(asked, _)| asked);
    format!(
        "{}\n\nYes shares it and starts Drive. No quits Freefall.",
        asked.trim_end()
    )
}

/// The status window's line about who receives the screen.
pub fn recipients_line(recipients: &[String]) -> String {
    if recipients.is_empty() {
        "Recipients: the agent using Freefall's tools. The brain names no hosted service.".into()
    } else {
        format!(
            "Recipients: the agent using Freefall's tools, and from the brain {}.",
            recipients.join(", ")
        )
    }
}

/// The app on Windows: its brain, the consent, the session thread, the
/// commands thread and the windows.
#[cfg(windows)]
mod drive {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use freefall_client_core::app::{AppCommand, AppExit, Cadence, connect_app, serve};
    use freefall_client_core::backend::Input;
    use freefall_client_core::consent::{self, Gate};
    use freefall_client_core::disclosure;
    use freefall_client_core::plan::PlannedEvent;
    use freefall_client_core::privacy::TargetBinding;
    use freefall_client_core::protocol::{Mode, SessionCreated};
    use freefall_client_core::runner::ANOTHER_FREEFALL_EXIT;
    use freefall_client_core::session::CONFIRM_WAIT_MAX_S;
    use freefall_client_core::transport::WsTransport;
    use freefall_client_core::{AppEvent, Client, ClientConfig};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        IDNO, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW,
        PostThreadMessageW, WM_QUIT,
    };
    use windows::core::PCWSTR;

    use super::{AppArgs, AppLog, event_line, log_path, recipients_line, recipients_question, redacted};
    use crate::CLIENT_NAME;
    use crate::brain::{self, OwnedBrain};
    use crate::win;
    use crate::win::input::WinInput;
    use crate::win::monitor::Monitor;
    use crate::win::ui::{self, PromptGuard, UiCommand, UiUpdate};

    /// The longest one turn of the session waits for the brain (ms): the
    /// user's input, the windows' commands and countdowns are seen at least
    /// this often.
    const POLL_MS: u64 = 100;
    /// How long the brain may take to answer `session.create`.
    const CONNECT_WAIT: Duration = Duration::from_secs(5);
    /// How long the app waits for a thread to end once the windows are gone.
    const JOIN_WAIT: Duration = Duration::from_secs(5);

    const CONNECTING: &str = "Connecting to Freefall's brain.";
    const READY: &str =
        "Ready: the agent can see your main screen and use the mouse and keyboard through Freefall's tools.";
    const TOOK_OVER: &str = "You took over";
    const RECIPIENTS_TITLE: &str = "Freefall: who receives your screen";
    const INTERNAL_ERROR: &str = "Freefall's session stopped on an internal error. When and where are in app.log, \
         in the .freefall folder of your user folder.";

    /// The app: its brain, the Drive consent, then the windows until the
    /// user quits. Returns the exit code.
    pub fn run(a: &AppArgs) -> i32 {
        let log = AppLog::open(log_path().as_deref());
        log.line(&format!(
            "start: freefall-app {} ({CLIENT_NAME}), pid {}, brain {}, a frame every {} ms{}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            a.brain,
            a.frame_ms,
            a.seconds.map(|s| format!(", quits after {s} s")).unwrap_or_default()
        ));
        log_panics(log.clone());
        // Per-monitor DPI before any window, and COM, as the one-shot client.
        if let Err(e) = win::init() {
            return cannot_start(&log, &format!("Freefall cannot start: {e}"));
        }
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => return cannot_start(&log, &format!("Freefall cannot find its own program file: {e}")),
        };
        let mut owned = match brain::ensure_owned_with_flags(&a.brain, &exe, brain::START_WAIT, brain::CREATE_NO_WINDOW)
        {
            Ok(owned) => owned,
            Err(e) => {
                let code = if e == brain::ANOTHER_BRAIN {
                    ANOTHER_FREEFALL_EXIT
                } else {
                    1
                };
                cannot_start(&log, &e);
                return code;
            }
        };
        match &owned {
            OwnedBrain::Started(b, _) => {
                log.line("brain: started the bundled brain, which stops with the app");
                for note in b.notes() {
                    log.line(&format!("brain {note}"));
                }
            }
            OwnedBrain::FromLauncher(_) => log.line("brain: the launcher's, which must prove its token"),
        }
        let allowed = {
            // Nothing is posted while the question shows (it holds one too).
            let _asking = PromptGuard::open();
            ui::ask_drive_consent(&ui::default_consent_text())
        };
        if !allowed {
            log.line("drive consent: not given, quitting");
            return 0;
        }
        log.line("drive consent: given");
        let code = drive(a, owned.token().to_string(), &log);
        if let OwnedBrain::Started(b, _) = &mut owned
            && let Some(why) = b.exited()
        {
            log.line(&format!("brain: {}", first_line(&why)));
        }
        // The brain this app started stops with it.
        drop(owned);
        log.line("quit");
        code
    }

    /// Drive until the windows close: the session on a thread of its own,
    /// the user's commands passed on by another, the windows on this one.
    fn drive(a: &AppArgs, token: String, log: &AppLog) -> i32 {
        let (updates_tx, updates_rx) = channel::<UiUpdate>();
        let (ui_tx, ui_rx) = channel::<UiCommand>();
        let (app_tx, app_rx) = channel::<AppCommand>();
        let holds = Arc::new(Holds::default());
        let commands = match spawn_commands(ui_rx, app_tx.clone(), holds.clone(), log.clone()) {
            Ok(thread) => thread,
            Err(e) => return cannot_start(log, &format!("Freefall cannot start its command thread: {e}")),
        };
        let setup = Setup {
            url: a.brain.clone(),
            token,
            frame_ms: a.frame_ms,
        };
        let session = match spawn_session(setup, app_rx, updates_tx, holds.clone(), log.clone()) {
            Ok(thread) => thread,
            Err(e) => {
                drop(ui_tx);
                let _ = join_within(commands, JOIN_WAIT);
                return cannot_start(log, &format!("Freefall cannot start its session thread: {e}"));
            }
        };
        if let Some(seconds) = a.seconds {
            // SAFETY: a plain read of this thread's id; it runs the windows.
            let windows = unsafe { GetCurrentThreadId() };
            if let Err(e) = spawn_timer(seconds, app_tx.clone(), windows, log.clone()) {
                log.line(&format!("no auto-quit: {e}"));
            }
        }
        // The windows, on this thread, until the user quits or the session ends.
        let shown = catch_unwind(AssertUnwindSafe(|| ui::run_status_ui(updates_rx, ui_tx)));
        // From here on nothing new is posted (a line being typed stops at its
        // next character), and it stays so: the app is ending. The session
        // lets go of what the agent holds as it leaves.
        std::mem::forget(PromptGuard::open());
        let _ = app_tx.send(AppCommand::Quit);
        drop(app_tx);
        if !join_within(session, JOIN_WAIT) {
            log.line("the session did not end in time");
        }
        let _ = join_within(commands, JOIN_WAIT);
        holds.clear();
        match shown {
            Ok(()) => 0,
            Err(_) => {
                log.line("the windows failed");
                1
            }
        }
    }

    /// What the session thread needs. Never printed: it holds the owner token.
    struct Setup {
        url: String,
        token: String,
        frame_ms: u64,
    }

    /// The session thread. The client and its backends are built there (they
    /// are not Send) and serve until the app quits; when Freefall cannot go
    /// on, the windows hear it as Fatal. Even a panic lets go of what the
    /// agent holds. The thread's end closes the updates channel, and with it
    /// the windows.
    fn spawn_session(
        setup: Setup,
        commands: Receiver<AppCommand>,
        updates: Sender<UiUpdate>,
        holds: Arc<Holds>,
        log: AppLog,
    ) -> std::io::Result<JoinHandle<()>> {
        std::thread::Builder::new().name("session".into()).spawn(move || {
            let input = SharedInput::default();
            let ran = catch_unwind(AssertUnwindSafe(|| {
                session(&setup, &input, &commands, &updates, &holds, &log)
            }));
            // The client let go as it was dropped; this covers a panic too.
            match input.let_go_now() {
                Ok(released) if !released.is_empty() => {
                    log.line(&format!("released at the end: {}", released.join(", ")));
                }
                Ok(_) => {}
                Err(e) => log.line(&format!("release at the end failed: {}", redacted(&e))),
            }
            holds.clear();
            let failed = match ran {
                Ok(Ok(())) => None,
                Ok(Err(message)) => Some(message),
                Err(_) => Some(INTERNAL_ERROR.to_string()),
            };
            if let Some(message) = failed {
                log.line(&format!("session failed: {}", redacted(&message)));
                let _ = updates.send(UiUpdate::Fatal(message));
            }
        })
    }

    /// Connect, ask who may receive the screen, then serve until the app
    /// quits. Ok also when the user says no to the recipients (the app
    /// ends); Err with what the windows show when Freefall cannot go on.
    fn session(
        setup: &Setup,
        input: &SharedInput,
        commands: &Receiver<AppCommand>,
        updates: &Sender<UiUpdate>,
        holds: &Holds,
        log: &AppLog,
    ) -> Result<(), String> {
        let show = |update: UiUpdate| {
            let _ = updates.send(update);
        };
        show(UiUpdate::Status(CONNECTING.into()));
        let (mut client, created) = connect(setup, input).map_err(|e| format!("Freefall cannot start Drive: {e}"))?;
        log.line(&format!("session {} with {}", created.session, created.brain));
        // A brain on another machine would receive the screen itself.
        let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
        recipients.extend(disclosure::brain_recipient(&setup.url));
        show(UiUpdate::Recipients(recipients_line(&recipients)));
        // Before the first frame, once per set of recipients, as the one-shot
        // client asks (~/.freefall/client-consent.json).
        let answered = Rc::new(Cell::new(true));
        let asked = answered.clone();
        let ask = Box::new(move |question: &str| {
            let answer = ask_recipients(question);
            asked.set(answer.is_some());
            answer
        });
        let mut said = Vec::new();
        let accepted = Gate::new(consent::default_path(), false, ask).check(&recipients, &mut |line| said.push(line));
        for line in said {
            log.line(&line);
        }
        if let Err(e) = accepted {
            if answered.get() {
                log.line("recipients: not accepted, quitting");
                return Ok(());
            }
            return Err(format!(
                "Freefall could not ask who may receive your screen, so nothing was sent: {e}"
            ));
        }
        // Esc twice, and the user's own input taking over, from here on.
        let monitor = Monitor::start().map_err(|e| format!("Freefall cannot watch for Esc twice: {e}"))?;
        client.set_user_monitor(Box::new(move || monitor.drain()));
        show(UiUpdate::Status(READY.into()));
        log.line("serving");
        let cadence = Cadence {
            poll_ms: POLL_MS,
            frame_every_ms: setup.frame_ms,
        };
        let mut on_event = |e: AppEvent| {
            log.line(&event_line(&e));
            match &e {
                AppEvent::Confirm(p) => {
                    // Up before its window can show: nothing is posted while
                    // the user reads it.
                    holds.hold(&p.confirm_id);
                    // Nothing left down: the user's click must not become a
                    // drag or a shift-click.
                    match input.let_go_now() {
                        Ok(released) if !released.is_empty() => {
                            log.line(&format!("released before a question: {}", released.join(", ")));
                        }
                        Ok(_) => {}
                        Err(e) => log.line(&format!("release before a question failed: {}", redacted(&e))),
                    }
                }
                AppEvent::ConfirmClosed { confirm_id, .. } => holds.release(confirm_id),
                _ => {}
            }
            show(ui_update(e));
        };
        match serve(&mut client, commands, &mut on_event, &cadence) {
            Ok(AppExit::Quit) => {
                log.line("session: the app quit");
                Ok(())
            }
            Ok(AppExit::BrainClosed(why)) => Err(format!("The brain closed the session: {why}")),
            Err(e) => Err(format!("Freefall's session failed: {e}")),
        }
    }

    /// The client, connected: full screen on display 1, as the one-shot
    /// client's full-screen run, in Drive with the user's consent and the
    /// app's confirmations, the brain proving the app's token.
    fn connect(setup: &Setup, input: &SharedInput) -> Result<(Client<WsTransport>, SessionCreated), String> {
        // COM on this thread, for capture and UI Automation.
        win::init()?;
        let mut backends = win::backends(None, false)?;
        // Shared, so the app can let go before a question shows.
        backends.input = Box::new(input.clone());
        let mut cfg = ClientConfig::new(CLIENT_NAME);
        cfg.mode = Mode::Drive;
        // The user allowed Drive in the consent window.
        cfg.drive_consent = true;
        cfg.confirm_ui = true;
        cfg.owner_token = Some(setup.token.clone());
        connect_app(&setup.url, cfg, backends, CONNECT_WAIT)
    }

    /// The recipients question in a Yes/No box on top of everything, No by
    /// default, so an Enter meant for another window quits rather than
    /// shares. Nothing is posted while it shows. None when it cannot show.
    fn ask_recipients(question: &str) -> Option<String> {
        let text = wide(&recipients_question(question));
        let title = wide(RECIPIENTS_TITLE);
        let _asking = PromptGuard::open();
        // SAFETY: both strings outlive the call; no owner window.
        let answer = unsafe {
            MessageBoxW(
                None,
                PCWSTR(text.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
            )
        };
        if answer == IDYES {
            Some("yes".into())
        } else if answer == IDNO {
            Some("no".into())
        } else {
            None
        }
    }

    /// What the windows show for a session event. A question waits a minute
    /// at most there, as in the session.
    fn ui_update(e: AppEvent) -> UiUpdate {
        match e {
            AppEvent::Label(label) => UiUpdate::Label(label),
            AppEvent::Say(text) | AppEvent::Error(text) => UiUpdate::Status(text),
            AppEvent::Confirm(p) => UiUpdate::Confirm {
                confirm_id: p.confirm_id,
                summary: p.summary,
                countdown_s: p.countdown_s.min(CONFIRM_WAIT_MAX_S),
            },
            AppEvent::ConfirmClosed { confirm_id, .. } => UiUpdate::ConfirmClosed { confirm_id },
            AppEvent::Stopped { reason } => UiUpdate::Stopped(reason),
            AppEvent::Resumed => UiUpdate::Resumed,
            AppEvent::TookOver => UiUpdate::Status(TOOK_OVER.into()),
        }
    }

    /// What the session does for a click in the windows.
    fn app_command(c: UiCommand) -> AppCommand {
        match c {
            UiCommand::Stop => AppCommand::Stop,
            UiCommand::Resume => AppCommand::Resume,
            UiCommand::Quit => AppCommand::Quit,
            UiCommand::Confirm { confirm_id, approved } => AppCommand::Confirm { confirm_id, approved },
        }
    }

    fn command_line(c: &UiCommand) -> String {
        match c {
            UiCommand::Stop => "command: stop".into(),
            UiCommand::Resume => "command: resume".into(),
            UiCommand::Quit => "command: quit".into(),
            UiCommand::Confirm { confirm_id, approved } => {
                format!(
                    "command: {} confirmation {confirm_id}",
                    if *approved { "allow" } else { "deny" }
                )
            }
        }
    }

    /// Passes the user's commands from the windows to the session, in
    /// order, until the windows are gone. An answer first lowers its
    /// question's hold, so the step the user approved is not refused for a
    /// window that is already closed.
    fn spawn_commands(
        from_windows: Receiver<UiCommand>,
        to_session: Sender<AppCommand>,
        holds: Arc<Holds>,
        log: AppLog,
    ) -> std::io::Result<JoinHandle<()>> {
        std::thread::Builder::new().name("commands".into()).spawn(move || {
            for command in from_windows {
                log.line(&command_line(&command));
                if let UiCommand::Confirm { confirm_id, .. } = &command {
                    holds.release(confirm_id);
                }
                // A session already gone needs nothing more.
                let _ = to_session.send(app_command(command));
            }
        })
    }

    /// `--seconds`: once they are up, the app quits as if the user clicked Quit.
    fn spawn_timer(
        seconds: u64,
        to_session: Sender<AppCommand>,
        windows: u32,
        log: AppLog,
    ) -> std::io::Result<JoinHandle<()>> {
        std::thread::Builder::new().name("timer".into()).spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            log.line(&format!("{seconds} s are up: quitting"));
            let _ = to_session.send(AppCommand::Quit);
            // SAFETY: ends the windows' message loop, which denies any open
            // question on its way out.
            unsafe {
                let _ = PostThreadMessageW(windows, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        })
    }

    /// Join `thread` if it ends within `wait`; false when it still runs.
    fn join_within(thread: JoinHandle<()>, wait: Duration) -> bool {
        let start = Instant::now();
        while !thread.is_finished() {
            if start.elapsed() >= wait {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = thread.join();
        true
    }

    /// A panic goes to the log with where it happened, never its message:
    /// that can quote a typed text.
    fn log_panics(log: AppLog) {
        std::panic::set_hook(Box::new(move |info| {
            let at = info
                .location()
                .map(|l| format!(" at {}:{}", l.file(), l.line()))
                .unwrap_or_default();
            log.try_line(&format!("panic{at}"));
        }));
    }

    /// Freefall cannot start: the log gets the first line, the user all of it.
    fn cannot_start(log: &AppLog, message: &str) -> i32 {
        log.line(&format!("cannot start: {}", first_line(message)));
        ui::error_box("Freefall", message);
        1
    }

    fn first_line(text: &str) -> &str {
        text.lines().next().unwrap_or_default()
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The Drive input, shared on the session thread: the session posts
    /// through it, and the app lets go through it before a question shows
    /// (the client is out of reach inside `serve`). Both run on that one
    /// thread, the app between the session's turns, so it is never borrowed
    /// twice; if it were, the second call would fail rather than panic.
    #[derive(Clone, Default)]
    struct SharedInput(Rc<RefCell<WinInput>>);

    const INPUT_BUSY: &str = "input: busy";

    impl SharedInput {
        fn let_go_now(&self) -> Result<Vec<String>, String> {
            self.0.try_borrow_mut().map_err(|_| INPUT_BUSY.to_string())?.let_go()
        }
    }

    impl Input for SharedInput {
        fn name(&self) -> &'static str {
            self.0.try_borrow().map_or("win32", |input| input.name())
        }

        fn post(
            &mut self,
            events: &[PlannedEvent],
            mode: Mode,
            target: Option<TargetBinding>,
        ) -> Result<&'static str, String> {
            self.0
                .try_borrow_mut()
                .map_err(|_| INPUT_BUSY.to_string())?
                .post(events, mode, target)
        }

        fn held(&self) -> Vec<String> {
            self.0.try_borrow().map(|input| input.held()).unwrap_or_default()
        }

        fn release_all(&mut self) -> Result<Vec<String>, String> {
            self.0
                .try_borrow_mut()
                .map_err(|_| INPUT_BUSY.to_string())?
                .release_all()
        }

        fn let_go(&mut self) -> Result<Vec<String>, String> {
            self.let_go_now()
        }
    }

    /// The questions handed to the windows and not settled yet. Each keeps
    /// INPUT_BLOCKED up (a PromptGuard) from before its window can show
    /// until the user's answer leaves for the session, or the session
    /// closes the question itself (time up, Stop, Esc twice, the end).
    #[derive(Default)]
    struct Holds(Mutex<HashMap<String, PromptGuard>>);

    impl Holds {
        fn hold(&self, confirm_id: &str) {
            self.lock()
                .entry(confirm_id.to_string())
                .or_insert_with(PromptGuard::open);
        }

        fn release(&self, confirm_id: &str) {
            self.lock().remove(confirm_id);
        }

        fn clear(&self) {
            self.lock().clear();
        }

        fn lock(&self) -> MutexGuard<'_, HashMap<String, PromptGuard>> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::atomic::Ordering;

        use freefall_client_core::PendingConfirm;

        use super::*;
        use crate::win::input::{INPUT_BLOCKED, SWITCH_TESTS};

        fn confirm(countdown_s: f64) -> AppEvent {
            AppEvent::Confirm(PendingConfirm {
                confirm_id: "c1".into(),
                cmd_id: Some("k1".into()),
                summary: "press return".into(),
                countdown_s,
            })
        }

        #[test]
        fn the_windows_show_what_the_session_says() {
            let label = AppEvent::Label("Working".into());
            assert_eq!(ui_update(label), UiUpdate::Label("Working".into()));
            let say = AppEvent::Say("Opening Drive".into());
            assert_eq!(ui_update(say), UiUpdate::Status("Opening Drive".into()));
            let error = AppEvent::Error("no key for the planner".into());
            assert_eq!(ui_update(error), UiUpdate::Status("no key for the planner".into()));
            assert_eq!(ui_update(AppEvent::TookOver), UiUpdate::Status("You took over".into()));
            let stopped = AppEvent::Stopped {
                reason: "Esc pressed twice".into(),
            };
            assert_eq!(ui_update(stopped), UiUpdate::Stopped("Esc pressed twice".into()));
            assert_eq!(ui_update(AppEvent::Resumed), UiUpdate::Resumed);
            let closed = AppEvent::ConfirmClosed {
                confirm_id: "c1".into(),
                approved: false,
                reason: "no answer in time".into(),
            };
            assert_eq!(
                ui_update(closed),
                UiUpdate::ConfirmClosed {
                    confirm_id: "c1".into()
                }
            );
            assert_eq!(
                ui_update(confirm(5.0)),
                UiUpdate::Confirm {
                    confirm_id: "c1".into(),
                    summary: "press return".into(),
                    countdown_s: 5.0
                }
            );
        }

        #[test]
        fn a_question_waits_a_minute_at_most_in_the_windows() {
            for countdown_s in [61.0, 120.0, f64::INFINITY, f64::NAN] {
                let UiUpdate::Confirm { countdown_s: shown, .. } = ui_update(confirm(countdown_s)) else {
                    panic!("a confirmation stays a confirmation");
                };
                assert!(
                    (shown - CONFIRM_WAIT_MAX_S).abs() < 1e-9,
                    "{countdown_s} s shown as {shown} s"
                );
            }
        }

        #[test]
        fn each_click_reaches_the_session_as_its_command() {
            assert_eq!(app_command(UiCommand::Stop), AppCommand::Stop);
            assert_eq!(app_command(UiCommand::Resume), AppCommand::Resume);
            assert_eq!(app_command(UiCommand::Quit), AppCommand::Quit);
            let allow = UiCommand::Confirm {
                confirm_id: "c1".into(),
                approved: true,
            };
            assert_eq!(command_line(&allow), "command: allow confirmation c1");
            assert_eq!(
                app_command(allow),
                AppCommand::Confirm {
                    confirm_id: "c1".into(),
                    approved: true
                }
            );
        }

        #[test]
        fn a_question_handed_to_the_windows_blocks_input_until_it_is_settled() {
            let _turn = SWITCH_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            let blocked = || INPUT_BLOCKED.load(Ordering::SeqCst);
            let holds = Holds::default();
            holds.hold("c1");
            holds.hold("c1");
            holds.hold("c2");
            assert!(blocked());
            holds.release("c1");
            assert!(blocked(), "c2 still waits");
            holds.release("c1");
            holds.release("c2");
            assert!(!blocked(), "both settled");
            holds.hold("c3");
            holds.clear();
            assert!(!blocked(), "the session ended");
        }

        #[test]
        fn an_answer_lowers_its_hold_before_the_session_hears_it() {
            let _turn = SWITCH_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            let holds = Arc::new(Holds::default());
            holds.hold("c1");
            let (to_commands, from_windows) = channel();
            let (to_session, from_commands) = channel();
            let thread = spawn_commands(from_windows, to_session, holds.clone(), AppLog::default()).unwrap();
            let allow = UiCommand::Confirm {
                confirm_id: "c1".into(),
                approved: true,
            };
            to_commands.send(allow).unwrap();
            let heard = from_commands.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(!INPUT_BLOCKED.load(Ordering::SeqCst), "down before the answer went on");
            assert_eq!(
                heard,
                AppCommand::Confirm {
                    confirm_id: "c1".into(),
                    approved: true
                }
            );
            drop(to_commands);
            assert!(join_within(thread, Duration::from_secs(5)), "it ends with the windows");
        }

        #[test]
        fn the_shared_input_lets_go_of_nothing_when_nothing_is_held() {
            let input = SharedInput::default();
            let mut posting = input.clone();
            assert_eq!(posting.name(), "win32");
            assert!(posting.held().is_empty());
            assert_eq!(input.let_go_now(), Ok(Vec::new()));
            assert_eq!(posting.let_go(), Ok(Vec::new()));
            assert_eq!(posting.release_all(), Ok(Vec::new()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use freefall_client_core::PendingConfirm;

    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_command_line_defaults_to_the_brain_port_and_a_frame_a_second() {
        let plain = AppArgs {
            brain: DEFAULT_BRAIN_URL.into(),
            frame_ms: 1000,
            seconds: None,
            check: false,
        };
        assert_eq!(parse_args(&[]).unwrap(), plain);
        assert!(parse_args(&args(&["--check"])).unwrap().check);
        let given = [
            "--brain",
            "ws://127.0.0.1:9000/v1/session",
            "--frame-ms",
            "500",
            "--seconds",
            "90",
        ];
        let a = parse_args(&args(&given)).unwrap();
        assert_eq!(a.brain, "ws://127.0.0.1:9000/v1/session");
        assert_eq!((a.frame_ms, a.seconds, a.check), (500, Some(90), false));
    }

    #[test]
    fn a_bad_command_line_says_what_is_wrong() {
        let err = |v: &[&str]| parse_args(&args(v)).unwrap_err();
        assert!(err(&["--frame-ms", "50"]).contains("at least 100"));
        assert!(err(&["--frame-ms", "soon"]).starts_with("--frame-ms is a whole number"));
        assert!(err(&["--seconds", "0"]).contains("at least 1"));
        assert_eq!(err(&["--seconds"]), "--seconds needs a value");
        let unknown = err(&["--mode", "drive"]);
        assert!(unknown.starts_with("unknown argument --mode\n"), "{unknown}");
        assert!(unknown.ends_with(USAGE), "{unknown}");
        assert_eq!(err(&["--help"]), USAGE);
    }

    #[test]
    fn the_check_says_what_the_app_would_find_at_its_start() {
        let exe = Path::new("C:/Freefall/bin/freefall-app.exe");
        let python = Path::new("C:/Freefall/brain/python/python.exe");
        let addr: SocketAddr = "127.0.0.1:8765".parse().unwrap();
        let report =
            |python: Option<&Path>, port, launcher| check_report(exe, DEFAULT_BRAIN_URL, python, port, launcher);
        let free = report(Some(python), Ok((addr, Listener::Nothing)), false);
        assert!(free.starts_with("Freefall app check (freefall-windows/"), "{free}");
        assert!(
            free.contains("freefall-app.exe") && free.contains(DEFAULT_BRAIN_URL),
            "{free}"
        );
        assert!(free.contains("bundled brain: found"), "{free}");
        assert!(free.contains("brain port 127.0.0.1:8765: free"), "{free}");
        let copied = report(None, Ok((addr, Listener::Nothing)), false);
        assert!(
            copied.contains("brain port 127.0.0.1:8765: free\n"),
            "no brain to start: {copied}"
        );
        let taken = report(None, Ok((addr, Listener::Freefall)), false);
        assert!(
            taken.contains("bundled brain: not found") && taken.contains("python.exe"),
            "{taken}"
        );
        assert!(taken.contains("a Freefall brain answers there"), "{taken}");
        let other = report(None, Ok((addr, Listener::Other)), false);
        assert!(other.contains("another program (not a Freefall brain)"), "{other}");
        let launched = report(None, Ok((addr, Listener::Freefall)), true);
        assert!(launched.contains("a launcher's owner token is set"), "{launched}");
        let bad = report(None, Err("only ws:// to a local brain is supported".into()), false);
        assert!(bad.contains("brain port: none, only ws://"), "{bad}");
        for text in [free, taken, other, launched, bad] {
            assert!(text.ends_with("no input hook was installed.\n"), "{text}");
        }
    }

    #[test]
    fn a_log_time_is_utc_to_the_millisecond() {
        assert_eq!(utc_stamp(Duration::ZERO), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_stamp(Duration::from_secs(68_256_000)), "1972-03-01T00:00:00.000Z");
        assert_eq!(utc_stamp(Duration::from_secs(951_782_400)), "2000-02-29T00:00:00.000Z");
        assert_eq!(
            utc_stamp(Duration::from_millis(1_798_101_296_789)),
            "2026-12-24T08:34:56.789Z"
        );
        assert_eq!(
            utc_stamp(Duration::from_secs(4_102_444_799)),
            "2099-12-31T23:59:59.000Z"
        );
    }

    #[test]
    fn the_log_never_holds_what_was_typed() {
        let typed = "hunter2 and more";
        let lines = [
            event_line(&AppEvent::Say(format!("I typed {typed}"))),
            event_line(&AppEvent::Error(format!("denied: type \"{typed}\""))),
            event_line(&AppEvent::Label(typed.into())),
            event_line(&AppEvent::Confirm(PendingConfirm {
                confirm_id: "c7".into(),
                cmd_id: Some("k1".into()),
                summary: format!("type \"{typed}\""),
                countdown_s: 60.0,
            })),
        ];
        for line in &lines {
            assert!(!line.contains("hunter2"), "{line}");
        }
        assert_eq!(lines[0], "event: say (24 characters)");
        assert!(lines[1].starts_with("event: error denied: ("), "{}", lines[1]);
        assert_eq!(lines[3], "event: confirmation c7 asked, 60 s to answer");
        assert_eq!(
            event_line(&AppEvent::Label("Waiting for you".into())),
            "event: label Waiting for you"
        );
        let closed = AppEvent::ConfirmClosed {
            confirm_id: "c7".into(),
            approved: false,
            reason: "no answer in time".into(),
        };
        assert_eq!(
            event_line(&closed),
            "event: confirmation c7 closed, denied (no answer in time)"
        );
        let stopped = AppEvent::Stopped {
            reason: "Esc pressed twice".into(),
        };
        assert_eq!(event_line(&stopped), "event: stopped (Esc pressed twice)");
    }

    #[test]
    fn free_text_keeps_only_a_plain_lead_in_and_its_length() {
        assert_eq!(
            redacted("cannot reach the brain: connection refused"),
            "cannot reach the brain: (19 more characters)"
        );
        assert_eq!(redacted("hello there"), "(11 characters)");
        assert_eq!(redacted("type \"a:b\""), "(10 characters)", "a quote is no plain word");
        assert_eq!(redacted(": nothing before"), "(16 characters)");
    }

    #[test]
    fn the_recipients_question_asks_with_buttons_not_the_terminal() {
        let asked = Rc::new(RefCell::new(String::new()));
        let seen = asked.clone();
        let ask = Box::new(move |question: &str| {
            *seen.borrow_mut() = question.to_string();
            Some("no".to_string())
        });
        let refused = consent::Gate::new(None, false, ask).check(&["Anthropic".to_string()], &mut |_| {});
        assert!(refused.is_err(), "a no sends nothing");
        let question = recipients_question(&asked.borrow());
        assert!(question.contains("to Anthropic"), "{question}");
        assert!(!question.contains("Enter"), "no terminal prompt: {question}");
        assert!(
            question.ends_with("accept.\n\nYes shares it and starts Drive. No quits Freefall."),
            "{question}"
        );
    }

    #[test]
    fn the_status_window_names_the_recipients() {
        assert!(recipients_line(&[]).ends_with("The brain names no hosted service."));
        let named = recipients_line(&["Anthropic".to_string(), "OpenAI".to_string()]);
        assert!(named.ends_with("from the brain Anthropic, OpenAI."), "{named}");
    }

    #[test]
    fn the_log_appends_one_stamped_line_per_entry_and_starts_over_when_large() {
        let dir = std::env::temp_dir().join(format!("freefall-app-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(".freefall").join(LOG_FILE);
        let log = AppLog::open(Some(&path));
        log.line("first");
        log.line("second\nline");
        drop(log);
        AppLog::open(Some(&path)).line("third");
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].ends_with("] first") && lines[0].contains("Z ["), "{text}");
        assert!(lines[1].ends_with("] second line"), "one entry, one line: {text}");
        assert!(lines[2].ends_with("] third"), "appended: {text}");
        let large = vec![b'x'; LOG_KEEP_BYTES as usize + 1];
        std::fs::write(&path, &large).unwrap();
        AppLog::open(Some(&path)).line("fresh");
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("] fresh\n"));
        let kept = dir.join(".freefall").join("app.log.1");
        assert_eq!(std::fs::metadata(kept).unwrap().len(), large.len() as u64);
        AppLog::open(None).line("nowhere");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_log_lives_next_to_the_consent_file() {
        if let Some(path) = log_path() {
            assert!(
                path.ends_with(Path::new(".freefall").join(LOG_FILE)),
                "{}",
                path.display()
            );
        }
    }
}
