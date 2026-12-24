//! Input. Background mode: window messages posted to the bound target only
//! (the window under the point, or the target's focused window), checked
//! against the target's pid and start time; the pointer never moves.
//! Drive mode: SendInput records tagged with EVENT_TAG in dwExtraInfo,
//! refused while the user holds a modifier (keys the agent holds aside), kept
//! on the target's window in Private mode; what the agent holds is tracked
//! and released (`keys::drive`, `Input::release_all`, `Input::let_go`).
//! When Freefall lets go on its own (a stop, a question), a held Alt or Win
//! goes up after the mask key (`keys::mask_lone_taps`), so letting go opens
//! neither the Start menu nor a menu bar. Drive input never
//! lands on Freefall's own windows (`keys::require_off_own_windows`), nor
//! on a window that runs as administrator (`keys::require_reachable`):
//! Windows would drop it while SendInput counts it as sent. Nothing is
//! posted while one of Freefall's windows waits for the user
//! ([`INPUT_BLOCKED`]). What a line presses must come back through the
//! input hooks ([`monitor::note_posted`]); letting go never has to.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use freefall_client_core::backend::Input;
use freefall_client_core::plan::{Held, PlannedEvent};
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    TokenIntegrityLevel,
};
use windows::Win32::System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GUITHREADINFO, GetAncestor, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics,
    GetWindowThreadProcessId, PostMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, WindowFromPoint,
};

use super::{monitor, probe};
use crate::background::{self, Msg};
use crate::keys::{self, EXTRA_INFO, Record};
use crate::winlist;

/// Holds what the agent holds down in drive mode, so the modifier guard
/// skips it and `release_all` lets go of it.
#[derive(Default)]
pub struct WinInput {
    held: Held,
    /// The layout the keys in `held` went down with (public #1561).
    held_layout: keys::HeldLayout<HKL>,
}

/// Up while one of the app's windows waits for the user's answer (the Drive
/// consent, a confirmation) or is on its way to the screen. Until it is
/// down again, every post in drive and background mode is refused
/// (`keys::blocked_guard`) and a line being typed stops at its next
/// character, so the agent's own input can never answer for the user.
/// Letting go of what the agent holds (`release_all`, `let_go`) stays
/// allowed: it presses nothing new, and a key left down would get in the
/// user's way. Process-wide: the app's windows run on their own UI thread.
/// The windows call it `ui::PROMPT_OPEN` and raise it only through
/// `ui::PromptGuard`, which counts the questions: it goes down with the
/// last one.
pub static INPUT_BLOCKED: AtomicBool = AtomicBool::new(false);

/// The tests that raise or read [`INPUT_BLOCKED`] take turns: it is one
/// switch for the whole process, and tests run in parallel.
#[cfg(test)]
pub(crate) static SWITCH_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn input_blocked() -> bool {
    INPUT_BLOCKED.load(Ordering::SeqCst)
}

/// The process of the top-level window under a point (0: no window there).
fn root_owner_at(x: f64, y: f64) -> u32 {
    let point = POINT {
        x: x.floor() as i32,
        y: y.floor() as i32,
    };
    // SAFETY: plain queries; a null window answers pid 0.
    probe::pid_of(unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) })
}

/// The integrity level Freefall takes for its own when that cannot be
/// read: medium (the RID of the medium mandatory level), a standard user's.
const MEDIUM_LEVEL: u32 = 0x2000;

/// A kernel handle, closed when dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle was opened here and is closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The integrity level of process `pid`: the last subauthority (RID) of its
/// token's integrity SID, 0x2000 for medium and 0x3000 for high (as
/// administrator). None when the process or its token cannot be opened or
/// read, which `keys::require_reachable` counts as higher.
fn integrity_level(pid: u32) -> Option<u32> {
    // SAFETY: query rights only, and both handles are closed by `Owned`.
    // The buffer is aligned for TOKEN_MANDATORY_LABEL and holds it and the
    // SID it points to (84 bytes at most); the SID is checked before use.
    unsafe {
        let process = Owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?);
        let mut token = HANDLE::default();
        OpenProcessToken(process.0, TOKEN_QUERY, &mut token).ok()?;
        let token = Owned(token);
        let mut label = [0u64; 16];
        let mut len = 0u32;
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(label.as_mut_ptr().cast()),
            size_of_val(&label) as u32,
            &mut len,
        )
        .ok()?;
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        if !IsValidSid(sid).as_bool() {
            return None;
        }
        let count = u32::from(*GetSidSubAuthorityCount(sid));
        if count == 0 {
            return None;
        }
        Some(*GetSidSubAuthority(sid, count - 1))
    }
}

/// Freefall's own integrity level, read once (medium when it cannot be read).
fn own_level() -> u32 {
    static OWN: OnceLock<u32> = OnceLock::new();
    *OWN.get_or_init(|| integrity_level(std::process::id()).unwrap_or(MEDIUM_LEVEL))
}

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("input: {what}: {e}")
}

/// The window is the bound instance's (same pid, same start time).
fn owned_by(h: HWND, target: TargetBinding) -> bool {
    !h.0.is_null() && probe::pid_of(h) == target.pid && probe::start_time(target.pid) == Some(target.start_time)
}

/// The target's control that takes keys: the thread's focus window; when
/// that is null (the app is in the background, so Windows reports no
/// focus), the caret's window, then the thread's active window, then the
/// topmost window. Each candidate must belong to the target.
fn focus_window(target: TargetBinding) -> Result<HWND, String> {
    let windows = probe::windows();
    let top = winlist::paint_order(&windows, target)
        .last()
        .map(|(h, _)| probe::hwnd(*h))
        .ok_or("off_target_window")?;
    // A Store app's input thread is its CoreWindow's, not the frame host's.
    let top = probe::hwnd(probe::owner_of(top).1);
    // SAFETY: plain queries on a window of the target.
    unsafe {
        let thread = GetWindowThreadProcessId(top, None);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let candidates = if GetGUIThreadInfo(thread, &mut gui).is_ok() {
            [gui.hwndFocus, gui.hwndCaret, gui.hwndActive].map(|h| h.0 as isize)
        } else {
            [0; 3]
        };
        let h = probe::hwnd(winlist::first_window(&candidates, top.0 as isize));
        if !owned_by(h, target) {
            return Err("off_target_window".into());
        }
        Ok(h)
    }
}

fn post(h: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<(), String> {
    // SAFETY: PostMessageW copies the values; the window was checked to be the target's.
    unsafe { PostMessageW(Some(h), msg, WPARAM(wparam), LPARAM(lparam)) }.map_err(err("post"))
}

fn background(events: &[PlannedEvent], target: TargetBinding) -> Result<&'static str, String> {
    let msgs = background::messages(events)?;
    let mut focus: Option<HWND> = None;
    for m in msgs {
        match m {
            Msg::Mouse { msg, x, y, wparam } => {
                let screen = POINT {
                    x: x.floor() as i32,
                    y: y.floor() as i32,
                };
                // SAFETY: plain queries; the result is checked before use.
                let h = unsafe { WindowFromPoint(screen) };
                if !owned_by(h, target) {
                    return Err("off_target_window".into());
                }
                let mut client = screen;
                // SAFETY: valid window and out pointer.
                unsafe {
                    let _ = ScreenToClient(h, &mut client);
                }
                post(h, msg, wparam, background::point_lparam(client.x, client.y))?;
            }
            Msg::Wheel { msg, x, y, delta } => {
                let screen = POINT {
                    x: x.floor() as i32,
                    y: y.floor() as i32,
                };
                // SAFETY: as above.
                let h = unsafe { WindowFromPoint(screen) };
                if !owned_by(h, target) {
                    return Err("off_target_window".into());
                }
                post(
                    h,
                    msg,
                    ((delta as u16) as usize) << 16,
                    background::point_lparam(screen.x, screen.y),
                )?;
            }
            Msg::Key { msg, vk } => {
                let h = match focus {
                    Some(h) => h,
                    None => *focus.insert(focus_window(target)?),
                };
                // SAFETY: a pure mapping call.
                let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
                let extended = keys::EXTENDED_VKS.contains(&vk);
                post(h, msg, vk as usize, background::key_lparam(msg, scan, extended))?;
            }
            Msg::Char { unit } => {
                let h = match focus {
                    Some(h) => h,
                    None => *focus.insert(focus_window(target)?),
                };
                post(h, background::WM_CHAR, unit as usize, 1)?;
            }
            Msg::Sleep { ms } => std::thread::sleep(Duration::from_millis(ms)),
        }
    }
    Ok("pid-events")
}

fn input(r: &Record) -> Option<INPUT> {
    Some(match *r {
        Record::Mouse { dx, dy, data, flags } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: MOUSE_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EXTRA_INFO,
                },
            },
        },
        Record::Key { vk, scan, flags } => INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EXTRA_INFO,
                },
            },
        },
        Record::Sleep { .. } => return None,
    })
}

/// One SendInput call; returns how many records Windows accepted.
fn send_input(records: &[Record]) -> usize {
    let inputs: Vec<INPUT> = records.iter().filter_map(input).collect();
    if inputs.is_empty() {
        return records.len();
    }
    // SAFETY: a slice of fully initialized INPUT records.
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as usize }
}

/// One SendInput call for a line; returns how many records Windows
/// accepted. The keys, buttons and wheels they press must come back through
/// their own input hook ([`monitor::note_posted`], `keys::presses`): Windows
/// may have removed one silently. The releases `keys::drive` sends on its
/// way out press nothing (`keys::presses` leaves out their mask key), so
/// nothing of them is waited for.
fn send(records: &[Record]) -> usize {
    let sent_at = monitor::clock();
    let sent = send_input(records);
    let taken: Vec<Record> = records
        .iter()
        .filter(|r| !matches!(r, Record::Sleep { .. }))
        .take(sent)
        .cloned()
        .collect();
    let (keys, mouse) = keys::presses(&taken);
    monitor::note_posted(keys, mouse, sent_at);
    sent
}

/// The virtual screen and the foreground thread's keyboard layout.
fn screen_and_layout() -> (keys::VirtualScreen, HKL) {
    // SAFETY: system metrics and the foreground thread's layout are plain reads.
    unsafe {
        let screen = [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ];
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        (screen, GetKeyboardLayout(thread))
    }
}

fn layout_fn(layout: HKL) -> impl Fn(char) -> Option<i16> {
    move |c| {
        let mut units = [0u16; 2];
        // SAFETY: VkKeyScanExW is a pure lookup in the layout.
        (c.encode_utf16(&mut units).len() == 1).then(|| unsafe { VkKeyScanExW(units[0], layout) })
    }
}

impl WinInput {
    fn drive(&mut self, events: &[PlannedEvent], target: Option<TargetBinding>) -> Result<&'static str, String> {
        let mut cursor = POINT::default();
        // SAFETY: plain reads; results are checked before use.
        let (cursor, in_front) = unsafe {
            let _ = GetCursorPos(&mut cursor);
            (cursor, GetForegroundWindow())
        };
        let cursor = (cursor.x as f64, cursor.y as f64);
        let me = std::process::id();
        let front_owner = probe::pid_of(in_front);
        // Freefall's own windows answer to the user only, in full screen as
        // in Private mode. Checked before anything is sent.
        keys::require_off_own_windows(events, cursor, &root_owner_at, front_owner, me)?;
        // Windows drops input aimed at a window that runs as administrator
        // while SendInput counts it as sent, and the hooks never see it.
        // Checked before anything is sent.
        keys::require_reachable(
            events,
            cursor,
            &root_owner_at,
            front_owner,
            &integrity_level,
            own_level(),
        )?;
        // SAFETY: GetAsyncKeyState only reads key state.
        keys::modifier_guard(
            &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
            &keys::held_vks(&self.held),
        )?;
        if let Some(target) = target {
            // Private mode: the pointer and the keys stay on the bound app,
            // as in background mode. Checked before anything is sent.
            let on_target = |x: f64, y: f64| {
                // SAFETY: a plain query; the window is checked against the target.
                owned_by(
                    unsafe {
                        WindowFromPoint(POINT {
                            x: x.floor() as i32,
                            y: y.floor() as i32,
                        })
                    },
                    target,
                )
            };
            keys::require_on_target(events, cursor, &on_target, owned_by(in_front, target))?;
        }
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_batch(front_layout);
        // Checked again before each typed character after the first (#939
        // review): Esc, a takeover, a held modifier or another window in
        // front stops the line within one pause.
        let user_input = monitor::user_input_count;
        // SAFETY: GetAsyncKeyState only reads key state.
        let modifiers =
            |held: &Held| keys::modifier_guard(&|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0, &keys::held_vks(held));
        // SAFETY: a plain read.
        let front = || unsafe { GetForegroundWindow() }.0 as isize;
        let on_target = |w: isize| target.is_none_or(|t| owned_by(HWND(w as *mut _), t));
        let mut watch = keys::TypingWatch::new(&user_input, &modifiers, &front, &on_target);
        let driven = keys::drive(
            events,
            screen,
            &layout_fn(layout),
            &mut self.held,
            &mut send,
            &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            &mut |ms, held| {
                std::thread::sleep(Duration::from_millis(ms));
                // A Freefall window that asks the user, or comes to the
                // front, while the line types stops it here too.
                keys::blocked_guard(input_blocked())?;
                keys::own_front_guard(probe::pid_of(probe::hwnd(front())), me)?;
                watch.check(held)
            },
        );
        self.held_layout.after_batch(&self.held, layout);
        driven?;
        Ok("hid-events")
    }
}

impl Input for WinInput {
    fn name(&self) -> &'static str {
        "win32"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        match mode {
            Mode::Background => {
                keys::blocked_guard(input_blocked())?;
                background(events, target.ok_or("no_target_app")?)
            }
            Mode::Drive => {
                keys::blocked_guard(input_blocked())?;
                self.drive(events, target)
            }
            Mode::DryRun | Mode::Guide => Err("bad_command: nothing is posted in this mode".into()),
        }
    }

    fn held(&self) -> Vec<String> {
        self.held.names()
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        self.release_with(keys::release_records)
    }

    /// Freefall's own let-go (a stop, a question, the app's end): a held
    /// button goes back to where it went down first, and a held Alt or Win
    /// goes up after the mask key (`keys::let_go_records`). `release_all` is
    /// the agent's own `release all` line, which lets go only as asked.
    fn let_go(&mut self) -> Result<Vec<String>, String> {
        self.release_with(keys::let_go_records)
    }
}

type Records = fn(&Held, keys::VirtualScreen, &dyn Fn(char) -> Option<i16>) -> Vec<keys::Record>;

impl WinInput {
    fn release_with(&mut self, records_for: Records) -> Result<Vec<String>, String> {
        if self.held.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.held.names();
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_release(front_layout);
        let records = records_for(&self.held, screen, &layout_fn(layout));
        // Forget them either way: retrying a blocked release would only repeat.
        self.held.clear();
        // Never waited for by the heartbeat: letting go, the mask key before
        // a held Alt or Win included, goes out wherever it lands, a window
        // running as administrator included, whose input never reaches the
        // hooks.
        if send_input(&records) < records.len() {
            return Err(format!("input: Windows blocked releasing {}", names.join(", ")));
        }
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_post_waits_for_the_users_answer() {
        // Empty batches: nothing could go out even without the switch, and
        // the refusal comes before any Win32 call.
        let _turn = SWITCH_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut input = WinInput::default();
        let question = crate::win::ui::PromptGuard::open();
        let drive = input.post(&[], Mode::Drive, None);
        let background = input.post(&[], Mode::Background, None);
        let released = input.release_all();
        drop(question);
        let waiting: Result<&'static str, String> = Err(keys::WAITING_FOR_USER.into());
        assert_eq!(drive, waiting);
        assert_eq!(background, waiting);
        assert_eq!(released, Ok(Vec::new()), "letting go is never refused");
        // Cleared: background goes on to its own checks (no target here).
        let no_target: Result<&'static str, String> = Err("no_target_app".into());
        assert_eq!(input.post(&[], Mode::Background, None), no_target);
    }

    #[test]
    fn freefalls_own_integrity_level_is_read_and_a_missing_process_has_none() {
        // w32-heartbeat-elevated-false-loss: the level keys::require_reachable
        // compares with. Only this process is opened; nothing is posted.
        let mine = integrity_level(std::process::id()).expect("Freefall's own level");
        assert!((0x1000..=0x4000).contains(&mine), "{mine:#x}");
        assert_eq!(own_level(), mine);
        assert_eq!(
            integrity_level(u32::MAX - 2),
            None,
            "no such process: counted as higher"
        );
    }

    #[test]
    fn the_mask_key_goes_out_tagged_like_every_record() {
        // Freefall's own let-go taps the mask key before a held Alt or Win
        // goes up (keys::mask_lone_taps). Tagged, the input hooks take it for
        // Freefall's own: no takeover, no Esc. Only the record is built here;
        // nothing is sent.
        for flags in [0, keys::KEYEVENTF_KEYUP] {
            let record = input(&Record::Key {
                vk: keys::VK_MASK,
                scan: 0,
                flags,
            })
            .expect("a key record");
            assert_eq!(record.r#type, INPUT_KEYBOARD);
            // SAFETY: a keyboard record, so `ki` is the member written.
            let ki = unsafe { record.Anonymous.ki };
            assert_eq!(ki.wVk, VIRTUAL_KEY(0xE8));
            assert_eq!(ki.dwFlags, KEYBD_EVENT_FLAGS(flags));
            assert_eq!(ki.dwExtraInfo, EXTRA_INFO);
        }
    }
}
