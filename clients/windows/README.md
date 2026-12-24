# Freefall for Windows

The Windows client: the shared Rust core (`../core`) plus real Windows
backends. The command-line client, `freefall-windows`, talks to the brain over
the loopback WebSocket like the macOS app does. The Windows app,
`freefall-app`, keeps a Drive session open for the brain's MCP tools (see
[Windows app (Drive mode)](#windows-app-drive-mode)).

```
freefall-windows [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
                 [--mode dry-run|background|guide] [--private APP] [--seconds N]
freefall-windows --fake ...      # fake backends, any OS: nothing captured or touched
```

Dry-run is the default. Full screen is the default capture scope; `--private
APP` (the executable name, e.g. `notepad`) binds the session to the topmost
running instance of that app (pid plus process creation time). Background
mode needs `--private APP`: it only acts on the bound app, and a full-screen
session binds none. The client prints what it shares before the first
frame, and Windows draws its yellow capture border around it while the run
lasts. `--private WindowsTerminal` is refused: its tabs can hold other
programs, so the agent could see or type into the wrong one. Start a shell in
a console window of its own (`conhost.exe powershell`) and name the shell.
A Store app is found by its own executable (`Notepad`, `CalculatorApp`), not by
ApplicationFrameHost, which draws every Store app's frame:
`--private ApplicationFrameHost` is refused for that reason. When no window
matches, the error lists the visible windows it considered (title, executable
file name, and why each did not count); titles can name your files, so edit
them before sharing that list.
Esc twice stops everything.

Command results and replies go to stdout. The exit status is 0 when the task
is done, when you stopped it with Esc twice, or when there was no `--text`
(a connection check); 1 when the brain stopped the task, `--seconds` ran out
first or the run failed (no brain, for one), with the reason on stderr; 2 for bad arguments, including a blank
`--text`. The Linux client (`freefall-linux`) shares this runner.

If every build script fails on Windows with `LNK1104: cannot open file
...build_script_build-*.exe`, the checkout path is too long: files under
`clients\target` add about 130 characters, and the linker cannot open paths
over 260. Clone to a shorter path, or point Cargo at a short folder for the
session:

```powershell
$env:CARGO_TARGET_DIR = "C:\ft"
```

## What each part does

| Part | Windows API | Decisions (tested on any OS) |
|---|---|---|
| Process identity, window list | `OpenProcess` + `GetProcessTimes` (exited processes refused), `EnumWindows`, `IsWindowVisible`, `IsIconic`, `DWMWA_CLOAKED`, `DWMWA_EXTENDED_FRAME_BOUNDS` | `winlist.rs` |
| Capture, full screen | Windows.Graphics.Capture monitor item, D3D11 staging readback, WIC JPEG | `frame.rs` (crop, fit the longer edge to 1920) |
| Capture, Private mode | one capture item per top-level window of the target, composited on black; no window or a failed window capture means no frame; `Frame.owner` is the target | `frame.rs` (composite), `winlist.rs` (paint order) |
| Accessibility | `IUIAutomation`, `ElementFromHandleBuildCache` on the target's windows, one cache request (control view, subtree) | `uia.rs` (`to_ax`, rect mapping, re-locating an element) |
| Secure fields | `IsPassword` cached; the value is never in the cache request and is read afterwards for plain fields only, never for a password field or under one; a password field is never acted on by element | `uia.rs` (`reads_value`, `plan_act`) |
| Act, background | `InvokePattern`, `TogglePattern`, `SelectionItemPattern`, `ExpandCollapsePattern`, `ValuePattern.SetValue`, `SetFocus`; raw lines as messages posted to the target's own windows (`WindowFromPoint` checked against the target; keys go to the target thread's focus window, or, when Windows reports none because the app is in the background, its caret window, active window, then topmost window). The pointer never moves. Shortcuts with modifiers need drive mode. | `uia.rs` (`plan_act`), `background.rs`, `winlist.rs` (`first_window`) |
| Act, drive | `SendInput`, every record tagged `EVENT_TAG` in `dwExtraInfo`; typed text goes one character per call with a 15 ms pause at every length (one burst lost and repeated characters in Windows 11 Notepad, and squeezing long lines down to 6 ms still corrupted 2,000-character runs, public #939); the brain refuses a Drive `type` line over 1,000 characters (about 15 s) and tells the model to split it; before each character after the first, a user key or button press, a scroll, lost hooks, a held modifier or another window in front stops the line and lets go of held keys; refused while the user holds left or right Shift, Ctrl, Alt or Win (keys the agent holds itself are left out); in Private mode every point and press must be on the target's window and keys go out only while it is in front; a line whose keys would go to a window running as administrator (a higher integrity level than Freefall's, read with `OpenProcessToken` and `TokenIntegrityLevel`), or whose click, scroll or held button would land on one, is refused before anything of it is posted; punctuation through `VkKeyScanExW` on the foreground layout; key names as the brain reads them on Windows, in background mode too: `delete` and `del` press the Delete key (`VK_DELETE`, an extended key, like `forwarddelete`), `backspace` and `bksp` press Backspace (the Linux client keeps the macOS names, where `delete` is Backspace) | `keys.rs` (`drive`, `pace_typing`, `modifier_guard`, `require_on_target`, `require_reachable`, `virtual_key`) |
| Held keys and buttons | what the agent holds (`hold control`, `hold mouse`) is tracked and let go of on Esc twice, takeover, `release all`, a `SendInput` that Windows cuts short (including a character left half typed) and exit; `computer.input.nack` lists what was released. Each key is held under one name, whatever name a line gives it (`ctrl` and `control`, `alt` and `option`, `win` and `cmd`, `enter` and `return`, `esc` and `escape`, `bksp` and `backspace`, `del`, `delete` and `forwarddelete`): `hold ctrl` then `release control` lets go of Ctrl, and the nack and the held keys the app reports name it `control`. A `press` of a held key ends with that key up. With the app's confirmations, held Shift, Ctrl, Alt and Win go up while a question waits and down again just before the step the user approves; with a mouse button held, the button is let go and the step is denied at once without asking. The brain refuses a step that would ask while the agent holds any other key (Return, Backspace, a letter) before it asks (`held_key`, naming the keys to release); should one still reach the app, every held key is let go and the step is denied at once without asking. When Freefall lets go on its own (a question, Esc twice, a takeover, Stop, a step denied for a held key or button, the task's end, Drive consent off, exit, a line Freefall stops or Windows cuts short), the unassigned virtual key 0xE8 goes down and up, tagged like all Freefall input, just before a held Alt or Win goes up: letting go then opens neither the Start menu nor the menu bar of the window in front. The agent's own `release alt`, `release win` and `release all` lines go out as written, and the heartbeat never waits for the 0xE8 key | core `plan::Held`, `plan::is_modifier`, `Input::release_all`, `session.rs` (`ask_user`, `press_again`); `keys.rs` (`canonical_key`, `let_go_records`, `mask_lone_taps`); the brain's `server/dispatch.py` (`held_key_refusal`) |
| Esc twice, takeover | `WH_KEYBOARD_LL` and `WH_MOUSE_LL` on their own thread, never swallowing input; the session polls them between brain messages and before every command. Each hook has its own heartbeat: the agent's tagged key presses must come back through `WH_KEYBOARD_LL` within 2 s, and its button and wheel presses through `WH_MOUSE_LL`; releases are never waited for. When one does not (Windows removed that hook without notice), the session stops as on Esc twice, the app drops its monitor and starts a new one, and the session waits for the user's Resume. Drive stays stopped until Freefall starts again only when the hook loop ends unasked (`GetMessageW` returns -1, or a `WM_QUIT` the monitor did not post), when the hooks cannot be put back, or on a fourth loss within 10 minutes | `hooks.rs` (`Heartbeats`, `Loss`, `Reinstalls`), `win/monitor.rs` (`loss`), `app.rs` (`LossNotice`), core `safety.rs` (`MonitorRestored`), `session.rs` (`poll_user`) |

Esc twice stops the session in every mode. Takeover (user input interrupting
the agent) applies while commands run or the agent holds a key or button,
and not in background or guide mode, as in the macOS app: the rest of the
batch never runs and held keys are let go.

Esc twice may not reach Freefall while a window running as administrator
has focus: Windows does not pass input meant for an elevated window to a
non-elevated process's hooks. Click a normal window first, or close the
terminal running `freefall-windows`. The client says so before the first frame.

Drive mode needs a consent UI. The headless `freefall-windows` has none, so it
refuses `--mode drive` (TODO in `clients/core/src/runner.rs`); the Windows app
below asks for consent in a window of its own. The drive fixes above are
tested with fakes on any OS and, on the Windows runner, by
`tests/e2e_windows.rs`; none has run on a real desktop yet.

The session sends `platform: "windows"` in `session.create`, so the brain plans
ctrl shortcuts (`cmd` is the Windows key there), the safety gate confirms
Shift+Delete and checks other combos for risk, and typed text goes through
the Windows shell deny rules.

Coordinates: the client is per-monitor DPI aware (v2), so global points are
physical pixels and every display reports scale 1. Full-screen capture uses
the primary monitor (display 1). At startup, `--private APP` picks the monitor
showing the largest part of the app's topmost visible window. It stays on
that monitor for the session. If you move the app to another monitor, start
a new session there.

## Windows app (Drive mode)

`freefall-app` is a windowed program (no console) that lets the agent behind
Freefall's MCP tools (`freefall_observe`, `freefall_act`, `freefall_set_mode`
and the others) use your real mouse and keyboard, with you in charge. The MCP
servers need no change: they find its brain on the port they already watch
(`~/.freefall/control-8765.json` for 8765).

**Use it from any agent.** Connect your MCP client over stdio or loopback
HTTP. See [Drive on Windows](../../docs/agents/windows-drive.md) for client
settings, examples and how to time clicks between frames.

```
freefall-app [--brain ws://127.0.0.1:8765/v1/session] [--frame-ms N] [--seconds N]
freefall-app --check [--brain URL]
freefall-app --mcp-config claude|codex|json [--brain URL]
```

Start: put `freefall-app.exe` in the `bin` folder of a Freefall install, next
to `freefall-windows.exe` (the MSI does not ship it yet), and run it. Then:

1. It starts its own brain: the bundled one (`brain\python\python.exe`, one
   folder above `bin`) on the brain port, with a fresh owner token and no
   console window. That brain serves this app only and stops when the app
   quits. A launcher's brain is used only if it proves the token the launcher
   gave the app. The app never shares a Freefall brain someone else runs and
   never moves to another port, where the MCP servers would not find it. One
   app runs at a time: starting `freefall-app` again while it runs brings the
   running app's status window back on screen and exits with code 0. So
   nothing else may hold port 8765: if a Freefall brain already answers there
   (the Start menu's "Freefall brain" window), it says so and exits with
   code 3; close that one first. If another program holds the port, it names
   the port and exits with code 1.
2. It asks for Drive consent in a window of its own: Allow Drive or Cancel.
   The consent names no single agent: any AI agent that uses Freefall's MCP
   tools, with the model provider it uses. Only a real mouse click on Allow
   counts: the agent's own input is tagged and refused, a message posted or
   sent to the window answers nothing, and nothing counts in the window's
   first half second. Cancel, Esc or the window's X quits, and the brain
   stops with the app. A click on its buttons or text does not make the
   window active, so your first click counts even right after a click on
   the taskbar. After you click another window, Esc reaches it again once
   you click its title bar.
3. It opens one Drive session, full screen on display 1. Before the first
   frame it asks, in a window like the consent window, who may receive the
   screen when that set of recipients is new (kept in
   `~/.freefall/client-consent.json`, shared with `freefall-windows`): each
   hosted service the brain names, one per line, and any AI agent that uses
   Freefall's MCP tools, with the model provider it uses. Only a real click
   on Share counts; Cancel, or closing the window, quits.
4. It keeps the session open: a frame every second while idle
   (`--frame-ms`), the brain's commands as they come. A click-through "Drive
   on" pill at the top of the screen and the status window show what happens.
   When the displays change (docking, a projector, a new resolution),
   Freefall puts the status window and any open question back on the new
   main screen, and a status window you minimized comes back at its bottom
   left when you restore it.

Stop and Resume: Esc twice, or Stop in the status window, stops everything.
Held keys and buttons are let go (a held Alt or Win without opening the
menu bar or the Start menu), queued commands fail and every open
confirmation is denied. Nothing runs and no frame is sent until you click
Resume: nothing the brain or the agent sends can resume. Moving the mouse or
pressing a key while the agent acts takes over from it. Quit, or closing the
status window, ends the app and its brain.

Windows can drop one of Freefall's input hooks without notice when the PC
is very busy. Freefall notices within about two seconds of the agent's next
key (the keyboard hook) or its next click or scroll (the mouse hook), whose
own input no longer comes back through that hook. Until it does, Esc twice
may not work; Stop and Quit in the status window always do. Then Drive
stops as on Esc twice, Freefall puts its hooks back, and the status window
says "Freefall put its input hooks back. Check that Esc twice works, then
click Resume." Resume works again. Drive stays stopped, Resume does nothing
and the status window asks you to quit Freefall and start it again only
when the hook thread ends, when the hooks cannot be put back, or on a
fourth loss within 10 minutes.

Confirmations: when the brain asks before a risky step (pressing Return, or
typing text with spaces when nothing reports the focused field, for example),
a small window at the top centre of the screen, just below the pill, says
what the agent wants to do, with Allow and Deny, and Windows beeps once.
Allow takes a click only once your pointer moved onto it after it appeared
there: a click from a pointer that was already resting where Allow
appeared, on the Allow of a question that just closed for example, is not
taken. Windows beeps and a bold line says "Move the pointer onto Allow,
then click it." When a bold line makes the window taller and Allow moves
down, move the pointer onto Allow again before you click; at the bottom
of the screen the window grows upward, Allow stays where it was, and your
earlier move still counts. A question that opens less than 3 s after
another one closed also takes another slot, lower where the screen has
room; the slots that do not fit all open at the bottom of the screen. A
step that types shows its text in quotes, however the agent wrote it, with the
command language's escapes: `\t` is a Tab, `\n` a Return and `\\` a
backslash, so `type "C:\\temp"` types the path `C:\temp`, and
`type "C:\temp"` types `C:`, a Tab, then `emp`. The window writes out the
control characters the step types, where they stand: a Tab as `\t`, a
carriage return as `\r`, any other control character as `\u{XXXX}`, and a
backslash typed before one of them as `\\`. Invisible characters
(zero-width spaces, direction marks) are left out. A long step keeps its
start and its end, with a "..." where its middle is cut. A bold line under
the step says what does not show: how many characters the cut hides and,
among them, how many line breaks and tabs, counted as the step types them
(a `\n` or `\t` written in the step counts, even when the "..." splits it,
`\\n` does not, and real line breaks and tabs count too), and how many
invisible characters were left out, so it can show when nothing is cut
("Not shown: 2 invisible characters."). The step's own text may hold a
"...", but it cannot write that line. Only your mouse click answers (Enter
and Space do nothing), and no answer before the countdown ends (58 s at
most, ending a little before the brain stops waiting, so an Allow the
window takes is never too late) is a no. If an Allow still arrives too
late, the status line says so.

Allow counts only while the window that was in front when the question
showed is still in front: the step acts on whatever window and selection
are current when it runs, and a key has no point to check. If you switched
windows meanwhile, a click on Allow is not taken: Windows beeps and a bold
line names the program that was in front (its file name, never a window
title). Bring it back with its taskbar button or Alt+Tab, not a click
inside it, then click Allow, or click Deny: a click inside it could select
another tab, row, file or field, and the step would act on that. A
question that showed while no window was in front (the PC locked, or a UAC
prompt on screen) is tied to the first window in front after it, which
Freefall checks ten times a second; from then on, Allow counts only while
that window is in front. A click on its Allow before then, while a window
is in front, is not taken: it ties the question to that window, and a bold
line names that program. Click Allow again if the step is for it, or click
Deny. If no window at all is in front when you click Allow before then,
the click counts: there is no window to tie the question to, and the step
acts on whatever is in front when it runs. app.log notes each click this
paragraph says is not taken, with the confirmation's id. A click inside
the window can still change its selection or focus, so answer before you
work there. Your input while a question waits is no takeover, and neither
is moving the mouse to answer, or away right after.

While a question is on screen nothing is posted, and the agent holds
nothing. Shift, Ctrl, Alt and Win that the agent holds go up before the
question shows (Alt and Win without opening the menu bar or the Start
menu) and go down again just before the step you approve, which runs as
the window describes it (`press w (held: control)` is still Ctrl+W). The
`(held: ...)` part names every key the brain counts as held, from its own
record and from the app's last report, so just after a key goes up it can
still name it. A no, no answer, Esc twice or the task's end leaves them
up. A step that would ask while the agent holds any other key (Return,
Backspace, a letter) is refused by the brain before it asks, and the agent
reads which keys to release (`held_key: release return first. ...`):
pressing that key again after your Allow would act a second time, for
example send a message twice. Should such a step still reach the app,
Freefall lets go of every key it holds and denies the step at once without
asking. A mouse button the agent holds (a drag) is let go and that step is
denied at once too, since it can no longer run as described. When the app
denies a step this way, the status line says why.

Freefall's own windows are left out of the frames (Windows 10 2004 or later;
a line of the status window says when Windows refuses), the agent's points
and keys are refused on them, and Private mode never binds Freefall itself.
Left out of the frames also means left out of screen sharing and remote
desktop tools (AnyDesk, TeamViewer, Teams, Zoom): the consent, the pill and
the confirmations do not show there. To show them there, set
`FREEFALL_SHOW_WINDOWS_IN_CAPTURE=1` before you start the app. The agent may
then see them in its frames too (a line of the status window says so), but
its input still cannot answer them.

`--check` prints a plain report and starts, captures and shows nothing: the
program's path, whether the bundled brain is there, and what holds the brain
port (free, a Freefall brain, another program). The app has no console, so
send the report somewhere: `freefall-app --check | Out-String` in PowerShell,
or `cmd /c "freefall-app --check > check.txt"`. PowerShell's own `>` does not
wait for a windowed program and captures nothing.

`--seconds N` quits by itself N seconds after you allowed Drive. Exit codes:
0 when you quit or said no (or Freefall was already running), 1 when
Freefall cannot start, 2 for a bad argument, 3 when another Freefall's brain
holds the port.

Connect any agent: any MCP client can drive the app, whatever model is
behind it (Claude Code or Claude Desktop, Codex, Bionic, Cursor and others).
Each one starts Freefall's MCP server with the bundled brain's Python
(`brain\python\python.exe -I -B -m freefall.cli mcp`), and that server finds
the app's brain on the brain port. `--mcp-config` prints the entry to paste,
with this install's path filled in and escaped for its format, and starts,
captures and shows nothing:

- `claude`: the `claude mcp add` command for Claude Code, and the same
  server as an entry for `~/.claude.json`.
- `codex`: a `[mcp_servers.freefall]` table for `~/.codex/config.toml`, with
  `tool_timeout_sec = 600`, since one `freefall_act` call can wait up to
  60 s for each line that asks you, plus up to 30 s per command.
- `json`: `{"mcpServers": {"freefall": ...}}` for Bionic's `mcp.json`,
  Cursor, Claude Desktop and other clients.

With `--brain` on another port, the entry also sets `FREEFALL_PORT` so the
MCP server looks there. As for `--check`, send the output somewhere:
`cmd /c "freefall-app --mcp-config codex > freefall.toml"`. Without a
bundled brain next to the app it says so and exits with code 1. Client
settings, the HTTP transport and how to time clicks between frames are in
[Drive on Windows](../../docs/agents/windows-drive.md).

The app writes its steps and the session's events to
`%USERPROFILE%\.freefall\app.log`, with times in UTC (over 1 MiB at start, the
log moves to `app.log.1`). It never writes a frame, a typed text, a say line
or what a confirmation asks, only the confirmation's id. When a click on
Allow, Share or Resume is not taken, it says why, and names any program
involved by its file name, never by a window title.

Limits to know:

- Another program running as you can still click Freefall's windows with
  input it injects without Freefall's tag: a click injected while your
  pointer rests on an Allow you moved onto counts, and so does one after a
  move it injects itself. Such a program can also draw over the screen, or
  bring a Freefall window forward under your pointer. Freefall puts its
  windows back where they settled when another program moves or resizes
  them, also when it does so without asking Windows first
  (`SWP_NOSENDCHANGING`), and starts the half-second settle again whenever
  one moves or comes forward; such a program can still inject the click
  itself. The guards (tagged input refused, the half-second settle, Allow
  only after a move onto it, no answer by keyboard or by a message posted
  or sent to the windows) keep the agent out, not every program on the PC.
- Allow, Share and Resume take no click while a see-through window of
  another program lies over the button: one that a click can pass through
  (click-through, colour-keyed, or transparent pixel by pixel). Ordinary
  windows do not count, nor app windows drawn with one transparency level
  for the whole window, as Chromium and Electron apps are, nor, when
  Windows lets Freefall read it, windows of programs with UIAccess
  (Magnifier, Narrator, Voice Access, the on-screen keyboard). A window
  counts where its visible frame is, not its invisible resize border.
  Freefall brings its own window to the front instead, and the next click
  counts. When it cannot rise above that window, or that window puts itself
  back on top, the click is not taken and the window names the program (a
  bold line in a confirmation, a line under the consent text, the status
  line for Resume), and so does app.log: close or pause that program's
  overlay and click again, or click Deny or Cancel.
- Windows can remove Freefall's input hooks without notice when the PC is
  very busy. Freefall notices within about two seconds of the agent's next
  key, click or scroll, stops Drive and puts the hooks back: click Resume
  once Esc twice works (quit and start it again only after a fourth loss
  within 10 minutes). Until Freefall notices, Esc twice may not work, but
  Stop and Quit in the status window do. A keyboard hook lost while the
  agent only clicks goes unnoticed until the agent's next key. A program
  that swallows the agent's last keys or clicks before Freefall sees them
  (a key remapper) stops Drive the same recoverable way.
- Windows running as administrator (an elevated Task Manager, an admin
  terminal, an installer) are out of the agent's reach. Drive refuses a
  whole line aimed at one before anything of it is posted: keys while such
  a window is in front, or a click, double click, drag start, scroll or
  held button over one. The agent gets "off_target_window: that window runs
  as administrator, out of Freefall's reach". A window whose process
  Freefall cannot read counts as such a window. Letting go of held keys and
  buttons still goes out. If Freefall itself runs as administrator, those
  windows are in reach. Esc twice may not reach Freefall while one of them
  is in front: click a normal window first.
- Input from a remote-control program such as AnyDesk is not tagged, so it
  counts as yours: its clicks answer Freefall's windows and take over from the
  agent like your own.

## Tests

```
make test-windows      # every decision above, on any OS
make check-windows     # the real backends type-check for x86_64-pc-windows-msvc, warnings denied
make test-clients      # plus the real brain: tests/brain_platform.rs checks ctrl is planned for this client
```

`tests/e2e_windows.rs` runs on a real Windows desktop only (the
`windows-latest` CI job sets `FREEFALL_WINDOWS_E2E=1`): it starts the brain
with a scripted fake model and the fixture app (`src/bin/fixture.rs`: a Name
field, a Password field holding a known secret, a button), binds to the
fixture in Private mode, types into the field and presses the button through
UI Automation, and checks that the fixture saw the press, the secret never
appeared in any tree, every read and frame was the fixture's, a full-screen
frame is a JPEG of the primary display, and the hooks turn the user's Esc
twice into a stop while ignoring the agent's own tagged Esc.

## Windows CI coverage

The [CI workflow](../../.github/workflows/ci.yml) runs Clippy and the Rust
client tests on a Windows runner, then the desktop end-to-end tests against
the fixture app: capture, UI Automation and the hooks. The separate `msi` job
builds the installer, then installs, checks and removes it.

Try the release on your own setup and report differences, especially for
particular apps, Windows versions and display configurations.

## Packaging

`packaging/build-msi.ps1` builds `Freefall-<version>-x64.msi` (WiX 5, pinned):
the release client in `bin\` (added to PATH), the python.org Windows
embeddable Python in `brain\python\` (version and SHA-256 pinned in the
script), the brain and its dependencies next to it, `freefall-brain.cmd`
to start it on loopback, and `freefall.cmd`, the Start menu entry. Only
`bin\` goes on PATH, so `bin\freefall-brain.cmd` runs the brain launcher one
folder up: `freefall-brain.cmd` (arguments pass through, e.g. `--port 8799`)
and `freefall-windows` both work by name in a new terminal (public #1105).

- **Started by hand.** `freefall-windows` run from a terminal, without
  `--fake`, starts the bundled brain itself when nothing listens at `--brain`
  (public #1213: it used to stop at "connection refused"). It finds the brain
  one folder above its own `bin\` (`brain\python\python.exe`), runs it the
  way `freefall-brain.cmd` does on the `--brain` port, waits up to a minute
  for it to listen, prints its notes (a missing model key, for one), and
  stops it when the run ends; the brain also exits when the client's pipe to
  it closes. If the brain exits before it listens, never listens, or dies
  during the run, the error ends with the brain's own output, one `brain:`
  line each. `--fake` never starts one (it is the Start menu entry's check),
  and a client outside an install adds how to start a brain to "cannot reach
  the brain".

- **The brain proves it is ours.** A brain the client or the Start menu entry
  starts gets a fresh 32-byte owner token in `FREEFALL_OWNER_TOKEN` (the
  entry makes it with the bundled Python). Every client run sends a fresh
  nonce and HMAC-SHA256(token, "freefall owner app\n" + nonce) in
  `session.create` and needs HMAC-SHA256(token, "freefall owner brain\n" +
  nonce) back in `session.created`: the Mac app's handshake. Until then the
  client acts on nothing the brain sends (no command, element table or
  confirmation reply), and without it the run stops with "brain not
  verified" before any frame. The token never crosses the socket. If another
  program (not a Freefall brain) holds the asked port, the client starts its
  brain on the next free one, up to 10 ports on. A brain started by hand
  (`freefall-brain.cmd`, no token) is used as it is, and the run prints
  "brain not verified: this launch did not start the brain".

- **A second launch.** A brain started with a token serves only the
  Freefall that started it. A second Start menu launch, or
  `freefall-windows` in a terminal, while that brain runs is refused by
  it: the client says "another Freefall is running ... Close that Freefall
  first (on Windows, the "Freefall brain" window on the taskbar)" and exits
  3, and the Start menu entry prints "Freefall is already running" at once
  instead of waiting a minute for a second brain that cannot get the port.
  If the first launch's brain window was closed, `freefall-windows` starts
  its own brain with a fresh token.

- **Keys and hosted services.** The brain the client or the Start menu entry
  starts keeps the keys set in the shell (that is where the planner's key
  lives on Windows), but runs with `serve --only-named-hosted`: the safety
  check and speech-to-text use a hosted model only when you named one
  (`decider` / `stt` in the brain's config file, `FREEFALL_DECIDER` /
  `FREEFALL_STT`, or `--decider` / `--stt` to `freefall-brain.cmd`).
  Otherwise the safety check is the offline `local` checker and push to talk
  is off, even with `OPENAI_API_KEY` set, and the brain prints a `note:`
  saying so (public #1250). Every run then prints which hosted services the
  brain sends the screen, text or audio to, from its `session.created`, for
  example `hosted services the brain sends screen, text or audio to:
  Anthropic (planner)`. A self-hosted server is named when its
  `FREEFALL_<VENDOR>_BASE_URL` in this shell is not loopback; an
  OpenAI-compatible server without one is named as "set in the brain's
  config". `freefall-brain.cmd` run by hand does not add the flag.

- **What a user sees.** The installer shows the license, its progress and a
  last page that says where Freefall was installed and that it is in the
  Start menu (WiX's UI extension, pinned to the WiX version). The Start menu
  entry "Freefall" (all users) runs `freefall.cmd`. It first says that the
  Windows preview plans each task and shows what it would do, and does not
  click or type yet. It starts the brain in its own minimized window through
  `freefall-brain.cmd`, unless a brain already answers. It waits up to a
  minute for the connection check to pass (`freefall-windows --fake` with no
  task: fake backends, so the check installs no input hooks and captures no
  screen), then asks for tasks and runs each one with `freefall-windows` in
  dry-run. `cmd.exe` runs both launchers, so no new program ships for them;
  the build writes them with CRLF line ends. Apps and features lists Freefall
  with links to the project and its issues, and removes it.
- **Package check.** Before installing anything, the `msi` CI job and the
  release job run `scripts/ci/check_msi.py tables` on the built MSI. It reads
  the MSI's own database and fails unless it ships `freefall.cmd`, both
  `freefall-brain.cmd` copies, the client, the brain's `python.exe` and
  `LICENSE.txt`, the Start menu entry running `freefall.cmd`, the PATH entry,
  the setup pages and the upgrade code. The v0.2.0 MSI had no launchers, no
  Start menu entry and no setup pages (public #1440, #1462). The same script
  runs locally with msitools: `python3 scripts/ci/check_msi.py tables <msi>`.
- **No Visual C++ runtime needed.** The client links the C runtime in
  (`+crt-static`): a clean Windows has no Visual C++ runtime, and the
  v0.2.0 client needed `VCRUNTIME140.dll`. The CI runners have that runtime,
  so the build checks the client's imports (`check_msi.py imports`) instead.
- **Install check.** The `msi` CI job and the release job run
  `packaging/check-msi.ps1` on the runner after the build. It installs the
  MSI silently and checks the Apps and features entry (name, version,
  publisher, uninstall command), the Start menu entry and its target, the
  installed files, that the installed brain imports, and, with the PATH a
  new terminal gets, that `freefall-brain.cmd` and `freefall-windows` are
  found by name and the brain starts by name. Then it uninstalls
  and checks that the entry, the Start menu entry and the folder are gone.

- **Signed Python.** Windows Smart App Control, which runs only signed or
  reputable code, blocked the unsigned `_asyncio.pyd` and `_overlapped.pyd` of
  the earlier standalone CPython, so the brain could not start (public #810).
  python.org's embeddable Python is signed, and the build fails unless every
  `.exe`, `.dll` and `.pyd` in it has a valid signature from an exact,
  expected signer, matched by certificate thumbprint and common name: the
  Python Software Foundation for everything except `vcruntime140.dll` and
  `vcruntime140_1.dll`, which are Microsoft's: their own signature ("Microsoft
  Windows Software Compatibility Publisher"), or the Windows system catalog's
  ("Microsoft Windows"), which Windows can report instead because it ships the
  same DLLs. The SHA-256 pin on the archive fixes the files themselves. A
  failed check lists every file that did not match.
- **Hash-locked dependencies,** as the macOS DMG does: every dependency is an
  exact pin in `pyproject.toml` (with `pywin32`, mcp's Windows-only
  dependency, under a `sys_platform == 'win32'` marker), installed from
  `scripts/brain-lock-windows.txt` (`python3 scripts/dmg_brain.py lock`
  regenerates it with `uv pip compile --python-platform x86_64-pc-windows-msvc
  --generate-hashes`) with `--require-hashes --no-deps`, wheels only, from
  PyPI only, with `PIP_CONFIG_FILE` set to the null device and no `PIP_*`
  variable from the build machine. The build fails if the lock and the pins
  differ or if pip installed anything that is not an exact pin. The embeddable
  Python has no pip, so a host Python of the same minor version installs into
  its `Lib\site-packages` through a throwaway build venv, and the brain itself
  is built offline (`--no-build-isolation --no-index`) with the locked
  setuptools.
- **Only what the brain runs,** as the macOS DMG does (`PRUNE_SITE` in
  `scripts/dmg_brain.py`). setuptools is left out after the build: its
  unsigned launchers would ship, and its `distutils-precedence.pth` would run
  at every brain start. Of pywin32 only what mcp imports stays: `pywintypes`,
  `win32api`, `win32con` and `win32job` (with `_win32sysloader` and the
  pywintypes DLL). Pythonwin, COM, ISAPI, the service host, the demos, tests,
  headers and the other extension modules are left out. The build, and the
  install check on the installed copy, import these modules and fail if they
  do not load.
- **Still unsigned:** the client and the compiled parts of some dependency
  wheels (cffi, cryptography, msgpack, pillow, pydantic-core, pywin32,
  rpds-py, websockets). The build prints them; Smart App Control judges those
  by reputation.
- **Isolated brain:** `freefall-brain.cmd` runs `python.exe -I -B`, so user
  site-packages, `PYTHONPATH` and `PYTHONUSERBASE` cannot load code into it.
- **No build-machine paths:** the client is built with `--remap-path-prefix`
  for the checkout and the cargo home, pip installs with `--no-compile`,
  `direct_url.json` and the console-script launchers are removed, byte-code is
  compiled once with
  `python -B -m compileall -f -s <stage> -p brain\python --invalidation-mode unchecked-hash`,
  and the build fails if any staged file still names the checkout, the stage
  folder or the cargo home.

It builds a file; it does not sign, upload or publish. The `msi` CI job runs it
on every pull request, with Python 3.13 as the host.

```
pwsh clients/windows/packaging/build-msi.ps1 -HostPython python
```
