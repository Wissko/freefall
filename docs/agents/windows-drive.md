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
agent input on them. Check the status line if Windows cannot hide them.

A small Freefall window asks you to **Allow** or **Deny** individual steps.
Click to answer. After 60 seconds without an answer the step is denied.
Press Esc twice or click **Stop** to stop input and frames, release held
keys and buttons and deny pending confirmations. Only you can click
**Resume**. If an administrator window has focus, click a normal window
first so Freefall can hear Esc. Quit closes the session and its brain.

## Connect your agent

Use the bundled Python at
`%LOCALAPPDATA%\Programs\Freefall\brain\python\python.exe`.
In JSON and TOML, replace `%LOCALAPPDATA%` with the value printed by
`echo %LOCALAPPDATA%` in Command Prompt. Clients may leave the placeholder
unexpanded. Keep backslashes doubled in JSON. Merge the entry into any
existing server list.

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
tool_timeout_sec = 120
```

Allow 120 seconds for tool calls. A `freefall_act` call can wait up to
60 seconds for confirmation plus 30 seconds per command. Keep batches short.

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
  Use `type "C:/temp/notes"` or `type "C:\\temp\\notes"`. JSON needs a
  second round of escaping for backslashes.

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
- `another Freefall brain is already running` means the app cannot start
  its own brain. Close the Start menu's **Freefall brain** window or quit
  the other copy of the app, then start the app again.
- `(denied: ... (not confirmed))` means the step was not approved. If no
  one clicked **Allow** within 60 seconds, the request expired.

Check the latest entries in `~/.freefall/app.log` (UTC) from PowerShell.

```powershell
Get-Content "$env:USERPROFILE\.freefall\app.log" -Tail 50
```
