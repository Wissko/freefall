//! The persistent Windows app, `freefall-app`: Drive mode for any agent that
//! uses Freefall's MCP tools (Claude, Codex, Bionic, Cursor or any other MCP
//! client, whatever model is behind it), with the user in charge.
//!
//! - It owns its brain: the bundled one, started on the brain port with a
//!   fresh owner token and stopped with the app, or a launcher's that it can
//!   prove; never a brain someone else runs (`brain::ensure_owned`). One app
//!   runs per user session: starting it again shows the running one's
//!   window instead (a named mutex).
//! - It asks for Drive consent in a window the agent cannot answer
//!   (`win::ui::ask_drive_consent`) and, before the first frame, who
//!   receives the screen (`consent::Gate`, once per set of recipients) in
//!   the same kind of window: the brain's hosted services, and any agent
//!   that uses the MCP tools, with its model provider.
//! - It keeps one Drive session open (`freefall_client_core::app::serve`): a
//!   frame every second while idle, the brain's commands as they come. The
//!   MCP servers find its brain on the port they already watch, and
//!   `--mcp-config claude|codex|json` prints the entry an MCP client needs.
//! - The status window, the "Drive on" pill and one small window per
//!   confirmation run on the main thread (`win::ui`). The session runs on a
//!   thread of its own, where the client and its backends are built (they
//!   are not Send). Esc twice or Stop stops everything until the user clicks
//!   Resume; Quit, or closing the status window, ends the app. While the
//!   input hooks are lost, Esc twice can no longer be seen: Drive stops and
//!   Resume does nothing (`win::monitor::hooks_lost`). When only their
//!   heartbeat stopped, the app puts them back and the user's Resume works
//!   again, three times in ten minutes at most ([`LossNotice`]); otherwise
//!   Drive stays stopped until Freefall starts again.
//! - While a question waits for the user nothing is posted
//!   (`win::input::INPUT_BLOCKED`, the windows' `PROMPT_OPEN`), and the
//!   agent holds nothing: the session lets go of its keys before the
//!   question shows, so the user's own clicks and keys meanwhile carry none
//!   of them, and presses them again just before the step the user
//!   approves. A held mouse button (a drag) is let go, and that step is
//!   denied at once; the status line says why.
//!
//! Its steps and the session's events go to `%USERPROFILE%\.freefall\app.log`:
//! never a frame, a typed text, a say line or what a confirmation asks (only
//! its id).
//!
//! The command line, the `--check` report, the MCP entries and the log are
//! OS-neutral and tested anywhere; the app itself runs on Windows only.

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
use freefall_client_core::safety::{UserEvent, UserEventKind};
use freefall_client_core::session::{CONFIRM_WAIT_MAX_S, reasons};
use freefall_client_core::transport;

use crate::brain;
use crate::hooks::{Loss, MAX_REINSTALLS, REINSTALL_WINDOW_S, Reinstalls};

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
    /// Print the MCP server entry for this client ([`mcp_config`]) and exit:
    /// no window, no capture, no hook, no brain started.
    pub mcp_config: Option<McpClient>,
}

pub const USAGE: &str = "usage: freefall-app [--brain URL] [--frame-ms N] [--seconds N]\n       freefall-app \
     --check [--brain URL]\n       freefall-app --mcp-config claude|codex|json [--brain URL]";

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
        mcp_config: None,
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
            "--mcp-config" => a.mcp_config = Some(McpClient::parse(&value()?)?),
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if a.check && a.mcp_config.is_some() {
        return Err(format!("--check and --mcp-config go one at a time\n{USAGE}"));
    }
    Ok(a)
}

/// The `freefall-app` binary. `args`: the whole command line, the program
/// first (`std::env::args`). The exit code: 0 once the windows close or the
/// user says no (or another `freefall-app` already runs: its window shows),
/// 1 when Freefall cannot start, 2 for a bad command line, 3 when another
/// Freefall's brain holds the brain port. `--mcp-config`: 0 once the entry
/// is printed, 1 without a bundled brain, 2 for a bad `--brain`.
pub fn run_app(args: Vec<String>) -> i32 {
    let a = match parse_args(args.get(1..).unwrap_or_default()) {
        Ok(a) => a,
        Err(e) => {
            bad_command_line(&e);
            return 2;
        }
    };
    if let Some(client) = a.mcp_config {
        return print_mcp_config(client, &a.brain);
    }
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
    print_out(&report);
    0
}

/// `text` on stdout. A GUI program has no console: it goes where stdout was
/// redirected, if anywhere.
fn print_out(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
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
            "brain port {addr}: a Freefall brain answers there: Freefall is already running (starting the app again \
             shows its status window), or the Start menu's \"Freefall brain\" window is open (close it first)"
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

/// The MCP clients `--mcp-config` prints Freefall's server entry for. Any
/// MCP client drives the app the same way, whatever model is behind it:
/// these are the formats they read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClient {
    /// Claude Code: a `claude mcp add` command, or the entry for
    /// `~/.claude.json`.
    Claude,
    /// Codex: a `[mcp_servers.freefall]` table for `~/.codex/config.toml`.
    Codex,
    /// The common `{"mcpServers": ...}` file: Bionic's `mcp.json`, Cursor,
    /// Claude Desktop and other MCP clients.
    Json,
}

impl McpClient {
    fn parse(name: &str) -> Result<McpClient, String> {
        match name.to_ascii_lowercase().as_str() {
            "claude" => Ok(McpClient::Claude),
            "codex" => Ok(McpClient::Codex),
            "json" => Ok(McpClient::Json),
            _ => Err(format!("--mcp-config is claude, codex or json, not {name}")),
        }
    }
}

/// Freefall's MCP server, after the bundled brain's Python: the brain's own
/// `freefall.cli mcp`, isolated (`-I`) as the brain itself runs.
pub const MCP_ARGS: [&str; 5] = ["-I", "-B", "-m", "freefall.cli", "mcp"];
/// The brain port the MCP server looks at unless `FREEFALL_PORT` names
/// another (`src/freefall/mcp/__init__.py`, `~/.freefall/control-8765.json`).
pub const MCP_DEFAULT_PORT: u16 = 8765;
/// Seconds an MCP tool call may take. One `freefall_act` call runs a batch
/// of lines: each line that asks waits up to 60 s for the user, and each
/// command up to 30 s for the app, so a batch with a few questions takes
/// minutes.
pub const MCP_TOOL_TIMEOUT_S: u32 = 600;

/// A ready-to-paste MCP server entry for `client`: the MCP server run by
/// the bundled brain's `python`, told the app's brain `port` when it is not
/// the default. Backslashes and quotes are escaped as each format needs.
pub fn mcp_config(client: McpClient, python: &Path, port: u16) -> String {
    let command = python.display().to_string();
    let port = (port != MCP_DEFAULT_PORT).then(|| port.to_string());
    let port = port.as_deref();
    match client {
        McpClient::Claude => claude_entry(&command, port),
        McpClient::Codex => codex_entry(&command, port),
        McpClient::Json => json_entry(&command, port, false),
    }
}

/// `{"mcpServers": {"freefall": ...}}` on a few lines. `stdio`: with Claude
/// Code's `"type": "stdio"`.
fn json_entry(command: &str, port: Option<&str>, stdio: bool) -> String {
    let mut fields = Vec::new();
    if stdio {
        fields.push("\"type\": \"stdio\"".to_string());
    }
    fields.push(format!("\"command\": {}", quoted(command)));
    fields.push(format!("\"args\": [{}]", mcp_args()));
    if let Some(port) = port {
        fields.push(format!("\"env\": {{ \"FREEFALL_PORT\": {} }}", quoted(port)));
    }
    format!(
        "{{\n  \"mcpServers\": {{\n    \"freefall\": {{\n      {}\n    }}\n  }}\n}}\n",
        fields.join(",\n      ")
    )
}

/// The `claude mcp add` commands for Command Prompt (the path in double
/// quotes, as typed), then the JSON entry for `~/.claude.json`.
fn claude_entry(command: &str, port: Option<&str>) -> String {
    let env = port
        .map(|port| format!("--env FREEFALL_PORT={port} "))
        .unwrap_or_default();
    let add = |scope: &str| {
        format!(
            "claude mcp add {scope}{env}freefall -- \"{command}\" {}",
            MCP_ARGS.join(" ")
        )
    };
    [
        "Freefall's MCP server for Claude Code. Keep freefall-app running: the tools drive this PC through it."
            .to_string(),
        String::new(),
        "In Command Prompt, for the project in the current folder:".into(),
        add(""),
        String::new(),
        "or for every project:".into(),
        add("--scope user "),
        String::new(),
        "Or merge this into ~/.claude.json (%USERPROFILE%\\.claude.json), where \"mcpServers\" at the top level \
         serves every project:"
            .into(),
        json_entry(command, port, true),
    ]
    .join("\n")
}

/// The `[mcp_servers.freefall]` table for Codex's `config.toml`, with what
/// it is for in TOML comments.
fn codex_entry(command: &str, port: Option<&str>) -> String {
    let mut lines = vec![
        "# Freefall's MCP server for Codex: add this to ~/.codex/config.toml".to_string(),
        "# (%USERPROFILE%\\.codex\\config.toml). Keep freefall-app running: the tools".into(),
        "# drive this PC through it. One freefall_act call can wait up to 60 s for".into(),
        "# each line that asks you, plus up to 30 s per command, so a call may take".into(),
        format!("# minutes: tool_timeout_sec is {MCP_TOOL_TIMEOUT_S}."),
        "[mcp_servers.freefall]".into(),
        format!("command = {}", quoted(command)),
        format!("args = [{}]", mcp_args()),
    ];
    if let Some(port) = port {
        lines.push(format!("env = {{ FREEFALL_PORT = {} }}", quoted(port)));
    }
    lines.push(format!("tool_timeout_sec = {MCP_TOOL_TIMEOUT_S}"));
    lines.join("\n") + "\n"
}

/// [`MCP_ARGS`] as a JSON (and TOML) array's items.
fn mcp_args() -> String {
    MCP_ARGS.iter().map(|arg| quoted(arg)).collect::<Vec<_>>().join(", ")
}

/// `text` as a JSON string, which is also a TOML basic string: quotes and
/// backslashes escaped (a Windows path's `\` becomes `\\`), and control
/// characters as `\uXXXX`.
pub fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What `--mcp-config` prints for the app at `exe`, and its exit code: the
/// entry (0); without a bundled brain, why there is none (1); a `--brain`
/// the app does not take (2).
pub fn mcp_config_report(client: McpClient, exe: &Path, python: Option<&Path>, url: &str) -> (String, i32) {
    let port = match transport::loopback_addr(url) {
        Ok(addr) => addr.port(),
        Err(e) => return (format!("freefall-app --mcp-config: --brain {url}: {e}\n"), 2),
    };
    match python {
        Some(python) => (mcp_config(client, python, port), 0),
        None => (
            format!(
                "No bundled brain next to this app (no {}), so there is no Freefall MCP server to point an agent \
                 at. Run --mcp-config with freefall-app.exe from the bin folder of a Freefall install.\n",
                expected_python(exe)
            ),
            1,
        ),
    }
}

/// `--mcp-config`: the entry, or why there is none, on stdout. Nothing is
/// started, captured or shown, and no hook is installed.
fn print_mcp_config(client: McpClient, url: &str) -> i32 {
    let exe = std::env::current_exe().unwrap_or_default();
    let python = brain::bundled_brain_python(&exe);
    let (text, code) = mcp_config_report(client, &exe, python.as_deref(), url);
    print_out(&text);
    code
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

/// The recipients question's window: the Drive consent's own
/// (`win::ui::ask_drive_consent`), which only a real click answers. The
/// Yes/No message box it replaces took a posted WM_COMMAND as an answer.
pub const RECIPIENTS_TITLE: &str = "Share your screen with these recipients?";
pub const RECIPIENTS_SHARE: &str = "Share";
pub const RECIPIENTS_CANCEL: &str = "Cancel";
/// The recipient no brain can name: whatever agent drives Freefall through
/// its MCP tools, and the model provider behind it.
pub const ANY_AGENT: &str = "and any AI agent that uses Freefall's MCP tools, with the model provider it uses";
/// How the core's question (`consent::Gate`) says the set changed since
/// the user last accepted; the window keeps that sentence.
const CHANGED: &str = "The recipients changed since you last accepted:";
const IS_NEW: &str = " is new.";
/// A recipient's name as shown: one line, at most this many characters.
const RECIPIENT_MAX: usize = 120;

/// The recipients question's text: the brain's hosted services
/// (`disclosure::recipients`), one per line, then any agent using the MCP
/// tools. `question` is the core's own (`consent::Gate`): what changed since
/// the user last accepted is kept from it.
pub fn recipients_body(recipients: &[String], question: &str) -> String {
    let mut lines =
        vec!["Freefall sends your screen, the text you type and the text of the app you use to:".to_string()];
    if recipients.is_empty() {
        lines.push("the brain on this computer, which names no hosted service".into());
    }
    lines.extend(recipients.iter().map(|r| plain_line(r, RECIPIENT_MAX)));
    lines.push(format!("{ANY_AGENT}."));
    let mut body = lines.join("\n");
    if let Some(changed) = changed_note(question) {
        body.push_str("\n\n");
        body.push_str(&plain_line(changed, 4 * RECIPIENT_MAX));
    }
    body.push_str("\n\nNothing is sent before you click Share. Cancel quits Freefall.");
    body
}

/// The core question's "The recipients changed ... is new." sentence.
fn changed_note(question: &str) -> Option<&str> {
    let start = question.find(CHANGED)?;
    let rest = &question[start..];
    rest.find(IS_NEW).map(|end| &rest[..end + IS_NEW.len()])
}

/// `text` on one line (line breaks and runs of spaces become one space),
/// without control characters, cut to `max` characters.
fn plain_line(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat: String = flat.chars().filter(|c| !c.is_control()).collect();
    if flat.chars().count() <= max {
        return flat;
    }
    let kept: String = flat.chars().take(max.saturating_sub(3)).collect();
    format!("{}...", kept.trim_end())
}

/// The status window's line about who receives the screen.
pub fn recipients_line(recipients: &[String]) -> String {
    if recipients.is_empty() {
        "Recipients: the agent using Freefall's MCP tools, with its model provider. The brain names no hosted \
         service."
            .into()
    } else {
        format!(
            "Recipients: the agent using Freefall's MCP tools, with its model provider, and the brain's hosted \
             services: {}.",
            recipients.join(", ")
        )
    }
}

/// The status line when the session denied a step without showing its
/// question: the agent held a mouse button (a drag).
pub const DRAG_DENIED: &str = "A step was denied: the agent held a mouse button down when it asked you, so \
     Freefall let go of the button first.";
/// The same when the keys the agent held could not be let go first.
pub const KEYS_DENIED: &str = "A step was denied: Freefall could not let go of the keys the agent held before \
     asking you.";
/// The same when the agent held a key other than Shift, Ctrl, Alt or Win:
/// let go for the question, it would have gone down again on Allow.
pub const HELD_KEY_DENIED: &str = "A step was denied: the agent held down a key that acts by itself, such as \
     Enter or Backspace, so allowing it would have pressed that key again.";
/// The status line when the user's Allow reached the session after the
/// question's time was up.
pub const LATE_ANSWER: &str = "Your Allow came after the time was up, so that step was denied.";

/// What the status line says when the session closes a question as
/// `reason` and the user would not know why otherwise: it never showed (a
/// drag, a held key that acts by itself, keys that could not be let go), or
/// their Allow came too late.
pub fn closed_notice(reason: &str) -> Option<&'static str> {
    match reason {
        reasons::MID_DRAG => Some(DRAG_DENIED),
        reasons::HELD_KEY => Some(HELD_KEY_DENIED),
        reasons::NOT_LET_GO => Some(KEYS_DENIED),
        reasons::TOO_LATE => Some(LATE_ANSWER),
        _ => None,
    }
}

/// How much sooner than the session a question's window gives up (s). The
/// window opens up to a turn of the session after the session started
/// counting (a frame may be captured first), and the user's answer takes up
/// to another turn to come back. So a click the window still takes reaches
/// the session in time.
pub const UI_MARGIN_S: f64 = 1.0;

/// The countdown a question's window runs: the session's, a minute at
/// most, less [`UI_MARGIN_S`]. None left is a no at once.
pub fn shown_countdown(countdown_s: f64) -> f64 {
    (countdown_s.min(CONFIRM_WAIT_MAX_S) - UI_MARGIN_S).max(0.0)
}

/// Why Drive stopped once the input hooks are lost: Esc twice can no
/// longer be seen, so it is not "Esc pressed twice".
pub const HOOKS_LOST: &str = "Freefall can no longer see Esc twice";
/// What the windows show once the hooks are lost for good (their thread
/// ended, or they could not be put back), and keep showing: Drive stays
/// stopped and Resume does nothing.
pub const HOOKS_LOST_FATAL: &str =
    "Freefall can no longer see Esc twice, so Drive stays stopped. Quit Freefall and start it again.";
/// Why Drive is still stopped once the app put the input hooks back.
pub const HOOKS_BACK: &str = "Freefall put its input hooks back";
/// The status line once the app put the input hooks back: Drive stays
/// stopped until the user's Resume, as after Esc twice.
pub const HOOKS_BACK_STATUS: &str = "Freefall put its input hooks back. Check that Esc twice works, then click Resume.";

/// A session event as the app logs and shows it: while the input hooks are
/// lost, a stop is theirs (the monitor reports the loss on every poll), and
/// once the app put them back, the stop says so.
pub fn shown_event(e: AppEvent, hooks_lost: bool) -> AppEvent {
    match e {
        AppEvent::Stopped { reason } if hooks_lost || reason == reasons::MONITOR_LOST => AppEvent::Stopped {
            reason: HOOKS_LOST.into(),
        },
        AppEvent::Stopped { reason } if reason == reasons::MONITOR_RESTORED => AppEvent::Stopped {
            reason: HOOKS_BACK.into(),
        },
        e => e,
    }
}

/// What the app passes on from the input monitor to the session. While
/// the input hooks are lost, the monitor reports the loss on every poll
/// (`win::monitor`, a `UserEventKind::MonitorLost`). That report always
/// goes on: the session stops on the first one and refuses Resume itself
/// until the app puts the hooks back, also when it was stopped already, and
/// once told it takes the next ones as no news, so the brain hears one
/// stop, not ten a second. Anything else the monitor still had is held
/// back once it is stopped. `stopped`: the session's last word was
/// Stopped, not Resumed.
pub fn passed_on(mut events: Vec<UserEvent>, hooks_lost: bool, stopped: bool) -> Vec<UserEvent> {
    if hooks_lost && stopped {
        events.retain(|e| e.kind == UserEventKind::MonitorLost);
    }
    events
}

/// What the app does about its input hooks at a poll of the monitor
/// ([`LossNotice::step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LossStep {
    /// They work: the monitor's events go on to the session.
    Pass,
    /// Lost: the session hears it and stops as on Esc twice (questions
    /// denied, keys let go).
    Report,
    /// Their heartbeat stopped and the session stopped on it: drop the
    /// monitor and start a new one, then tell the session they are back
    /// ([`LossNotice::restored`]), or give up ([`LossNotice::failed`]).
    Reinstall,
    /// Lost for good: Drive stays stopped, and the session keeps hearing
    /// the loss, until Freefall starts again. Why, the first time only: the
    /// windows hear it then.
    Fatal(Option<GiveUp>),
}

/// Why the app gave up on its input hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GiveUp {
    /// The hook thread's loop ended unasked.
    ThreadEnded,
    /// A new monitor could not start.
    CannotStart,
    /// Lost again after [`MAX_REINSTALLS`] reinstalls within
    /// [`REINSTALL_WINDOW_S`]: the PC is too busy to keep them.
    TooOften,
}

impl GiveUp {
    /// The log's line for it.
    pub fn line(self) -> String {
        match self {
            GiveUp::ThreadEnded => "input hooks lost: their thread ended, Drive stays stopped".into(),
            GiveUp::CannotStart => "input hooks lost: they could not be put back, Drive stays stopped".into(),
            GiveUp::TooOften => format!(
                "input hooks lost again after {MAX_REINSTALLS} reinstalls within {} minutes, Drive stays stopped",
                REINSTALL_WINDOW_S / 60.0
            ),
        }
    }
}

/// Tells the windows about lost input hooks, and decides when the app puts
/// them back: only after a heartbeat loss ([`Loss::Heartbeat`]: Windows
/// removed a hook on a busy PC, or a program swallowed the agent's last
/// presses), once the session heard the loss and stopped on it (questions
/// denied, keys let go), and [`MAX_REINSTALLS`] times within
/// [`REINSTALL_WINDOW_S`] at most. Back, the session still waits for the
/// user's Resume. When the hook thread ended, a new monitor could not
/// start, or they were put back that often already, Drive stays stopped
/// until Freefall starts again.
#[derive(Debug, Default)]
pub struct LossNotice {
    /// The session heard of the loss at hand.
    reported: bool,
    reinstalls: Reinstalls,
    gave_up: bool,
    /// Put back, and the user has not resumed since: the status line asks
    /// for Resume.
    asks_resume: bool,
}

impl LossNotice {
    /// The step at a poll. `loss`: why the hooks are lost, if they are
    /// (`win::monitor::loss`); `stopped`: the session's last word was
    /// Stopped; `now`: the monitor's clock (s).
    pub fn step(&mut self, loss: Option<Loss>, stopped: bool, now: f64) -> LossStep {
        if self.gave_up {
            return LossStep::Fatal(None);
        }
        match loss {
            None => {
                self.reported = false;
                LossStep::Pass
            }
            Some(Loss::Thread) => self.give_up(GiveUp::ThreadEnded),
            Some(Loss::Heartbeat) => {
                if !(self.reported && stopped) {
                    self.reported = true;
                    LossStep::Report
                } else if self.reinstalls.allow(now) {
                    LossStep::Reinstall
                } else {
                    self.give_up(GiveUp::TooOften)
                }
            }
        }
    }

    /// The new monitor has its hooks in place: the session hears they are
    /// back, and stays stopped until the user resumes.
    pub fn restored(&mut self) {
        self.reported = false;
        self.asks_resume = true;
    }

    /// The new monitor could not start: lost for good.
    pub fn failed(&mut self) -> LossStep {
        self.give_up(GiveUp::CannotStart)
    }

    /// True once, when the user resumed after the hooks were put back: the
    /// status line no longer asks for Resume.
    pub fn resumed(&mut self, stopped: bool) -> bool {
        let resumed = self.asks_resume && !stopped;
        if resumed {
            self.asks_resume = false;
        }
        resumed
    }

    fn give_up(&mut self, why: GiveUp) -> LossStep {
        let first = !std::mem::replace(&mut self.gave_up, true);
        LossStep::Fatal(first.then_some(why))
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
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    use freefall_client_core::transport::{WRITE_TIMEOUT, WsTransport};
    use freefall_client_core::{AppEvent, Client, ClientConfig};
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, WPARAM};
    use windows::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId, ReleaseMutex};
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, HWND_TOP, IsIconic, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SW_SHOWNOACTIVATE,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, WM_QUIT, WM_USER,
    };
    use windows::core::{PCWSTR, w};

    use super::{
        AppArgs, AppLog, LossNotice, RECIPIENTS_CANCEL, RECIPIENTS_SHARE, RECIPIENTS_TITLE, closed_notice, event_line,
        log_path, passed_on, recipients_body, recipients_line, redacted, shown_countdown, shown_event,
    };
    use crate::CLIENT_NAME;
    use crate::brain::{self, OwnedBrain};
    use crate::win;
    use crate::win::input::WinInput;
    use crate::win::monitor::{self, Monitor};
    use crate::win::ui::{self, PromptGuard, UiCommand, UiUpdate};

    /// The longest one turn of the session waits for the brain (ms): the
    /// user's input, the windows' commands and countdowns are seen at least
    /// this often.
    const POLL_MS: u64 = 100;
    /// How long the brain may take to answer `session.create`.
    const CONNECT_WAIT: Duration = Duration::from_secs(5);
    /// How long the app waits for a thread to end once the windows are gone:
    /// longer than a write to a brain that stopped reading can block
    /// (`WRITE_TIMEOUT`), so the session thread still lets go of what the
    /// agent holds before the app exits.
    const JOIN_WAIT: Duration = WRITE_TIMEOUT.saturating_add(Duration::from_secs(3));

    const CONNECTING: &str = "Connecting to Freefall's brain.";
    const READY: &str = "Ready: the agent using Freefall's MCP tools can see your main screen and use the mouse \
         and keyboard.";
    const TOOK_OVER: &str = "You took over";
    const INTERNAL_ERROR: &str = "Freefall's session stopped on an internal error. When and where are in app.log, \
         in the .freefall folder of your user folder.";
    /// One app per user session (BR-2): a second start finds this name taken.
    const INSTANCE_NAME: &str = "Local\\Freefall-app";
    /// What a second start brings back on screen, as `win::ui` registers
    /// them: the status window, else the consent window (it shows before
    /// the status window exists, and asks the recipients question).
    const RUNNING_WINDOWS: [PCWSTR; 2] = [w!("FreefallStatus"), w!("FreefallConsent")];

    /// The app: its brain, the Drive consent, then the windows until the
    /// user quits. Returns the exit code.
    pub fn run(a: &AppArgs) -> i32 {
        // One app per user session (BR-2). A second start shows the running
        // one's window and ends, before it touches the log or the brain port:
        // its error about the port could not be followed.
        let instance = SingleInstance::take(INSTANCE_NAME);
        if matches!(instance, Ok(None)) {
            show_running_app();
            return 0;
        }
        let log = AppLog::open(log_path().as_deref());
        log.line(&format!(
            "start: freefall-app {} ({CLIENT_NAME}), pid {}, brain {}, a frame every {} ms{}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            a.brain,
            a.frame_ms,
            a.seconds.map(|s| format!(", quits after {s} s")).unwrap_or_default()
        ));
        if let Err(e) = &instance {
            // The brain port check below still keeps a second brain out.
            log.line(&format!("no single-instance check: {e}"));
        }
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
        // Nothing is posted while the question shows (it holds one too).
        let allowed = asking(|| ui::ask_drive_consent(&ui::default_consent_text()));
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
        drop(instance);
        code
    }

    /// Held while the app runs: a second `freefall-app` finds the name
    /// taken and shows this one's window instead of starting (BR-2).
    struct SingleInstance(HANDLE);

    impl SingleInstance {
        /// Some while no other app holds `name` in this user session, None
        /// when one does; an error when Windows cannot tell.
        fn take(name: &str) -> Result<Option<SingleInstance>, String> {
            let name = wide(name);
            // SAFETY: a named mutex in this session's namespace; the handle
            // is closed here or when the instance is dropped.
            unsafe {
                let handle =
                    CreateMutexW(None, true, PCWSTR(name.as_ptr())).map_err(|e| format!("named mutex: {e}"))?;
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(handle);
                    return Ok(None);
                }
                Ok(Some(SingleInstance(handle)))
            }
        }
    }

    impl Drop for SingleInstance {
        fn drop(&mut self) {
            // SAFETY: our own mutex, taken on this thread when it was made.
            unsafe {
                let _ = ReleaseMutex(self.0);
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// A second start: the running app's status window (or its consent
    /// window while it asks) comes back above the other windows, restored if
    /// minimized, without taking the keyboard focus from the window the
    /// agent may be typing in (a Freefall window in front refuses its keys).
    fn show_running_app() {
        for class in RUNNING_WINDOWS {
            // SAFETY: a lookup, then a restore and a raise of that top-level
            // window; nothing is activated.
            unsafe {
                let Ok(hwnd) = FindWindowW(class, PCWSTR::null()) else {
                    continue;
                };
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                let raise = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
                let _ = SetWindowPos(hwnd, Some(HWND_TOP), 0, 0, 0, 0, raise);
            }
            return;
        }
    }

    /// `ask` with the input blocked (`INPUT_BLOCKED`) from before its window
    /// can show until it returns: the agent's input can never answer it.
    fn asking<T>(ask: impl FnOnce() -> T) -> T {
        let _asking = PromptGuard::open();
        ask()
    }

    /// Drive until the windows close: the session on a thread of its own,
    /// the user's commands passed on by another, the windows on this one.
    fn drive(a: &AppArgs, token: String, log: &AppLog) -> i32 {
        let (updates_tx, updates_rx) = channel::<UiUpdate>();
        let (ui_tx, ui_rx) = channel::<UiCommand>();
        let (app_tx, app_rx) = channel::<AppCommand>();
        let holds = Arc::new(Holds::default());
        let commands = match spawn_commands(ui_rx, app_tx.clone(), holds.clone(), log.clone(), monitor::hooks_lost) {
            Ok(thread) => thread,
            Err(e) => return cannot_start(log, &format!("Freefall cannot start its command thread: {e}")),
        };
        let setup = Setup {
            url: a.brain.clone(),
            token,
            frame_ms: a.frame_ms,
        };
        let ending = Arc::new(AtomicBool::new(false));
        let session_thread = Arc::new(AtomicU32::new(0));
        let links = Links {
            commands: app_rx,
            updates: updates_tx,
            holds: holds.clone(),
            ending: ending.clone(),
            thread: session_thread.clone(),
            log: log.clone(),
        };
        let session = match spawn_session(setup, links) {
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
        // A recipients question the session thread shows, or is about to,
        // is a Cancel: the app is ending.
        ending.store(true, Ordering::SeqCst);
        end_question(session_thread.load(Ordering::SeqCst));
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

    /// How the session thread talks to the rest of the app.
    struct Links {
        /// The user's commands, from the commands thread.
        commands: Receiver<AppCommand>,
        /// What the windows show; the thread's end closes them.
        updates: Sender<UiUpdate>,
        holds: Arc<Holds>,
        /// Set once the windows are gone: nothing more is asked.
        ending: Arc<AtomicBool>,
        /// The session thread's id while its recipients question may show,
        /// for a WM_QUIT that ends it (0 before and after).
        thread: Arc<AtomicU32>,
        log: AppLog,
    }

    /// The session thread. The client and its backends are built there (they
    /// are not Send) and serve until the app quits; when Freefall cannot go
    /// on, the windows hear it as Fatal. Even a panic lets go of what the
    /// agent holds. The thread's end closes the updates channel, and with it
    /// the windows.
    fn spawn_session(setup: Setup, links: Links) -> std::io::Result<JoinHandle<()>> {
        std::thread::Builder::new().name("session".into()).spawn(move || {
            // This thread's message queue, made now: a WM_QUIT posted at the
            // app's end waits there for the recipients question's window.
            let mut msg = MSG::default();
            // SAFETY: a peek that removes nothing, and a plain read of this
            // thread's id.
            unsafe {
                let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
                links.thread.store(GetCurrentThreadId(), Ordering::SeqCst);
            }
            let (updates, holds, log) = (&links.updates, &links.holds, &links.log);
            let input = SharedInput::default();
            let ran = catch_unwind(AssertUnwindSafe(|| session(&setup, &input, &links)));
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
    fn session(setup: &Setup, input: &SharedInput, links: &Links) -> Result<(), String> {
        let (holds, log) = (&links.holds, &links.log);
        let show = |update: UiUpdate| {
            let _ = links.updates.send(update);
        };
        show(UiUpdate::Status(CONNECTING.into()));
        let (mut client, created) = connect(setup, input).map_err(|e| format!("Freefall cannot start Drive: {e}"))?;
        log.line(&format!("session {} with {}", created.session, created.brain));
        // A brain on another machine would receive the screen itself.
        let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
        recipients.extend(disclosure::brain_recipient(&setup.url));
        show(UiUpdate::Recipients(recipients_line(&recipients)));
        // Before the first frame, once per set of recipients, as the one-shot
        // client asks (~/.freefall/client-consent.json), in the Drive
        // consent's window: only a real click answers it.
        let shared = Rc::new(Cell::new(false));
        let (said_yes, names, ending) = (shared.clone(), recipients.clone(), links.ending.clone());
        let ask = Box::new(move |question: &str| {
            // The windows are gone: nobody is there to answer.
            if ending.load(Ordering::SeqCst) {
                return Some("no".to_string());
            }
            let yes = ask_recipients(&recipients_text(&names, question));
            said_yes.set(yes);
            Some(if yes { "yes" } else { "no" }.to_string())
        });
        let mut said = Vec::new();
        let accepted = Gate::new(consent::default_path(), false, ask).check(&recipients, &mut |line| said.push(line));
        // Nothing more to end with a WM_QUIT: the question is over.
        links.thread.store(0, Ordering::SeqCst);
        for line in said {
            log.line(&line);
        }
        if let Err(e) = accepted {
            if shared.get() {
                // A yes that could not be kept: nothing is sent all the same.
                return Err(format!("Freefall could not keep your answer, so nothing was sent: {e}"));
            }
            log.line("recipients: not accepted, quitting");
            return Ok(());
        }
        // Esc twice, and the user's own input taking over, from here on.
        let watch = Monitor::start().map_err(|e| format!("Freefall cannot watch for Esc twice: {e}"))?;
        let mut watch = Some(watch);
        let (lost_updates, lost_log) = (links.updates.clone(), log.clone());
        let mut notice = LossNotice::default();
        // The session's stop as its events tell it (Stopped, Resumed).
        let stopped = Rc::new(Cell::new(false));
        let seen_stopped = stopped.clone();
        client.set_user_monitor(Box::new(move || {
            use super::LossStep;
            let (t, is_stopped) = (monitor::clock(), seen_stopped.get());
            let show = |update: UiUpdate| {
                let _ = lost_updates.send(update);
            };
            // Lost for good: the windows say why once.
            let give_up = |step: LossStep| {
                if let LossStep::Fatal(Some(why)) = step {
                    lost_log.line(&why.line());
                    show(UiUpdate::Fatal(super::HOOKS_LOST_FATAL.into()));
                }
            };
            match notice.step(monitor::loss(), is_stopped, t) {
                LossStep::Pass => {
                    if notice.resumed(is_stopped) {
                        show(UiUpdate::Status(READY.into()));
                    }
                    passed_on(drained(watch.as_ref(), t), false, is_stopped)
                }
                // The monitor reports the loss on every poll while it lasts;
                // the session's stop is logged as its event.
                LossStep::Report => passed_on(drained(watch.as_ref(), t), true, is_stopped),
                LossStep::Reinstall => {
                    // The old monitor goes first, one per process: its own
                    // thread takes its hooks off, and the new monitor's
                    // thread puts new ones in.
                    drop(watch.take());
                    match Monitor::start() {
                        Ok(fresh) => {
                            watch = Some(fresh);
                            notice.restored();
                            lost_log.line(
                                "input hooks put back after the agent's presses stopped coming back through them: \
                                 Drive stays stopped until the user resumes",
                            );
                            show(UiUpdate::Status(super::HOOKS_BACK_STATUS.into()));
                            // Only this path tells the session; it stays stopped.
                            vec![super::UserEvent::monitor_restored(t)]
                        }
                        Err(e) => {
                            lost_log.line(&format!("input hooks not put back: {e}"));
                            give_up(notice.failed());
                            crate::hooks::hooks_lost(t).to_vec()
                        }
                    }
                }
                step @ LossStep::Fatal(_) => {
                    give_up(step);
                    passed_on(drained(watch.as_ref(), t), true, is_stopped)
                }
            }
        }));
        show(UiUpdate::Status(READY.into()));
        log.line("serving");
        let cadence = Cadence {
            poll_ms: POLL_MS,
            frame_every_ms: setup.frame_ms,
        };
        let mut on_event = |e: AppEvent| {
            let e = shown_event(e, monitor::hooks_lost());
            log.line(&event_line(&e));
            match &e {
                AppEvent::Stopped { .. } => stopped.set(true),
                AppEvent::Resumed => stopped.set(false),
                // Up before its window can show: nothing is posted while the
                // user reads it. The session already let go of what the agent
                // held.
                AppEvent::Confirm(p) => holds.hold(&p.confirm_id),
                AppEvent::ConfirmClosed { confirm_id, reason, .. } => {
                    holds.release(confirm_id);
                    // A question that never showed, or an Allow too late: the
                    // user hears why the step was denied.
                    if let Some(notice) = closed_notice(reason) {
                        show(UiUpdate::Status(notice.into()));
                    }
                }
                _ => {}
            }
            show(ui_update(e));
        };
        match serve(&mut client, &links.commands, &mut on_event, &cadence) {
            Ok(AppExit::Quit) => {
                log.line("session: the app quit");
                Ok(())
            }
            Ok(AppExit::BrainClosed(why)) => Err(format!("The brain closed the session: {why}")),
            Err(e) => Err(format!("Freefall's session failed: {e}")),
        }
    }

    /// What the input monitor saw since the last poll, with the loss while
    /// the hooks are lost; only the loss once no monitor runs (a new one
    /// could not start).
    fn drained(watch: Option<&Monitor>, t: f64) -> Vec<super::UserEvent> {
        match watch {
            Some(watch) => watch.drain(),
            None => crate::hooks::hooks_lost(t).to_vec(),
        }
    }

    /// The client, connected: full screen on display 1, as the one-shot
    /// client's full-screen run, in Drive with the user's consent and the
    /// app's confirmations, the brain proving the app's token.
    fn connect(setup: &Setup, input: &SharedInput) -> Result<(Client<WsTransport>, SessionCreated), String> {
        // COM on this thread, for capture and UI Automation.
        win::init()?;
        let mut backends = win::backends(None, false)?;
        // Shared, so the app can still let go once the client is gone (a panic).
        backends.input = Box::new(input.clone());
        let mut cfg = ClientConfig::new(CLIENT_NAME);
        cfg.mode = Mode::Drive;
        // The user allowed Drive in the consent window.
        cfg.drive_consent = true;
        cfg.confirm_ui = true;
        cfg.owner_token = Some(setup.token.clone());
        connect_app(&setup.url, cfg, backends, CONNECT_WAIT)
    }

    /// The recipients question's window: the brain's hosted services one per
    /// line, any agent using the MCP tools, Share or Cancel.
    fn recipients_text(recipients: &[String], question: &str) -> ui::ConsentText {
        ui::ConsentText {
            title: RECIPIENTS_TITLE.into(),
            body: recipients_body(recipients, question),
            allow: RECIPIENTS_SHARE.into(),
            cancel: RECIPIENTS_CANCEL.into(),
        }
    }

    /// The recipients question in the Drive consent's own window: only a
    /// real click answers it (a posted WM_COMMAND IDYES answered the message
    /// box it replaces), and closing it is Cancel. Nothing is posted while
    /// it shows. True for Share.
    fn ask_recipients(text: &ui::ConsentText) -> bool {
        asking(|| ui::ask_drive_consent(text))
    }

    /// Ends a recipients question the session thread shows, or is about to
    /// show, as a Cancel: its window takes WM_QUIT as one. `thread` is 0
    /// when no question can show any more (or yet).
    fn end_question(thread: u32) {
        if thread != 0 {
            // SAFETY: a plain post to the session thread's queue.
            unsafe {
                let _ = PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// What the windows show for a session event. A question's window gives
    /// up a little before the session ([`shown_countdown`]), so a click it
    /// takes is never too late.
    fn ui_update(e: AppEvent) -> UiUpdate {
        match e {
            AppEvent::Label(label) => UiUpdate::Label(label),
            AppEvent::Say(text) | AppEvent::Error(text) => UiUpdate::Status(text),
            AppEvent::Confirm(p) => UiUpdate::Confirm {
                confirm_id: p.confirm_id,
                summary: p.summary,
                countdown_s: shown_countdown(p.countdown_s),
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
    /// window that is already closed. While `hooks_lost` says the input
    /// hooks are gone, Resume never reaches the session: Esc twice could no
    /// longer stop it (`monitor::hooks_lost`).
    fn spawn_commands(
        from_windows: Receiver<UiCommand>,
        to_session: Sender<AppCommand>,
        holds: Arc<Holds>,
        log: AppLog,
        hooks_lost: fn() -> bool,
    ) -> std::io::Result<JoinHandle<()>> {
        std::thread::Builder::new().name("commands".into()).spawn(move || {
            for command in from_windows {
                log.line(&command_line(&command));
                if let UiCommand::Confirm { confirm_id, .. } = &command {
                    holds.release(confirm_id);
                }
                if command == UiCommand::Resume && hooks_lost() {
                    log.line("resume refused: the input hooks are lost");
                    continue;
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
    /// through it, and the app lets go through it once the session ended,
    /// even after a panic. Both run on that one thread, so it is never
    /// borrowed twice; if it were, the second call would fail rather than
    /// panic.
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
        fn the_app_waits_for_the_session_longer_than_a_write_can_block() {
            // A brain that stops reading blocks a write for WRITE_TIMEOUT at
            // most. The session then ends and lets go of what the agent
            // holds, and the app must still be waiting for it.
            let margin = JOIN_WAIT.checked_sub(WRITE_TIMEOUT).unwrap_or_default();
            assert!(
                margin >= Duration::from_secs(3),
                "JOIN_WAIT {JOIN_WAIT:?}, WRITE_TIMEOUT {WRITE_TIMEOUT:?}"
            );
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
                    countdown_s: 4.0
                }
            );
        }

        #[test]
        fn a_question_waits_a_minute_at_most_in_the_windows() {
            use freefall_client_core::session::CONFIRM_WAIT_MAX_S;
            for countdown_s in [61.0, 120.0, f64::INFINITY, f64::NAN] {
                let UiUpdate::Confirm { countdown_s: shown, .. } = ui_update(confirm(countdown_s)) else {
                    panic!("a confirmation stays a confirmation");
                };
                assert!(
                    (shown - (CONFIRM_WAIT_MAX_S - super::super::UI_MARGIN_S)).abs() < 1e-9,
                    "{countdown_s} s shown as {shown} s"
                );
            }
        }

        #[test]
        fn the_status_line_shows_every_text_the_app_gives_it_whole() {
            // rr-win32-status-capture-warning-clipped: measured with the
            // window's own font at 100% to 200%, each fits the status line,
            // and the capture note has a line of its own.
            use super::super::{DRAG_DENIED, HOOKS_LOST_FATAL, KEYS_DENIED, LATE_ANSWER};
            for text in [
                CONNECTING,
                READY,
                TOOK_OVER,
                DRAG_DENIED,
                KEYS_DENIED,
                LATE_ANSWER,
                super::super::HELD_KEY_DENIED,
                INTERNAL_ERROR,
                HOOKS_LOST_FATAL,
            ] {
                assert!(ui::status_fits(text), "{text}");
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
            let thread = spawn_commands(from_windows, to_session, holds.clone(), AppLog::default(), || false).unwrap();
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

        #[test]
        fn a_resume_never_reaches_the_session_while_the_hooks_are_lost() {
            // claude-safety-resume-after-lost-hooks: Esc twice can no longer
            // be seen, so the user's Resume must not lift the stop.
            let (to_commands, from_windows) = channel();
            let (to_session, from_commands) = channel();
            let holds = Arc::new(Holds::default());
            let thread = spawn_commands(from_windows, to_session, holds, AppLog::default(), || true).unwrap();
            to_commands.send(UiCommand::Resume).unwrap();
            to_commands.send(UiCommand::Stop).unwrap();
            let heard = from_commands.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(heard, AppCommand::Stop, "Resume was dropped, Stop went on");
            drop(to_commands);
            assert!(join_within(thread, Duration::from_secs(5)));
            assert!(from_commands.try_recv().is_err(), "nothing else reached the session");
        }

        #[test]
        fn a_resume_reaches_the_session_once_the_hooks_are_back() {
            // rr2-heartbeat-latch-permanent: the commands thread asks at each
            // Resume, so the user's click goes on once the app put the
            // hooks back (the session itself still refuses it until it
            // heard they are back).
            static LOST: AtomicBool = AtomicBool::new(true);
            let (to_commands, from_windows) = channel();
            let (to_session, from_commands) = channel();
            let holds = Arc::new(Holds::default());
            let lost = || LOST.load(Ordering::SeqCst);
            let thread = spawn_commands(from_windows, to_session, holds, AppLog::default(), lost).unwrap();
            let wait = Duration::from_secs(5);
            to_commands.send(UiCommand::Resume).unwrap();
            to_commands.send(UiCommand::Stop).unwrap();
            assert_eq!(
                from_commands.recv_timeout(wait).unwrap(),
                AppCommand::Stop,
                "lost: dropped"
            );
            LOST.store(false, Ordering::SeqCst);
            to_commands.send(UiCommand::Resume).unwrap();
            assert_eq!(from_commands.recv_timeout(wait).unwrap(), AppCommand::Resume, "back");
            drop(to_commands);
            assert!(join_within(thread, wait));
        }

        #[test]
        fn the_status_window_shows_the_hooks_back_line_whole() {
            // rr2-heartbeat-latch-permanent: the status line after a
            // reinstall, and the stop's reason on the pill.
            use super::super::{HOOKS_BACK, HOOKS_BACK_STATUS};
            assert!(ui::status_fits(HOOKS_BACK_STATUS), "{HOOKS_BACK_STATUS}");
            assert_eq!(
                ui::pill_text(HOOKS_BACK, true),
                "Freefall Drive stopped - Freefall put its input hooks back"
            );
        }

        #[test]
        fn the_recipients_question_blocks_input_while_it_is_open() {
            // claude-safety-forged-wm-command-answers-for-the-user: the
            // question is the consent window now, and nothing is posted
            // while it is open.
            let _turn = SWITCH_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            let blocked = || INPUT_BLOCKED.load(Ordering::SeqCst);
            assert!(!blocked());
            assert!(asking(blocked), "up while the question is open");
            assert!(!blocked(), "down once it is answered");
            let text = recipients_text(&["Anthropic".to_string()], "");
            assert_eq!(
                (text.title.as_str(), text.allow.as_str(), text.cancel.as_str()),
                ("Share your screen with these recipients?", "Share", "Cancel")
            );
            assert!(text.body.contains("\nAnthropic\n"), "{}", text.body);
        }

        #[test]
        fn one_app_runs_per_user_session() {
            // BR-2: the first start holds the name, a second finds it taken,
            // and once the first is gone the name is free again.
            let name = format!("Local\\Freefall-app-test-{}", std::process::id());
            let first = SingleInstance::take(&name).unwrap();
            assert!(first.is_some(), "the first start runs");
            assert!(
                SingleInstance::take(&name).unwrap().is_none(),
                "a second start finds it"
            );
            drop(first);
            assert!(SingleInstance::take(&name).unwrap().is_some(), "free again");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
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
            mcp_config: None,
        };
        assert_eq!(parse_args(&[]).unwrap(), plain);
        assert!(parse_args(&args(&["--check"])).unwrap().check);
        for (name, client) in [
            ("claude", McpClient::Claude),
            ("codex", McpClient::Codex),
            ("json", McpClient::Json),
            ("JSON", McpClient::Json),
        ] {
            let a = parse_args(&args(&["--mcp-config", name])).unwrap();
            assert_eq!(a.mcp_config, Some(client), "{name}");
        }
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
        assert_eq!(
            USAGE.lines().collect::<Vec<_>>(),
            [
                "usage: freefall-app [--brain URL] [--frame-ms N] [--seconds N]",
                "       freefall-app --check [--brain URL]",
                "       freefall-app --mcp-config claude|codex|json [--brain URL]",
            ]
        );
        assert_eq!(err(&["--mcp-config"]), "--mcp-config needs a value");
        assert_eq!(
            err(&["--mcp-config", "vscode"]),
            "--mcp-config is claude, codex or json, not vscode"
        );
        assert!(err(&["--check", "--mcp-config", "json"]).starts_with("--check and --mcp-config go one at a time"));
    }

    /// A bundled brain's Python in a folder with spaces, as under
    /// `C:\Program Files` or a user name with a space.
    const PYTHON: &str = "C:\\Program Files\\Free fall\\brain\\python\\python.exe";

    #[test]
    fn the_json_entry_serves_bionic_cursor_claude_desktop_and_other_clients() {
        let json = mcp_config(McpClient::Json, Path::new(PYTHON), MCP_DEFAULT_PORT);
        assert_eq!(
            json,
            "{\n  \"mcpServers\": {\n    \"freefall\": {\n      \
             \"command\": \"C:\\\\Program Files\\\\Free fall\\\\brain\\\\python\\\\python.exe\",\n      \
             \"args\": [\"-I\", \"-B\", \"-m\", \"freefall.cli\", \"mcp\"]\n    }\n  }\n}\n"
        );
        // The app's brain on another port: the MCP server is told where.
        let moved = mcp_config(McpClient::Json, Path::new(PYTHON), 9100);
        assert!(
            moved.contains(",\n      \"env\": { \"FREEFALL_PORT\": \"9100\" }\n"),
            "{moved}"
        );
    }

    #[test]
    fn the_codex_entry_is_a_toml_table_with_time_for_a_confirmation() {
        let toml = mcp_config(McpClient::Codex, Path::new(PYTHON), MCP_DEFAULT_PORT);
        let table: Vec<&str> = toml.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            table,
            [
                "[mcp_servers.freefall]",
                "command = \"C:\\\\Program Files\\\\Free fall\\\\brain\\\\python\\\\python.exe\"",
                "args = [\"-I\", \"-B\", \"-m\", \"freefall.cli\", \"mcp\"]",
                "tool_timeout_sec = 600",
            ]
        );
        assert!(toml.starts_with("# Freefall's MCP server for Codex: add this to ~/.codex/config.toml\n"));
        // rr-win32-codex-tool-timeout-per-call: 60 s for each line that asks,
        // not per call, so a batch with a few questions takes minutes.
        assert!(toml.contains("up to 60 s for\n# each line that asks you"), "{toml}");
        assert!(toml.contains("plus up to 30 s per command"), "{toml}");
        assert!(toml.contains("tool_timeout_sec is 600."), "{toml}");
        let questions = 5;
        let commands = 8;
        assert!(
            u32::try_from(60 * questions + 30 * commands).unwrap() <= MCP_TOOL_TIMEOUT_S,
            "five questions read for a minute each, in an eight-line batch"
        );
        let moved = mcp_config(McpClient::Codex, Path::new(PYTHON), 9100);
        assert!(moved.contains("\nenv = { FREEFALL_PORT = \"9100\" }\n"), "{moved}");
    }

    #[test]
    fn a_question_closed_unseen_or_answered_late_says_why_on_the_status_line() {
        // rr-win32-mid-drag-denial-silent and CC-9: the session closes these
        // without the user's answer; the status line says why nothing ran.
        assert_eq!(closed_notice(reasons::MID_DRAG), Some(DRAG_DENIED));
        assert_eq!(closed_notice(reasons::HELD_KEY), Some(HELD_KEY_DENIED));
        assert_eq!(closed_notice(reasons::NOT_LET_GO), Some(KEYS_DENIED));
        assert_eq!(closed_notice(reasons::TOO_LATE), Some(LATE_ANSWER));
        for quiet in [
            reasons::APPROVED,
            reasons::DECLINED,
            reasons::TIMED_OUT,
            reasons::TOOK_OVER,
            reasons::ESC_TWICE,
            reasons::CLOSED,
        ] {
            assert_eq!(closed_notice(quiet), None, "{quiet}");
        }
        let line = event_line(&AppEvent::ConfirmClosed {
            confirm_id: "c3".into(),
            approved: false,
            reason: reasons::MID_DRAG.into(),
        });
        assert_eq!(
            line,
            "event: confirmation c3 closed, denied (the agent held a mouse button when it asked)"
        );
    }

    #[test]
    fn a_questions_window_gives_up_before_the_session_does() {
        // CC-9: the window opens up to a session turn late and the answer
        // takes up to another to come back; the window's own deadline comes
        // early enough for both.
        assert_eq!(shown_countdown(59.0), 58.0);
        assert_eq!(shown_countdown(10.0), 9.0);
        assert_eq!(shown_countdown(0.5), 0.0, "no time to answer: a no at once");
        assert_eq!(shown_countdown(-3.0), 0.0);
        assert_eq!(shown_countdown(3600.0), CONFIRM_WAIT_MAX_S - UI_MARGIN_S);
        const { assert!(UI_MARGIN_S >= 0.5) };
    }

    #[test]
    fn the_claude_entry_is_a_command_and_the_claude_json_entry() {
        let claude = mcp_config(McpClient::Claude, Path::new(PYTHON), MCP_DEFAULT_PORT);
        let lines: Vec<&str> = claude.lines().collect();
        // Command Prompt keeps the backslashes; the quotes hold the spaces.
        let add = "freefall -- \"C:\\Program Files\\Free fall\\brain\\python\\python.exe\" -I -B -m freefall.cli mcp";
        assert!(lines.contains(&format!("claude mcp add {add}").as_str()), "{claude}");
        assert!(
            lines.contains(&format!("claude mcp add --scope user {add}").as_str()),
            "{claude}"
        );
        // The JSON entry, as Claude Code writes it, with JSON's own escaping.
        let json = &claude[claude.find('{').unwrap()..];
        assert_eq!(
            json,
            "{\n  \"mcpServers\": {\n    \"freefall\": {\n      \"type\": \"stdio\",\n      \
             \"command\": \"C:\\\\Program Files\\\\Free fall\\\\brain\\\\python\\\\python.exe\",\n      \
             \"args\": [\"-I\", \"-B\", \"-m\", \"freefall.cli\", \"mcp\"]\n    }\n  }\n}\n"
        );
        assert!(claude.contains("~/.claude.json"), "{claude}");
        let moved = mcp_config(McpClient::Claude, Path::new(PYTHON), 9100);
        assert!(
            moved.contains("claude mcp add --env FREEFALL_PORT=9100 freefall -- \""),
            "{moved}"
        );
    }

    #[test]
    fn no_entry_names_one_provider_as_the_only_agent() {
        // Any MCP client, any model: the entries only differ in format.
        for client in [McpClient::Json, McpClient::Codex] {
            let text = mcp_config(client, Path::new(PYTHON), MCP_DEFAULT_PORT);
            assert!(!text.to_ascii_lowercase().contains("claude"), "{text}");
        }
    }

    #[test]
    fn mcp_config_needs_the_bundled_brain_and_a_local_brain_url() {
        let exe = Path::new("C:/Freefall/bin/freefall-app.exe");
        let (text, code) = mcp_config_report(McpClient::Json, exe, Some(Path::new(PYTHON)), DEFAULT_BRAIN_URL);
        assert_eq!(
            (code, text.as_str()),
            (0, mcp_config(McpClient::Json, Path::new(PYTHON), 8765).as_str())
        );
        let (text, code) = mcp_config_report(McpClient::Codex, exe, None, DEFAULT_BRAIN_URL);
        assert_eq!(code, 1);
        assert!(text.starts_with("No bundled brain next to this app (no "), "{text}");
        assert!(text.contains("python.exe"), "{text}");
        let (text, code) = mcp_config_report(
            McpClient::Json,
            exe,
            Some(Path::new(PYTHON)),
            "ws://example.com:8765/v1",
        );
        assert_eq!(code, 2, "{text}");
        assert!(
            text.starts_with("freefall-app --mcp-config: --brain ws://example.com:8765/v1: "),
            "{text}"
        );
        let (text, _) = mcp_config_report(
            McpClient::Json,
            exe,
            Some(Path::new(PYTHON)),
            "ws://127.0.0.1:9100/v1/session",
        );
        assert!(text.contains("\"FREEFALL_PORT\": \"9100\""), "{text}");
        // The MCP server's default port is the app's.
        assert_eq!(
            transport::loopback_addr(DEFAULT_BRAIN_URL).unwrap().port(),
            MCP_DEFAULT_PORT
        );
    }

    #[test]
    fn json_and_toml_strings_escape_quotes_backslashes_and_control_characters() {
        assert_eq!(quoted("C:\\a b\\c"), "\"C:\\\\a b\\\\c\"");
        assert_eq!(quoted("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quoted("a\nb\tc\u{7f}"), "\"a\\u000Ab\\u0009c\\u007F\"");
        assert_eq!(quoted("é"), "\"é\"");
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
        assert!(
            taken.contains("starting the app again shows its status window"),
            "{taken}"
        );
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
    fn the_recipients_question_lists_each_recipient_and_any_agent() {
        // The core's question, asked twice: first ever, then with a new
        // recipient (the window keeps what changed).
        let dir = std::env::temp_dir().join(format!("freefall-app-recipients-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let asked = Rc::new(RefCell::new(Vec::<String>::new()));
        let seen = asked.clone();
        let ask = Box::new(move |question: &str| {
            seen.borrow_mut().push(question.to_string());
            Some("yes".to_string())
        });
        let mut gate = consent::Gate::new(Some(dir.join(consent::FILE)), false, ask);
        gate.check(&["Anthropic".to_string()], &mut |_| {}).unwrap();
        let both = ["Anthropic".to_string(), "OpenAI".to_string()];
        gate.check(&both, &mut |_| {}).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let first = recipients_body(&["Anthropic".to_string()], &asked.borrow()[0]);
        assert_eq!(
            first,
            "Freefall sends your screen, the text you type and the text of the app you use to:\n\
             Anthropic\n\
             and any AI agent that uses Freefall's MCP tools, with the model provider it uses.\n\n\
             Nothing is sent before you click Share. Cancel quits Freefall."
        );
        let second = recipients_body(&both, &asked.borrow()[1]);
        assert!(second.contains(":\nAnthropic\nOpenAI\nand any AI agent"), "{second}");
        assert!(
            second.contains("\n\nThe recipients changed since you last accepted: OpenAI is new.\n\n"),
            "{second}"
        );
        assert!(!second.contains("Enter"), "no terminal prompt: {second}");
        // Nothing hosted: the brain stays here, and any agent is still named.
        let local = recipients_body(&[], "");
        assert!(
            local.contains(":\nthe brain on this computer, which names no hosted service\nand any AI agent"),
            "{local}"
        );
        // A name is one line, so it cannot push the rest out of sight.
        let odd = recipients_body(&["Odd\n\n\nName".to_string(), "x".repeat(300)], "");
        assert!(odd.contains("\nOdd Name\n"), "{odd}");
        assert!(odd.contains(&format!("\n{}...\n", "x".repeat(117))), "{odd}");
    }

    #[test]
    fn the_status_window_names_the_recipients() {
        let none = recipients_line(&[]);
        assert!(none.starts_with("Recipients: the agent using Freefall's MCP tools, with its model provider."));
        assert!(none.ends_with("The brain names no hosted service."), "{none}");
        let named = recipients_line(&["Anthropic".to_string(), "OpenAI".to_string()]);
        assert!(
            named.ends_with("and the brain's hosted services: Anthropic, OpenAI."),
            "{named}"
        );
    }

    /// A Drive session on the core's fake backends, and its brain's end.
    fn fake_drive_session() -> (
        freefall_client_core::Client<transport::MemTransport>,
        transport::MemTransport,
    ) {
        use freefall_client_core::transport::Transport;
        let (client_end, mut brain) = transport::mem_pair();
        let (backends, _) = freefall_client_core::fakes::backends(None);
        let mut cfg = freefall_client_core::ClientConfig::new("freefall-test/0.1");
        cfg.mode = freefall_client_core::protocol::Mode::Drive;
        cfg.drive_consent = true;
        let created = concat!(
            r#"{"type":"session.created","id":"evt_b","session":"s_1","ts":1.0,"#,
            r#""data":{"session":"s_1","brain":"freefall/0.2"}}"#
        );
        brain.send_text(created.into()).unwrap();
        let mut c = freefall_client_core::Client::new(cfg, client_end, backends);
        c.start(Duration::from_secs(1)).unwrap();
        (c, brain)
    }

    /// How many `kind` messages the brain got since the last call.
    fn heard(brain: &mut transport::MemTransport, kind: &str) -> usize {
        use freefall_client_core::transport::{Incoming, Transport};
        let wanted = format!("\"type\":\"{kind}\"");
        let mut n = 0;
        loop {
            match brain.recv(Duration::from_millis(1)).unwrap() {
                Some(Incoming::Text(t)) if t.contains(&wanted) => n += 1,
                Some(Incoming::Closed) | None => return n,
                Some(_) => {}
            }
        }
    }

    #[test]
    fn lost_hooks_stop_the_session_for_good_and_the_brain_hears_it_once() {
        use freefall_client_core::safety::Decision;
        use freefall_client_core::session::reasons;
        // The app's wiring (`drive::session`): what the monitor reports goes
        // through `passed_on`, with the session's stop as its events tell it.
        // These hooks are lost from the first poll on.
        let (mut c, mut brain) = fake_drive_session();
        let stopped = Rc::new(Cell::new(false));
        let seen = stopped.clone();
        c.set_user_monitor(Box::new(move || {
            passed_on(crate::hooks::hooks_lost(1.0).to_vec(), true, seen.get())
        }));
        let events = |c: &mut freefall_client_core::Client<transport::MemTransport>| {
            let events = c.take_app_events();
            for e in &events {
                match e {
                    AppEvent::Stopped { .. } => stopped.set(true),
                    AppEvent::Resumed => stopped.set(false),
                    _ => {}
                }
            }
            events
        };
        let lost = AppEvent::Stopped {
            reason: reasons::MONITOR_LOST.into(),
        };
        let _ = events(&mut c);
        let _ = heard(&mut brain, "computer.input.nack");
        // A running session stops at the first poll, with the loss's reason.
        assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
        assert_eq!(events(&mut c), std::slice::from_ref(&lost));
        assert_eq!(heard(&mut brain, "computer.input.nack"), 1);
        assert_eq!(
            shown_event(lost.clone(), true),
            AppEvent::Stopped {
                reason: HOOKS_LOST.into()
            }
        );
        // Then no news: the brain does not hear a stop ten times a second.
        for _ in 0..10 {
            assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
        }
        assert!(events(&mut c).is_empty());
        assert_eq!(heard(&mut brain, "computer.input.nack"), 0);
        // A Resume that got past the app is refused by the session itself.
        assert!(!c.resume_input());
        assert_eq!(events(&mut c), [lost]);
        assert!(c.stopped() && c.input_monitor_lost());
    }

    #[test]
    fn hooks_lost_after_a_stop_still_keep_resume_from_lifting_it() {
        use freefall_client_core::safety::Decision;
        use freefall_client_core::session::reasons;
        // The user stopped Drive (Stop, or Esc twice) before the hooks went.
        // The loss still reaches the session, which then refuses Resume
        // itself, and the windows hear that Resume no longer works.
        let (mut c, _brain) = fake_drive_session();
        let lost = Rc::new(Cell::new(false));
        let hooks = lost.clone();
        c.set_user_monitor(Box::new(move || {
            let reports = if hooks.get() {
                crate::hooks::hooks_lost(2.0).to_vec()
            } else {
                Vec::new()
            };
            // The session's last word was Stopped.
            passed_on(reports, hooks.get(), true)
        }));
        c.stop_by_user().unwrap();
        let _ = c.take_app_events();
        lost.set(true);
        assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
        assert_eq!(
            c.take_app_events(),
            [AppEvent::Stopped {
                reason: reasons::MONITOR_LOST.into()
            }]
        );
        assert!(!c.resume_input(), "the session itself refuses Resume");
        assert!(c.stopped());
        // Once stopped, what the monitor still had is held back; the loss is not.
        let click = UserEvent {
            kind: UserEventKind::MouseDown,
            tag: 0,
            t: 1.0,
        };
        let report = UserEvent::monitor_lost(1.0);
        assert_eq!(passed_on(vec![click, report], true, true), [report]);
        assert_eq!(passed_on(vec![click, report], true, false), [click, report]);
        // Hooks that work: everything goes through, stopped or not.
        assert_eq!(passed_on(vec![click], false, true), [click]);
    }

    #[test]
    fn a_stop_after_the_hooks_are_lost_has_its_own_reason() {
        let esc = AppEvent::Stopped {
            reason: "Esc pressed twice".into(),
        };
        assert_eq!(shown_event(esc.clone(), false), esc);
        assert_eq!(
            shown_event(esc, true),
            AppEvent::Stopped {
                reason: HOOKS_LOST.into()
            }
        );
        assert_eq!(
            event_line(&shown_event(AppEvent::Resumed, true)),
            "event: resumed",
            "only stops change"
        );
        // The session's own words for a lost monitor and one put back.
        let stopped = |why: &str| AppEvent::Stopped { reason: why.into() };
        assert_eq!(shown_event(stopped(reasons::MONITOR_LOST), false), stopped(HOOKS_LOST));
        assert_eq!(
            shown_event(stopped(reasons::MONITOR_RESTORED), false),
            stopped(HOOKS_BACK)
        );
        assert_eq!(
            shown_event(stopped(reasons::MONITOR_RESTORED), true),
            stopped(HOOKS_LOST),
            "lost again meanwhile"
        );
        assert!(HOOKS_LOST_FATAL.contains("Quit Freefall and start it again"));
        assert_eq!(
            HOOKS_BACK_STATUS,
            "Freefall put its input hooks back. Check that Esc twice works, then click Resume."
        );
    }

    #[test]
    fn the_app_puts_the_hooks_back_only_after_a_heartbeat_loss_the_session_stopped_on() {
        // rr2-heartbeat-latch-permanent: what the app's monitor path does at
        // each poll.
        let mut n = LossNotice::default();
        assert_eq!(n.step(None, false, 1.0), LossStep::Pass);
        assert_eq!(n.step(Some(Loss::Heartbeat), false, 2.0), LossStep::Report);
        assert_eq!(
            n.step(Some(Loss::Heartbeat), false, 2.1),
            LossStep::Report,
            "not stopped yet: reported again, never put back"
        );
        assert_eq!(n.step(Some(Loss::Heartbeat), true, 2.2), LossStep::Reinstall);
        n.restored();
        assert_eq!(n.step(None, true, 2.3), LossStep::Pass);
        assert!(!n.resumed(true), "still stopped: the status line asks for Resume");
        assert!(n.resumed(false), "the user resumed");
        assert!(!n.resumed(false), "once");
        // Stopped already (Esc twice) when the heartbeat stopped: the
        // session hears the loss first all the same.
        assert_eq!(n.step(Some(Loss::Heartbeat), true, 3.0), LossStep::Report);
        assert_eq!(n.step(Some(Loss::Heartbeat), true, 3.1), LossStep::Reinstall);
        n.restored();
        assert_eq!(n.step(None, true, 3.2), LossStep::Pass);

        // A new monitor that cannot start: for good, and said once.
        let mut n = LossNotice::default();
        assert_eq!(n.step(Some(Loss::Heartbeat), false, 1.0), LossStep::Report);
        assert_eq!(n.step(Some(Loss::Heartbeat), true, 1.1), LossStep::Reinstall);
        assert_eq!(n.failed(), LossStep::Fatal(Some(GiveUp::CannotStart)));
        assert_eq!(n.step(Some(Loss::Heartbeat), true, 1.2), LossStep::Fatal(None));
        assert_eq!(n.step(None, true, 1.3), LossStep::Fatal(None), "for good");

        // The hook thread ended: for good at once, never put back.
        let mut n = LossNotice::default();
        assert_eq!(
            n.step(Some(Loss::Thread), false, 1.0),
            LossStep::Fatal(Some(GiveUp::ThreadEnded))
        );
        assert_eq!(n.step(Some(Loss::Thread), true, 1.1), LossStep::Fatal(None));
        let mut n = LossNotice::default();
        assert_eq!(n.step(Some(Loss::Heartbeat), false, 1.0), LossStep::Report);
        assert_eq!(
            n.step(Some(Loss::Thread), true, 1.1),
            LossStep::Fatal(Some(GiveUp::ThreadEnded)),
            "the thread ended meanwhile"
        );

        // Three reinstalls within ten minutes at most, then for good.
        let mut n = LossNotice::default();
        for k in 0..MAX_REINSTALLS {
            let t = 10.0 + 120.0 * k as f64;
            assert_eq!(n.step(Some(Loss::Heartbeat), false, t), LossStep::Report);
            assert_eq!(n.step(Some(Loss::Heartbeat), true, t + 0.1), LossStep::Reinstall, "{k}");
            n.restored();
            assert_eq!(n.step(None, true, t + 0.2), LossStep::Pass);
        }
        assert_eq!(n.step(Some(Loss::Heartbeat), false, 500.0), LossStep::Report);
        assert_eq!(
            n.step(Some(Loss::Heartbeat), true, 500.1),
            LossStep::Fatal(Some(GiveUp::TooOften))
        );
        assert_eq!(n.step(None, true, 900.0), LossStep::Fatal(None));
        assert_eq!(
            GiveUp::TooOften.line(),
            "input hooks lost again after 3 reinstalls within 10 minutes, Drive stays stopped"
        );
    }

    #[test]
    fn a_heartbeat_loss_puts_the_hooks_back_and_only_the_users_resume_lifts_the_stop() {
        use crate::hooks::Loss;
        use freefall_client_core::safety::Decision;
        // rr2-heartbeat-latch-permanent: the app's wiring (`drive::session`)
        // with a monitor whose heartbeat stops four times in a few minutes,
        // and new monitors that start. The session stops on each loss, the
        // hooks go back three times, and Resume lifts the stop only once
        // they are back; the fourth loss is for good.
        let (mut c, mut brain) = fake_drive_session();
        let stopped = Rc::new(Cell::new(false));
        let seen = stopped.clone();
        let loss = Rc::new(Cell::new(None::<Loss>));
        let hooks = loss.clone();
        let steps = Rc::new(RefCell::new(Vec::new()));
        let taken = steps.clone();
        let mut notice = LossNotice::default();
        let mut t = 100.0;
        c.set_user_monitor(Box::new(move || {
            t += 0.1;
            let step = notice.step(hooks.get(), seen.get(), t);
            taken.borrow_mut().push(step);
            match step {
                LossStep::Pass => passed_on(Vec::new(), false, seen.get()),
                LossStep::Report | LossStep::Fatal(_) => {
                    passed_on(crate::hooks::hooks_lost(t).to_vec(), true, seen.get())
                }
                LossStep::Reinstall => {
                    // A new monitor with its hooks in place.
                    hooks.set(None);
                    notice.restored();
                    vec![UserEvent::monitor_restored(t)]
                }
            }
        }));
        let events = |c: &mut freefall_client_core::Client<transport::MemTransport>| {
            let events: Vec<AppEvent> = c
                .take_app_events()
                .into_iter()
                .map(|e| shown_event(e, loss.get().is_some()))
                .collect();
            for e in &events {
                match e {
                    AppEvent::Stopped { .. } => stopped.set(true),
                    AppEvent::Resumed => stopped.set(false),
                    _ => {}
                }
            }
            events
        };
        let shown = |why: &str| AppEvent::Stopped { reason: why.into() };
        let _ = events(&mut c);
        let _ = heard(&mut brain, "computer.input.nack");
        for round in 1..=MAX_REINSTALLS {
            assert_eq!(c.poll_user().unwrap(), Decision::Ignore, "round {round}: hooks fine");
            loss.set(Some(Loss::Heartbeat));
            assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
            assert_eq!(events(&mut c), [shown(HOOKS_LOST)]);
            assert_eq!(heard(&mut brain, "computer.input.nack"), 1);
            assert!(!c.resume_input(), "lost: Resume is refused");
            assert_eq!(events(&mut c), [shown(HOOKS_LOST)]);
            // Put back: still stopped, and the brain hears nothing.
            assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
            assert_eq!(events(&mut c), [shown(HOOKS_BACK)]);
            assert!(c.stopped() && !c.input_monitor_lost());
            assert_eq!(heard(&mut brain, "computer.input.nack"), 0);
            assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
            assert!(c.stopped(), "only the user's Resume lifts it");
            // The user's Resume.
            assert!(c.resume_input());
            assert_eq!(events(&mut c), [AppEvent::Resumed]);
        }
        assert_eq!(
            steps.borrow().iter().filter(|s| **s == LossStep::Reinstall).count(),
            MAX_REINSTALLS
        );
        // The fourth loss within ten minutes is for good.
        loss.set(Some(Loss::Heartbeat));
        assert_eq!(c.poll_user().unwrap(), Decision::KillAll);
        assert_eq!(events(&mut c), [shown(HOOKS_LOST)]);
        assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
        assert_eq!(steps.borrow().last(), Some(&LossStep::Fatal(Some(GiveUp::TooOften))));
        for _ in 0..3 {
            assert_eq!(c.poll_user().unwrap(), Decision::Ignore);
        }
        assert!(events(&mut c).is_empty());
        assert!(!c.resume_input());
        assert!(c.stopped() && c.input_monitor_lost());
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
