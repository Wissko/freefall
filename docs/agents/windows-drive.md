# Drive on Windows

## What the Windows app does

Run `freefall-app.exe` from the install's `bin` folder. See the
[Windows app setup](../../clients/windows/README.md#windows-app-drive-mode)
if the executable is missing. Keep the app open. It starts its own Python
brain on `127.0.0.1:8765` and keeps one Drive session open. Each MCP server
running as you finds that session through `~/.freefall/control-8765.json`.
Only connect clients you trust. They share the screen and controls.

Only a person can click **Allow Drive** in the consent window. Review who
receives the screen when asked. Drive sees and can act anywhere on the
primary screen. Freefall hides its own windows from frames and refuses
agent input on them. The status line says when they are not hidden: Windows
cannot hide them, or the user set `FREEFALL_SHOW_WINDOWS_IN_CAPTURE=1` to
see them over screen sharing or remote desktop.

A small Freefall window at the top centre of the screen asks you, with a
beep, to **Allow** or **Deny** individual steps. Move the pointer onto
**Allow** and click to answer: a click from a pointer that was already
resting there when the window appeared is not taken. Without an answer
within its countdown (58 seconds at most) the step is denied. **Allow**
works only while the window that was in front when the question appeared
is still in front; a question that appeared while no window was in front
(the PC locked, for example) is tied to the first window in front after
it. A click on **Allow** before that, while a window is in front, is not
taken and names that window's program; with no window in front at all, it
counts. If you switched windows, a click on **Allow** is not taken and the
question then names that window's program: bring it back with its taskbar
button or Alt+Tab, not a click inside it, then click **Allow**, or click
**Deny**.
Shift, Ctrl, Alt and Win that the agent holds go up while the window
waits, without opening a menu bar or the Start menu, and go down again
just before a step you allow. A step that would ask while the agent holds
any other key is refused without asking. Press Esc twice or click
**Stop** to stop input and frames, release held keys and buttons and deny
pending confirmations. Only you can click **Resume**. Windows running as
administrator are out of the agent's reach; if one has focus, click a
normal window first so Freefall can hear Esc. Quit closes the session and
its brain.

## Connect your agent

Use the bundled Python at
`%LOCALAPPDATA%\Programs\Freefall\brain\python\python.exe`.
In JSON and TOML, replace `%LOCALAPPDATA%` with the value printed by
`echo %LOCALAPPDATA%` in Command Prompt. Clients may leave the placeholder
unexpanded. Keep backslashes doubled in JSON. Merge the entry into any
existing server list.

The app can print these entries for you, with your install's path filled
in and escaped: `freefall-app --mcp-config json` (or `claude`, or `codex`)
from the install's `bin` folder. It is a windowed program, so send its
output to a file, for example
`cmd /c "freefall-app --mcp-config json > freefall.json"`.

### Claude Code, Claude Desktop, Bionic and Cursor

Use this same stdio configuration in the file for your client.

- Claude Code uses `~/.claude.json` for user settings.
- Claude Desktop uses `%APPDATA%\Claude\claude_desktop_config.json`.
- Bionic uses its `mcp.json`.
- Cursor uses `~/.cursor/mcp.json` or the project's `.cursor/mcp.json`.

```json
{
  "mcpServers": {
    "freefall": {
      "command": "%LOCALAPPDATA%\\Programs\\Freefall\\brain\\python\\python.exe",
      "args": ["-I", "-B", "-m", "freefall.cli", "mcp"]
    }
  }
}
```

For Claude Code you can also run this in Command Prompt, which expands
the path for you.

```bat
claude mcp add freefall -- "%LOCALAPPDATA%\Programs\Freefall\brain\python\python.exe" -I -B -m freefall.cli mcp
```

### Codex CLI and app

Add this to `~/.codex/config.toml`. The single quotes keep backslashes
literal.

```toml
[mcp_servers.freefall]
command = '%LOCALAPPDATA%\Programs\Freefall\brain\python\python.exe'
args = ["-I", "-B", "-m", "freefall.cli", "mcp"]
tool_timeout_sec = 600
```

Allow 600 seconds for tool calls. A `freefall_act` call can wait up to
60 seconds for each line that asks for confirmation, plus up to 30 seconds
per command. Keep batches short.

### Other stdio clients

Name the server `freefall` and use the `command` and `args` above. If the
client takes a single command line, use the expanded path in this line.

```bat
"%LOCALAPPDATA%\Programs\Freefall\brain\python\python.exe" -I -B -m freefall.cli mcp
```

### HTTP-only clients

Run the brain's streamable HTTP MCP server on loopback only. Set
`FREEFALL_MCP_TOKEN` in the server's environment to a random secret of at
least 32 printable ASCII characters without spaces. Pick a free port
(`8766` here) and keep this Command Prompt open.

```bat
"%LOCALAPPDATA%\Programs\Freefall\brain\python\python.exe" -I -B -m freefall.cli mcp --http 127.0.0.1:8766
```

Connect to `http://127.0.0.1:8766/mcp`. Send `Authorization: Bearer <token>`
on every request, replacing `<token>` with the same secret.

With either transport, reload the client and call `freefall_observe`.
Check that the mode is `drive` and that you see the primary screen.

## How to drive well

These timings came from a Windows 11 ARM64 desktop at 200% scaling.

- Use pixel coordinates from the **newest** `freefall_observe` frame
  (1920 pixels on the long edge here). Do not apply Windows scaling again.
- Make one screen-changing action per `freefall_act` call. Frames arrive
  about once a second and can lag the screen by 1 to 2.5 seconds. After a
  click that opens a menu, dialog or page, end the call with `wait 1500`
  to `wait 2500` (milliseconds). Observe again before the next click.
  If the view is stale, wait and observe again. A second click on a menu
  that seemed closed once selected its first item.
- Always click the target field or window immediately before `type` in
  the same call. Keys go to the front window. Without the click, text
  once went into the agent's own chat box.
- Plain text without spaces normally goes through at once. Text with
  spaces, Return and Space ask for confirmation. In full-screen Drive
  the safety gate cannot see which element has focus.
- In quoted command strings, `\t` becomes Tab and `\n` becomes a newline.
  Write them that way: a raw Tab or other control character shows written
  out in the user's confirmation (`\t`, `\u{XXXX}`). Use
  `type "C:/temp/notes"` or `type "C:\\temp\\notes"`. JSON needs a second
  round of escaping for backslashes. The user's confirmation always shows a
  `type` line's text quoted with these escapes, however the line was
  written: an unquoted `type C:\temp` (a backslash and a t) shows as
  `type "C:\\temp"`.
- Names of one key are one key: `hold ctrl` then `release control` lets
  go of Ctrl, and so do `alt` and `option`, `win` and `cmd`, `enter` and
  `return`, `esc` and `escape`, `del` and `delete`, and `bksp` and
  `backspace`. A `press` of a key the agent holds lets go of it too: after
  `hold down` then `press down`, nothing is held.
- `press delete` or `press del` presses the Delete key (it deletes the
  next character, or the selected file in Explorer); `press backspace` or
  `press bksp` presses Backspace. `press shift+delete` deletes past the
  Recycle Bin, so the step asks first. `press alt` still activates the
  menu bar of the window in front, and so do `hold alt` and `release alt`
  with no key between them; `hold win` and `release win` alone open the
  Start menu. When Freefall lets go of a held Alt or Win itself (for a
  question, a stop or the end of the act), nothing opens.
- Across a line that may ask for confirmation, hold only Shift, Ctrl, Alt
  or Win: after the user's **Allow**, Freefall would press any other held
  key again, and Return would act twice. Freefall refuses such a step
  before it asks: the act's result reads `<line> (denied: held_key:
  release return first. ...)`, with the keys named as the agent wrote them
  (`hold Enter` gives `enter`). Nothing of the line is posted and the act
  stops, as for any denial. Send the step again without holding those
  keys: every act lets go of held keys when it ends, so a `release return`
  in the next act is harmless but not needed.
- Windows running as administrator (an elevated Task Manager, an admin
  terminal, an installer) are out of reach. A line whose keys would go to
  one in front, or whose click, scroll or held button would land on one,
  fails with `off_target_window: that window runs as administrator, out of
  Freefall's reach`, and nothing of it is posted. Click a normal window
  first, or ask the user to do that step.
- The user's **Allow** counts only while the window that was in front when
  the step asked is still in front, since the step acts on whatever is in
  front when it runs. A step that asked while no window was in front (the
  PC locked) is tied to the first window in front after it. If the user
  switched windows meanwhile, their **Allow** is not taken until they bring
  that window back.

The `freefall_act` tool description gives the same rules for held keys,
key names and administrator windows.

For example, pass these `lines` to `freefall_act` to focus a field and
type. Replace the sample coordinates with the field's location.

```json
{"lines": ["click 640 410", "type \"notes\"", "wait 1500"]}
```

In native file dialogs, prefer clicks and type-ahead. Click the list and
type one letter in the same call. Use `double X Y` to open a folder and
`scroll X Y 0 N` with positive `N` to scroll down.

If a web button needs a longer press, send these lines in one call, then
observe again.

```text
move X Y
hold mouse
wait 120
release mouse
wait 1500
```

**Paused** after the user moved the mouse means they took over. Observe
again and continue when the window is free. Never act on a window the user
is using. Call `freefall_stop` to cancel the task and pending commands.

## Troubleshooting

- `mode unavailable on this client` usually means the app is not running.
  The MCP server alone has only a dry-run fallback. Start `freefall-app`,
  allow Drive and observe again.
- `Another Freefall brain is already running` means the app cannot start
  its own brain: the Start menu's **Freefall brain** window is open, or
  another Freefall brain holds the port. Close it, then start the app
  again. Starting the app while it already runs only brings its status
  window back.
- `Freefall can no longer see Esc twice` means Windows dropped one of
  Freefall's input hooks, which it can do without notice when the PC is
  very busy. Freefall notices within about two seconds of the agent's next
  key, click or scroll; until then Esc twice may not work, but **Stop** and
  **Quit** in the status window do. Drive stops, Freefall puts its hooks
  back, and the status window says "Freefall put its input hooks back.
  Check that Esc twice works, then click Resume." After the user's
  **Resume** the agent can act again. Quit Freefall and start it again only
  when the status window keeps saying "Freefall can no longer see Esc
  twice, so Drive stays stopped. Quit Freefall and start it again.": after
  a fourth loss within 10 minutes, when the hooks cannot be put back, or
  when the hook thread ends.
- `off_target_window: that window runs as administrator, out of Freefall's
  reach` means the line's keys would go to a window running as
  administrator, or its click, scroll or held button would land on one.
  Nothing of the line was posted. Click a normal window first, or ask the
  user to do that step.
- `(denied: ... (not confirmed))` means the step was not approved. If no
  one clicked **Allow** within the countdown (58 seconds at most), the
  request expired. The agent sees only `(not confirmed)`; the status window
  and `app.log` say why when an **Allow** came too late, or when a step was
  denied without asking because the agent held a mouse button (a drag) or,
  rarely, a key the brain did not know was held.
- `held_key: release return first. In Windows Drive a step that needs the
  user's yes cannot run while a key other than Shift, Ctrl, Alt or Win is
  held.` means the step would have asked the user while the agent held
  that key, named as the agent wrote it. Freefall refused it before asking:
  nothing of the line was posted and the act stopped. The act's end let go
  of the key, so send the step again without holding it.
- "The window in front changed since this question (it was X.exe)" in a
  confirmation means the step would go to another window than the one in
  front when it asked. Bring that window back with its taskbar button or
  Alt+Tab, not a click inside it (that click could select another tab, row
  or file), then click **Allow**, or click **Deny**.
- "This question opened while no window was in front. The step will act on
  X.exe" means the question appeared while the PC was locked or a UAC
  prompt was on screen, and is now tied to that program's window, in front
  now. Click **Allow** again if the step is for it, or click **Deny**.
- "Allow was not taken: the pointer has not moved onto it since it
  appeared there" means the pointer was already resting where **Allow**
  appeared, for example on the **Allow** of a question that had just
  closed. Read the question, move the pointer onto **Allow** and click it,
  or click **Deny**.
- "Allow was not taken: a see-through window of X.exe stays over it" (or
  Allow Drive, Share or Resume) means an overlay of that program, such as a
  screen-sharing toolbar or a pointer highlighter, keeps itself above
  Freefall's window. Close or pause it and click again, or click **Deny**.

Check the latest entries in `~/.freefall/app.log` (UTC) from PowerShell.

```powershell
Get-Content "$env:USERPROFILE\.freefall\app.log" -Tail 50
```
