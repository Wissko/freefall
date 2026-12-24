//! The app's own windows, plain Win32 on the calling thread: the consent
//! window (the Drive consent, or any yes or no question the user must
//! answer themselves), the status window (Stop, Resume, Quit), the "Drive
//! on" pill and one small window per confirmation the brain asks for.
//!
//! The agent drives the real mouse and keyboard, so it must never answer
//! one of these windows itself:
//! - every window is left out of capture (WDA_EXCLUDEFROMCAPTURE), so the
//!   agent never sees one in a frame, unless the user chose to show them
//!   to screen sharing ([`show_windows_in_capture`]);
//! - a button answers only a real click: a press and a release of the
//!   mouse on it that come from a device through this thread's input queue
//!   (GetCurrentInputMessageSource names one, see [`from_a_device`]), that
//!   are not the agent's own SendInput (its records carry EVENT_TAG in
//!   dwExtraInfo, see [`accept_click`]), and that do not land in the
//!   window's first half second, which may be aimed at what was there
//!   before;
//! - a window takes a button's BN_CLICKED only while that button's own
//!   click delivers it ([`CLICK_IN_FLIGHT`]). A WM_COMMAND posted or sent
//!   by another program, BM_CLICK (UI Automation's Invoke), a mouse message
//!   posted or sent to a button, and every key do nothing;
//! - buttons never take the keyboard focus and no dialog manager runs, so
//!   neither Enter nor Space answers anything;
//! - [`PROMPT_OPEN`] is true while the consent window or a confirmation is
//!   on screen, and the input backend posts nothing meanwhile.
//!
//! The limit left: another program running as the user can inject real
//! input with SendInput, without Freefall's tag. Freefall cannot tell it
//! apart from the input a remote-control tool such as AnyDesk injects,
//! whose clicks must count as the user's, so it counts too. It moves the
//! real pointer, in plain view.
//!
//! Closing a window is always the safe answer: Cancel, Deny or Quit.
//! Window procedures only queue what happened ([`Event`]); the loop that
//! owns the windows handles it, so no handler ever runs inside another.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use freefall_client_core::safety::EVENT_TAG;
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE, CreateFontW, CreateRoundRectRgn,
    CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_CENTER, DT_EDITCONTROL,
    DT_END_ELLIPSIS, DT_EXPANDTABS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteObject, DrawTextW,
    EndPaint, FF_SWISS, FW_BOLD, FW_NORMAL, FillRect, GetDC, GetMonitorInfoW, HBRUSH, HFONT, InvalidateRect,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, ReleaseDC, SelectObject,
    SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetCapture, ReleaseCapture, SetCapture, VK_ESCAPE};
use windows::Win32::UI::Input::{GetCurrentInputMessageSource, IMDT_UNAVAILABLE, INPUT_MESSAGE_SOURCE};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_CLICK, BM_SETSTATE, BN_CLICKED, CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWL_EXSTYLE, GWL_STYLE, GetClassInfoW, GetClientRect, GetDlgCtrlID, GetForegroundWindow,
    GetMessageExtraInfo, GetMessageW, GetParent, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, HMENU, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, InSendMessage, IsIconic,
    IsWindow, KillTimer, LWA_ALPHA, LoadCursorW, MA_NOACTIVATE, MB_ICONERROR, MB_ICONEXCLAMATION, MB_OK,
    MB_SETFOREGROUND, MSG, MessageBoxW, PostQuitMessage, RegisterClassW, SW_HIDE, SW_RESTORE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, SetWindowTextW,
    ShowWindow, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_LONG_PTR_INDEX, WINDOW_STYLE,
    WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND, WM_DPICHANGED, WM_KEYDOWN, WM_KEYFIRST, WM_KEYLAST, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT, WM_SETFONT, WNDCLASSW,
    WNDPROC, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::hooks::{self, Pumped};

/// The consent window's words: its title (caption and heading), its body
/// and its two buttons, yes then no. [`default_consent_text`] is the Drive
/// one; [`ask_drive_consent`] asks any other question with its own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentText {
    pub title: String,
    pub body: String,
    pub allow: String,
    pub cancel: String,
}

/// What the app tells the status window, the pill and the confirmations.
#[derive(Debug, Clone, PartialEq)]
pub enum UiUpdate {
    /// The brain's label (Thinking, Working, Waiting for you...).
    Label(String),
    /// The status line, shown as given but for control and invisible
    /// format characters.
    Status(String),
    /// Who receives the screen, shown as given but for control and
    /// invisible format characters.
    Recipients(String),
    /// A risky step waits for the user's OK (the brain's confirm.request).
    Confirm {
        confirm_id: String,
        summary: String,
        countdown_s: f64,
    },
    /// The confirmation was settled elsewhere: its window closes, no answer.
    ConfirmClosed { confirm_id: String },
    /// Drive stopped (Esc twice, takeover, Stop): the reason.
    Stopped(String),
    /// Drive acts again after the user's Resume.
    Resumed,
    /// Freefall cannot go on: shown until the user quits.
    Fatal(String),
}

/// What the user asked for in a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    Stop,
    Resume,
    Quit,
    Confirm { confirm_id: String, approved: bool },
}

/// True while the consent window or a confirmation window is on screen, or
/// while the app holds a [`PromptGuard`] for a question on its way there.
/// The input backend posts nothing meanwhile: the agent cannot see these
/// windows (they are left out of capture), so it must not click blind. It
/// is the input backend's own switch under another name, so the two never
/// disagree; it goes up and down only through [`PromptGuard`].
pub use super::input::INPUT_BLOCKED as PROMPT_OPEN;

/// A click in a window's first half second may be aimed at what was there
/// before the window appeared: it does nothing.
pub const SETTLE_MS: u64 = 500;

/// Whether a button click counts: not the agent's own input (its SendInput
/// records carry EVENT_TAG in dwExtraInfo, which GetMessageExtraInfo reads
/// back during the click) and not in the window's first [`SETTLE_MS`].
pub fn accept_click(extra_info: usize, shown_for_ms: u64) -> bool {
    extra_info != EVENT_TAG as usize && shown_for_ms >= SETTLE_MS
}

/// The line under a confirmation: whole seconds, rounded up.
pub fn countdown_label(remaining_s: f64) -> String {
    let seconds = if remaining_s > 0.0 && remaining_s.is_finite() {
        remaining_s.ceil() as u64
    } else {
        0
    };
    format!("Denied in {seconds} s unless you click Allow.")
}

/// The pill's words: Drive is on and how to stop it, or that it stopped.
/// The label (the stop reason once stopped) goes on one line, cut to fit.
pub fn pill_text(label: &str, stopped: bool) -> String {
    let head = if stopped {
        "Freefall Drive stopped"
    } else {
        "Freefall Drive on - Esc twice stops"
    };
    let label = one_line(label, PILL_LABEL_MAX);
    if label.is_empty() {
        head.to_string()
    } else {
        format!("{head} - {label}")
    }
}

/// What the consent window says before Drive starts.
pub fn default_consent_text() -> ConsentText {
    ConsentText {
        title: "Allow Freefall to drive this PC?".into(),
        body: [
            "Drive mode lets an AI agent that uses Freefall's MCP tools (Claude, Codex, Bionic or any other, with \
             any model) use your real mouse and keyboard on your main screen.",
            "While Freefall runs, screenshots of your main screen are sent to that agent and to the model provider \
             it uses.",
            "- Press Esc twice at any time to stop everything.",
            "- Move the mouse or press a key while it acts to take over.",
            "- Risky steps wait for your OK in a small Freefall window at the top of the screen.",
            "- Windows running as administrator are out of its reach, and Esc may not reach Freefall while one of \
             them is in front.",
            "Your consent lasts until you quit Freefall.",
        ]
        .join("\n"),
        allow: "Allow Drive".into(),
        cancel: "Cancel".into(),
    }
}

/// A message box with the error icon, for failures before the windows run
/// (or once they are gone). Blocks until the user closes it.
pub fn error_box(title: &str, text: &str) {
    let (title, text) = (wide(title), wide(text));
    // SAFETY: both strings outlive the call; no owner window.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// Asks the user a yes or no question in a window of its own, on top of
/// everything, and blocks the calling thread until they answer: whether
/// the agent may drive this PC ([`default_consent_text`]), or any other
/// question only the user may answer, such as who may receive the screen.
/// This is the protected way to ask the user anything: only their real
/// click on a button answers (see the module notes), where a MessageBoxW
/// also takes a WM_COMMAND that any program can post to it.
///
/// The title, the body and both button labels all come from `text`. Line
/// breaks in the body are kept; control and invisible format characters
/// are dropped everywhere; a body too long for the screen loses its
/// middle, marked, never its end. True only for a click on the first
/// button (`text.allow`) that [`accept_click`] accepts. The second button,
/// the window's X, Esc, and a window that cannot show (the user hears why)
/// are no. The window that was in front before goes back in front.
///
/// Call it on a thread that shows no other Freefall window: before
/// [`run_status_ui`], or on another thread while it runs.
pub fn ask_drive_consent(text: &ConsentText) -> bool {
    let _dpi = ThreadDpi::per_monitor();
    let text = shown_consent(text);
    let before = others_front_window();
    // Up before the window can show, down once it is gone (dropped last).
    let _prompt = PromptGuard::open();
    let mut consent = match ConsentWindow::open(&text) {
        Ok(consent) => consent,
        Err(e) => {
            error_box("Freefall", &format!("Freefall cannot ask \"{}\": {e}", text.title));
            return false;
        }
    };
    let allowed = consent.answer();
    // Back in front before this window closes, so that Windows does not
    // hand the focus to another Freefall window: the agent's keys are
    // refused while one of them is in front.
    back_in_front(before);
    drop(consent);
    EVENTS.with(|q| q.borrow_mut().clear());
    allowed
}

/// The status window and the pill, and a window per confirmation, on the
/// calling thread. Reads `updates` every 100 ms without ever blocking, and
/// sends the user's Stop, Resume, answers and Quit on `commands`. Returns
/// once the user quits (Quit, or the status window's X) or `updates` is
/// closed; every window is gone by then, any open confirmation denied, and
/// Quit sent. After a Fatal update, a closed channel shows the error once
/// more in a message box, so the user always gets to read it.
pub fn run_status_ui(updates: Receiver<UiUpdate>, commands: Sender<UiCommand>) {
    let _dpi = ThreadDpi::per_monitor();
    let (status, pill) = match open_windows() {
        Ok(windows) => windows,
        Err(e) => {
            // No window, so no way to see Drive or stop it here: the app quits.
            let _ = commands.send(UiCommand::Quit);
            error_box("Freefall", &format!("Freefall cannot show its windows: {e}"));
            return;
        }
    };
    let mut ui = StatusUi {
        updates,
        commands,
        status,
        pill,
        confirms: Vec::new(),
        label: String::new(),
        status_text: String::new(),
        recipients: String::new(),
        stopped: None,
        fatal: None,
        end: None,
    };
    ui.refresh();
    ui.status.show();
    ui.pill.show();
    // SAFETY: a thread timer with its own procedure: any message loop on
    // this thread runs it, a window's move loop included.
    let timer = unsafe { SetTimer(None, 0, TICK_MS, Some(tick)) };
    if timer == 0 {
        ui.finish(End::Ended);
        drop(ui);
        error_box("Freefall", "Freefall cannot start its window timer.");
        return;
    }
    STATUS.with(|cell| *cell.borrow_mut() = Some(ui));
    let mut msg = MSG::default();
    while running() {
        // SAFETY: this thread's message loop; -1 (an error) ends it, never spins.
        match hooks::pumped(unsafe { GetMessageW(&mut msg, None, 0, 0) }.0) {
            Pumped::Message => {
                // SAFETY: a message this thread just received.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                drain_status();
            }
            Pumped::Quit => {
                // Not ours to swallow: the loop further out ends too.
                // SAFETY: posts WM_QUIT back on this thread.
                unsafe { PostQuitMessage(msg.wParam.0 as i32) };
                break;
            }
            Pumped::Failed => break,
        }
    }
    // SAFETY: the timer made above.
    unsafe {
        let _ = KillTimer(None, timer);
    }
    let ui = STATUS.with(|cell| cell.borrow_mut().take());
    EVENTS.with(|q| q.borrow_mut().clear());
    if let Some(mut ui) = ui {
        ui.finish(End::Ended);
        let fatal = if ui.end == Some(End::Disconnected) {
            ui.fatal.take()
        } else {
            None
        };
        drop(ui);
        if let Some(message) = fatal {
            error_box("Freefall", &message);
        }
    }
}

const TICK_MS: u32 = 100;
/// Updates handled per tick at most: a flood never freezes the windows.
const UPDATES_PER_TICK: usize = 256;
/// The longest a confirmation waits here; the brain gives up after 60 s.
const MAX_COUNTDOWN_S: f64 = 120.0;
const PILL_LABEL_MAX: usize = 48;
const LABEL_MAX: usize = 80;
const SUMMARY_MAX: usize = 600;
const SUMMARY_LINES: i32 = 8;
/// The characters a cut text always keeps at its end: the brain ends a
/// summary with its target and the keys held, and a question ends with
/// what its buttons do.
const KEEP_TAIL: usize = 120;
/// The longest consent title, button label and body, in characters.
const TITLE_MAX: usize = 120;
const BUTTON_LABEL_MAX: usize = 24;
const CONSENT_BODY_MAX: usize = 2000;
/// What marks the characters a cut left out.
const CUT_MARK: &str = "...";
const PILL_ALPHA: u8 = 230;

// Widths in device-independent pixels (1/96 inch).
const CONSENT_WIDTH: i32 = 480;
const STATUS_WIDTH: i32 = 440;
const CONFIRM_WIDTH: i32 = 360;
/// The pill's distance from the top of the work area, and its padding
/// around its line of text.
const PILL_TOP: i32 = 6;
const PILL_PADDING: i32 = 12;
/// Between the pill and the first confirmation, and between two.
const CONFIRM_GAP: i32 = 8;

const ID_ALLOW: u16 = 1;
/// Cancel in the consent window, Deny in a confirmation.
const ID_REFUSE: u16 = 2;
const ID_STOP: u16 = 3;
const ID_RESUME: u16 = 4;
const ID_QUIT: u16 = 5;

const DRIVE_ON: &str = "Drive is on. Press Esc twice to stop.";
const DRIVE_STOPPED: &str = "Drive is stopped. Click Resume to let the agent act again.";
const DRIVE_FAILED: &str = "Freefall stopped because of an error.";
const STOPPED_HERE: &str = "Stopped from the Freefall window";
const NOT_HIDDEN: &str = "Freefall's windows are not hidden from capture: the agent may see them";
const WANTS_TO: &str = "Freefall wants to:";

/// The STATIC style that shows '&' as itself, not as an underline
/// (Win32_UI_Controls is not enabled for this one bit).
const SS_NOPREFIX: u32 = 0x80;
/// The STATIC style that wraps as a multiline edit control does, a word
/// too long for a line included (DT_EDITCONTROL).
const SS_EDITCONTROL: u32 = 0x2000;

/// How the summary and the consent text wrap, measured and drawn alike:
/// between words, and inside a word too long for a line.
const WRAPPED: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_WORDBREAK.0 | DT_EDITCONTROL.0);

/// The pill's window extra bytes: its font and whether Drive is stopped,
/// read when it paints (it takes no input, so it holds nothing else).
const PILL_FONT: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(0);
const PILL_STOPPED: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(size_of::<isize>() as i32);
const PILL_EXTRA_BYTES: i32 = 2 * size_of::<isize>() as i32;

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

const PILL_ON: COLORREF = rgb(32, 33, 36);
const PILL_OFF: COLORREF = rgb(168, 28, 28);
const PILL_INK: COLORREF = rgb(255, 255, 255);

/// Set once one of these windows shows in captures: Windows refused to
/// leave it out (before Windows 10 2004), or the user chose to show them.
/// The status line says so.
static CAPTURE_EXPOSED: AtomicBool = AtomicBool::new(false);

/// Set by [`show_windows_in_capture`].
static SHOWN_IN_CAPTURE: AtomicBool = AtomicBool::new(false);

/// The environment variable that shows Freefall's windows in captures, as
/// [`show_windows_in_capture`] does, when it is 1, true, yes or on.
pub const SHOW_IN_CAPTURE_ENV: &str = "FREEFALL_SHOW_WINDOWS_IN_CAPTURE";

/// Shows Freefall's windows to every screen capture from the next window
/// that opens (`true`), or leaves them out (`false`, the default).
///
/// Left out, no agent ever sees one in a frame, but neither does AnyDesk,
/// TeamViewer, or Teams and Zoom screen sharing: whoever watches from there
/// sees no consent, no pill and no confirmation, and a confirmation they
/// cannot see times out as a no. Shown, the agent's frames hold them too,
/// and the status line says so. The agent still cannot answer them: its
/// own input is refused on them, and nothing is posted while a question is
/// open.
pub fn show_windows_in_capture(show: bool) {
    SHOWN_IN_CAPTURE.store(show, Ordering::SeqCst);
}

/// Whether the windows that open now show in captures: the app said so,
/// or [`SHOW_IN_CAPTURE_ENV`] is on.
fn shown_in_capture() -> bool {
    SHOWN_IN_CAPTURE.load(Ordering::SeqCst) || switch_on(std::env::var(SHOW_IN_CAPTURE_ENV).ok().as_deref())
}

/// An on or off setting: on for 1, true, yes or on, in any case.
fn switch_on(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// How many questions are on screen or on their way there; PROMPT_OPEN
/// follows it under the lock.
static OPEN_PROMPTS: Mutex<usize> = Mutex::new(0);

/// Keeps PROMPT_OPEN up while it lives: made before a question window can
/// show, dropped once the window is gone. The app holds one too for a
/// question it hands to these windows, until the user's answer leaves for
/// the session. PROMPT_OPEN goes down with the last guard.
pub struct PromptGuard(());

impl PromptGuard {
    #[must_use = "PROMPT_OPEN goes down again when the guard is dropped"]
    pub fn open() -> PromptGuard {
        let mut open = OPEN_PROMPTS.lock().unwrap_or_else(|e| e.into_inner());
        *open += 1;
        PROMPT_OPEN.store(true, Ordering::SeqCst);
        PromptGuard(())
    }
}

impl Drop for PromptGuard {
    fn drop(&mut self) {
        let mut open = OPEN_PROMPTS.lock().unwrap_or_else(|e| e.into_inner());
        *open = open.saturating_sub(1);
        PROMPT_OPEN.store(*open > 0, Ordering::SeqCst);
    }
}

/// Unicode format characters that change how text reads without showing
/// themselves: zero-width spaces and joiners, direction marks, bidi
/// embeddings, overrides and isolates, the word joiner and invisible
/// operators, the byte order mark, annotation marks and tags. In a summary
/// they could make the user read something other than what is approved.
fn invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// `text` without control characters (but its line breaks, CR LF as one)
/// and without invisible format characters.
fn visible(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .filter(|&c| c == '\n' || !(c.is_control() || invisible_format(c)))
        .collect()
}

/// Text on one line (line breaks and runs of spaces become one space),
/// without control or invisible format characters, cut to `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let kept: String = text
        .chars()
        .filter(|&c| c.is_whitespace() || !(c.is_control() || invisible_format(c)))
        .collect();
    cut(&kept.split_whitespace().collect::<Vec<_>>().join(" "), max)
}

/// `text` cut to `max` characters, "..." marking the cut.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{}...", kept.trim_end())
}

/// `text` when `fits` takes it. Else as many of its characters as fit
/// around a visible "...": its last `tail` characters first (the brain ends
/// a summary with its target and the keys held), then as much of its start
/// as fits. A cut is never silent and never takes the end first. `fits`
/// measures a candidate, so the same cut works for a count of characters
/// and for lines on screen.
fn fit_middle(text: &str, tail: usize, mut fits: impl FnMut(&str) -> bool) -> String {
    if fits(text) {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let kept = |count: usize| {
        let at_end = count.min(tail);
        let start: String = chars[..count - at_end].iter().collect();
        let end: String = chars[chars.len() - at_end..].iter().collect();
        match (start.trim_end(), end.trim_start()) {
            ("", "") => CUT_MARK.to_string(),
            ("", end) => format!("{CUT_MARK} {end}"),
            (start, "") => format!("{start} {CUT_MARK}"),
            (start, end) => format!("{start} {CUT_MARK} {end}"),
        }
    };
    // The most characters that still fit: kept(low) fits (none kept is the
    // mark alone), kept(high) does not, or is the whole text.
    let (mut low, mut high) = (0, chars.len());
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if fits(&kept(middle)) {
            low = middle;
        } else {
            high = middle;
        }
    }
    kept(low)
}

/// A confirmation's summary as shown: its line breaks kept, control and
/// invisible format characters dropped, at most SUMMARY_MAX characters (a
/// longer one loses its middle, never its end).
fn summary_text(summary: &str) -> String {
    match visible(summary).trim() {
        "" => "(no description)".to_string(),
        text => fit_middle(text, KEEP_TAIL, |s| s.chars().count() <= SUMMARY_MAX),
    }
}

/// The consent window's words as shown: the title and the labels on one
/// line, the body with its line breaks, none with control or invisible
/// format characters, each at most its length (the body loses its middle,
/// never its end). An empty title or label gets a plain one.
fn shown_consent(text: &ConsentText) -> ConsentText {
    let or = |shown: String, plain: &str| if shown.is_empty() { plain.to_string() } else { shown };
    ConsentText {
        title: or(one_line(&text.title, TITLE_MAX), "Freefall"),
        body: fit_middle(visible(&text.body).trim(), KEEP_TAIL, |s| {
            s.chars().count() <= CONSENT_BODY_MAX
        }),
        allow: or(one_line(&text.allow, BUTTON_LABEL_MAX), "Allow"),
        cancel: or(one_line(&text.cancel, BUTTON_LABEL_MAX), "Cancel"),
    }
}

/// How long a confirmation window waits, in ms: nothing for a countdown
/// that is not a positive number, at most MAX_COUNTDOWN_S.
fn countdown_ms(countdown_s: f64) -> u64 {
    if countdown_s.is_nan() || countdown_s <= 0.0 {
        return 0;
    }
    (countdown_s.min(MAX_COUNTDOWN_S) * 1000.0) as u64
}

/// The lowest slot no open confirmation uses (slot 0 is just below the
/// pill). Open windows keep their place: nothing moves under the user's
/// pointer.
fn free_slot(used: &[usize]) -> usize {
    (0..=used.len()).find(|slot| !used.contains(slot)).unwrap_or(used.len())
}

/// Where the confirmation in `slot` opens: centred across the work area,
/// its top at `first` (just below the pill) and a `step` lower per slot,
/// kept inside the work area.
fn confirm_origin(work: RECT, size: (i32, i32), first: i32, step: i32, slot: usize) -> (i32, i32) {
    let (width, height) = size;
    let x = (work.left + (work.right - work.left - width) / 2).max(work.left);
    let down = step.saturating_mul(i32::try_from(slot).unwrap_or(i32::MAX));
    let y = first.saturating_add(down).min(work.bottom - height).max(work.top);
    (x, y)
}

/// `dips` device-independent pixels (1/96 inch) at `dpi`, rounded.
fn scale(dips: i32, dpi: u32) -> i32 {
    ((i64::from(dips) * i64::from(dpi) + 48) / 96) as i32
}

/// The status window's first line.
fn heading(stopped: bool, fatal: bool) -> &'static str {
    if fatal {
        DRIVE_FAILED
    } else if stopped {
        DRIVE_STOPPED
    } else {
        DRIVE_ON
    }
}

/// The status window's line for the brain's label.
fn label_line(label: &str) -> String {
    match one_line(label, LABEL_MAX).as_str() {
        "" => "Now: waiting for the agent".to_string(),
        label => format!("Now: {label}"),
    }
}

/// The status line, without control or invisible format characters, with
/// a note when Freefall's windows show in captures.
fn status_line(status: &str, hidden: bool) -> String {
    let status = visible(status);
    match (hidden, status.trim()) {
        (true, status) => status.to_string(),
        (false, "") => NOT_HIDDEN.to_string(),
        (false, status) => format!("{status} - {NOT_HIDDEN}"),
    }
}

fn ms_between(shown: Instant, at: Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(shown).as_millis()).unwrap_or(u64::MAX)
}

fn loword(value: usize) -> u16 {
    (value & 0xFFFF) as u16
}

fn hiword(value: usize) -> u16 {
    ((value >> 16) & 0xFFFF) as u16
}

/// What a window procedure saw, handled later by the loop that owns the
/// windows (never inside another handler).
#[derive(Clone, Copy)]
enum Event {
    /// A button was clicked: its top-level window, the button, the
    /// dwExtraInfo of the input that clicked it, and when.
    Click {
        window: HWND,
        id: u16,
        extra: usize,
        at: Instant,
    },
    /// The window's X (or Esc in the consent window): the safe answer.
    Close(HWND),
    /// The window moved to a monitor with another DPI.
    Dpi(HWND),
    /// The 100 ms timer: read the app's updates, count down.
    Tick,
}

thread_local! {
    static EVENTS: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
    static STATUS: RefCell<Option<StatusUi>> = const { RefCell::new(None) };
    /// The quiet button whose click [`notify_click`] delivers right now:
    /// the only BN_CLICKED a window here takes.
    static CLICK_IN_FLIGHT: Cell<Option<HWND>> = const { Cell::new(None) };
}

fn push(event: Event) {
    EVENTS.with(|q| q.borrow_mut().push_back(event));
}

fn pop() -> Option<Event> {
    EVENTS.with(|q| q.borrow_mut().pop_front())
}

/// The status UI handles the queued events, unless it is already handling
/// some further up this thread's stack (then the next tick does).
fn drain_status() {
    STATUS.with(|cell| {
        if let Ok(mut ui) = cell.try_borrow_mut()
            && let Some(ui) = ui.as_mut()
        {
            ui.handle_events();
        }
    });
}

fn running() -> bool {
    STATUS.with(|cell| match cell.try_borrow() {
        Ok(ui) => ui.as_ref().is_some_and(|ui| ui.end.is_none()),
        // Only while it handles events, further up this stack.
        Err(_) => true,
    })
}

/// The status UI's 100 ms timer.
extern "system" fn tick(_: HWND, _: u32, _: usize, _: u32) {
    push(Event::Tick);
    drain_status();
}

/// Per-monitor DPI awareness (v2) for the windows made on this thread,
/// whatever the process default; the thread's own setting comes back when
/// dropped.
struct ThreadDpi(DPI_AWARENESS_CONTEXT);

impl ThreadDpi {
    fn per_monitor() -> ThreadDpi {
        // SAFETY: a thread setting; returns the previous one (null if refused).
        ThreadDpi(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for ThreadDpi {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: puts back what this thread had.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().filter(|&c| c != 0).chain(Some(0)).collect()
}

fn instance() -> HINSTANCE {
    // SAFETY: the module handle of this executable.
    unsafe { GetModuleHandleW(None) }
        .map(HINSTANCE::from)
        .unwrap_or_default()
}

fn dpi_of(hwnd: HWND) -> u32 {
    // SAFETY: a plain query on our own window.
    match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        dpi => dpi,
    }
}

/// The primary monitor's area and work area (without the taskbar), where
/// every window here shows.
fn primary() -> (RECT, RECT) {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the primary monitor always holds (0, 0); info outlives the call.
    let found = unsafe {
        GetMonitorInfoW(
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
            &mut info,
        )
    };
    if found.as_bool() {
        (info.rcMonitor, info.rcWork)
    } else {
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        (screen, screen)
    }
}

/// The window in front, unless it is one of Freefall's own or there is
/// none.
fn others_front_window() -> Option<HWND> {
    let mut owner = 0u32;
    // SAFETY: plain queries about the window in front; owner outlives the call.
    let front = unsafe {
        let front = GetForegroundWindow();
        GetWindowThreadProcessId(front, Some(&raw mut owner));
        front
    };
    (!front.is_invalid() && owner != 0 && owner != std::process::id()).then_some(front)
}

/// Puts `window` back in front, if it still exists (Windows may refuse).
fn back_in_front(window: Option<HWND>) {
    if let Some(window) = window {
        // SAFETY: plain calls on a top-level window, checked first.
        unsafe {
            if IsWindow(Some(window)).as_bool() {
                let _ = SetForegroundWindow(window);
            }
        }
    }
}

/// Segoe UI 9 pt, normal and bold, made for one DPI.
struct Fonts {
    dpi: u32,
    normal: HFONT,
    bold: HFONT,
}

impl Fonts {
    fn new(dpi: u32) -> Fonts {
        Fonts {
            dpi,
            normal: font(dpi, FW_NORMAL.0),
            bold: font(dpi, FW_BOLD.0),
        }
    }

    /// New fonts when the DPI changed. The old ones come back, to be
    /// dropped once every control uses the new ones.
    fn refresh(&mut self, dpi: u32) -> Option<Fonts> {
        (dpi != self.dpi).then(|| std::mem::replace(self, Fonts::new(dpi)))
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        // SAFETY: fonts this struct made; their window is gone (it drops
        // first) or its controls use newer ones.
        unsafe {
            let _ = DeleteObject(self.normal.into());
            let _ = DeleteObject(self.bold.into());
        }
    }
}

fn font(dpi: u32, weight: u32) -> HFONT {
    // 9 pt is 9/72 inch; a negative height asks for the character height.
    let height = -((9 * dpi as i32 + 36) / 72);
    // SAFETY: a new font object, deleted by Fonts.
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(DEFAULT_PITCH.0 | FF_SWISS.0),
            w!("Segoe UI"),
        )
    }
}

/// The size `text` takes in `font`: wrapped at `width` pixels with
/// DT_WORDBREAK, or on one line with DT_SINGLELINE.
fn measure(font: HFONT, text: &str, width: i32, format: DRAW_TEXT_FORMAT) -> (i32, i32) {
    let mut chars: Vec<u16> = text.encode_utf16().filter(|&c| c != 0).collect();
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: 0,
    };
    // SAFETY: the screen DC, released below; the font is selected only for
    // the measure.
    unsafe {
        let dc = GetDC(None);
        let old = SelectObject(dc, font.into());
        DrawTextW(
            dc,
            &mut chars,
            &mut rect,
            DT_CALCRECT | DT_NOPREFIX | DT_EXPANDTABS | format,
        );
        SelectObject(dc, old);
        ReleaseDC(None, dc);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// One line of text in `font`, in pixels.
fn line_height(font: HFONT) -> i32 {
    measure(font, "Ag", 0, DT_SINGLELINE).1.max(1)
}

/// The pill's height in pixels at `dpi`: one line of its bold font and its
/// padding. The confirmations open just below it.
fn pill_height(bold: HFONT, dpi: u32) -> i32 {
    line_height(bold) + scale(PILL_PADDING, dpi)
}

/// Leaves the window out of every capture, the agent's frames included,
/// unless the user chose to show Freefall's windows
/// ([`show_windows_in_capture`]). The status line says when one shows.
fn hide_from_capture(hwnd: HWND) {
    // SAFETY: our own top-level window.
    if shown_in_capture() || unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }.is_err() {
        CAPTURE_EXPOSED.store(true, Ordering::SeqCst);
    }
}

fn place(hwnd: HWND, x: i32, y: i32, width: i32, height: i32) {
    // SAFETY: our own control or window.
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn set_font(hwnd: HWND, font: HFONT) {
    // SAFETY: our own control; the font outlives it (Fonts drops after the
    // window, or after the controls switched to newer fonts).
    unsafe { SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1))) };
}

fn enable(hwnd: HWND, on: bool) {
    // SAFETY: our own control.
    unsafe {
        let _ = EnableWindow(hwnd, on);
    }
}

fn window_text(hwnd: HWND) -> Vec<u16> {
    // SAFETY: our own window; the buffer outlives the call.
    unsafe {
        let mut text = vec![0u16; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
        let length = GetWindowTextW(hwnd, &mut text).max(0) as usize;
        text.truncate(length);
        text
    }
}

/// Sets a window's text, only when it changed (no flicker every tick).
fn set_text(hwnd: HWND, text: &str) {
    let chars = wide(text);
    if window_text(hwnd).as_slice() == &chars[..chars.len() - 1] {
        return;
    }
    // SAFETY: our own window; the text outlives the call.
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(chars.as_ptr()));
    }
}

/// The window size whose client area is `width` x `height` at `dpi`.
fn outer_size(hwnd: HWND, width: i32, height: i32, dpi: u32) -> (i32, i32) {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // SAFETY: plain queries on our own window's styles.
    unsafe {
        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        let ex_style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let _ = AdjustWindowRectExForDpi(&mut rect, style, false, ex_style, dpi);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

fn window_size(hwnd: HWND) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: our own window.
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

const QUIET_BUTTON: PCWSTR = w!("FreefallQuietButton");

static CLASSES: OnceLock<Result<(), String>> = OnceLock::new();
/// The BUTTON class's own procedure: quiet buttons pass it all but the
/// left button and the keys.
static BUTTON_PROC: OnceLock<WNDPROC> = OnceLock::new();

fn register_classes() -> Result<(), String> {
    CLASSES.get_or_init(register).clone()
}

fn register() -> Result<(), String> {
    let hinstance = instance();
    // SAFETY: class registration for this process; every name and procedure
    // is static.
    unsafe {
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let face = HBRUSH((COLOR_BTNFACE.0 + 1) as isize as *mut _);
        let class = |name: PCWSTR, proc: WNDPROC, background: HBRUSH, extra: i32| WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: hinstance,
            lpszClassName: name,
            hCursor: cursor,
            hbrBackground: background,
            cbWndExtra: extra,
            ..Default::default()
        };
        // Quiet buttons: the system BUTTON (same look, same extra bytes)
        // with the mouse handled in quiet_button_proc.
        let mut button = WNDCLASSW::default();
        GetClassInfoW(None, w!("BUTTON"), &mut button).map_err(|e| format!("cannot read the button class: {e}"))?;
        let _ = BUTTON_PROC.set(button.lpfnWndProc);
        button.lpfnWndProc = Some(quiet_button_proc);
        button.hInstance = hinstance;
        button.lpszClassName = QUIET_BUTTON;
        for wc in [
            class(w!("FreefallConsent"), Some(consent_proc), face, 0),
            class(w!("FreefallStatus"), Some(status_proc), face, 0),
            class(w!("FreefallConfirm"), Some(confirm_proc), face, 0),
            class(w!("FreefallPill"), Some(pill_proc), HBRUSH::default(), PILL_EXTRA_BYTES),
            button,
        ] {
            if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(format!(
                    "cannot register a window class: {}",
                    windows::core::Error::from_thread()
                ));
            }
        }
    }
    Ok(())
}

/// What every window here does with a click, its X and a DPI change.
fn common(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    match msg {
        // Only a quiet button's BN_CLICKED while its own click delivers it
        // (lparam is the button). Any other WM_COMMAND, posted or sent by
        // another program, does nothing.
        WM_COMMAND => {
            if hiword(wparam.0) == BN_CLICKED as u16 && own_click(hwnd, HWND(lparam.0 as *mut _)) {
                // The input that clicked it: read now, before the next GetMessageW.
                // SAFETY: a plain query about this thread's last input message.
                let extra = unsafe { GetMessageExtraInfo() }.0 as usize;
                push(Event::Click {
                    window: hwnd,
                    id: loword(wparam.0),
                    extra,
                    at: Instant::now(),
                });
            }
            Some(LRESULT(0))
        }
        WM_CLOSE => {
            push(Event::Close(hwnd));
            Some(LRESULT(0))
        }
        WM_DPICHANGED if lparam.0 != 0 => {
            // SAFETY: for WM_DPICHANGED, lparam points to the suggested
            // window rectangle, which Windows asks to take at once.
            unsafe {
                let r = *(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            push(Event::Dpi(hwnd));
            Some(LRESULT(0))
        }
        _ => None,
    }
}

/// Whether a BN_CLICKED from `button` is the click [`notify_click`]
/// delivers right now, on this thread, to that button's own window.
fn own_click(window: HWND, button: HWND) -> bool {
    if !in_flight(CLICK_IN_FLIGHT.get(), button) {
        return false;
    }
    // SAFETY: plain queries about the message being handled and our own button.
    unsafe { !InSendMessage().as_bool() && GetParent(button).is_ok_and(|parent| parent == window) }
}

/// The click in flight is `button`'s, a real button.
fn in_flight(delivering: Option<HWND>, button: HWND) -> bool {
    !button.is_invalid() && delivering == Some(button)
}

extern "system" fn consent_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = common(hwnd, msg, wparam, lparam) {
        return result;
    }
    if msg == WM_KEYDOWN && wparam.0 == usize::from(VK_ESCAPE.0) {
        // Esc is Cancel, like the X.
        push(Event::Close(hwnd));
        return LRESULT(0);
    }
    // SAFETY: default handling for everything else.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

extern "system" fn status_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = common(hwnd, msg, wparam, lparam) {
        return result;
    }
    if msg == WM_MOUSEACTIVATE {
        // Clicked (Stop, Resume), it stays inactive: the app the agent drives
        // keeps the focus, so the agent's keys are not refused for it.
        return LRESULT(MA_NOACTIVATE as isize);
    }
    // SAFETY: default handling for everything else.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

extern "system" fn confirm_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = common(hwnd, msg, wparam, lparam) {
        return result;
    }
    if msg == WM_MOUSEACTIVATE {
        // Clicked, it stays inactive: the app the agent drives keeps the focus.
        return LRESULT(MA_NOACTIVATE as isize);
    }
    // SAFETY: default handling for everything else.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

extern "system" fn pill_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // Every click goes to the window below.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            paint_pill(hwnd);
            LRESULT(0)
        }
        // The pill goes away with the status UI only.
        WM_CLOSE => LRESULT(0),
        WM_DPICHANGED => common(hwnd, msg, wparam, lparam).unwrap_or(LRESULT(0)),
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint_pill(hwnd: HWND) {
    let mut text = window_text(hwnd);
    // SAFETY: WM_PAINT on our own window: BeginPaint and EndPaint pair up,
    // the brush made here is deleted here, the font is the pill's own.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        let stopped = GetWindowLongPtrW(hwnd, PILL_STOPPED) != 0;
        let brush = CreateSolidBrush(if stopped { PILL_OFF } else { PILL_ON });
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush.into());
        let old = SelectObject(dc, HFONT(GetWindowLongPtrW(hwnd, PILL_FONT) as *mut _).into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, PILL_INK);
        // Clear of the round ends.
        let inset = (rect.bottom - rect.top) / 2;
        rect.left += inset;
        rect.right -= inset;
        DrawTextW(
            dc,
            &mut text,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(dc, old);
        let _ = EndPaint(hwnd, &ps);
    }
}

/// The BUTTON class, mouse only. It never takes the keyboard focus: a
/// focused button answers Space, and taking the focus would activate a
/// confirmation window, pulling the focus off the app the agent drives.
/// A press and a release on the button click it when both are real input
/// ([`real_mouse_input`]). Every key does nothing, and so do BM_CLICK
/// (which UI Automation's Invoke and other programs send) and a mouse
/// message posted to the button or sent from another thread.
extern "system" fn quiet_button_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: messages to our own button, on its thread.
    unsafe {
        match msg {
            BM_CLICK | WM_KEYFIRST..=WM_KEYLAST => LRESULT(0),
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP if !real_mouse_input() => LRESULT(0),
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                SetCapture(hwnd);
                pushed(hwnd, true);
                LRESULT(0)
            }
            WM_MOUSEMOVE if GetCapture() == hwnd => {
                pushed(hwnd, on_button(hwnd, lparam));
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                if GetCapture() == hwnd {
                    let clicked = on_button(hwnd, lparam);
                    // WM_CAPTURECHANGED lets the button up.
                    let _ = ReleaseCapture();
                    if clicked {
                        notify_click(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                pushed(hwnd, false);
                LRESULT(0)
            }
            _ => match BUTTON_PROC.get().copied().flatten() {
                Some(proc) => CallWindowProcW(Some(proc), hwnd, msg, wparam, lparam),
                None => DefWindowProcW(hwnd, msg, wparam, lparam),
            },
        }
    }
}

/// Whether the mouse message being handled is real input: it came through
/// this thread's input queue from a device, the user's own or one a
/// remote-control tool such as AnyDesk injects. A message that another
/// program posted (to forge a click) or sent has none.
fn real_mouse_input() -> bool {
    let mut source = INPUT_MESSAGE_SOURCE::default();
    // SAFETY: plain queries about the message this thread is handling;
    // source outlives the call.
    let known = unsafe { !InSendMessage().as_bool() && GetCurrentInputMessageSource(&mut source).is_ok() };
    from_a_device(known.then_some(source))
}

/// The source Windows gives for the input message being handled names a
/// device (mouse, touch, pen or touchpad, real or injected). A posted or
/// sent message has none (IMDT_UNAVAILABLE), and no source is no device.
fn from_a_device(source: Option<INPUT_MESSAGE_SOURCE>) -> bool {
    source.is_some_and(|source| source.deviceType != IMDT_UNAVAILABLE)
}

/// Shows the button pressed or not.
fn pushed(button: HWND, on: bool) {
    // SAFETY: our own button.
    unsafe { SendMessageW(button, BM_SETSTATE, Some(WPARAM(usize::from(on))), None) };
}

/// The mouse message's point is on the button.
fn on_button(button: HWND, lparam: LPARAM) -> bool {
    let x = i32::from((lparam.0 & 0xFFFF) as u16 as i16);
    let y = i32::from(((lparam.0 >> 16) & 0xFFFF) as u16 as i16);
    let mut rect = RECT::default();
    // SAFETY: our own button.
    unsafe {
        let _ = GetClientRect(button, &mut rect);
    }
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

/// The parent hears BN_CLICKED, as from any button, while the click's
/// input message is still this thread's last one. It takes it because
/// [`CLICK_IN_FLIGHT`] names the button meanwhile.
fn notify_click(button: HWND) {
    // SAFETY: our own button and its parent window, on this thread.
    unsafe {
        let id = GetDlgCtrlID(button) as usize & 0xFFFF;
        if let Ok(parent) = GetParent(button) {
            let _delivering = InFlight::new(button);
            SendMessageW(
                parent,
                WM_COMMAND,
                Some(WPARAM(id | ((BN_CLICKED as usize) << 16))),
                Some(LPARAM(button.0 as isize)),
            );
        }
    }
}

/// Names `button` in [`CLICK_IN_FLIGHT`] until dropped.
struct InFlight;

impl InFlight {
    fn new(button: HWND) -> InFlight {
        CLICK_IN_FLIGHT.set(Some(button));
        InFlight
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        CLICK_IN_FLIGHT.set(None);
    }
}

/// A top-level window this module made; destroyed when dropped, its child
/// controls with it.
struct Window {
    hwnd: HWND,
    /// When the user could first see it: clicks are refused for SETTLE_MS.
    shown: Instant,
}

impl Window {
    /// Made hidden at the primary work area's corner, so its DPI is the
    /// primary monitor's until it is laid out and shown; left out of
    /// capture (unless the user chose to show it) before it can ever show.
    fn new(ex_style: WINDOW_EX_STYLE, class: PCWSTR, title: &str, style: WINDOW_STYLE) -> Result<Window, String> {
        register_classes()?;
        let (_, work) = primary();
        let title = wide(title);
        // SAFETY: a window of a class registered above, on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                class,
                PCWSTR(title.as_ptr()),
                style,
                work.left,
                work.top,
                1,
                1,
                None,
                None,
                Some(instance()),
                None,
            )
        }
        .map_err(|e| format!("cannot create a window: {e}"))?;
        hide_from_capture(hwnd);
        Ok(Window {
            hwnd,
            shown: Instant::now(),
        })
    }

    /// A child control: a STATIC, or a quiet button with its `id`. The
    /// window's layout places it.
    fn child(&self, class: PCWSTR, text: &str, style: u32, id: u16) -> Result<HWND, String> {
        let text = wide(text);
        // SAFETY: a child control of our own window, on its thread.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(text.as_ptr()),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                0,
                0,
                0,
                0,
                Some(self.hwnd),
                Some(HMENU(usize::from(id) as *mut _)),
                Some(instance()),
                None,
            )
        }
        .map_err(|e| format!("cannot create a control: {e}"))
    }

    /// The size for a client area of `width` x `height`; it keeps its place.
    fn resize_client(&self, width: i32, height: i32, dpi: u32) {
        let (w, h) = outer_size(self.hwnd, width, height, dpi);
        // SAFETY: our own window.
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    fn destroy(&mut self) {
        if !self.hwnd.is_invalid() {
            // SAFETY: our own window, on the thread that made it.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND::default();
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// The consent window: centred on the primary monitor, on top of
/// everything, the question's yes button then its no button.
struct ConsentWindow {
    window: Window,
    fonts: Fonts,
    heading: HWND,
    body: HWND,
    allow: HWND,
    cancel: HWND,
    title_text: String,
    body_text: String,
    allow_text: String,
    cancel_text: String,
}

impl ConsentWindow {
    fn open(text: &ConsentText) -> Result<ConsentWindow, String> {
        let window = Window::new(
            WS_EX_TOPMOST,
            w!("FreefallConsent"),
            &text.title,
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
        )?;
        let wrapped = SS_NOPREFIX | SS_EDITCONTROL;
        let mut consent = ConsentWindow {
            heading: window.child(w!("STATIC"), &text.title, wrapped, 0)?,
            body: window.child(w!("STATIC"), &text.body, wrapped, 0)?,
            allow: window.child(QUIET_BUTTON, &text.allow, 0, ID_ALLOW)?,
            cancel: window.child(QUIET_BUTTON, &text.cancel, 0, ID_REFUSE)?,
            fonts: Fonts::new(dpi_of(window.hwnd)),
            title_text: text.title.clone(),
            body_text: text.body.clone(),
            allow_text: text.allow.clone(),
            cancel_text: text.cancel.clone(),
            window,
        };
        consent.layout();
        consent.show();
        Ok(consent)
    }

    fn layout(&mut self) {
        let hwnd = self.window.hwnd;
        let dpi = dpi_of(hwnd);
        let old = self.fonts.refresh(dpi);
        set_font(self.heading, self.fonts.bold);
        for control in [self.body, self.allow, self.cancel] {
            set_font(control, self.fonts.normal);
        }
        drop(old);
        let px = |dips| scale(dips, dpi);
        let (normal, bold) = (self.fonts.normal, self.fonts.bold);
        let (width, margin, gap, bh) = (px(CONSENT_WIDTH), px(16), px(8), px(30));
        let inner = width - 2 * margin;
        let line = line_height(normal);
        let heading = measure(bold, &self.title_text, inner, WRAPPED).1.max(line);
        // Both buttons as wide as the wider label needs (labels are short),
        // half the row at most.
        let label = |text: &str| measure(normal, text, 0, DT_SINGLELINE).0 + px(24);
        let bw = label(&self.allow_text)
            .max(label(&self.cancel_text))
            .max(px(104))
            .min((inner - gap) / 2);
        // The body as tall as the primary work area lets it be: a longer one
        // loses its middle, marked, never its end.
        let (_, work) = primary();
        let chrome = outer_size(hwnd, width, 0, dpi).1;
        let room = (work.bottom - work.top - chrome - (2 * margin + heading + px(8 + 16) + bh)).max(line);
        let body_text = fit_middle(&self.body_text, KEEP_TAIL, |text| {
            let (w, h) = measure(normal, text, inner, WRAPPED);
            w <= inner && h <= room
        });
        set_text(self.body, &body_text);
        let body = measure(normal, &body_text, inner, WRAPPED).1.max(line);
        let mut y = margin;
        place(self.heading, margin, y, inner, heading);
        y += heading + px(8);
        place(self.body, margin, y, inner, body);
        y += body + px(16);
        place(self.allow, width - margin - 2 * bw - gap, y, bw, bh);
        place(self.cancel, width - margin - bw, y, bw, bh);
        self.window.resize_client(width, y + bh + margin, dpi);
    }

    fn show(&mut self) {
        let hwnd = self.window.hwnd;
        let (_, work) = primary();
        let (w, h) = window_size(hwnd);
        let x = (work.left + (work.right - work.left - w) / 2).max(work.left);
        let y = (work.top + (work.bottom - work.top - h) / 2).max(work.top);
        // SAFETY: our own window: on top of everything, then in front.
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, 0, 0, SWP_NOSIZE | SWP_SHOWWINDOW);
            let _ = SetForegroundWindow(hwnd);
        }
        self.window.shown = Instant::now();
    }

    /// Runs this thread's messages until the user answers: true only for an
    /// accepted click on Allow. WM_QUIT is put back and counts as Cancel.
    fn answer(&mut self) -> bool {
        let mut msg = MSG::default();
        loop {
            while let Some(event) = pop() {
                match event {
                    Event::Click { window, id, extra, at }
                        if window == self.window.hwnd && accept_click(extra, ms_between(self.window.shown, at)) =>
                    {
                        match id {
                            ID_ALLOW => return true,
                            ID_REFUSE => return false,
                            _ => {}
                        }
                    }
                    Event::Close(window) if window == self.window.hwnd => return false,
                    Event::Dpi(window) if window == self.window.hwnd => self.layout(),
                    _ => {}
                }
            }
            // SAFETY: this thread's message loop while the window shows;
            // -1 (an error) ends it, never spins.
            match hooks::pumped(unsafe { GetMessageW(&mut msg, None, 0, 0) }.0) {
                // SAFETY: a message this thread just received.
                Pumped::Message => unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                },
                Pumped::Quit => {
                    // SAFETY: posts WM_QUIT back for the loop further out.
                    unsafe { PostQuitMessage(msg.wParam.0 as i32) };
                    return false;
                }
                Pumped::Failed => return false,
            }
        }
    }
}

/// The status window: a normal window (not on top, can be minimized) with
/// the Drive state, the brain's label, a status line, the recipients, and
/// Stop, Resume, Quit. It never takes the focus by itself, nor when its
/// buttons are clicked; only a fatal error brings it in front.
struct StatusWindow {
    window: Window,
    fonts: Fonts,
    heading: HWND,
    label: HWND,
    status: HWND,
    recipients: HWND,
    stop: HWND,
    resume: HWND,
    quit: HWND,
}

impl StatusWindow {
    fn open() -> Result<StatusWindow, String> {
        let window = Window::new(
            WINDOW_EX_STYLE(0),
            w!("FreefallStatus"),
            "Freefall",
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        )?;
        let text = |text: &str| window.child(w!("STATIC"), text, SS_NOPREFIX, 0);
        let button = |text: &str, id| window.child(QUIET_BUTTON, text, 0, id);
        let mut status = StatusWindow {
            heading: text(DRIVE_ON)?,
            label: text("")?,
            status: text("")?,
            recipients: text("")?,
            stop: button("Stop", ID_STOP)?,
            resume: button("Resume", ID_RESUME)?,
            quit: button("Quit", ID_QUIT)?,
            fonts: Fonts::new(dpi_of(window.hwnd)),
            window,
        };
        status.layout();
        Ok(status)
    }

    fn layout(&mut self) {
        let hwnd = self.window.hwnd;
        let dpi = dpi_of(hwnd);
        let old = self.fonts.refresh(dpi);
        set_font(self.heading, self.fonts.bold);
        for control in [
            self.label,
            self.status,
            self.recipients,
            self.stop,
            self.resume,
            self.quit,
        ] {
            set_font(control, self.fonts.normal);
        }
        drop(old);
        let px = |dips| scale(dips, dpi);
        let (width, margin) = (px(STATUS_WIDTH), px(12));
        let inner = width - 2 * margin;
        let line = line_height(self.fonts.normal);
        let mut y = margin;
        for (control, lines) in [
            (self.heading, 1),
            (self.label, 1),
            (self.status, 2),
            (self.recipients, 3),
        ] {
            place(control, margin, y, inner, lines * line);
            y += lines * line + px(4);
        }
        y += px(6);
        let (bw, bh) = (px(88), px(28));
        place(self.stop, margin, y, bw, bh);
        place(self.resume, margin + bw + px(8), y, bw, bh);
        // Quit stands apart from Stop and Resume.
        place(self.quit, width - margin - bw, y, bw, bh);
        self.window.resize_client(width, y + bh + margin, dpi);
    }

    /// Shown at the bottom left of the primary work area, away from the pill
    /// and the confirmations (top centre), above the other windows but
    /// without taking the focus: the app the agent drives keeps it, and the
    /// agent's keys still go there.
    fn show(&mut self) {
        let hwnd = self.window.hwnd;
        let (_, work) = primary();
        let (_, h) = window_size(hwnd);
        let margin = scale(16, dpi_of(hwnd));
        // SAFETY: our own window; None puts it at the top (HWND_TOP).
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                work.left + margin,
                (work.bottom - margin - h).max(work.top),
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        self.window.shown = Instant::now();
    }

    /// Back on screen, and in front if Windows lets it, after a fatal error.
    fn bring_forward(&mut self) {
        let hwnd = self.window.hwnd;
        // SAFETY: our own window.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        self.window.shown = Instant::now();
    }
}

/// The "Drive on" pill: top centre of the primary work area, on top of
/// everything, mostly opaque, red once Drive stopped. Every click goes
/// through it and it never takes the focus.
struct PillWindow {
    window: Window,
    fonts: Fonts,
    text: String,
    stopped: bool,
    hidden: bool,
}

impl PillWindow {
    fn open() -> Result<PillWindow, String> {
        let window = Window::new(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("FreefallPill"),
            "Freefall",
            WS_POPUP,
        )?;
        // SAFETY: our own layered window; it shows once this is set.
        unsafe {
            let _ = SetLayeredWindowAttributes(window.hwnd, COLORREF(0), PILL_ALPHA, LWA_ALPHA);
        }
        let fonts = Fonts::new(dpi_of(window.hwnd));
        Ok(PillWindow {
            window,
            fonts,
            text: String::new(),
            stopped: false,
            hidden: false,
        })
    }

    fn set(&mut self, text: &str, stopped: bool) {
        if self.text == text && self.stopped == stopped {
            return;
        }
        self.text = text.to_string();
        self.stopped = stopped;
        set_text(self.window.hwnd, text);
        // SAFETY: the pill's own extra bytes, read when it paints.
        unsafe { SetWindowLongPtrW(self.window.hwnd, PILL_STOPPED, isize::from(stopped)) };
        self.layout();
        // SAFETY: our own window.
        unsafe {
            let _ = InvalidateRect(Some(self.window.hwnd), None, false);
        }
    }

    fn layout(&mut self) {
        let hwnd = self.window.hwnd;
        let dpi = dpi_of(hwnd);
        let old = self.fonts.refresh(dpi);
        // SAFETY: the pill paints with this font, which lives as long as it.
        unsafe { SetWindowLongPtrW(hwnd, PILL_FONT, self.fonts.bold.0 as isize) };
        drop(old);
        let px = |dips| scale(dips, dpi);
        let (monitor, work) = primary();
        let height = pill_height(self.fonts.bold, dpi);
        let widest = (monitor.right - monitor.left - px(32)).max(px(160));
        let text_width = measure(self.fonts.bold, &self.text, 0, DT_SINGLELINE).0;
        let width = (text_width + height + px(8)).clamp(px(160), widest);
        let x = work.left + (work.right - work.left - width) / 2;
        // SAFETY: our own window; the window owns the region once it is set.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                work.top + px(PILL_TOP),
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let round = CreateRoundRectRgn(0, 0, width + 1, height + 1, height, height);
            if !round.is_invalid() && SetWindowRgn(hwnd, Some(round), true) == 0 {
                let _ = DeleteObject(round.into());
            }
        }
    }

    fn show(&self) {
        if self.hidden {
            return;
        }
        // SAFETY: our own window: on top, shown without taking the focus.
        unsafe {
            let _ = SetWindowPos(
                self.window.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    /// Drive is not on any more (a fatal error): the pill must not say it is.
    fn hide(&mut self) {
        self.hidden = true;
        // SAFETY: our own window.
        unsafe {
            let _ = ShowWindow(self.window.hwnd, SW_HIDE);
        }
    }
}

/// One confirmation: "Freefall wants to:", the summary, the countdown, then
/// Allow and Deny. Top centre of the primary work area, just below the
/// pill, where Windows' notifications (bottom right) never cover it; on
/// top, never activated (a click leaves the focus where it is); it beeps
/// once as it opens.
struct ConfirmWindow {
    window: Window,
    fonts: Fonts,
    /// PROMPT_OPEN while it lives; dropped after the window (field order).
    _prompt: PromptGuard,
    id: String,
    slot: usize,
    deadline: Instant,
    summary_text: String,
    title: HWND,
    summary: HWND,
    countdown: HWND,
    allow: HWND,
    deny: HWND,
}

impl ConfirmWindow {
    fn open(id: String, summary: &str, slot: usize, deadline: Instant) -> Result<ConfirmWindow, String> {
        // Up before the window can show; dropped last on an error below.
        let prompt = PromptGuard::open();
        let window = Window::new(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("FreefallConfirm"),
            "Freefall",
            WS_POPUP | WS_BORDER,
        )?;
        let summary_text = summary_text(summary);
        let left = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
        let mut confirm = ConfirmWindow {
            title: window.child(w!("STATIC"), WANTS_TO, SS_NOPREFIX, 0)?,
            summary: window.child(w!("STATIC"), &summary_text, SS_NOPREFIX | SS_EDITCONTROL, 0)?,
            countdown: window.child(w!("STATIC"), &countdown_label(left), SS_NOPREFIX, 0)?,
            allow: window.child(QUIET_BUTTON, "Allow", 0, ID_ALLOW)?,
            deny: window.child(QUIET_BUTTON, "Deny", 0, ID_REFUSE)?,
            fonts: Fonts::new(dpi_of(window.hwnd)),
            _prompt: prompt,
            id,
            slot,
            deadline,
            summary_text,
            window,
        };
        confirm.layout();
        confirm.show();
        // Once, as it opens: a question waits at the top of the screen.
        // SAFETY: asks Windows to play its exclamation sound; returns at once.
        unsafe {
            let _ = MessageBeep(MB_ICONEXCLAMATION);
        }
        Ok(confirm)
    }

    fn layout(&mut self) {
        let hwnd = self.window.hwnd;
        let dpi = dpi_of(hwnd);
        let old = self.fonts.refresh(dpi);
        set_font(self.title, self.fonts.bold);
        for control in [self.summary, self.countdown, self.allow, self.deny] {
            set_font(control, self.fonts.normal);
        }
        drop(old);
        let px = |dips| scale(dips, dpi);
        let (width, margin) = (px(CONFIRM_WIDTH), px(12));
        let inner = width - 2 * margin;
        let normal = self.fonts.normal;
        let line = line_height(normal);
        // At most SUMMARY_LINES lines: a longer summary loses its middle,
        // marked, never its end (the target and the keys held).
        let shown = fit_middle(&self.summary_text, KEEP_TAIL, |text| {
            let (w, h) = measure(normal, text, inner, WRAPPED);
            w <= inner && h <= SUMMARY_LINES * line
        });
        set_text(self.summary, &shown);
        let summary = measure(normal, &shown, inner, WRAPPED)
            .1
            .clamp(line, SUMMARY_LINES * line);
        let mut y = margin;
        place(self.title, margin, y, inner, line);
        y += line + px(4);
        place(self.summary, margin, y, inner, summary);
        y += summary + px(6);
        place(self.countdown, margin, y, inner, line);
        y += line + px(10);
        let (bw, bh, gap) = (px(88), px(28), px(8));
        place(self.allow, width - margin - 2 * bw - gap, y, bw, bh);
        place(self.deny, width - margin - bw, y, bw, bh);
        let size = outer_size(hwnd, width, y + bh + margin, dpi);
        // One slot per open confirmation, each as tall as the tallest can
        // be, stacked down from just below the pill.
        let step = (SUMMARY_LINES + 2) * line + 2 * margin + px(4 + 6 + 10 + CONFIRM_GAP) + bh + 2;
        let (_, work) = primary();
        let first = work.top + px(PILL_TOP) + pill_height(self.fonts.bold, dpi) + px(CONFIRM_GAP);
        let (x, y) = confirm_origin(work, size, first, step, self.slot);
        // SAFETY: our own window.
        unsafe {
            let _ = SetWindowPos(hwnd, None, x, y, size.0, size.1, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    fn show(&mut self) {
        // SAFETY: our own window: on top, shown without taking the focus.
        unsafe {
            let _ = SetWindowPos(
                self.window.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        self.window.shown = Instant::now();
    }

    fn show_countdown(&self, left_s: f64) {
        set_text(self.countdown, &countdown_label(left_s));
    }
}

/// Why the status UI ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The user quit (Quit, or the status window's X).
    Quit,
    /// The app closed the updates channel.
    Disconnected,
    /// The message loop ended (WM_QUIT, an error, no timer).
    Ended,
}

/// The status UI's state, on the thread that runs it.
struct StatusUi {
    updates: Receiver<UiUpdate>,
    commands: Sender<UiCommand>,
    status: StatusWindow,
    pill: PillWindow,
    confirms: Vec<ConfirmWindow>,
    label: String,
    status_text: String,
    recipients: String,
    /// Why Drive stopped, while it is stopped.
    stopped: Option<String>,
    fatal: Option<String>,
    end: Option<End>,
}

fn open_windows() -> Result<(StatusWindow, PillWindow), String> {
    Ok((StatusWindow::open()?, PillWindow::open()?))
}

impl StatusUi {
    fn handle_events(&mut self) {
        while self.end.is_none() {
            let Some(event) = pop() else {
                break;
            };
            match event {
                Event::Tick => self.tick(),
                Event::Click { window, id, extra, at } => self.click(window, id, extra, at),
                Event::Close(window) => self.close(window),
                Event::Dpi(window) => self.dpi_changed(window),
            }
        }
    }

    fn tick(&mut self) {
        for _ in 0..UPDATES_PER_TICK {
            match self.updates.try_recv() {
                Ok(update) => self.update(update),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.finish(End::Disconnected);
                    return;
                }
            }
            if self.end.is_some() {
                return;
            }
        }
        self.count_down();
    }

    fn update(&mut self, update: UiUpdate) {
        match update {
            UiUpdate::Label(label) => {
                self.label = label;
                self.refresh();
            }
            UiUpdate::Status(status) => {
                self.status_text = status;
                self.refresh();
            }
            UiUpdate::Recipients(recipients) => {
                self.recipients = recipients;
                self.refresh();
            }
            UiUpdate::Confirm {
                confirm_id,
                summary,
                countdown_s,
            } => self.ask(confirm_id, &summary, countdown_s),
            // Settled elsewhere: the window goes, nothing is sent.
            UiUpdate::ConfirmClosed { confirm_id } => self.confirms.retain(|c| c.id != confirm_id),
            UiUpdate::Stopped(reason) => self.stop(reason),
            UiUpdate::Resumed => {
                if self.fatal.is_none() {
                    self.stopped = None;
                    self.refresh();
                }
            }
            UiUpdate::Fatal(message) => self.fail(message),
        }
    }

    fn click(&mut self, window: HWND, id: u16, extra: usize, at: Instant) {
        if window == self.status.window.hwnd {
            if accept_click(extra, ms_between(self.status.window.shown, at)) {
                match id {
                    ID_STOP => self.user_stop(),
                    ID_RESUME => self.user_resume(),
                    ID_QUIT => self.finish(End::Quit),
                    _ => {}
                }
            }
        } else if let Some(index) = self.confirms.iter().position(|c| c.window.hwnd == window)
            && accept_click(extra, ms_between(self.confirms[index].window.shown, at))
        {
            match id {
                ID_ALLOW => self.settle(index, true),
                ID_REFUSE => self.settle(index, false),
                _ => {}
            }
        }
    }

    /// The X: Quit for the status window, Deny for a confirmation.
    fn close(&mut self, window: HWND) {
        if window == self.status.window.hwnd {
            self.finish(End::Quit);
        } else if let Some(index) = self.confirms.iter().position(|c| c.window.hwnd == window) {
            self.settle(index, false);
        }
    }

    fn dpi_changed(&mut self, window: HWND) {
        if window == self.status.window.hwnd {
            self.status.layout();
        } else if window == self.pill.window.hwnd {
            self.pill.layout();
        } else if let Some(confirm) = self.confirms.iter_mut().find(|c| c.window.hwnd == window) {
            confirm.layout();
        }
    }

    fn user_stop(&mut self) {
        if self.fatal.is_none() && self.stopped.is_none() {
            let _ = self.commands.send(UiCommand::Stop);
            // Stopped here at once (the safe side); the app's Stopped follows.
            self.stop(STOPPED_HERE.to_string());
        }
    }

    fn user_resume(&mut self) {
        // Drive is on again only once the app says Resumed.
        if self.fatal.is_none() && self.stopped.is_some() {
            let _ = self.commands.send(UiCommand::Resume);
        }
    }

    fn stop(&mut self, reason: String) {
        if self.fatal.is_some() {
            return;
        }
        // Nothing may be approved once Drive stopped.
        self.deny_all();
        self.stopped = Some(reason);
        self.refresh();
    }

    fn fail(&mut self, message: String) {
        self.deny_all();
        self.fatal = Some(message);
        self.pill.hide();
        self.refresh();
        self.status.bring_forward();
    }

    /// A window for a confirmation, or a Deny when none may show.
    fn ask(&mut self, confirm_id: String, summary: &str, countdown_s: f64) {
        if self.confirms.iter().any(|c| c.id == confirm_id) {
            return;
        }
        let wait = countdown_ms(countdown_s);
        if self.fatal.is_some() || self.stopped.is_some() || wait == 0 {
            // Stopped, failed, or no time to answer: no.
            let _ = self.commands.send(UiCommand::Confirm {
                confirm_id,
                approved: false,
            });
            return;
        }
        let used: Vec<usize> = self.confirms.iter().map(|c| c.slot).collect();
        let deadline = Instant::now() + Duration::from_millis(wait);
        match ConfirmWindow::open(confirm_id.clone(), summary, free_slot(&used), deadline) {
            Ok(confirm) => self.confirms.push(confirm),
            // A question the user cannot see is a no.
            Err(_) => {
                let _ = self.commands.send(UiCommand::Confirm {
                    confirm_id,
                    approved: false,
                });
            }
        }
    }

    /// Closes confirmation `index`, then sends its answer: the window and
    /// PROMPT_OPEN go first, so an approved step is not refused for them.
    fn settle(&mut self, index: usize, approved: bool) {
        let confirm = self.confirms.remove(index);
        let confirm_id = confirm.id.clone();
        drop(confirm);
        let _ = self.commands.send(UiCommand::Confirm { confirm_id, approved });
    }

    fn deny_all(&mut self) {
        while !self.confirms.is_empty() {
            self.settle(0, false);
        }
    }

    /// Denies what timed out (no answer is a no) and updates the rest.
    fn count_down(&mut self) {
        let now = Instant::now();
        let mut index = 0;
        while index < self.confirms.len() {
            let left = self.confirms[index].deadline.saturating_duration_since(now);
            if left.is_zero() {
                self.settle(index, false);
            } else {
                self.confirms[index].show_countdown(left.as_secs_f64());
                index += 1;
            }
        }
    }

    fn refresh(&mut self) {
        let stopped = self.stopped.is_some();
        let fatal = self.fatal.is_some();
        let hidden = !CAPTURE_EXPOSED.load(Ordering::SeqCst);
        let window = &self.status;
        set_text(window.heading, heading(stopped, fatal));
        set_text(window.label, &label_line(&self.label));
        set_text(
            window.status,
            &status_line(self.fatal.as_deref().unwrap_or(&self.status_text), hidden),
        );
        set_text(window.recipients, &visible(&self.recipients));
        enable(window.stop, !fatal && !stopped);
        enable(window.resume, !fatal && stopped);
        if !fatal {
            let label = self.stopped.as_deref().unwrap_or(&self.label);
            self.pill.set(&pill_text(label, stopped), stopped);
        }
    }

    /// The end: any open confirmation is denied (closing one is a no), the
    /// windows go, and the app hears Quit.
    fn finish(&mut self, end: End) {
        if self.end.is_some() {
            return;
        }
        self.end = Some(end);
        self.deny_all();
        self.pill.window.destroy();
        self.status.window.destroy();
        let _ = self.commands.send(UiCommand::Quit);
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_SPACE;
    use windows::Win32::UI::Input::{
        IMDT_MOUSE, IMDT_PEN, IMDT_TOUCH, IMDT_TOUCHPAD, IMO_HARDWARE, IMO_INJECTED, IMO_SYSTEM, IMO_UNAVAILABLE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW, PostMessageW, WM_CHAR, WM_KEYUP};

    use super::*;

    #[test]
    fn only_the_users_clicks_after_the_settle_time_count() {
        assert!(accept_click(0, SETTLE_MS));
        assert!(accept_click(0, 60_000));
        assert!(!accept_click(0, SETTLE_MS - 1), "aimed at what was there before");
        assert!(!accept_click(0, 0));
        let ours = EVENT_TAG as usize;
        assert_eq!(ours, crate::keys::EXTRA_INFO, "the tag the input backend posts");
        assert!(!accept_click(ours, 60_000), "the agent never answers for the user");
        assert!(!accept_click(ours, 0));
        // Input another program tagged otherwise counts as the user's.
        assert!(accept_click(ours + 1, SETTLE_MS));
        assert!(accept_click(usize::MAX, SETTLE_MS));
    }

    #[test]
    fn the_countdown_rounds_up_and_stops_at_zero() {
        assert_eq!(countdown_label(60.0), "Denied in 60 s unless you click Allow.");
        assert_eq!(countdown_label(59.01), "Denied in 60 s unless you click Allow.");
        assert_eq!(countdown_label(59.0), "Denied in 59 s unless you click Allow.");
        assert_eq!(countdown_label(0.2), "Denied in 1 s unless you click Allow.");
        assert_eq!(countdown_label(0.0), "Denied in 0 s unless you click Allow.");
        assert_eq!(countdown_label(-4.0), "Denied in 0 s unless you click Allow.");
        assert_eq!(countdown_label(f64::NAN), "Denied in 0 s unless you click Allow.");
        assert_eq!(countdown_label(f64::INFINITY), "Denied in 0 s unless you click Allow.");
    }

    #[test]
    fn a_countdown_waits_a_positive_time_and_two_minutes_at_most() {
        assert_eq!(countdown_ms(60.0), 60_000);
        assert_eq!(countdown_ms(2.5), 2_500);
        assert_eq!(countdown_ms(0.0), 0);
        assert_eq!(countdown_ms(-1.0), 0);
        assert_eq!(countdown_ms(f64::NAN), 0);
        assert_eq!(countdown_ms(1e12), 120_000);
        assert_eq!(countdown_ms(f64::INFINITY), 120_000);
    }

    #[test]
    fn the_pill_says_drive_is_on_and_how_to_stop_it() {
        assert_eq!(
            pill_text("Working", false),
            "Freefall Drive on - Esc twice stops - Working"
        );
        assert_eq!(pill_text("", false), "Freefall Drive on - Esc twice stops");
        assert_eq!(pill_text("   ", false), "Freefall Drive on - Esc twice stops");
        assert_eq!(
            pill_text(" Waiting\r\nfor\tyou ", false),
            "Freefall Drive on - Esc twice stops - Waiting for you"
        );
        assert_eq!(
            pill_text("Esc pressed twice", true),
            "Freefall Drive stopped - Esc pressed twice"
        );
        assert_eq!(pill_text("", true), "Freefall Drive stopped");
        let long = pill_text(&"step ".repeat(40), false);
        let label = long.strip_prefix("Freefall Drive on - Esc twice stops - ").unwrap();
        assert!(label.ends_with("..."), "{long}");
        assert!(label.chars().count() <= PILL_LABEL_MAX, "{long}");
        let accents = pill_text(&"\u{e9}".repeat(100), false);
        assert!(accents.ends_with("..."), "cut on characters, not bytes: {accents}");
    }

    #[test]
    fn the_default_consent_names_what_drive_does_and_how_to_stop() {
        let text = default_consent_text();
        assert_eq!(text.title, "Allow Freefall to drive this PC?");
        assert_eq!(text.allow, "Allow Drive");
        assert_eq!(text.cancel, "Cancel");
        let lines: Vec<&str> = text.body.lines().collect();
        assert_eq!(
            lines,
            [
                "Drive mode lets an AI agent that uses Freefall's MCP tools (Claude, Codex, Bionic or any other, \
                 with any model) use your real mouse and keyboard on your main screen.",
                "While Freefall runs, screenshots of your main screen are sent to that agent and to the model \
                 provider it uses.",
                "- Press Esc twice at any time to stop everything.",
                "- Move the mouse or press a key while it acts to take over.",
                "- Risky steps wait for your OK in a small Freefall window at the top of the screen.",
                "- Windows running as administrator are out of its reach, and Esc may not reach Freefall while \
                 one of them is in front.",
                "Your consent lasts until you quit Freefall.",
            ]
        );
    }

    #[test]
    fn the_consent_names_no_single_agent_or_provider() {
        let body = default_consent_text().body;
        for words in [
            "Claude",
            "Codex",
            "Bionic",
            "any other",
            "any model",
            "the model provider",
        ] {
            assert!(body.contains(words), "{words}: {body}");
        }
        assert!(!body.contains("for example"), "no agent is the example: {body}");
    }

    #[test]
    fn no_text_uses_a_dash_people_cannot_type() {
        let consent = default_consent_text();
        let texts = [
            consent.title,
            consent.body,
            consent.allow,
            consent.cancel,
            DRIVE_ON.to_string(),
            DRIVE_STOPPED.to_string(),
            DRIVE_FAILED.to_string(),
            STOPPED_HERE.to_string(),
            NOT_HIDDEN.to_string(),
            WANTS_TO.to_string(),
            pill_text("Working", false),
            pill_text("Esc pressed twice", true),
            countdown_label(12.0),
            label_line(""),
            status_line("", false),
            summary_text(""),
            CUT_MARK.to_string(),
        ];
        for text in &texts {
            assert!(!text.contains(['\u{2013}', '\u{2014}']), "{text}");
        }
    }

    #[test]
    fn the_status_window_says_what_happens() {
        assert_eq!(heading(false, false), "Drive is on. Press Esc twice to stop.");
        assert!(heading(true, false).contains("Resume"));
        assert_eq!(heading(true, true), DRIVE_FAILED, "an error outranks a stop");
        assert_eq!(label_line("Working"), "Now: Working");
        assert_eq!(label_line(" "), "Now: waiting for the agent");
        assert_eq!(status_line("Connected", true), "Connected");
        assert_eq!(
            status_line("Connected", false),
            "Connected - Freefall's windows are not hidden from capture: the agent may see them"
        );
        assert_eq!(status_line(" ", false), NOT_HIDDEN);
        assert_eq!(status_line("", true), "");
    }

    #[test]
    fn a_summary_keeps_its_lines_and_drops_control_characters() {
        assert_eq!(summary_text("press enter\r\nin Chrome\u{7}"), "press enter\nin Chrome");
        assert_eq!(summary_text("  "), "(no description)");
        let long = summary_text(&"x".repeat(SUMMARY_MAX + 50));
        assert_eq!(long.chars().count(), SUMMARY_MAX, "{long}");
        assert!(long.contains(" ... "), "never a silent cut: {long}");
        assert!(long.ends_with(&"x".repeat(KEEP_TAIL)), "the end stays: {long}");
    }

    #[test]
    fn a_summary_never_shows_invisible_format_characters() {
        // A right-to-left override makes "txt.exe" read as "exe.txt".
        assert_eq!(summary_text("open \u{202E}txt.exe\u{202C} now"), "open txt.exe now");
        let invisible = [
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{200E}',
            '\u{200F}',
            '\u{202A}',
            '\u{202B}',
            '\u{202C}',
            '\u{202D}',
            '\u{202E}',
            '\u{2060}',
            '\u{2061}',
            '\u{2062}',
            '\u{2063}',
            '\u{2064}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            '\u{FEFF}',
            '\u{061C}',
            '\u{E0041}',
        ];
        for c in invisible {
            let code = c as u32;
            assert_eq!(summary_text(&format!("type a{c}b")), "type ab", "U+{code:04X}");
            assert_eq!(one_line(&format!("a{c}b"), 10), "ab", "U+{code:04X}");
            assert_eq!(status_line(&format!("a{c}b"), true), "ab", "U+{code:04X}");
            assert_eq!(visible(&format!("a{c}\nb")), "a\nb", "U+{code:04X}");
        }
        // What shows stays as it is: accents, other scripts, emoji.
        let shown = "caf\u{e9} \u{5d0}\u{5d1} \u{1F600}";
        assert_eq!(summary_text(shown), shown);
        assert_eq!(one_line("a \u{200B} b", 10), "a b", "no double space left behind");
    }

    /// Lines `text` takes at `width` characters a line, a word too long for
    /// a line broken too (as DT_EDITCONTROL does): a stand-in for DrawText.
    fn lines_at(text: &str, width: usize) -> i32 {
        text.split('\n')
            .map(|line| line.chars().count().div_ceil(width).max(1) as i32)
            .sum()
    }

    #[test]
    fn a_nine_line_summary_shows_its_last_line_and_a_mark() {
        // The review's case: every line typed is a Return, the last a command.
        let summary = "type:\necho 1\necho 2\necho 3\necho 4\necho 5\necho 6\necho 7\nrm -rf ~/Documents \
                       (the focused element is unknown)";
        let eight = |text: &str| lines_at(text, 40) <= SUMMARY_LINES;
        assert!(!eight(summary), "more than eight lines");
        let shown = fit_middle(&summary_text(summary), KEEP_TAIL, eight);
        assert!(eight(&shown), "{shown}");
        assert!(shown.contains(CUT_MARK), "never a silent cut: {shown}");
        assert!(
            shown.ends_with("\nrm -rf ~/Documents (the focused element is unknown)"),
            "{shown}"
        );
    }

    #[test]
    fn a_long_summary_keeps_its_start_and_its_end_around_a_mark() {
        let tail = " (the focused element is unknown) (held: shift)";
        let summary = format!("type \"{}\"{tail}", "word ".repeat(130));
        assert!(summary.chars().count() > 700);
        // At most SUMMARY_MAX characters first: the end stays.
        let text = summary_text(&summary);
        assert!(text.chars().count() <= SUMMARY_MAX, "{text}");
        assert!(text.starts_with("type \"word word"), "{text}");
        assert!(text.contains(" ... ") && text.ends_with(tail), "{text}");
        // Then eight lines of 50 characters: the end still stays.
        let eight = |text: &str| lines_at(text, 50) <= SUMMARY_LINES;
        let shown = fit_middle(&text, KEEP_TAIL, eight);
        assert!(eight(&shown), "{shown}");
        assert!(shown.starts_with("type \"word word"), "{shown}");
        assert!(shown.contains(" ... ") && shown.ends_with(tail), "{shown}");
        assert!(shown.chars().count() > 300, "as much of the start as fits: {shown}");
        // A word too long for a line (a URL) is cut the same way.
        let url = format!("open https://example.com/{} (target: Chrome)", "a".repeat(700));
        let text = summary_text(&url);
        assert!(text.starts_with("open https://example.com/aaa"), "{text}");
        assert!(
            text.contains(CUT_MARK) && text.ends_with("aaa (target: Chrome)"),
            "{text}"
        );
    }

    #[test]
    fn a_text_that_fits_is_never_cut() {
        assert_eq!(
            fit_middle("press enter\nin Chrome", KEEP_TAIL, |_| true),
            "press enter\nin Chrome"
        );
        assert_eq!(summary_text("press enter (target)"), "press enter (target)");
        // Nothing else fits: the mark alone, never an empty window.
        assert_eq!(fit_middle("abc", KEEP_TAIL, |s| s == CUT_MARK), CUT_MARK);
        assert_eq!(fit_middle("abc", KEEP_TAIL, |_| false), CUT_MARK);
        // Characters, not bytes.
        let accents = fit_middle(&"\u{e9}".repeat(700), 10, |s| s.chars().count() <= 100);
        assert!(accents.chars().count() <= 100, "{accents}");
        assert!(
            accents.ends_with(&"\u{e9}".repeat(10)) && accents.contains(" ... "),
            "{accents}"
        );
    }

    #[test]
    fn any_question_shows_plainly_in_the_consent_window() {
        let asked = ConsentText {
            title: "Freefall:\nwho receives\u{202E} your screen".into(),
            body: "The brain sends frames to:\r\n- api.example.com\u{200B}\n\nYes shares it. No quits.\u{7}".into(),
            allow: " Yes ".into(),
            cancel: "No".into(),
        };
        assert_eq!(
            shown_consent(&asked),
            ConsentText {
                title: "Freefall: who receives your screen".into(),
                body: "The brain sends frames to:\n- api.example.com\n\nYes shares it. No quits.".into(),
                allow: "Yes".into(),
                cancel: "No".into(),
            }
        );
        // Nothing left to show: plain words, never a blank button.
        let blank = ConsentText {
            title: "\u{200B}".into(),
            body: String::new(),
            allow: " ".into(),
            cancel: "\u{202E}".into(),
        };
        let shown = shown_consent(&blank);
        assert_eq!(
            (shown.title.as_str(), shown.allow.as_str(), shown.cancel.as_str()),
            ("Freefall", "Allow", "Cancel")
        );
        // The Drive consent shows as written.
        assert_eq!(shown_consent(&default_consent_text()), default_consent_text());
        // A very long question keeps its end (what the buttons do), marked.
        let long = ConsentText {
            body: format!("{}\nYes shares it. No quits.", "recipient, ".repeat(400)),
            ..default_consent_text()
        };
        let body = shown_consent(&long).body;
        assert!(
            body.chars().count() <= CONSENT_BODY_MAX && body.contains(CUT_MARK),
            "{body}"
        );
        assert!(body.ends_with("\nYes shares it. No quits."), "{body}");
    }

    #[test]
    fn showing_the_windows_to_screen_sharing_is_a_plain_switch() {
        for on in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(switch_on(Some(on)), "{on}");
        }
        for off in ["", "0", "false", "no", "off", "2", "enabled"] {
            assert!(!switch_on(Some(off)), "{off}");
        }
        assert!(!switch_on(None));
    }

    #[test]
    fn confirmations_open_top_centre_below_the_pill_and_stack_down() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        // At 200%, a window 360 DIP wide is 720 pixels wide.
        let (size, first, step) = ((720, 400), 80, 450);
        assert_eq!(
            confirm_origin(work, size, first, step, 0),
            (600, 80),
            "centred, below the pill"
        );
        assert_eq!(
            confirm_origin(work, size, first, step, 1),
            (600, 530),
            "the next one lower"
        );
        assert_eq!(
            confirm_origin(work, size, first, step, 2),
            (600, 632),
            "inside the work area"
        );
        assert_eq!(confirm_origin(work, size, first, step, usize::MAX), (600, 632));
        // A work area that does not start at 0 (a taskbar at the top or left).
        let shifted = RECT {
            left: 100,
            top: 48,
            right: 2020,
            bottom: 1080,
        };
        assert_eq!(confirm_origin(shifted, size, 48 + 80, step, 0), (700, 128));
        // Wider or taller than the work area: from its top left corner.
        assert_eq!(confirm_origin(work, (2000, 2000), first, step, 0), (0, 0));
    }

    #[test]
    fn confirmations_take_the_lowest_free_slot_and_never_move() {
        assert_eq!(free_slot(&[]), 0);
        assert_eq!(free_slot(&[0]), 1);
        assert_eq!(free_slot(&[0, 1]), 2);
        assert_eq!(free_slot(&[1]), 0, "the bottom slot freed up");
        assert_eq!(free_slot(&[0, 2]), 1);
        assert_eq!(free_slot(&[2, 0, 1]), 3);
    }

    #[test]
    fn sizes_follow_the_dpi() {
        assert_eq!(scale(100, 96), 100);
        assert_eq!(scale(100, 192), 200, "200%, this PC's scale");
        assert_eq!(scale(90, 144), 135);
        assert_eq!(scale(9, 120), 11);
        assert_eq!(scale(0, 192), 0);
    }

    #[test]
    fn text_on_one_line_is_cut_with_a_mark() {
        assert_eq!(one_line("a\n b\t\tc", 10), "a b c");
        assert_eq!(cut("abcdef", 6), "abcdef");
        assert_eq!(cut("abcdefg", 6), "abc...");
        assert_eq!(cut("ab   cdefg", 6), "ab...", "no space before the mark");
    }

    #[test]
    fn a_question_holds_prompt_open_until_the_last_one_closes() {
        // One switch for the whole process: the tests that touch it take turns.
        let _turn = crate::win::input::SWITCH_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let first = PromptGuard::open();
        assert!(PROMPT_OPEN.load(Ordering::SeqCst));
        let second = PromptGuard::open();
        drop(first);
        assert!(PROMPT_OPEN.load(Ordering::SeqCst), "one question is still on screen");
        drop(second);
        assert!(!PROMPT_OPEN.load(Ordering::SeqCst));
    }

    #[test]
    fn a_question_on_screen_blocks_the_input_backend() {
        let _turn = crate::win::input::SWITCH_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let blocked = &crate::win::input::INPUT_BLOCKED;
        assert!(std::ptr::eq(&PROMPT_OPEN, blocked), "one switch, two names");
        let question = PromptGuard::open();
        assert!(blocked.load(Ordering::SeqCst));
        drop(question);
        assert!(!blocked.load(Ordering::SeqCst));
    }

    #[test]
    fn only_the_button_whose_click_is_in_flight_clicks() {
        let (button, other) = (HWND(8 as *mut _), HWND(16 as *mut _));
        assert!(in_flight(Some(button), button));
        assert!(
            !in_flight(None, button),
            "a posted or sent WM_COMMAND: nothing in flight"
        );
        assert!(!in_flight(Some(other), button), "another button's click");
        assert!(!in_flight(Some(HWND::default()), HWND::default()), "no button at all");
    }

    #[test]
    fn only_input_from_a_device_clicks() {
        let source = |device, origin| {
            Some(INPUT_MESSAGE_SOURCE {
                deviceType: device,
                originId: origin,
            })
        };
        assert!(from_a_device(source(IMDT_MOUSE, IMO_HARDWARE)), "the user's mouse");
        assert!(
            from_a_device(source(IMDT_MOUSE, IMO_INJECTED)),
            "a remote tool such as AnyDesk"
        );
        assert!(from_a_device(source(IMDT_TOUCHPAD, IMO_HARDWARE)));
        assert!(from_a_device(source(IMDT_TOUCH, IMO_HARDWARE)));
        assert!(from_a_device(source(IMDT_PEN, IMO_SYSTEM)));
        assert!(
            !from_a_device(source(IMDT_UNAVAILABLE, IMO_UNAVAILABLE)),
            "posted or sent"
        );
        assert!(!from_a_device(None), "no source");
    }

    /// A consent window that never shows, with its Allow button. These tests
    /// send messages to their own windows only: no input, nothing on screen.
    fn hidden_consent() -> (Window, HWND) {
        let window = Window::new(
            WINDOW_EX_STYLE(0),
            w!("FreefallConsent"),
            "Freefall test",
            WS_OVERLAPPED,
        )
        .expect("a hidden window");
        let allow = window.child(QUIET_BUTTON, "Allow", 0, ID_ALLOW).expect("a button");
        place(allow, 0, 0, 100, 30);
        (window, allow)
    }

    /// The clicks this thread's windows queued.
    fn clicks() -> Vec<(HWND, u16)> {
        EVENTS.with(|q| {
            q.borrow_mut()
                .drain(..)
                .filter_map(|event| match event {
                    Event::Click { window, id, .. } => Some((window, id)),
                    _ => None,
                })
                .collect()
        })
    }

    /// Handles what was posted to this thread's windows.
    fn handle_posted() {
        let mut msg = MSG::default();
        // SAFETY: this thread's own messages, handled at once.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    #[test]
    fn a_forged_answer_is_never_a_click() {
        let (window, allow) = hidden_consent();
        let command = WPARAM(usize::from(ID_ALLOW) | ((BN_CLICKED as usize) << 16));
        let from = LPARAM(allow.0 as isize);
        // MK_LBUTTON down, at (5, 5) on the button.
        let (down, on_it) = (WPARAM(1), LPARAM(5 | (5 << 16)));
        let space = WPARAM(usize::from(VK_SPACE.0));
        // SAFETY: messages to this test's own hidden window and button.
        unsafe {
            // Sent on this thread: BN_CLICKED, a press and a release, keys,
            // and BM_CLICK as UI Automation's Invoke sends it.
            SendMessageW(window.hwnd, WM_COMMAND, Some(command), Some(from));
            SendMessageW(allow, WM_LBUTTONDOWN, Some(down), Some(on_it));
            SendMessageW(allow, WM_LBUTTONUP, Some(WPARAM(0)), Some(on_it));
            SendMessageW(allow, WM_KEYDOWN, Some(space), Some(LPARAM(0)));
            SendMessageW(allow, WM_CHAR, Some(WPARAM(usize::from(b' '))), Some(LPARAM(0)));
            SendMessageW(allow, WM_KEYUP, Some(space), Some(LPARAM(0)));
            SendMessageW(allow, BM_CLICK, None, None);
            // Posted, as any program running as the user can: the review's
            // forged BN_CLICKED, a press and a release on the button, Space.
            PostMessageW(Some(window.hwnd), WM_COMMAND, command, from).expect("posted");
            PostMessageW(Some(allow), WM_LBUTTONDOWN, down, on_it).expect("posted");
            PostMessageW(Some(allow), WM_LBUTTONUP, WPARAM(0), on_it).expect("posted");
            PostMessageW(Some(allow), WM_KEYDOWN, space, LPARAM(0)).expect("posted");
            PostMessageW(Some(allow), WM_KEYUP, space, LPARAM(0)).expect("posted");
        }
        handle_posted();
        let clicked = clicks();
        assert!(clicked.is_empty(), "only a real click answers: {clicked:?}");
        // SAFETY: a plain query.
        assert_ne!(unsafe { GetCapture() }, allow, "a forged press never takes the mouse");
    }

    #[test]
    fn a_buttons_own_click_reaches_its_window_once() {
        let (window, allow) = hidden_consent();
        let (other, _) = hidden_consent();
        // What the button does after a real press and release on it.
        notify_click(allow);
        assert_eq!(clicks(), [(window.hwnd, ID_ALLOW)]);
        assert_eq!(CLICK_IN_FLIGHT.get(), None, "in flight only while it is delivered");
        // To its own window only, and only while it is in flight.
        let delivering = InFlight::new(allow);
        assert!(own_click(window.hwnd, allow));
        assert!(!own_click(other.hwnd, allow), "not that window's button");
        drop(delivering);
        assert!(!own_click(window.hwnd, allow));
    }

    #[test]
    fn a_button_click_splits_into_its_id_and_notification() {
        let wparam = usize::from(ID_STOP) | ((BN_CLICKED as usize) << 16);
        assert_eq!(loword(wparam), ID_STOP);
        assert_eq!(hiword(wparam), BN_CLICKED as u16);
        assert_eq!(hiword(0x0005_0001), 5);
    }
}
