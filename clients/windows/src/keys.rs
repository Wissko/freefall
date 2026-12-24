//! Key names to Windows virtual-key codes, and planned events to SendInput
//! records. Pure: no Win32 calls, so it is tested on any OS.
//!
//! Ported from the Windows port in the aievolutionpl/Voice-control-agent fork
//! of Freefall, file `src/freefall/act/windows.py`, MIT licensed
//! (<https://github.com/aievolutionpl/Voice-control-agent/blob/main/LICENSE>):
//! the virtual-key table, extended keys,
//! the 65536-unit absolute pointer mapping, Unicode typing as UTF-16 units and
//! the wheel range check.
//!
//! SendInput posts system input: it moves the user's pointer and goes to the
//! foreground window. Freefall uses it only in drive mode. Background mode
//! acts through UI Automation patterns on the bound target instead.
//!
//! Key names mean what the brain reads them as on Windows (`normalize_key` in
//! `src/freefall/act/keys.py`): `delete` and `del` are the Delete key, like
//! `forwarddelete`, and `backspace` and `bksp` are Backspace. The Linux client
//! keeps the macOS names on purpose: `delete` is Backspace there. What the
//! agent holds goes by one name per key ([`canonical_key`]), since the brain
//! takes `ctrl` and `control` for one key: `hold ctrl` then `release control`
//! lets go of Ctrl.
//!
//! When Freefall lets go of a held Alt or Win key on its own (a stop, a
//! question), the mask key goes down and up first ([`mask_lone_taps`]), so
//! letting go opens neither the Start menu nor the menu bar of the window in
//! front.

use freefall_client_core::lines::Button;
use freefall_client_core::plan::{Held, PlannedEvent};

pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_UNICODE: u32 = 0x0004;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const WHEEL_DELTA: i64 = 120;

/// Wheel units for a count of scroll lines (positive up or left, as
/// `PlannedEvent::Scroll`): a notch of `WHEEL_DELTA` is three lines
/// (`LINES_PER_NOTCH`, Windows' default wheel scroll lines), so a line is 40
/// units and the brain's 120 px notch is one Windows notch. None past the
/// signed 16-bit range a wheel record or message carries.
pub fn wheel_units(lines: i64) -> Option<i16> {
    use freefall_client_core::plan::LINES_PER_NOTCH;
    lines
        .checked_mul(WHEEL_DELTA / LINES_PER_NOTCH)
        .and_then(|units| i16::try_from(units).ok())
}

/// Left and right Shift, Ctrl, Alt and Windows keys: input must not start
/// while the user holds one, or plain input would become a different
/// shortcut. Side-specific codes, so a key the agent itself holds (left
/// Ctrl for `hold control`) is told apart from the other side.
pub const MODIFIER_VKS: [u16; 8] = [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];

/// Key names to virtual keys. On Windows the brain reads `delete` and `del`
/// as the Delete key (`forwarddelete`, its own name for it) and `backspace`
/// and `bksp` as Backspace, and its safety gate judges a line by that
/// reading: `press shift+delete` asks as a delete past the Recycle Bin.
const NAMED: &[(&str, u16)] = &[
    ("backspace", 0x08),
    ("bksp", 0x08),
    ("tab", 0x09),
    ("return", 0x0D),
    ("enter", 0x0D),
    ("capslock", 0x14),
    ("escape", 0x1B),
    ("esc", 0x1B),
    ("space", 0x20),
    ("pageup", 0x21),
    ("pagedown", 0x22),
    ("end", 0x23),
    ("home", 0x24),
    ("left", 0x25),
    ("up", 0x26),
    ("right", 0x27),
    ("down", 0x28),
    ("delete", 0x2E),
    ("del", 0x2E),
    ("forwarddelete", 0x2E),
    ("help", 0x2F),
    ("cmd", 0x5B),
    ("win", 0x5B),
    ("rightcmd", 0x5C),
    ("shift", 0xA0),
    ("rightshift", 0xA1),
    ("control", 0xA2),
    ("ctrl", 0xA2),
    ("rightcontrol", 0xA3),
    ("option", 0xA4),
    ("alt", 0xA4),
    ("rightoption", 0xA5),
    ("mute", 0xAD),
    ("volumedown", 0xAE),
    ("volumeup", 0xAF),
];

const EXTENDED: &[&str] = &[
    "pageup",
    "pagedown",
    "end",
    "home",
    "left",
    "up",
    "right",
    "down",
    "delete",
    "del",
    "forwarddelete",
    "cmd",
    "win",
    "rightcmd",
    "rightcontrol",
    "rightoption",
    "mute",
    "volumedown",
    "volumeup",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vk {
    Code(u16),
    /// Punctuation: the code depends on the target window's keyboard layout
    /// (VkKeyScanExW). The real backend resolves it and must refuse a key
    /// that would need extra modifiers.
    NeedsLayout(char),
}

pub fn virtual_key(key: &str) -> Result<Vk, String> {
    let k = key.to_ascii_lowercase();
    if let Some((_, vk)) = NAMED.iter().find(|(n, _)| *n == k) {
        return Ok(Vk::Code(*vk));
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
        && (1..=12).contains(&n)
    {
        return Ok(Vk::Code(0x70 + n - 1));
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Ok(Vk::Code(c.to_ascii_uppercase() as u16)),
        (Some(c), None) => Ok(Vk::NeedsLayout(c)),
        _ => Err(format!("unsupported Windows key: {key}")),
    }
}

/// One name per key: a name in [`NAMED`] becomes the first name there with
/// the same virtual key (`ctrl` is `control`, `alt` is `option`, `win` is
/// `cmd`, `enter` is `return`, `esc` is `escape`, `bksp` is `backspace`,
/// `del` and `forwarddelete` are `delete`), and any other name is only
/// lowercased. The brain and its gate take each of these pairs for one key,
/// and `Held` lets go of a key only under the name it went down with:
/// without one name, `hold ctrl` then `release control` would let go of Ctrl
/// in Windows but keep it in `held`, where a question parks it and presses
/// it again before the step the user approves. The virtual key and the
/// extended flag are the same under either name.
pub fn canonical_key(name: &str) -> String {
    let k = name.to_ascii_lowercase();
    NAMED
        .iter()
        .find(|(n, _)| *n == k)
        .and_then(|(_, vk)| NAMED.iter().find(|(_, v)| v == vk))
        .map_or(k, |(n, _)| (*n).to_string())
}

/// `e` with its key, if any, named by [`canonical_key`].
fn with_canonical_key(e: &PlannedEvent) -> PlannedEvent {
    match e {
        PlannedEvent::KeyDown { key } => PlannedEvent::KeyDown {
            key: canonical_key(key),
        },
        PlannedEvent::KeyUp { key } => PlannedEvent::KeyUp {
            key: canonical_key(key),
        },
        other => other.clone(),
    }
}

/// The virtual keys of [`EXTENDED`], for messages built from a code.
pub const EXTENDED_VKS: [u16; 16] = [
    0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2E, 0x5B, 0x5C, 0xA3, 0xA5, 0xAD, 0xAE, 0xAF,
];

pub fn is_extended(key: &str) -> bool {
    EXTENDED.contains(&key.to_ascii_lowercase().as_str())
}

/// A global pixel to SendInput's 0..65535 absolute space over the virtual
/// desktop (`origin`, `size` from SM_X/YVIRTUALSCREEN, SM_CX/CYVIRTUALSCREEN),
/// aiming inside the target pixel.
pub fn absolute(point: f64, origin: i32, size: i32) -> Result<i32, String> {
    let pixel = point.floor() as i64 - origin as i64;
    if !(0 < size && size <= 65536 && 0 <= pixel && pixel < size as i64) {
        return Err("pointer outside the addressable Windows desktop".into());
    }
    Ok((((pixel as f64 + 0.5) * 65536.0 / size as f64) - 0.5).ceil() as i32)
}

pub fn utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// One piece of typed text: a virtual key, or a UTF-16 unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    Key(u16),
    Unit(u16),
}

/// Typed text as Windows should receive it: line breaks as VK_RETURN (CRLF
/// is one) and tabs as VK_TAB, since most controls ignore a raw LF or TAB
/// unit; every other character as its UTF-16 units, surrogate pairs included.
pub fn typed(text: &str) -> Vec<Typed> {
    let mut out = Vec::new();
    let mut buf = [0u16; 2];
    for ch in text.replace("\r\n", "\n").chars() {
        match ch {
            '\n' | '\r' => out.push(Typed::Key(VK_RETURN)),
            '\t' => out.push(Typed::Key(VK_TAB)),
            _ => out.extend(ch.encode_utf16(&mut buf).iter().map(|&u| Typed::Unit(u))),
        }
    }
    out
}

/// Drive mode's pause between typed characters, in milliseconds (public
/// #939). One `SendInput` burst of KEYEVENTF_UNICODE records dropped and
/// repeated characters in Windows 11 Notepad while SendInput accepted every
/// record (a classic EDIT control took the same burst exactly). On the
/// reporter's machine, 1 character per call with a ~15 ms pause was exact in
/// 30 of 30 runs (and 9 of 9 on `main`), 8-character batches in 14 of 30,
/// one batch in 3 of 10, and squeezing long lines down to 6 ms corrupted 1
/// of 3 2,000-character runs (1,993/2,000 chars, edit distance 10). Keep the
/// full 15 ms pause at every length. The brain refuses a Windows Drive `type`
/// line over 1,000 characters (`WINDOWS_DRIVE_TYPE_CHARS` in `dispatch.py`), so
/// a line takes at most about 15 s, inside its 30 s wait for the command.
pub const TYPE_GAP_MS: u64 = 15;

/// Drive mode types one character per SendInput call, with [`TYPE_GAP_MS`]
/// between characters: each `Unicode` event becomes one event per character
/// with a pause between them, and `drive` sends each run between pauses as
/// its own call. The flags say which sleeps are those pauses (`drive` checks
/// for a stop there). A character is never split (a surrogate pair stays in
/// one call), and CR LF stays one Return, as `typed` sends it. Grapheme
/// clusters of several characters (ZWJ emoji, flags, combining accents) do
/// go out over several calls.
pub fn pace_typing(events: &[PlannedEvent]) -> (Vec<PlannedEvent>, Vec<bool>) {
    let mut out = Vec::with_capacity(events.len());
    let mut gap = Vec::with_capacity(events.len());
    for e in events {
        let PlannedEvent::Unicode { text } = e else {
            out.push(e.clone());
            gap.push(false);
            continue;
        };
        let text = text.replace("\r\n", "\n");
        for (i, ch) in text.chars().enumerate() {
            if i > 0 {
                out.push(PlannedEvent::Sleep { ms: TYPE_GAP_MS });
                gap.push(true);
            }
            out.push(PlannedEvent::Unicode { text: ch.to_string() });
            gap.push(false);
        }
    }
    (out, gap)
}

/// What drive mode checks before each typed character after the first
/// (#939 review): a 2,000-character line types for seconds, and Esc twice,
/// a takeover, held modifiers and the window in front are otherwise only
/// looked at between commands. Any change stops the line.
pub struct TypingWatch<'a> {
    /// A count of user input the hooks saw (key or button down, scroll);
    /// any change since the line began stops it, and so does `u64::MAX`,
    /// which the caller reports when the hooks are lost.
    pub user_input: &'a dyn Fn() -> u64,
    /// `modifier_guard` for the keys held now, given what the agent holds.
    pub modifiers: &'a dyn Fn(&Held) -> Result<(), String>,
    /// The window in front now.
    pub front: &'a dyn Fn() -> isize,
    /// Private mode: whether that window is the bound app's (always true otherwise).
    pub on_target: &'a dyn Fn(isize) -> bool,
    input_at_start: u64,
    window: Option<isize>,
}

impl<'a> TypingWatch<'a> {
    /// Takes the user-input count now: create it before the batch is sent.
    pub fn new(
        user_input: &'a dyn Fn() -> u64,
        modifiers: &'a dyn Fn(&Held) -> Result<(), String>,
        front: &'a dyn Fn() -> isize,
        on_target: &'a dyn Fn(isize) -> bool,
    ) -> Self {
        TypingWatch {
            user_input,
            modifiers,
            front,
            on_target,
            input_at_start: user_input(),
            window: None,
        }
    }

    /// Ok while typing may go on. The window in front is taken at the first
    /// check, after the line's first character, so a click earlier in the
    /// same batch may still bring a window forward.
    pub fn check(&mut self, held: &Held) -> Result<(), String> {
        let input = (self.user_input)();
        if input == u64::MAX {
            return Err("interrupted: the input hooks are lost".into());
        }
        if input != self.input_at_start {
            return Err("interrupted: user input while typing".into());
        }
        (self.modifiers)(held)?;
        let now = (self.front)();
        if !(self.on_target)(now) {
            return Err("off_target_window: the target app is no longer in front".into());
        }
        match self.window {
            None => self.window = Some(now),
            Some(w) if w != now => {
                return Err("off_target_window: another window came to the front while typing".into());
            }
            Some(_) => {}
        }
        Ok(())
    }
}

/// One SendInput INPUT record, before it becomes the Win32 struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Mouse { dx: i32, dy: i32, data: i32, flags: u32 },
    Key { vk: u16, scan: u16, flags: u32 },
    Sleep { ms: u64 },
}

/// The virtual desktop: `[x, y, width, height]` in physical pixels.
pub type VirtualScreen = [i32; 4];

fn buttons(b: Button) -> (u32, u32) {
    match b {
        Button::Left => (0x0002, 0x0004),
        Button::Right => (0x0008, 0x0010),
        Button::Middle => (0x0020, 0x0040),
    }
}

/// `dwExtraInfo` of every INPUT record the agent sends: the low-level hooks
/// see it and the arbiter ignores the agent's own input.
pub const EXTRA_INFO: usize = freefall_client_core::safety::EVENT_TAG as usize;

/// Drive mode never starts while the user holds Shift, Ctrl, Alt or Win:
/// plain agent input would combine with it into another shortcut.
/// `is_down` answers GetAsyncKeyState's high bit for a virtual key, which
/// also reports keys the agent injected; `agent_holds` are those
/// ([`held_vks`]) and are left out.
pub fn modifier_guard(is_down: &dyn Fn(u16) -> bool, agent_holds: &[u16]) -> Result<(), String> {
    if MODIFIER_VKS.iter().any(|vk| !agent_holds.contains(vk) && is_down(*vk)) {
        return Err("bad_command: release Shift, Ctrl, Alt and Win before Freefall types".into());
    }
    Ok(())
}

/// The virtual keys of the keys the agent holds.
pub fn held_vks(held: &Held) -> Vec<u16> {
    held.keys()
        .iter()
        .filter_map(|k| match virtual_key(k) {
            Ok(Vk::Code(vk)) => Some(vk),
            _ => None,
        })
        .collect()
}

/// Private mode in drive: every point the pointer moves to, presses or
/// scrolls at must be on the bound app's own window (`on_target`, from
/// WindowFromPoint), and keys go out only while that app is in front
/// (`keys_on_target`). Checked for the whole batch before anything is sent.
/// Releasing (key up, button up) is always allowed. `cursor` is where the
/// pointer is now.
pub fn require_on_target(
    events: &[PlannedEvent],
    cursor: (f64, f64),
    on_target: &dyn Fn(f64, f64) -> bool,
    keys_on_target: bool,
) -> Result<(), String> {
    let mut at = cursor;
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                at = (*x, *y);
                if !on_target(*x, *y) {
                    return Err("off_target_window".into());
                }
            }
            PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. } if !on_target(at.0, at.1) => {
                return Err("off_target_window".into());
            }
            PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } if !keys_on_target => {
                return Err("off_target_window: the target app is not in front".into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Refused while one of Freefall's own windows (the Drive consent, a
/// confirmation) waits for the user's answer.
pub const WAITING_FOR_USER: &str = "refused: waiting for the user's answer in a Freefall window";
/// Refused: a pointer point on one of Freefall's own windows.
pub const ON_FREEFALL_WINDOW: &str = "refused: that point is on a Freefall window";
/// Refused: keys while one of Freefall's own windows is in front (the
/// status window, when the user brought it there). Freefall leaves its
/// windows out of the frames, so the agent sees another window in front and
/// would try the same keys again: the words say what to do instead.
pub const FREEFALL_WINDOW_IN_FRONT: &str = "refused: a Freefall window is in front, and Freefall leaves its windows \
     out of your frames: click the window you want to type in first";

/// Nothing is posted, in drive or background mode, while one of Freefall's
/// windows waits for the user's answer (`blocked`, the app's
/// `win::input::INPUT_BLOCKED`): the agent's own input must never answer
/// for the user.
pub fn blocked_guard(blocked: bool) -> Result<(), String> {
    if blocked {
        return Err(WAITING_FOR_USER.into());
    }
    Ok(())
}

/// Keys go to the window in front: refused while it is one of Freefall's
/// own. `front_owner` is that window's process (0: no window in front),
/// `me` this process.
pub fn own_front_guard(front_owner: u32, me: u32) -> Result<(), String> {
    if front_owner == me {
        return Err(FREEFALL_WINDOW_IN_FRONT.into());
    }
    Ok(())
}

/// Drive mode, in full screen as in Private mode: Freefall's own windows
/// (the Drive consent, a confirmation, the pill's Stop button) take only the
/// user's clicks and keys. Every point the pointer moves to, presses or
/// scrolls at must be off them: `owner_at` answers the process of the
/// top-level window under a point (WindowFromPoint, then GetAncestor
/// GA_ROOT; 0 where there is none), and `me` is this process. Keys go out
/// only while none of them is in front (`own_front_guard`). Checked for the
/// whole batch before anything is sent, as `require_on_target`. Releasing
/// (key up, button up) is always allowed: it presses nothing new. `cursor`
/// is where the pointer is now.
pub fn require_off_own_windows(
    events: &[PlannedEvent],
    cursor: (f64, f64),
    owner_at: &dyn Fn(f64, f64) -> u32,
    front_owner: u32,
    me: u32,
) -> Result<(), String> {
    let on_own = |(x, y): (f64, f64)| owner_at(x, y) == me;
    let mut at = cursor;
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                at = (*x, *y);
                if on_own(at) {
                    return Err(ON_FREEFALL_WINDOW.into());
                }
            }
            PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. } if on_own(at) => {
                return Err(ON_FREEFALL_WINDOW.into());
            }
            PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } => own_front_guard(front_owner, me)?,
            _ => {}
        }
    }
    Ok(())
}

/// Refused: the window a line would go to belongs to a process that runs
/// at a higher integrity level than Freefall's own (as administrator).
pub const ELEVATED_WINDOW: &str = "off_target_window: that window runs as administrator, out of Freefall's reach";

/// Drive mode: Windows drops input aimed at a window whose process runs at
/// a higher integrity level than Freefall's own (an elevated Task Manager,
/// an admin terminal, an installer), while SendInput still counts it as
/// sent, and Freefall's hooks never see it come back: the heartbeat would
/// take them for lost. So a line that would go there is refused as a whole
/// before anything of it is posted. Key lines (type, press, hold and release
/// of keys) go to the window in front: `front_owner` is its process (0: no
/// window in front, no refusal). A click, a double click, a drag (where it
/// presses), a scroll and a held mouse button go to the top-level window
/// under the point: `owner_at`, as in [`require_off_own_windows`] (0: no
/// window there). A move alone and a button release are not checked.
/// `level` reads a process's integrity level (the last subauthority of its
/// token's integrity SID), None when the process or its token cannot be
/// opened or read, which counts as higher; `mine` is Freefall's own. Each
/// process is read once per line. `cursor` is where the pointer is now.
pub fn require_reachable(
    events: &[PlannedEvent],
    cursor: (f64, f64),
    owner_at: &dyn Fn(f64, f64) -> u32,
    front_owner: u32,
    level: &dyn Fn(u32) -> Option<u32>,
    mine: u32,
) -> Result<(), String> {
    let mut at = cursor;
    let mut reachable: Vec<u32> = Vec::new();
    for e in events {
        let receiver = match e {
            PlannedEvent::MouseMove { x, y } => {
                at = (*x, *y);
                continue;
            }
            PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. } => owner_at(at.0, at.1),
            PlannedEvent::KeyDown { .. } | PlannedEvent::KeyUp { .. } | PlannedEvent::Unicode { .. } => front_owner,
            PlannedEvent::MouseUp { .. } | PlannedEvent::Sleep { .. } => continue,
        };
        if receiver == 0 || reachable.contains(&receiver) {
            continue;
        }
        if level(receiver).is_none_or(|l| l > mine) {
            return Err(ELEVATED_WINDOW.into());
        }
        reachable.push(receiver);
    }
    Ok(())
}

/// Drive mode, pure. Plans every event's records first (an unknown key
/// refuses the whole batch before anything is sent), then sends them in
/// SendInput batches split at sleeps. `send` returns how many records
/// Windows accepted. `held` follows each event whose records all went out,
/// each key under one name ([`canonical_key`]).
/// When Windows cuts a batch short (UIPI, a secure desktop), it lets go of
/// everything the agent holds, including a key left down in the middle of
/// an event (a Unicode character), and returns an error. Typed text goes one
/// character per call (`pace_typing`, public #939). Each pause between typed
/// characters goes through `pause`, which sleeps and then checks that typing
/// may go on (`TypingWatch`); when it says no, everything held is let go and
/// the error is returned, so a stop lands within one pause. Both let-gos are
/// Freefall's own: a held Alt or Win goes up after the mask key
/// ([`mask_lone_taps`]).
pub fn drive(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
    held: &mut Held,
    send: &mut dyn FnMut(&[Record]) -> usize,
    sleep: &mut dyn FnMut(u64),
    pause: &mut dyn FnMut(u64, &Held) -> Result<(), String>,
) -> Result<(), String> {
    // One name per key, so a release under another name than the hold
    // (`release control` after `hold ctrl`) lets go of it in `held` too.
    let named: Vec<PlannedEvent> = events.iter().map(with_canonical_key).collect();
    let (paced, gaps) = pace_typing(&named);
    let events = &paced[..];
    let per_event: Vec<Vec<Record>> = events
        .iter()
        .map(|e| records_with(std::slice::from_ref(e), screen, layout))
        .collect::<Result<_, _>>()?;
    let mut i = 0;
    while i < events.len() {
        if let PlannedEvent::Sleep { ms } = events[i] {
            if !gaps[i] {
                sleep(ms);
            } else if let Err(e) = pause(ms, held) {
                let release = mask_lone_taps(release_records(held, screen, layout));
                held.clear();
                if !release.is_empty() {
                    send(&release);
                }
                return Err(e);
            }
            i += 1;
            continue;
        }
        let end = (i..events.len())
            .find(|&k| matches!(events[k], PlannedEvent::Sleep { .. }))
            .unwrap_or(events.len());
        let batch: Vec<Record> = per_event[i..end].iter().flatten().cloned().collect();
        let sent = if batch.is_empty() {
            0
        } else {
            send(&batch).min(batch.len())
        };
        let mut left = sent;
        let mut dangling = Vec::new();
        for k in i..end {
            let n = per_event[k].len();
            if left >= n {
                held.apply(&events[k]);
                left -= n;
            } else {
                dangling = ups_for(&per_event[k][..left]);
                break;
            }
        }
        if sent < batch.len() {
            let mut release = dangling;
            release.extend(release_records(held, screen, layout));
            let release = mask_lone_taps(release);
            held.clear();
            if !release.is_empty() {
                send(&release);
            }
            return Err("input: SendInput was blocked part way (UIPI or a secure desktop); held keys released".into());
        }
        i = end;
    }
    Ok(())
}

/// The keyboard layout the keys still held went down with. They go up with
/// it too: by then another window, with another layout, may be in front,
/// where a punctuation key (`hold ;`) maps to another key or to none, so the
/// held key would stay down. `L` is the platform's layout handle.
#[derive(Debug, Default)]
pub struct HeldLayout<L>(Option<L>);

impl<L: Copy> HeldLayout<L> {
    /// The layout for a batch: the held keys' while any are held, else `front`.
    pub fn for_batch(&self, front: L) -> L {
        self.0.unwrap_or(front)
    }

    /// After a batch sent with `used`: kept while keys stay held, forgotten
    /// once none do.
    pub fn after_batch(&mut self, held: &Held, used: L) {
        self.0 = (!held.is_empty()).then_some(used);
    }

    /// The layout to let every held key go with; forgotten afterwards.
    pub fn for_release(&mut self, front: L) -> L {
        self.0.take().unwrap_or(front)
    }
}

/// Records that let go of everything in `held`, as the agent's own `release
/// all` line asks: key and button ups only, without the mask key of
/// [`let_go_records`].
pub fn release_records(held: &Held, screen: VirtualScreen, layout: &dyn Fn(char) -> Option<i16>) -> Vec<Record> {
    records_each(&held.release_events(), screen, layout)
}

/// Records Freefall lets go with on its own (a stop, a question, the app's
/// end): a held button moves back to where it went down first
/// (`Held::let_go_events`), and a held Alt or Win goes up after the mask key
/// ([`mask_lone_taps`]).
pub fn let_go_records(held: &Held, screen: VirtualScreen, layout: &dyn Fn(char) -> Option<i16>) -> Vec<Record> {
    mask_lone_taps(records_each(&held.let_go_events(), screen, layout))
}

/// The mask key: virtual key 0xE8, which Windows leaves unassigned (the menu
/// mask key AutoHotkey uses). It goes out tagged like every record Freefall
/// sends, so the input hooks take it for Freefall's own.
pub const VK_MASK: u16 = 0xE8;

/// Left and right Alt, left and right Windows key. Let go of alone, each
/// acts: Win opens the Start menu, and Alt activates the menu bar of the
/// window in front and moves the keyboard focus into it.
const ALT_WIN_VKS: [u16; 4] = [0xA4, 0xA5, 0x5B, 0x5C];

/// Freefall's own let-go: when a left or right Alt or Win key goes up in
/// `records`, the mask key goes down and up just before the first of them.
/// To Windows another key then went down while they were down, so letting
/// go of them taps nothing. Only for what Freefall lets go of on its own
/// ([`let_go_records`]; `drive` when it stops a line or Windows cuts a batch
/// short): the agent's own lines, `release alt`, `release win` and `release
/// all` included, go out as written, since a lone tap there is what the
/// agent asked for. The heartbeat never waits for the mask key ([`presses`]).
pub fn mask_lone_taps(mut records: Vec<Record>) -> Vec<Record> {
    let first = records.iter().position(
        |r| matches!(*r, Record::Key { vk, flags, .. } if flags & KEYEVENTF_KEYUP != 0 && ALT_WIN_VKS.contains(&vk)),
    );
    if let Some(i) = first {
        let mask = |flags| Record::Key {
            vk: VK_MASK,
            scan: 0,
            flags,
        };
        records.insert(i, mask(KEYEVENTF_KEYUP));
        records.insert(i, mask(0));
    }
    records
}

/// Mouse record flags that press: a button going down, a wheel turning.
const MOUSE_PRESS_FLAGS: u32 = 0x0002 | 0x0008 | 0x0020 | MOUSEEVENTF_WHEEL | MOUSEEVENTF_HWHEEL;

/// What of `records` the heartbeat waits to see come back through the
/// low-level hooks (`hooks::Heartbeats`, `hooks::agent_press`): the key
/// records, which WH_KEYBOARD_LL sees, and the button and wheel records,
/// which WH_MOUSE_LL sees, as (keys, buttons and wheels). Only what presses
/// counts: a key or a button going down, a wheel turning. A pointer move may
/// never come back, and letting go (key and button ups, and the mask key
/// Freefall taps before a held Alt or Win goes up, [`mask_lone_taps`]) is
/// never waited for: a release goes out wherever it lands, a window running
/// as administrator included, whose input never reaches the hooks.
pub fn presses(records: &[Record]) -> (usize, usize) {
    records.iter().fold((0, 0), |(keys, mouse), r| match *r {
        Record::Key { vk: VK_MASK, .. } => (keys, mouse),
        Record::Key { flags, .. } if flags & KEYEVENTF_KEYUP == 0 => (keys + 1, mouse),
        Record::Mouse { flags, .. } if flags & MOUSE_PRESS_FLAGS != 0 => (keys, mouse + 1),
        _ => (keys, mouse),
    })
}

fn records_each(events: &[PlannedEvent], screen: VirtualScreen, layout: &dyn Fn(char) -> Option<i16>) -> Vec<Record> {
    events
        .iter()
        .filter_map(|e| records_with(std::slice::from_ref(e), screen, layout).ok())
        .flatten()
        .collect()
}

/// Key-up and button-up records for what a cut-short prefix left down.
fn ups_for(prefix: &[Record]) -> Vec<Record> {
    let mut down: Vec<Record> = Vec::new();
    for r in prefix {
        match *r {
            Record::Key { vk, scan, flags } if flags & KEYEVENTF_KEYUP == 0 => {
                down.push(Record::Key { vk, scan, flags })
            }
            Record::Key { vk, scan, .. } => {
                down.retain(|d| !matches!(*d, Record::Key { vk: v, scan: s, .. } if v == vk && s == scan))
            }
            Record::Mouse { flags, .. } => {
                for (dn, up) in [(0x0002, 0x0004), (0x0008, 0x0010), (0x0020, 0x0040)] {
                    if flags & dn != 0 {
                        down.push(Record::Mouse {
                            dx: 0,
                            dy: 0,
                            data: 0,
                            flags: up,
                        });
                    }
                    if flags & up != 0 {
                        down.retain(|d| !matches!(*d, Record::Mouse { flags: f, .. } if f == up));
                    }
                }
            }
            Record::Sleep { .. } => {}
        }
    }
    down.into_iter()
        .rev()
        .map(|r| match r {
            Record::Key { vk, scan, flags } => Record::Key {
                vk,
                scan,
                flags: flags | KEYEVENTF_KEYUP,
            },
            other => other,
        })
        .collect()
}

/// A VkKeyScanExW result for `c` (low byte the virtual key, high byte the
/// shift state; -1 when the layout has no key for it) to a virtual key.
/// Keys that need Shift, Ctrl or Alt on this layout are refused: the plan
/// presses exactly the keys it names.
pub fn layout_vk(c: char, scan: i16) -> Result<u16, String> {
    if scan == -1 {
        return Err(format!("key {c:?} is not on the target's keyboard layout"));
    }
    let [vk, shift] = (scan as u16).to_le_bytes();
    if shift & 0x07 != 0 {
        return Err(format!(
            "key {c:?} needs a modifier on the target's keyboard layout; use type \"{c}\""
        ));
    }
    Ok(vk as u16)
}

/// Planned events to SendInput records. Keys that need the target's layout
/// are refused here; the real backend resolves them first.
pub fn records(events: &[PlannedEvent], screen: VirtualScreen) -> Result<Vec<Record>, String> {
    records_with(events, screen, &|_| None)
}

/// [`records`] with a keyboard layout: `layout` answers VkKeyScanExW for a
/// punctuation key on the target's layout (None: no layout, refuse).
pub fn records_with(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
) -> Result<Vec<Record>, String> {
    let mut out = Vec::new();
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => out.push(Record::Mouse {
                dx: absolute(*x, screen[0], screen[2])?,
                dy: absolute(*y, screen[1], screen[3])?,
                data: 0,
                flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            }),
            PlannedEvent::MouseDown { button } => out.push(Record::Mouse {
                dx: 0,
                dy: 0,
                data: 0,
                flags: buttons(*button).0,
            }),
            PlannedEvent::MouseUp { button } => out.push(Record::Mouse {
                dx: 0,
                dy: 0,
                data: 0,
                flags: buttons(*button).1,
            }),
            PlannedEvent::Scroll { dx, dy } => {
                // Lines are positive up or left; positive wheel deltas scroll
                // up or right, so the horizontal sign flips. Checked: a huge
                // or i64::MIN distance is refused, never overflowed.
                let (Some(up), Some(left)) = (wheel_units(*dy), wheel_units(*dx)) else {
                    return Err("scroll distance exceeds the Windows wheel range".into());
                };
                for (flags, data) in [
                    (MOUSEEVENTF_WHEEL, i32::from(up)),
                    (MOUSEEVENTF_HWHEEL, -i32::from(left)),
                ] {
                    if data != 0 {
                        out.push(Record::Mouse {
                            dx: 0,
                            dy: 0,
                            data,
                            flags,
                        });
                    }
                }
            }
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                let vk = match virtual_key(key)? {
                    Vk::Code(vk) => vk,
                    Vk::NeedsLayout(c) => match layout(c) {
                        Some(scan) => layout_vk(c, scan)?,
                        None => return Err(format!("key {c:?} needs the target's keyboard layout")),
                    },
                };
                let mut flags = if is_extended(key) { KEYEVENTF_EXTENDEDKEY } else { 0 };
                if matches!(e, PlannedEvent::KeyUp { .. }) {
                    flags |= KEYEVENTF_KEYUP;
                }
                out.push(Record::Key { vk, scan: 0, flags });
            }
            PlannedEvent::Unicode { text } => {
                // UTF-16 units straight to the window: the clipboard and the
                // user's layout stay untouched; surrogate pairs included.
                // Line breaks and tabs go as Return and Tab keys (keys::typed).
                for piece in typed(text) {
                    let (vk, scan, flags) = match piece {
                        Typed::Key(vk) => (vk, 0, 0),
                        Typed::Unit(unit) => (0, unit, KEYEVENTF_UNICODE),
                    };
                    out.push(Record::Key { vk, scan, flags });
                    out.push(Record::Key {
                        vk,
                        scan,
                        flags: flags | KEYEVENTF_KEYUP,
                    });
                }
            }
            PlannedEvent::Sleep { ms } => out.push(Record::Sleep { ms: *ms }),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_letters_function_and_layout_keys() {
        assert_eq!(virtual_key("return").unwrap(), Vk::Code(0x0D));
        assert_eq!(virtual_key("cmd").unwrap(), Vk::Code(0x5B));
        assert_eq!(virtual_key("a").unwrap(), Vk::Code(0x41));
        assert_eq!(virtual_key("7").unwrap(), Vk::Code(0x37));
        assert_eq!(virtual_key("F12").unwrap(), Vk::Code(0x7B));
        assert_eq!(virtual_key(";").unwrap(), Vk::NeedsLayout(';'));
        assert!(virtual_key("f13").is_err());
        assert!(virtual_key("hyper").is_err());
        assert!(is_extended("left") && !is_extended("a"));
        for k in EXTENDED {
            let Vk::Code(vk) = virtual_key(k).unwrap() else {
                panic!("{k}")
            };
            assert!(EXTENDED_VKS.contains(&vk), "{k} {vk:#x}");
        }
    }

    #[test]
    fn absolute_mapping_hits_the_pixel_and_refuses_outside() {
        assert_eq!(absolute(0.0, 0, 1920).unwrap(), 17);
        assert_eq!(absolute(1919.9, 0, 1920).unwrap(), 65519);
        assert_eq!(absolute(-1920.0, -1920, 3840).unwrap(), 9);
        assert!(absolute(1920.0, 0, 1920).is_err());
        assert!(absolute(-1.0, 0, 1920).is_err());
        assert!(absolute(0.0, 0, 70000).is_err());
    }

    #[test]
    fn records_for_a_click_a_combo_text_and_scroll() {
        let screen = [0, 0, 1920, 1080];
        let ev = |e| vec![e];
        let r = records(&ev(PlannedEvent::MouseMove { x: 960.0, y: 540.0 }), screen).unwrap();
        assert_eq!(
            r,
            vec![Record::Mouse {
                dx: 32785,
                dy: 32798,
                data: 0,
                flags: 0xC001
            }]
        );
        let r = records(
            &[
                PlannedEvent::KeyDown { key: "control".into() },
                PlannedEvent::KeyUp { key: "right".into() },
            ],
            screen,
        )
        .unwrap();
        assert_eq!(
            r,
            vec![
                Record::Key {
                    vk: 0xA2,
                    scan: 0,
                    flags: 0
                },
                Record::Key {
                    vk: 0x27,
                    scan: 0,
                    flags: 3
                }
            ]
        );
        let r = records(&ev(PlannedEvent::Unicode { text: "é😀".into() }), screen).unwrap();
        assert_eq!(r.len(), 6, "one BMP unit plus a surrogate pair, down and up each");
        // Lines, positive up and left: 2 lines down, 1 line right.
        let r = records(&ev(PlannedEvent::Scroll { dx: -1, dy: -2 }), screen).unwrap();
        assert_eq!(
            r,
            vec![
                Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: -80,
                    flags: MOUSEEVENTF_WHEEL
                },
                Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 40,
                    flags: MOUSEEVENTF_HWHEEL
                },
            ]
        );
        assert!(records(&ev(PlannedEvent::Scroll { dx: 0, dy: 820 }), screen).is_err());
        for (dx, dy) in [(i64::MAX, 0), (0, i64::MIN), (i64::MIN, i64::MIN), (i64::MAX / 100, 1)] {
            assert!(
                records(&ev(PlannedEvent::Scroll { dx, dy }), screen).is_err(),
                "{dx} {dy}"
            );
        }
        assert_eq!(
            records(&ev(PlannedEvent::Scroll { dx: 0, dy: 819 }), screen)
                .unwrap()
                .len(),
            1
        );
        assert!(records(&ev(PlannedEvent::KeyDown { key: ";".into() }), screen).is_err());
    }

    #[test]
    fn scroll_commands_scroll_the_pixels_asked_the_way_asked() {
        // Public #1195 and #322: `scroll X Y DX DY` is in screenshot pixels,
        // DY > 0 down and DX > 0 right. 40 px are a line and 120 px (the
        // brain's NOTCH_PX) one notch of WHEEL_DELTA; the wheel's positive
        // deltas scroll up and right.
        use crate::background::{Msg, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, messages};
        use freefall_client_core::lines::parse;
        use freefall_client_core::plan::{Mapping, plan};

        let map = Mapping {
            region: [0.0, 0.0, 1920.0, 1080.0],
            frame: [1920, 1080],
        };
        let screen = [0, 0, 1920, 1080];
        let planned = |line: &str| plan(&parse(line).unwrap(), &map).unwrap();
        let wheel = |line: &str| -> Vec<(u32, i32)> {
            records(&planned(line), screen)
                .unwrap()
                .into_iter()
                .filter_map(|r| match r {
                    Record::Mouse { data, flags, .. } if flags & (MOUSEEVENTF_WHEEL | MOUSEEVENTF_HWHEEL) != 0 => {
                        Some((flags, data))
                    }
                    _ => None,
                })
                .collect()
        };
        // "scroll down" (360 px, three notches) scrolls down three notches.
        assert_eq!(wheel("scroll 10 10 0 360"), [(MOUSEEVENTF_WHEEL, -360)]);
        assert_eq!(wheel("scroll 10 10 0 -360"), [(MOUSEEVENTF_WHEEL, 360)]);
        assert_eq!(
            wheel("scroll 10 10 0 120"),
            [(MOUSEEVENTF_WHEEL, -(WHEEL_DELTA as i32))]
        );
        // Most of a 1080-line frame is no longer out of range.
        assert_eq!(wheel("scroll 10 10 0 918"), [(MOUSEEVENTF_WHEEL, -920)]);
        // Small distances still move one line, the right way.
        assert_eq!(wheel("scroll 10 10 0 3"), [(MOUSEEVENTF_WHEEL, -40)]);
        assert_eq!(wheel("scroll 10 10 0 -59"), [(MOUSEEVENTF_WHEEL, 40)]);
        // DX > 0 scrolls right: positive horizontal wheel data.
        assert_eq!(wheel("scroll 10 10 120 0"), [(MOUSEEVENTF_HWHEEL, 120)]);
        assert_eq!(wheel("scroll 10 10 -120 0"), [(MOUSEEVENTF_HWHEEL, -120)]);
        assert_eq!(
            wheel("scroll 10 10 80 -120"),
            [(MOUSEEVENTF_WHEEL, 120), (MOUSEEVENTF_HWHEEL, 80)]
        );
        // The largest distance a 16-bit wheel delta carries (819 lines), and past it.
        assert_eq!(wheel("scroll 10 10 0 32760"), [(MOUSEEVENTF_WHEEL, -32_760)]);
        assert!(records(&planned("scroll 10 10 0 32800"), screen).is_err());
        // Background mode posts the same deltas.
        assert_eq!(
            messages(&planned("scroll 10 10 0 360")).unwrap(),
            [Msg::Wheel {
                msg: WM_MOUSEWHEEL,
                x: 10.5,
                y: 10.5,
                delta: -360
            }]
        );
        assert_eq!(
            messages(&planned("scroll 10 10 80 -120")).unwrap(),
            [
                Msg::Wheel {
                    msg: WM_MOUSEWHEEL,
                    x: 10.5,
                    y: 10.5,
                    delta: 120
                },
                Msg::Wheel {
                    msg: WM_MOUSEHWHEEL,
                    x: 10.5,
                    y: 10.5,
                    delta: 80
                },
            ]
        );
        assert!(
            messages(&planned("scroll 10 10 0 32800"))
                .unwrap_err()
                .contains("wheel range")
        );
    }

    #[test]
    fn layout_keys_resolve_without_extra_modifiers() {
        // US layout: ';' is VK_OEM_1 (0xBA) unshifted; ':' needs Shift (0x01BA).
        assert_eq!(layout_vk(';', 0x00BA).unwrap(), 0xBA);
        assert!(layout_vk(':', 0x01BA).is_err());
        assert!(layout_vk('@', 0x0632).is_err(), "AltGr (ctrl+alt) refused");
        assert!(layout_vk('§', -1).is_err());
        let screen = [0, 0, 1920, 1080];
        let us = |c: char| Some(if c == ';' { 0x00BA } else { 0x01BA });
        let r = records_with(&[PlannedEvent::KeyDown { key: ";".into() }], screen, &us).unwrap();
        assert_eq!(
            r,
            vec![Record::Key {
                vk: 0xBA,
                scan: 0,
                flags: 0
            }]
        );
        assert!(records_with(&[PlannedEvent::KeyDown { key: ":".into() }], screen, &us).is_err());
    }

    #[test]
    fn modifier_guard_refuses_while_the_user_holds_one() {
        assert!(modifier_guard(&|_| false, &[]).is_ok());
        assert!(modifier_guard(&|vk| vk == 0xA2, &[]).is_err(), "left ctrl held");
        assert!(modifier_guard(&|vk| vk == 0xA3, &[]).is_err(), "right ctrl held");
        assert!(modifier_guard(&|vk| vk == 0x5C, &[]).is_err(), "right win held");
        assert!(
            modifier_guard(&|vk| vk == 0x41, &[]).is_ok(),
            "a letter is not a modifier"
        );
        assert_eq!(EXTRA_INFO as i64, freefall_client_core::safety::EVENT_TAG);
    }

    #[test]
    fn keys_the_agent_holds_are_left_out_of_the_guard() {
        // `hold control` went out: GetAsyncKeyState now reports left ctrl down.
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "control".into() });
        let agent = held_vks(&held);
        assert_eq!(agent, vec![0xA2]);
        let left_ctrl_down = |vk: u16| vk == 0xA2;
        assert!(
            modifier_guard(&left_ctrl_down, &agent).is_ok(),
            "the agent's own hold does not block it"
        );
        // The user holding the other ctrl, or shift, still blocks.
        assert!(modifier_guard(&|vk| vk == 0xA2 || vk == 0xA3, &agent).is_err());
        assert!(modifier_guard(&|vk| vk == 0xA2 || vk == 0xA0, &agent).is_err());
    }

    const SCREEN: VirtualScreen = [0, 0, 1920, 1080];

    fn no_layout(_: char) -> Option<i16> {
        None
    }

    #[test]
    fn a_held_punctuation_key_goes_up_as_it_went_down_only_with_the_same_layout() {
        // From public #1561 (fiodorov9): another window's layout maps ';'
        // elsewhere (here 'Z', as on Dvorak) or to a shifted key, which is
        // dropped, so the layout a key went down with must be kept.
        let us = |c: char| (c == ';').then_some(0x00BA);
        let other = |c: char| (c == ';').then_some(0x005A);
        let shifted = |c: char| (c == ';').then_some(0x01BC);
        let mut held = Held::default();
        let mut down = Vec::new();
        drive(
            &[PlannedEvent::KeyDown { key: ";".into() }],
            SCREEN,
            &us,
            &mut held,
            &mut |b| {
                down.extend_from_slice(b);
                b.len()
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        )
        .unwrap();
        let vk = |r: &[Record]| match r {
            [Record::Key { vk, .. }] => Some(*vk),
            _ => None,
        };
        assert_eq!(vk(&down), Some(0xBA));
        assert_eq!(vk(&release_records(&held, SCREEN, &us)), Some(0xBA));
        assert_eq!(
            vk(&release_records(&held, SCREEN, &other)),
            Some(0x5A),
            "another key goes up"
        );
        assert!(release_records(&held, SCREEN, &shifted).is_empty(), "no key goes up");
    }

    /// Layout handles 1 (US: ';' is 0xBA) and 2 (';' is Z's key).
    fn layout_of(id: u8) -> impl Fn(char) -> Option<i16> {
        move |c| (c == ';').then_some(if id == 1 { 0x00BA } else { 0x005A })
    }

    /// One drive batch the way win/input.rs sends it, with `front` in front.
    fn batch(events: &[PlannedEvent], front: u8, held: &mut Held, pin: &mut HeldLayout<u8>) -> Vec<Record> {
        let layout = pin.for_batch(front);
        let mut sent = Vec::new();
        drive(
            events,
            SCREEN,
            &layout_of(layout),
            held,
            &mut |b| {
                sent.extend_from_slice(b);
                b.len()
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        )
        .unwrap();
        pin.after_batch(held, layout);
        sent
    }

    #[test]
    fn held_keys_go_up_with_the_layout_they_went_down_with() {
        let vk = |r: &[Record]| match r {
            [Record::Key { vk, .. }] => Some(*vk),
            _ => None,
        };
        let (mut held, mut pin) = (Held::default(), HeldLayout::default());
        let down = batch(&[PlannedEvent::KeyDown { key: ";".into() }], 1, &mut held, &mut pin);
        assert_eq!(vk(&down), Some(0xBA));
        // Another window, with layout 2, is now in front.
        let up = batch(&[PlannedEvent::KeyUp { key: ";".into() }], 2, &mut held, &mut pin);
        assert_eq!(vk(&up), Some(0xBA), "the key that went down goes up");
        assert!(held.is_empty());
        // Nothing held: the front window's layout again.
        let press = batch(&[PlannedEvent::KeyDown { key: ";".into() }], 2, &mut held, &mut pin);
        assert_eq!(vk(&press), Some(0x5A));

        // release all / Esc twice / a takeover: the same rule.
        let layout = pin.for_release(1);
        assert_eq!(vk(&release_records(&held, SCREEN, &layout_of(layout))), Some(0x5A));
        held.clear();
        assert_eq!(pin.for_batch(1), 1, "forgotten after the release");
    }

    #[test]
    fn drive_tracks_holds_and_sleeps_between_batches() {
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut slept = Vec::new();
        let events = [
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::Sleep { ms: 5 },
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
        ];
        drive(
            &events,
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |ms| slept.push(ms),
            &mut |_, _| panic!("no typed text, so no typing pause"),
        )
        .unwrap();
        assert_eq!(sent.len(), 2, "split at the sleep");
        assert_eq!(slept, vec![5]);
        assert_eq!(held.names(), ["control", "mouse_left"]);
        // Release: button up, then ctrl up.
        let release = release_records(&held, SCREEN, &no_layout);
        assert_eq!(
            release,
            vec![
                Record::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 0,
                    flags: 0x0004
                },
                Record::Key {
                    vk: 0xA2,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                },
            ]
        );
    }

    #[test]
    fn typing_is_split_into_one_character_per_event() {
        let events = [
            PlannedEvent::KeyDown { key: "shift".into() },
            PlannedEvent::Unicode {
                text: "a😀\r\nb".into(),
            },
            PlannedEvent::Unicode { text: String::new() },
            PlannedEvent::Sleep { ms: 5 },
        ];
        let gap = PlannedEvent::Sleep { ms: TYPE_GAP_MS };
        let ch = |s: &str| PlannedEvent::Unicode { text: s.into() };
        let (paced, gaps) = pace_typing(&events);
        assert_eq!(
            gaps,
            [false, false, true, false, true, false, true, false, false],
            "only the pauses between characters are typing pauses, not the plan's own sleep"
        );
        assert_eq!(
            paced,
            vec![
                PlannedEvent::KeyDown { key: "shift".into() },
                ch("a"),
                gap.clone(),
                ch("😀"), // a surrogate pair stays one character
                gap.clone(),
                ch("\n"), // CR LF is one Return, as typed() sends it
                gap.clone(),
                ch("b"),
                PlannedEvent::Sleep { ms: 5 },
            ]
        );
    }

    #[test]
    fn drive_types_one_character_per_sendinput_call() {
        // Public #939: one SendInput burst of the whole text dropped and
        // repeated characters in Windows 11 Notepad.
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut paused = Vec::new();
        drive(
            &[PlannedEvent::Unicode {
                text: "hi😀\r\n".into(),
            }],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |_| panic!("typing pauses go through pause"),
            &mut |ms, _| {
                paused.push(ms);
                Ok(())
            },
        )
        .unwrap();
        let sizes: Vec<usize> = sent.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![2, 2, 4, 2], "h, i, the surrogate pair, one Return");
        assert_eq!(paused, vec![TYPE_GAP_MS; 3]);
        assert_eq!(
            sent[3],
            vec![
                Record::Key {
                    vk: VK_RETURN,
                    scan: 0,
                    flags: 0
                },
                Record::Key {
                    vk: VK_RETURN,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                },
            ]
        );
        assert!(held.is_empty());
    }

    #[test]
    fn a_stop_mid_line_ends_typing_within_one_pause_and_releases_held_keys() {
        // #939 review: Esc twice, a takeover or the brain's stop must not
        // wait for the whole line.
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let stop = std::cell::Cell::new(false);
        let mut pauses = 0;
        let r = drive(
            &[
                PlannedEvent::KeyDown { key: "shift".into() },
                PlannedEvent::Unicode { text: "abcdef".into() },
            ],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                if sent.len() == 2 {
                    stop.set(true); // the user presses Esc while 'b' goes out
                }
                b.len()
            },
            &mut |_| {},
            &mut |_, h| {
                pauses += 1;
                assert_eq!(h.names(), ["shift"], "the pause sees what the agent holds");
                if stop.get() {
                    Err("interrupted: user input while typing".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(r.unwrap_err(), "interrupted: user input while typing");
        assert_eq!(pauses, 2, "stopped at the first pause after the stop");
        assert_eq!(
            sent.len(),
            3,
            "shift + a, then b, then the release; c to f never go out"
        );
        assert_eq!(
            sent[2],
            vec![Record::Key {
                vk: 0xA0,
                scan: 0,
                flags: KEYEVENTF_KEYUP
            }],
            "shift is let go"
        );
        assert!(held.is_empty());
    }

    #[test]
    fn typing_watch_stops_on_input_modifiers_hooks_lost_and_window_changes() {
        use std::cell::Cell;
        let input = Cell::new(7u64);
        let modifier_down = Cell::new(false);
        let front = Cell::new(100isize);
        let target_windows = [100isize, 101];
        let user_input = || input.get();
        let modifiers = |_: &Held| {
            if modifier_down.get() {
                Err("bad_command: release Shift".to_string())
            } else {
                Ok(())
            }
        };
        let front_now = || front.get();
        let on_target = |w: isize| target_windows.contains(&w);
        let held = Held::default();
        let reset = || {
            input.set(7);
            modifier_down.set(false);
            front.set(100);
        };
        let watch = || TypingWatch::new(&user_input, &modifiers, &front_now, &on_target);

        let mut w = watch();
        assert!(w.check(&held).is_ok());
        assert!(w.check(&held).is_ok(), "nothing changed");
        input.set(8); // a key or button press, or a scroll, by the user
        assert!(w.check(&held).unwrap_err().starts_with("interrupted"));

        reset();
        let mut w = watch();
        input.set(u64::MAX); // the hooks are lost
        assert!(w.check(&held).unwrap_err().contains("hooks are lost"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        modifier_down.set(true);
        assert!(w.check(&held).unwrap_err().contains("Shift"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        front.set(200); // Private mode: the user switched to another app
        assert!(w.check(&held).unwrap_err().contains("no longer in front"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        front.set(101); // still the target app, but another of its windows
        assert!(w.check(&held).unwrap_err().contains("another window"));
    }

    #[test]
    fn a_target_change_mid_line_stops_typing_in_drive() {
        use std::cell::Cell;
        let front = Cell::new(1isize);
        let (user_input, modifiers) = (|| 0u64, |_: &Held| Ok(()));
        let front_now = || front.get();
        let on_target = |w: isize| w == 1;
        let mut watch = TypingWatch::new(&user_input, &modifiers, &front_now, &on_target);
        let mut held = Held::default();
        let mut typed = 0;
        let r = drive(
            &[PlannedEvent::Unicode { text: "hello".into() }],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                typed += 1;
                if typed == 3 {
                    front.set(2); // another app comes to the front after 'l'
                }
                b.len()
            },
            &mut |_| {},
            &mut |_, h| watch.check(h),
        );
        assert!(r.unwrap_err().starts_with("off_target_window"));
        assert_eq!(typed, 3, "h, e, l; the rest never goes to the other app");
    }

    #[test]
    fn long_lines_keep_the_measured_typing_pause() {
        // Public #939: squeezing long lines down to 6 ms corrupted Windows 11
        // Notepad (1/3 at 2,000 chars). Every length up to MAX_TYPE_CHARS
        // keeps the full TYPE_GAP_MS pause. The brain sends Windows Drive at
        // most 1,000 characters in one line (dispatch.py), ~15 s of pauses.
        use freefall_client_core::lines::MAX_TYPE_CHARS;
        let pause_list = |text: String| -> Vec<u64> {
            let (paced, gaps) = pace_typing(&[PlannedEvent::Unicode { text }]);
            paced
                .iter()
                .zip(gaps)
                .filter_map(|(e, g)| match e {
                    PlannedEvent::Sleep { ms } if g => Some(*ms),
                    _ => None,
                })
                .collect()
        };
        assert!(pause_list(String::new()).is_empty());
        assert!(pause_list("a".into()).is_empty());
        for n in [2, 100, 801, 802, 1000, 1500, MAX_TYPE_CHARS] {
            let pauses = pause_list("a".repeat(n));
            assert_eq!(pauses.len(), n - 1, "{n} characters");
            assert!(
                pauses.iter().all(|&ms| ms == TYPE_GAP_MS),
                "{n} characters must keep TYPE_GAP_MS"
            );
        }
        // CRLF collapses to one Return, so 1,000 CRLF pairs have 999 pauses.
        let crlf_pauses = pause_list("\r\n".repeat(1000));
        assert_eq!(crlf_pauses.len(), 999);
        assert!(crlf_pauses.iter().all(|&ms| ms == TYPE_GAP_MS));
        // The longest line the brain sends Windows Drive (1,000 characters)
        // pauses at most half of the brain's 30 s wait for the command.
        let max_pauses_ms: u64 = pause_list("a".repeat(1_000)).into_iter().sum();
        assert_eq!(max_pauses_ms, 999 * TYPE_GAP_MS);
        assert!(max_pauses_ms <= 15_000);
        // A stop mid-line still cuts a MAX_TYPE_CHARS line at the next pause.
        let mut held = Held::default();
        let sent = std::cell::Cell::new(0usize);
        let err = drive(
            &[PlannedEvent::Unicode {
                text: "a".repeat(MAX_TYPE_CHARS),
            }],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.set(sent.get() + 1);
                b.len()
            },
            &mut |_| panic!("typing pauses go through pause"),
            &mut |ms, _| {
                assert_eq!(ms, TYPE_GAP_MS);
                if sent.get() == 5 {
                    Err("interrupted: user input while typing".into())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(err, "interrupted: user input while typing");
        assert_eq!(sent.get(), 5);
    }

    #[test]
    fn a_cut_short_batch_releases_everything_held_and_the_half_typed_key() {
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "shift".into() }); // from an earlier post
        let events = [
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::Unicode { text: "ab".into() },
        ];
        let mut sent: Vec<Vec<Record>> = Vec::new();
        // Windows takes ctrl down and 'a' down, then blocks (3 of 5 records).
        let mut first = true;
        let r = drive(
            &events,
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                if std::mem::take(&mut first) { 2 } else { b.len() }
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        );
        assert!(r.unwrap_err().contains("released"));
        assert!(held.is_empty());
        let release = &sent[1];
        assert_eq!(
            release,
            &vec![
                Record::Key {
                    vk: 0,
                    scan: 'a' as u16,
                    flags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                },
                Record::Key {
                    vk: 0xA2,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                },
                Record::Key {
                    vk: 0xA0,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                },
            ],
            "the half-typed 'a', then ctrl and shift in reverse order"
        );
        // A batch with an unknown key is refused before anything is sent.
        let mut calls = 0;
        assert!(
            drive(
                &[PlannedEvent::KeyDown { key: "hyper".into() }],
                SCREEN,
                &no_layout,
                &mut held,
                &mut |_| {
                    calls += 1;
                    0
                },
                &mut |_| {},
                &mut |_, _| Ok(())
            )
            .is_err()
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn private_mode_drive_stays_on_the_target() {
        let on = |x: f64, _y: f64| x < 500.0; // the target's window covers x < 500
        let click = |x| {
            [
                PlannedEvent::MouseMove { x, y: 10.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        };
        assert!(require_on_target(&click(100.0), (900.0, 0.0), &on, true).is_ok());
        assert_eq!(
            require_on_target(&click(800.0), (100.0, 0.0), &on, true),
            Err("off_target_window".into())
        );
        // A press where the pointer already is: checked at the cursor.
        assert!(
            require_on_target(
                &[PlannedEvent::MouseDown { button: Button::Left }],
                (900.0, 0.0),
                &on,
                true
            )
            .is_err()
        );
        assert!(require_on_target(&[PlannedEvent::Scroll { dx: 0, dy: 1 }], (100.0, 0.0), &on, true).is_ok());
        // A drag that leaves the window is refused as a whole.
        let drag = [
            PlannedEvent::MouseMove { x: 100.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 700.0, y: 10.0 },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        assert!(require_on_target(&drag, (0.0, 0.0), &on, true).is_err());
        // Keys only while the target is in front; letting go always works.
        let typing = [PlannedEvent::Unicode { text: "hi".into() }];
        assert!(require_on_target(&typing, (0.0, 0.0), &on, false).is_err());
        assert!(
            require_on_target(
                &[
                    PlannedEvent::KeyUp { key: "control".into() },
                    PlannedEvent::MouseUp { button: Button::Left }
                ],
                (900.0, 0.0),
                &on,
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn unicode_newlines_and_tabs_emit_virtual_keys() {
        let got = records(
            &[PlannedEvent::Unicode {
                text: "a\r\nb\tc".into(),
            }],
            [0, 0, 1920, 1080],
        )
        .unwrap();
        let key = |vk, flags| Record::Key { vk, scan: 0, flags };
        let unit = |c: u8, flags| Record::Key {
            vk: 0,
            scan: c as u16,
            flags: KEYEVENTF_UNICODE | flags,
        };
        assert_eq!(
            got,
            vec![
                unit(b'a', 0),
                unit(b'a', KEYEVENTF_KEYUP),
                key(VK_RETURN, 0),
                key(VK_RETURN, KEYEVENTF_KEYUP),
                unit(b'b', 0),
                unit(b'b', KEYEVENTF_KEYUP),
                key(VK_TAB, 0),
                key(VK_TAB, KEYEVENTF_KEYUP),
                unit(b'c', 0),
                unit(b'c', KEYEVENTF_KEYUP),
            ]
        );
    }

    /// This process, for the own-window guards.
    const ME: u32 = 4242;

    #[test]
    fn freefall_windows_take_no_agent_pointer_or_keys() {
        // A Freefall window (the Drive consent, say) covers x >= 1000,
        // another app the rest, and no window is under y >= 2000.
        let owner_at = |x: f64, y: f64| {
            if y >= 2000.0 {
                0
            } else if x >= 1000.0 {
                ME
            } else {
                7
            }
        };
        let check =
            |events: &[PlannedEvent], cursor, front| require_off_own_windows(events, cursor, &owner_at, front, ME);
        let on_own: Result<(), String> = Err(ON_FREEFALL_WINDOW.into());
        let click = |x| {
            [
                PlannedEvent::MouseMove { x, y: 10.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        };
        assert!(check(&click(100.0), (1200.0, 10.0), 7).is_ok(), "another app's window");
        assert_eq!(check(&click(1200.0), (100.0, 10.0), 7), on_own);
        let double = [
            PlannedEvent::MouseMove { x: 1200.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        assert_eq!(check(&double, (100.0, 10.0), 7), on_own);
        let nowhere = [PlannedEvent::MouseMove { x: 1200.0, y: 2500.0 }];
        assert!(check(&nowhere, (0.0, 0.0), 7).is_ok(), "no window there is nobody's");
        // A press or a scroll where the pointer already is: checked at the cursor.
        let press = [PlannedEvent::MouseDown { button: Button::Left }];
        assert_eq!(check(&press, (1200.0, 10.0), 7), on_own);
        assert!(check(&press, (100.0, 10.0), 7).is_ok());
        let scroll = [PlannedEvent::Scroll { dx: 0, dy: -3 }];
        assert_eq!(check(&scroll, (1200.0, 10.0), 7), on_own);
        assert!(check(&scroll, (100.0, 10.0), 7).is_ok());
        let scroll_at = |x| {
            [
                PlannedEvent::MouseMove { x, y: 10.0 },
                PlannedEvent::Scroll { dx: 0, dy: -3 },
            ]
        };
        assert_eq!(check(&scroll_at(1200.0), (100.0, 10.0), 7), on_own);
        // A drag that starts or ends on a Freefall window is refused as a whole.
        let drag = |x1, x2| {
            [
                PlannedEvent::MouseMove { x: x1, y: 10.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseMove { x: x2, y: 10.0 },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        };
        assert_eq!(check(&drag(100.0, 1200.0), (0.0, 0.0), 7), on_own);
        assert_eq!(check(&drag(1200.0, 100.0), (0.0, 0.0), 7), on_own);
        assert!(check(&drag(100.0, 900.0), (1200.0, 10.0), 7).is_ok());
        // Keys and typing only while no Freefall window is in front,
        // wherever the pointer is: they go to the window in front.
        let in_front: Result<(), String> = Err(FREEFALL_WINDOW_IN_FRONT.into());
        let typing = [PlannedEvent::Unicode { text: "ok".into() }];
        let enter = [
            PlannedEvent::KeyDown { key: "return".into() },
            PlannedEvent::KeyUp { key: "return".into() },
        ];
        assert_eq!(check(&typing, (100.0, 10.0), ME), in_front);
        assert_eq!(check(&enter, (100.0, 10.0), ME), in_front);
        assert!(check(&typing, (1200.0, 10.0), 7).is_ok());
        assert!(check(&enter, (1200.0, 10.0), 0).is_ok(), "no window in front");
        // Letting go is always allowed, over or behind a Freefall window,
        // and so is a pause.
        let release = [
            PlannedEvent::KeyUp { key: "control".into() },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::Sleep { ms: 5 },
        ];
        assert!(check(&release, (1200.0, 10.0), ME).is_ok());
    }

    #[test]
    fn nothing_is_posted_while_a_freefall_window_waits_for_the_user() {
        assert!(blocked_guard(false).is_ok());
        assert_eq!(blocked_guard(true), Err(WAITING_FOR_USER.to_string()));
        assert!(own_front_guard(7, ME).is_ok());
        assert!(own_front_guard(0, ME).is_ok(), "no window in front");
        assert_eq!(own_front_guard(ME, ME), Err(FREEFALL_WINDOW_IN_FRONT.to_string()));
        // The words the agent, and through it the user, reads.
        assert_eq!(
            WAITING_FOR_USER,
            "refused: waiting for the user's answer in a Freefall window"
        );
        assert_eq!(ON_FREEFALL_WINDOW, "refused: that point is on a Freefall window");
        // The agent cannot see the Freefall window in front (it is left out
        // of the frames), so the refusal says what to do (CC-7).
        assert_eq!(
            FREEFALL_WINDOW_IN_FRONT,
            "refused: a Freefall window is in front, and Freefall leaves its windows out of your frames: \
             click the window you want to type in first"
        );
    }

    #[test]
    fn keys_and_buttons_are_waited_for_by_their_own_hook_and_releases_never() {
        // rr-safety-silent-hook-removal-undetected and rr2-heartbeat-one-seen-time:
        // what each hook's heartbeat waits for after a click, a scroll, shift
        // and two typed characters: the keyboard hook's keys, the mouse
        // hook's buttons and wheels, each counted where it presses.
        let events = [
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::Scroll { dx: 1, dy: -3 },
            PlannedEvent::KeyDown { key: "shift".into() },
            PlannedEvent::Unicode { text: "ab".into() },
            PlannedEvent::Sleep { ms: 5 },
        ];
        let records = records(&events, SCREEN).unwrap();
        assert_eq!(records.len(), 11, "{records:?}");
        assert_eq!(presses(&records), (3, 3), "shift, a and b; the click and two wheels");
        assert_eq!(presses(&records[..1]), (0, 0), "a move alone may never come back");
        assert_eq!(presses(&records[..2]), (0, 1));
        assert_eq!(presses(&records[6..8]), (1, 0), "a typed character");
        assert_eq!(presses(&[]), (0, 0));
        // w32-heartbeat-elevated-false-loss: what a release sends is never
        // waited for, nor a line that only lets go.
        let mut held = Held::default();
        for e in [
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::MouseDown { button: Button::Right },
            PlannedEvent::MouseMove { x: 300.0, y: 10.0 },
        ] {
            held.apply(&e);
        }
        let release = release_records(&held, SCREEN, &no_layout);
        let let_go = let_go_records(&held, SCREEN, &no_layout);
        assert_eq!((release.len(), let_go.len()), (2, 3), "{release:?} {let_go:?}");
        assert_eq!(presses(&release), (0, 0));
        assert_eq!(presses(&let_go), (0, 0), "the move back and the ups");
        let ups = [
            PlannedEvent::KeyUp { key: "control".into() },
            PlannedEvent::MouseUp { button: Button::Right },
        ];
        assert_eq!(presses(&super::records(&ups, SCREEN).unwrap()), (0, 0));
    }

    #[test]
    fn the_releases_drive_sends_on_its_way_out_are_never_waited_for() {
        // w32-heartbeat-elevated-false-loss: a stop mid-line (another window
        // came to the front, say one running as administrator) and a batch
        // Windows cut short let go of what the agent holds, wherever that
        // lands; the heartbeat waits only for the line's own presses.
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let r = drive(
            &[
                PlannedEvent::KeyDown { key: "shift".into() },
                PlannedEvent::Unicode { text: "abc".into() },
            ],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |_| {},
            &mut |_, _| Err("off_target_window: another window came to the front while typing".into()),
        );
        assert!(r.is_err());
        assert_eq!(sent.len(), 2, "shift + a, then the release");
        assert_eq!(presses(&sent[0]), (2, 0));
        assert_eq!(presses(&sent[1]), (0, 0), "the release: {:?}", sent[1]);
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut first = true;
        let r = drive(
            &[
                PlannedEvent::KeyDown { key: "control".into() },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::Unicode { text: "a".into() },
            ],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                if std::mem::take(&mut first) { 3 } else { b.len() }
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        );
        assert!(r.unwrap_err().contains("released"));
        assert_eq!(sent.len(), 2);
        assert_eq!(presses(&sent[1]), (0, 0), "the cut-short release: {:?}", sent[1]);
    }

    #[test]
    fn a_line_to_a_window_running_as_administrator_is_refused_before_it_is_posted() {
        // w32-heartbeat-elevated-false-loss: Windows drops input aimed at a
        // window of a higher integrity level, SendInput counts it as sent,
        // and the hooks never see it come back. Integrity levels are RIDs:
        // low 0x1000, medium 0x2000, high (as administrator) 0x3000.
        const LOW: u32 = 0x1000;
        const MEDIUM: u32 = 0x2000;
        const HIGH: u32 = 0x3000;
        // Under the point, by x: an app at Freefall's own level (11), an
        // elevated Task Manager (12), a process whose token cannot be read
        // (13), a lower one (14, a Store app), then no window at all.
        let owner_at = |x: f64, _y: f64| match x {
            x if x < 500.0 => 11,
            x if x < 1000.0 => 12,
            x if x < 1500.0 => 13,
            x if x < 2000.0 => 14,
            _ => 0,
        };
        let reads = std::cell::RefCell::new(Vec::new());
        let level = |pid: u32| {
            reads.borrow_mut().push(pid);
            match pid {
                11 => Some(MEDIUM),
                12 => Some(HIGH),
                14 => Some(LOW),
                _ => None,
            }
        };
        let check = |events: &[PlannedEvent], cursor, front| {
            require_reachable(events, cursor, &owner_at, front, &level, MEDIUM)
        };
        let refused: Result<(), String> = Err(ELEVATED_WINDOW.into());
        let click = |x| {
            [
                PlannedEvent::MouseMove { x, y: 10.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        };
        // Clicks: equal, lower, higher, a lookup that fails, no window.
        assert!(check(&click(100.0), (700.0, 10.0), 12).is_ok(), "Freefall's own level");
        assert!(check(&click(1700.0), (700.0, 10.0), 12).is_ok(), "a lower level");
        assert_eq!(check(&click(700.0), (100.0, 10.0), 11), refused, "as administrator");
        assert_eq!(
            check(&click(1200.0), (100.0, 10.0), 11),
            refused,
            "unreadable counts as higher"
        );
        assert!(check(&click(2500.0), (700.0, 10.0), 12).is_ok(), "no window there");
        // Keys go to the window in front, wherever the pointer is: equal,
        // lower, higher, a lookup that fails, no window in front.
        let typing = [PlannedEvent::Unicode { text: "hi".into() }];
        assert!(check(&typing, (700.0, 10.0), 11).is_ok());
        assert!(check(&typing, (700.0, 10.0), 14).is_ok());
        assert_eq!(check(&typing, (100.0, 10.0), 12), refused);
        assert_eq!(check(&typing, (100.0, 10.0), 13), refused);
        assert!(check(&typing, (700.0, 10.0), 0).is_ok(), "no window in front");
        // Press, hold and release of keys alike.
        let press = [
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::KeyDown { key: "c".into() },
            PlannedEvent::KeyUp { key: "c".into() },
            PlannedEvent::KeyUp { key: "control".into() },
        ];
        assert_eq!(check(&press, (100.0, 10.0), 12), refused);
        assert_eq!(check(&press[..1], (100.0, 10.0), 12), refused, "hold");
        assert_eq!(check(&press[3..], (100.0, 10.0), 12), refused, "release of a key");
        // A drag is checked where it presses, a scroll where it turns, a
        // held button where the pointer is.
        let drag = |x1, x2| {
            [
                PlannedEvent::MouseMove { x: x1, y: 10.0 },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseMove { x: x2, y: 10.0 },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        };
        assert_eq!(check(&drag(700.0, 100.0), (100.0, 10.0), 11), refused);
        assert!(check(&drag(100.0, 700.0), (700.0, 10.0), 11).is_ok());
        let scroll = [
            PlannedEvent::MouseMove { x: 700.0, y: 10.0 },
            PlannedEvent::Scroll { dx: 0, dy: -3 },
        ];
        assert_eq!(check(&scroll, (100.0, 10.0), 11), refused);
        assert_eq!(check(&scroll[1..], (700.0, 10.0), 11), refused, "at the cursor");
        let hold = [PlannedEvent::MouseDown { button: Button::Left }];
        assert_eq!(check(&hold, (700.0, 10.0), 11), refused);
        assert!(check(&hold, (100.0, 10.0), 12).is_ok());
        // A move alone, a button release and a pause are never checked.
        let quiet = [
            PlannedEvent::MouseMove { x: 700.0, y: 10.0 },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::Sleep { ms: 5 },
        ];
        reads.borrow_mut().clear();
        assert!(check(&quiet, (1200.0, 10.0), 12).is_ok());
        assert!(reads.borrow().is_empty(), "nothing read: {:?}", reads.borrow());
        // Each process is read once per line.
        let double = [
            PlannedEvent::MouseMove { x: 100.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        assert!(check(&double, (0.0, 10.0), 11).is_ok());
        assert!(check(&press, (0.0, 10.0), 11).is_ok());
        assert_eq!(*reads.borrow(), [11, 11], "one read per line");
        // Freefall itself running as administrator reaches those windows.
        assert!(require_reachable(&click(700.0), (0.0, 0.0), &owner_at, 12, &level, HIGH).is_ok());
        assert_eq!(
            ELEVATED_WINDOW,
            "off_target_window: that window runs as administrator, out of Freefall's reach"
        );
    }

    #[test]
    fn a_freefall_window_opening_mid_line_stops_typing_within_one_pause() {
        // win/input.rs checks the app's question and the window in front at
        // every typing pause: a consent or confirmation window that opens
        // while a line types stops it at the next character, and what the
        // agent holds is let go.
        use std::cell::Cell;
        for (asks, front, error) in [(true, 7, WAITING_FOR_USER), (false, ME, FREEFALL_WINDOW_IN_FRONT)] {
            let blocked = Cell::new(false);
            let front_owner = Cell::new(7u32);
            let mut held = Held::default();
            let mut sent: Vec<Vec<Record>> = Vec::new();
            let r = drive(
                &[
                    PlannedEvent::KeyDown { key: "shift".into() },
                    PlannedEvent::Unicode { text: "abcdef".into() },
                ],
                SCREEN,
                &no_layout,
                &mut held,
                &mut |b| {
                    sent.push(b.to_vec());
                    if sent.len() == 2 {
                        // The app's window opens while 'b' goes out.
                        blocked.set(asks);
                        front_owner.set(front);
                    }
                    b.len()
                },
                &mut |_| {},
                &mut |_, _| {
                    blocked_guard(blocked.get())?;
                    own_front_guard(front_owner.get(), ME)
                },
            );
            assert_eq!(r.unwrap_err(), error);
            assert_eq!(
                sent.len(),
                3,
                "shift + a, then b, then the release; c to f never go out"
            );
            assert_eq!(
                sent[2],
                vec![Record::Key {
                    vk: 0xA0,
                    scan: 0,
                    flags: KEYEVENTF_KEYUP
                }],
                "shift is let go"
            );
            assert!(held.is_empty());
        }
    }

    /// The events of one line, on a 1920x1080 frame.
    fn planned(line: &str) -> Vec<PlannedEvent> {
        use freefall_client_core::lines::parse;
        use freefall_client_core::plan::{Mapping, plan};
        let map = Mapping {
            region: [0.0, 0.0, 1920.0, 1080.0],
            frame: [1920, 1080],
        };
        plan(&parse(line).unwrap(), &map).unwrap()
    }

    /// The records drive mode sends for one line.
    fn line_records(line: &str) -> Vec<Record> {
        records(&planned(line), SCREEN).unwrap()
    }

    fn key(vk: u16, flags: u32) -> Record {
        Record::Key { vk, scan: 0, flags }
    }

    const VK_BACK: u16 = 0x08;
    const VK_DELETE: u16 = 0x2E;

    #[test]
    fn delete_and_del_are_the_delete_key_and_backspace_and_bksp_are_backspace() {
        // The brain on Windows reads a literal `delete` or `del` as the
        // Delete key (`forwarddelete`, act/keys.py normalize_key), and its
        // gate judges the line so. An approved `press delete` must not press
        // Backspace, which goes up a folder in Explorer and erases the
        // character before the caret.
        use crate::background::{Msg, WM_KEYDOWN, WM_KEYUP, messages};
        let (ext, up) = (KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP);
        for name in ["delete", "del", "forwarddelete", "Delete", "DEL"] {
            assert_eq!(virtual_key(name), Ok(Vk::Code(VK_DELETE)), "{name}");
            assert!(is_extended(name), "{name} goes out as an extended key");
        }
        for name in ["backspace", "bksp", "BackSpace"] {
            assert_eq!(virtual_key(name), Ok(Vk::Code(VK_BACK)), "{name}");
            assert!(!is_extended(name), "{name}");
        }
        for line in ["press delete", "press del", "press forwarddelete", "hotkey Delete"] {
            assert_eq!(
                line_records(line),
                [key(VK_DELETE, ext), key(VK_DELETE, ext | up)],
                "{line}"
            );
        }
        for line in ["press backspace", "press bksp"] {
            assert_eq!(line_records(line), [key(VK_BACK, 0), key(VK_BACK, up)], "{line}");
        }
        // Ctrl+Delete deletes the next word; Shift+Delete deletes a file past
        // the Recycle Bin, which the gate asks about first.
        assert_eq!(
            line_records("press ctrl+delete"),
            [
                key(0xA2, 0),
                key(VK_DELETE, ext),
                key(VK_DELETE, ext | up),
                key(0xA2, up)
            ]
        );
        assert_eq!(
            line_records("press shift+del"),
            [
                key(0xA0, 0),
                key(VK_DELETE, ext),
                key(VK_DELETE, ext | up),
                key(0xA0, up)
            ]
        );
        assert_eq!(
            line_records("press ctrl+backspace"),
            [key(0xA2, 0), key(VK_BACK, 0), key(VK_BACK, up), key(0xA2, up)]
        );
        // Held and let go of the same way.
        let mut held = Held::default();
        for e in planned("hold delete") {
            held.apply(&e);
        }
        assert_eq!(held_vks(&held), [VK_DELETE]);
        assert_eq!(release_records(&held, SCREEN, &no_layout), [key(VK_DELETE, ext | up)]);
        // Background mode posts the same key, with the extended bit.
        assert_eq!(
            messages(&planned("press del")).unwrap(),
            [
                Msg::Key {
                    msg: WM_KEYDOWN,
                    vk: VK_DELETE
                },
                Msg::Key {
                    msg: WM_KEYUP,
                    vk: VK_DELETE
                },
            ]
        );
        assert!(EXTENDED_VKS.contains(&VK_DELETE) && !EXTENDED_VKS.contains(&VK_BACK));
    }

    #[test]
    fn a_named_key_is_extended_by_its_name_as_by_its_code() {
        // Drive mode sets the extended flag from a key's name (`is_extended`),
        // background mode from its code (`EXTENDED_VKS`): every name agrees.
        for (name, vk) in NAMED {
            assert_eq!(is_extended(name), EXTENDED_VKS.contains(vk), "{name} {vk:#x}");
        }
    }

    #[test]
    fn each_key_goes_by_one_name_that_presses_the_same_key() {
        // rr4-alias-phantom-modifier: the names the brain takes for one key
        // become one name, which goes out as the same key.
        use freefall_client_core::plan::is_modifier;
        for (name, one) in [
            ("ctrl", "control"),
            ("CTRL", "control"),
            ("alt", "option"),
            ("win", "cmd"),
            ("enter", "return"),
            ("esc", "escape"),
            ("bksp", "backspace"),
            ("del", "delete"),
            ("forwarddelete", "delete"),
            ("Delete", "delete"),
            ("rightcontrol", "rightcontrol"),
            ("A", "a"),
            ("F4", "f4"),
            (";", ";"),
            ("hyper", "hyper"),
        ] {
            assert_eq!(canonical_key(name), one, "{name}");
        }
        for (name, vk) in NAMED {
            let one = canonical_key(name);
            assert_eq!(canonical_key(&one), one, "{name}");
            assert_eq!(virtual_key(&one), Ok(Vk::Code(*vk)), "{name}");
            assert_eq!(is_extended(&one), is_extended(name), "{name}");
            // A question parks every held key and presses again only the
            // modifiers (session.rs press_again): each one keeps its kind.
            assert_eq!(is_modifier(&one), MODIFIER_VKS.contains(vk), "{name}");
        }
    }

    #[test]
    fn a_key_held_under_one_name_is_let_go_under_another() {
        // rr4-alias-phantom-modifier: after `hold ctrl` then `release
        // control`, Windows had Ctrl up but `held` still listed ctrl. The app
        // reported it held, the next question parked it, and after Allow it
        // went down again before the approved line.
        let (ext, up) = (KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP);
        let post = |e: PlannedEvent, held: &mut Held, sent: &mut Vec<Record>| {
            drive(
                &[e],
                SCREEN,
                &no_layout,
                held,
                &mut |b| {
                    sent.extend_from_slice(b);
                    b.len()
                },
                &mut |_| {},
                &mut |_, _| Ok(()),
            )
            .unwrap()
        };
        for (hold, release, vk, flags) in [
            ("ctrl", "control", 0xA2, 0),
            ("control", "ctrl", 0xA2, 0),
            ("alt", "option", 0xA4, 0),
            ("win", "cmd", 0x5B, ext),
            ("delete", "del", VK_DELETE, ext),
            ("del", "forwarddelete", VK_DELETE, ext),
            ("forwarddelete", "delete", VK_DELETE, ext),
            ("bksp", "backspace", VK_BACK, 0),
            ("backspace", "bksp", VK_BACK, 0),
            ("enter", "return", VK_RETURN, 0),
            ("return", "enter", VK_RETURN, 0),
            ("esc", "escape", 0x1B, 0),
        ] {
            let (mut held, mut sent) = (Held::default(), Vec::new());
            post(PlannedEvent::KeyDown { key: hold.into() }, &mut held, &mut sent);
            assert_eq!(held.names(), [canonical_key(hold)], "hold {hold}");
            post(PlannedEvent::KeyUp { key: release.into() }, &mut held, &mut sent);
            assert!(held.is_empty(), "hold {hold}, release {release}: {:?}", held.names());
            assert_eq!(
                sent,
                [key(vk, flags), key(vk, flags | up)],
                "hold {hold}, release {release}"
            );
        }
        // Each key is held once, whichever name each line used.
        let (mut held, mut sent) = (Held::default(), Vec::new());
        for name in ["ctrl", "control", "Ctrl", "enter", "return"] {
            post(PlannedEvent::KeyDown { key: name.into() }, &mut held, &mut sent);
        }
        assert_eq!(held.names(), ["control", "return"]);
        assert_eq!(
            release_records(&held, SCREEN, &no_layout),
            [key(VK_RETURN, up), key(0xA2, up)]
        );
    }

    #[test]
    fn freefall_lets_go_of_a_held_alt_or_win_after_the_mask_key() {
        // Let go of alone, Win opens the Start menu, and Alt activates the
        // menu bar of the window in front, where the step the user then
        // allows would type. When Freefall lets go on its own (a question, a
        // stop), the mask key goes down and up just before them.
        let (ext, up) = (KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP);
        let holding = |keys: &[&str]| {
            let mut held = Held::default();
            for k in keys {
                held.apply(&PlannedEvent::KeyDown { key: (*k).into() });
            }
            held
        };
        let let_go = |keys: &[&str]| let_go_records(&holding(keys), SCREEN, &no_layout);
        let (mask_down, mask_up) = (key(VK_MASK, 0), key(VK_MASK, up));
        for (name, alt_or_win) in [
            ("alt", key(0xA4, up)),
            ("option", key(0xA4, up)),
            ("rightoption", key(0xA5, ext | up)),
            ("win", key(0x5B, ext | up)),
            ("cmd", key(0x5B, ext | up)),
            ("rightcmd", key(0x5C, ext | up)),
        ] {
            assert_eq!(
                let_go(&[name]),
                [mask_down.clone(), mask_up.clone(), alt_or_win],
                "{name}"
            );
        }
        // Shift and Ctrl tap nothing: no mask key.
        assert_eq!(let_go(&["shift"]), [key(0xA0, up)]);
        assert_eq!(let_go(&["control"]), [key(0xA2, up)]);
        assert_eq!(let_go(&["shift", "rightcontrol"]), [key(0xA3, ext | up), key(0xA0, up)]);
        // With Ctrl, the mask key goes just before Alt goes up, in either order.
        assert_eq!(
            let_go(&["control", "alt"]),
            [mask_down.clone(), mask_up.clone(), key(0xA4, up), key(0xA2, up)]
        );
        assert_eq!(
            let_go(&["alt", "control"]),
            [key(0xA2, up), mask_down.clone(), mask_up.clone(), key(0xA4, up)]
        );
        // Win and Alt: one mask key, before the first of them.
        assert_eq!(
            let_go(&["win", "alt"]),
            [mask_down.clone(), mask_up.clone(), key(0xA4, up), key(0x5B, ext | up)]
        );
        // A held mouse button with Alt: the button goes back and up as
        // before, then the mask key and Alt.
        let mut held = Held::default();
        let mut button_only = Held::default();
        for e in [
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::KeyDown { key: "alt".into() },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 300.0, y: 10.0 },
        ] {
            held.apply(&e);
            if !matches!(e, PlannedEvent::KeyDown { .. }) {
                button_only.apply(&e);
            }
        }
        let button = let_go_records(&button_only, SCREEN, &no_layout);
        assert_eq!(button.len(), 2, "the move back, then the button up: {button:?}");
        assert_eq!(
            button[1],
            Record::Mouse {
                dx: 0,
                dy: 0,
                data: 0,
                flags: 0x0004
            }
        );
        let mut expected = button;
        expected.extend([mask_down.clone(), mask_up.clone(), key(0xA4, up)]);
        assert_eq!(let_go_records(&held, SCREEN, &no_layout), expected);
        // The heartbeat waits for none of it; a typed 'è' (U+00E8) still
        // counts, since the mask key is told by its virtual key.
        assert_eq!(presses(&let_go(&["win", "alt"])), (0, 0));
        assert_eq!(presses(&expected), (0, 0));
        assert_eq!(presses(&line_records("type \"è\"")), (1, 0));
        // The agent's own lines go out as written: `release alt`, `release
        // win`, `press alt` and `release all` (release_records) tap them
        // alone when that is what the agent wrote.
        assert_eq!(line_records("release alt"), [key(0xA4, up)]);
        assert_eq!(line_records("release win"), [key(0x5B, ext | up)]);
        assert_eq!(line_records("press alt"), [key(0xA4, 0), key(0xA4, up)]);
        assert_eq!(release_records(&holding(&["alt"]), SCREEN, &no_layout), [key(0xA4, up)]);
        assert_eq!(
            release_records(&holding(&["win"]), SCREEN, &no_layout),
            [key(0x5B, ext | up)]
        );
    }

    #[test]
    fn a_line_freefall_stops_or_windows_cuts_short_lets_go_of_alt_after_the_mask_key() {
        // The agent holds Alt from an earlier line. A stop mid-line, or a
        // batch Windows cuts short, lets go on Freefall's own: the mask key
        // first, and the heartbeat waits for none of it.
        let up = KEYEVENTF_KEYUP;
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "alt".into() });
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let r = drive(
            &[PlannedEvent::Unicode { text: "ab".into() }],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |_| {},
            &mut |_, _| Err("interrupted: user input while typing".into()),
        );
        assert_eq!(r.unwrap_err(), "interrupted: user input while typing");
        assert_eq!(sent.len(), 2, "a, then the release: {sent:?}");
        assert_eq!(sent[1], [key(VK_MASK, 0), key(VK_MASK, up), key(0xA4, up)]);
        assert_eq!(presses(&sent[1]), (0, 0));
        assert!(held.is_empty());
        // Windows takes Ctrl down and 'a' down, then blocks: 'a' and Ctrl go
        // up, then the mask key and Alt.
        held.apply(&PlannedEvent::KeyDown { key: "alt".into() });
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut first = true;
        let r = drive(
            &[
                PlannedEvent::KeyDown { key: "control".into() },
                PlannedEvent::Unicode { text: "a".into() },
            ],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                if std::mem::take(&mut first) { 2 } else { b.len() }
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        );
        assert!(r.unwrap_err().contains("released"));
        let typed_up = Record::Key {
            vk: 0,
            scan: 'a' as u16,
            flags: KEYEVENTF_UNICODE | up,
        };
        assert_eq!(
            sent[1],
            [
                typed_up,
                key(0xA2, up),
                key(VK_MASK, 0),
                key(VK_MASK, up),
                key(0xA4, up)
            ]
        );
        assert_eq!(presses(&sent[1]), (0, 0));
        assert!(held.is_empty());
    }

    #[test]
    fn the_input_hooks_take_the_mask_key_for_freefalls_own() {
        // The mask key goes out tagged like every record (win/input.rs puts
        // EXTRA_INFO in each dwExtraInfo). With Alt down the keyboard hook
        // sees it as WM_SYSKEYDOWN, else WM_KEYDOWN: no takeover, no Esc, no
        // user input that stops a typed line. Seen, it only tells that the
        // keyboard hook works (`agent_press`).
        use crate::hooks::{
            WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP, agent_press, counts_as_user_input, keyboard,
        };
        use freefall_client_core::safety::{Decision, InputArbiter};
        let mut arbiter = InputArbiter::new();
        for wparam in [WM_SYSKEYDOWN, WM_SYSKEYUP, WM_KEYDOWN, WM_KEYUP] {
            let ours = keyboard(wparam, u32::from(VK_MASK), EXTRA_INFO, 1.0).unwrap();
            assert!(!counts_as_user_input(&ours), "{wparam:#x}");
            assert_eq!(arbiter.observe(ours, true), Decision::Ignore, "{wparam:#x}");
            assert!(agent_press(&ours), "{wparam:#x}");
        }
        assert!(!arbiter.kill.stopped());
        // The tag decides: the same key from another program is the user's.
        let theirs = keyboard(WM_SYSKEYDOWN, u32::from(VK_MASK), 0, 2.0).unwrap();
        assert!(counts_as_user_input(&theirs));
        assert_eq!(arbiter.observe(theirs, true), Decision::Interrupt);
        // No modifier: the guard never takes it for one the user holds.
        assert!(!MODIFIER_VKS.contains(&VK_MASK));
        assert!(modifier_guard(&|vk| vk == VK_MASK, &[]).is_ok());
    }
}
