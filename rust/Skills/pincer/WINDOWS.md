# Pincer: Windows

Orchestrates Windows app automation via the `pincer` binary (`pincer.exe`). Whenever a user
asks to drive a native Windows app, follow the loop in this doc
rather than calling tools ad-hoc: the snapshot-before-action
invariant is not optional and silently breaks if you skip it.

`SKILL.md` in this directory describes the cross-platform core;
this file is the Windows-specific extension. Read both:
the snapshot invariant, MCP-vs-CLI choice, agent cursor overlay, and
recording flow are identical. The launch, click, and accessibility-
tree mechanics in this file replace the macOS ones.

## Background window delivery

**Background window actions must preserve the user's frontmost app.**
Foreground and desktop actions follow the authorization boundary in
[RUNTIME.md](RUNTIME.md#foreground-boundary). Users pay for the right
to keep typing in their editor while an agent drives another app in
the background. Violate this rule and every other nice property the
driver gives you (no taskbar flash, no window restore-and-raise, a
cursor that stays put on most targets) stops mattering: you just
shipped a `SendInput` wrapper with extra steps.

### How the contract is enforced per call: the `delivery_mode` field

Every Windows input tool (`click`, `double_click`, `right_click`,
`drag`, `scroll`, `press_key`, `hotkey`, `type_text`) accepts an
optional `delivery_mode` field: this mirrors the macOS `delivery_mode`
surface (same name, same two values). The default is `"background"`:
strict no-foreground:

| `delivery_mode`          | Behavior on Windows                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `"background"` (DEFAULT) | Never fronts and **never raises/restacks** the target, macOS-aligned (mirrors CGEvent-to-pid). **Pixel clicks**: a UIA hit-test at the point first (accessibility-channel Invoke, works on UWP / WinUI3 / Win11 packaged apps, no flash); if that misses, coordinate-injected pen/touch, **but only when the target is the _visible_ window at that point**; PostMessage for plain Win32. Chromium windows skip the hit-test: a single left click is posted, other clicks are pen-injected. It returns a structured error (rather than raising or fronting): `background_occluded` when a pen-injected target is **occluded** at the point, `background_uipi_blocked` when a higher-integrity target blocks the injection, and `background_unavailable` when the event kind is known-dropped (for example Chromium keys, text and scroll, any scroll at `x,y`, WPF drags, LibreOffice accelerators, right clicks and drags, Windows Terminal, mintty and Vim text, WPF text with no `element_token`) or a pen-injected click uses the middle button. **Pincer never swaps the foreground for it.** LibreOffice can bring itself to the front for a posted click; Pincer then gives the foreground back. An element click on an MSAA-only tree (LibreOffice) is a SendInput click that moves the real cursor there and back; when another window covers the element it returns `background_occluded`. A pen-injected click on a window that turns pen input into mouse input (WPF, for example) moves the real cursor to the point and leaves it there; see [Pen injection and the user's cursor](#pen-injection-and-the-users-cursor). |
| `"foreground"`           | SendInput with brief `SetForegroundWindow(target)` → restore. The explicit, agent-chosen rung where fronting IS allowed: required to reach occluded targets, Chromium keys, text and scroll, VCL accelerators, WPF drag, Windows Terminal, and canvas / custom-drawn surfaces with no UIA peer. Implemented for **every** input tool: `type_text` (SendInput Unicode via `send_text_synthesized`) and `scroll` (SendInput wheel via `send_wheel_synthesized`) included. Clicks, `drag` and `scroll` at a point also check, once the target is in front, that the point belongs to it or to its own menu, drop-down or dialog; when another window still covers it (an always-on-top one, for example), or the target is minimized or behind its own dialog, they return `foreground_unavailable` and send nothing. A drag also checks, 40 ms after its press, that the target is still in front, and otherwise lets go and returns `foreground_unavailable`. Exceptions: `hotkey` on a XAML / UWP host uses the UIA accelerator path in either mode; and `type_text` to a classic console window (`ConsoleWindowClass`: cmd or PowerShell in conhost) posts its characters in either mode, and does not bring the window to the front for them. The activation and restoration are scoped to that action.                                                                                                                                                                                                                       |

In a `background` call Pincer never takes the focus, and it never raises,
restacks, or flashes: no z-order raise for occluded targets, no focus-activate
for WPF drags, and no hidden focus-grab for keystrokes. When strict background delivery
can't land, the tool returns `background_unavailable` (or `background_occluded`
/ `background_uipi_blocked`) and the agent decides whether to escalate to
`delivery_mode:"foreground"`, the rung where fronting is explicitly opted into.
Any other value, including `"auto"`, resolves to `"background"`; pass
`delivery_mode:"foreground"` where fronting is needed.

### Always try `delivery_mode:"background"` first

The hit-test fallback above means **`delivery_mode:"background"` is the correct
default even when the target is a XAML host whose input stack drops raw
PostMessage** (UWP Calculator, Win11 Notepad, WinUI3 apps, etc.). pincer
turns the pixel coord into a UIA Invoke at that point and delivers
through the accessibility channel: no flash, no focus steal. Only
escalate to `delivery_mode:"foreground"` when you actually see a
`background_unavailable` (or `background_occluded` / `background_uipi_blocked`)
structured error. Retry only that action with
`delivery_mode:"foreground"`; pincer briefly activates the target, delivers
the input, and restores the previous foreground.

Empirical: pixel-clicks via `delivery_mode:"background"` against the UWP
Calculator on Win11 (Number-pad buttons + operators) consistently
resolve through `try_invoke_in_window_at_point` and produce
`"✅ Performed UIA Invoke at (sx,sy) for pid X."` with zero visible
flash. `delivery_mode:"foreground"` on the same coords also works but
brings the Calculator window to the front for at least 220 ms: it's the
costlier path; only use it for surfaces with no UIA peer.

`background_unavailable` error shape:

```json
{
  "isError": true,
  "structuredContent": {
    "code": "background_unavailable",
    "target_class": "Chrome_WidgetWin_1",
    "event_kind": "key_combo",
    "escalation": {
      "recommended": "foreground",
      "reason": "background input is dropped by this surface; retry this action with delivery_mode:\"foreground\"."
    },
    "suggestion": "Retry this action with delivery_mode:\"foreground\"."
  }
}
```

A failed pen/touch injection uses the same shape plus a `cause` field, with
`code:"background_occluded"` when the target is covered at the point or
`code:"background_uipi_blocked"` when the target runs at a higher integrity
level.

Errors retain their diagnostic `escalation.recommended` hint. Successful
action results use the narrower `escalation.target` contract instead (see
[WORKFLOW.md](WORKFLOW.md#verify-and-stop)). On Windows this error recommendation is
`"foreground"` because the dropped event needs the fronting rung. (Contrast
macOS / X11, where a background pixel click can still land in the background.)

The normal flow when an agent gets that error:

1. Confirm the user authorized visible control, then reissue only the refused action with `delivery_mode:"foreground"`.
2. pincer activates the target, delivers through SendInput, and restores
   the previous foreground.
3. Continue with `delivery_mode:"background"` for later actions unless they
   are also refused.

### Persistent focus-proxy exception

`bring_to_front` is not part of the normal input ladder. Use it only when a
focus-proxy surface must remain foreground across multiple calls, such as an
RDP or Windows App session, or when repeated action-scoped activation prevents
the remote surface from accepting input.

The `bring_to_front` tool uses an `AttachThreadInput` trick to _attempt_
the foreground swap even when the daemon isn't at UIAccess integrity (the
same trick that powers `send_key_synthesized`). Returns
`{previous_fg_hwnd, now_fg_hwnd, landed_on_target}`: **check
`landed_on_target`**. Without UIAccess, Windows' foreground-lock can still
reject the swap (and a subsequent `delivery_mode:"foreground"` call will
fail with a `foreground_unavailable` error that says no input was sent,
rather than landing input on the wrong window). When that happens the
target genuinely cannot be driven by SendInput/keystrokes in this session:
use an interactively launched High-IL daemon. The reserved `pincer-uia`
worker is a daemon-internal, default-off service boundary and public clients
must never connect to its pipe directly. Alternatively, for tasks
that produce a file: generate the document and `launch_app` it instead of
driving the GUI (e.g. building a spreadsheet and opening it in LibreOffice
Calc rather than typing it in cell by cell).

Before running any shell command, ask: **"does this raise, activate,
foreground, or steal focus from any app?"** If yes, don't run it.
Every one of the commands below activates the target on Windows and
is therefore forbidden unless the user **explicitly** asked for
frontmost state:

- **`Start-Process <exe>` / `Start-Process <url>` / `Start-Process
-FilePath ...`**: defaults to launching with `SW_SHOWNORMAL` which
  _activates_ the new window. Windows treats new processes as
  user-initiated foreground apps. The CmdLine flag `-WindowStyle Hidden`
  helps but does not block activation for apps that call
  `SetForegroundWindow` themselves on startup (Edge, most browsers,
  Office, most installers). **Never use `Start-Process` to launch a
  visible app.** Use `launch_app`: desktop apps start with
  `SW_SHOWNOACTIVATE` and a polling restore of the previous foreground;
  packaged apps are activated normally and Pincer then restores the
  previous foreground, after a no-op `VK_NONAME keybd_event` that lets
  Windows allow that restore.
- **`& "C:\path\to\app.exe"` from PowerShell**: same as
  `Start-Process` on activation. PowerShell's `&` invocation operator
  spawns the process with foreground intent.
- **`cmd /c start <thing>` and `start /b <thing>`**: `start` on
  Windows is the equivalent of macOS's `open`: it goes through the
  shell's protocol-handler / file-association lookup and activates
  the resulting process. `start /min` helps for taskbar minimization
  but still activates the new window before minimizing it (flash
  visible to the user). Forbidden for the same reason.
- **`explorer.exe shell:AppsFolder\<AUMID>` / `explorer.exe ms-edge:
<url>`**: these are the Windows-shell equivalents of `open -a` /
  `open <url>` on macOS. They go through `IApplicationActivationManager`
  with the wrong activation kind and foreground the target. Use
  `launch_app({aumid})` (`IApplicationActivationManager::ActivateApplication`,
  then a restore of the previous foreground) or `launch_app({urls})`
  (`ShellExecuteEx` with `SW_SHOWNOACTIVATE`, which hands them to the
  default browser) instead.
- **`SetForegroundWindow(hwnd)` / `BringWindowToTop(hwnd)` /
  `SwitchToThisWindow(hwnd, fAltTab)` / `ShowWindow(hwnd, SW_SHOW)` /
  `SetActiveWindow(hwnd)`**: all foreground the named window by
  definition. Never call these from Bash via PowerShell add-types or
  C# inline. If you find yourself doing this to "make a click land,"
  the click is already wrong: re-read "Click semantics" below.
- **`AttachThreadInput` + `SetForegroundWindow` trickery**: the
  classic Windows focus-bypass hack. Even when it works it's a
  visible focus pop and a UIPI/UIAccess violation. Forbidden.
- **`SendInput(MOUSEEVENTF_*)` over the user's real cursor**: moves
  the cursor and synthesizes input. The cursor warps to coordinates,
  any handler in the topmost window at those coordinates fires, and
  for most apps the receiving window activates because input arrived
  from the OS-trusted pipeline. Use `click({pid, x, y})` or
  `click({pid, element_token})` instead: both route per-pid and, in
  the default background mode, leave the OS cursor alone, except an
  element click on an MSAA-only tree (LibreOffice), which moves it for
  the click and puts it back, and a pen-injected click on a window that
  turns pen input into mouse input (such as WPF), which leaves it at the
  click point.
- **`SendInput(KEYBDINPUT)` with no target HWND**: same idea, it goes
  to the focused window, not your target. Use `hotkey({pid, keys:
[...]})`, which in the background posts `WM_KEYDOWN/UP` to the named
  pid's focused window on ordinary Win32 targets, uses UIA accelerators
  on XAML / UWP hosts, and returns `background_unavailable` where posted
  keys are dropped (for example Chromium, LibreOffice and Tk windows).
- **Keyboard shortcuts that semantically mean "focus here":
  Chromium / Edge / Firefox `Ctrl+L` (focus address bar),
  Explorer's `Ctrl+L` / `Alt+D` (focus path bar), `F6` (focus
  cycle).** These aren't pure key events: the receiving app
  interprets "user wants to type here" as activation intent and
  raises its window to be key. Where a background `hotkey` delivers
  them, the downstream app pulls focus; to a Chromium / Edge window a
  background `hotkey` is refused with `background_unavailable`. **For omnibox
  navigation specifically**, the correct path is `launch_app({urls:
["https://…"]})`, which always opens the URL in the default browser
  (`urls` is never passed to the app named by `path` or `aumid`). For a
  particular browser, pass the URL on its command line:
  `launch_app({path: "...msedge.exe", additional_arguments:
["https://…"]})`. No
  omnibox dance, no `Ctrl+L`, no focus-steal. The browser opens the
  URL in a new window without activating it.
- **Tab-switching shortcuts in browsers (`Ctrl+1..9`, `Ctrl+Tab`,
  `Ctrl+Shift+Tab`, `Ctrl+PageUp/Down`)** are visibly disruptive
  whenever they reach the browser (a background `hotkey` to a Chromium
  window is refused with `background_unavailable`). The app's key handler
  processes the shortcut, the window re-renders the new tab's
  content, the user sees their tabs flipping. Same as macOS:
  there is no UIA-only workaround: page content (HTML, DOM,
  WebView2's accessible tree) populates only for the focused tab;
  inspecting a background tab requires activating it, which is the
  visible flip.

  **Prefer the windows-over-tabs pattern**: for each URL you need to
  drive backgrounded, use `launch_app({urls: [url]})`. Chromium-
  family browsers open each URL in a new **window**. Each window has
  its own `window_id`, its own UIA tree, and can be inspected /
  interacted with via `element_token` without activating or switching
  anything. Tabs are a UX grouping for humans; pincer
  workflows should default to windows.

- **Win+key shortcuts owned by the shell**: `Win+E` (Explorer),
  `Win+R` (Run), `Win+S` / `Win+Q` (Search), `Win+number` (taskbar
  pinned-app activation), `Win+Tab` (Task View), `Alt+Tab` (window
  switcher), `Win+D` (show desktop), `Win+L` (lock), `Win+M` /
  `Win+Up/Down` (minimize / maximize). All hard-coded to the shell
  and visibly disruptive: they bypass any per-pid routing. Forbidden
  in `hotkey` calls regardless of target pid.
- **`taskkill /F /IM <exe>` to close an app the user is using**:
  not a focus-steal but a data-loss vector. Use
  `hotkey({pid, keys:["alt","f4"]})` and let the app close cleanly,
  or ask the user first. In the background that hotkey is refused (retry
  with `delivery_mode:"foreground"`) for Chromium / Electron, LibreOffice
  and Tk windows and for WPF windows that are not in front; on a XAML /
  UWP host it works only if a UIA element advertises Alt+F4
  (accelerator key or name hint).

Reading state is fine. Listing windows, reading registry, querying
process info via `Get-Process`, calling `tasklist`, walking UIA trees
via `pincer get_window_state`: none of these change focus.
**Mutating state via shell shims is the line.**

**Corollary: the Win+Search rule.** Don't use Win+S/Win+Q "open Start
search, type query, press Enter" patterns to launch apps. They (a)
foreground the Search UI, (b) leave the Search UI populated with the
agent's typed text, (c) trigger the new app via the Start Menu's own
activation path which `SW_SHOWNORMAL`s it. Use `launch_app({name})` /
`{aumid}` / `{path}` instead.

**"Open \<app\>" in user speech means launch, not activate.**
`pincer launch_app` is the one correct path for process startup:
it returns the pid, but it does not check for a running instance, so
calling it again for a desktop app starts another process. Desktop
apps start with `SW_SHOWNOACTIVATE`. Packaged apps go through the
AppX-broker activation flow, which may foreground them; Pincer then
restores the previous foreground window, after pumping a no-op
`VK_NONAME` keystroke so that the restore is not blocked by [Windows
focus-stealing prevention
rules](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow).

**`launch_app` foreground-restore behaviour (Windows).** In addition to
`SW_SHOWNOACTIVATE`, a desktop `launch_app` notes the foreground window before
the spawn (or the window an action that just ended still has to give the
foreground back to) and schedules a post-spawn polling restore (every 100 ms)
that flips the foreground back to the prior window whenever a window of the
spawned process, or of a process it started, has taken it: LibreOffice's
windows belong to a child process, and its splash screen, main window and first
dialog each take it. It ends 4 s after the spawn, or 3 s after the last time
the app took the foreground (15 s in all at most). It ends earlier when the
user goes to the new app (Alt+Tab, a Windows key, the taskbar, or a click
outside the prior app less than a second before), when a Pincer action brings
that app to the front, or when Windows refuses the change five times in a row.
When the user goes to a third app meanwhile, that one gets the foreground back.
This mirrors the internal focus-steal suppressor of the macOS `launch_app`. For
`urls`-only invocations (open these links in the default browser, no
app-identifying field) the restore is **skipped**, because the user explicitly
asked for the page to come up. The restore is best-effort:
`SetForegroundWindow` from non-UIAccess processes is subject to Windows'
foreground-lock and may silently no-op: failures are logged at
`tracing::debug!` and not surfaced as errors.

**`hotkey` modifier dispatch on Chromium/Electron (Windows).** When
the target is detected as a Chromium-family window (`Chrome_WidgetWin_*`
class, covering every Chromium browser AND every Electron app: Chrome,
Edge, Brave, Arc, Vivaldi, Slack, VS Code, Discord, Teams, Notion),
a background `hotkey` returns `background_unavailable`: posted key
messages do not reach the Chromium renderer. Retry it with
`delivery_mode:"foreground"`, which uses the SendInput-swap path
(`send_key_synthesized`). Other Win32 targets get
`PostMessage(WM_KEYDOWN/UP)` in the background (unless refused as listed
above) and SendInput only in foreground. Classic apps (LibreOffice, FAR,
classic Notepad) use `TranslateAccelerator`, which requires the system
modifier state updated, and PostMessage can't do that, so send their
modifier shortcuts with `delivery_mode:"foreground"`.

**`modifier` on a _background_ click is a Windows residual.** A
backgrounded click delivers through UIA `Invoke` or `PostMessage`, and
neither carries live keyboard state, so a `delivery_mode:"background"`
click that passes a `modifier` (Ctrl/Shift/etc.) **is refused** on Windows
with `background_unavailable`, and nothing is clicked. The `modifier`
parameter is part of the shared schema, but on Windows it only works on
the SendInput rung, i.e. a
`delivery_mode:"foreground"` click, where SendInput sets real modifier state.
If you need a modifier-click on Windows, escalate that one action to
`foreground`. Reserve `bring_to_front` for the persistent focus-proxy exception
described above.

### Cross-platform schema residuals (Windows)

The capture/dispatch/addressing params are a shared cross-platform
contract (see [WORKFLOW.md](WORKFLOW.md)). Three
Windows-relevant notes:

- **`session` is accepted on every action/cursor tool**: cursor-wired
  where a cursor glides, accepted elsewhere.
- **`debug_window_info` is a Windows-only tool** (window-handle / class /
  rect / z-order diagnostics for triaging the click chain). It is
  deliberately not part of the cross-platform surface: there is no macOS
  or Linux counterpart.
- **`launch_app` identifiers are platform-specific.** Windows takes
  `aumid` / `launch_path` / `path` / `start_minimized` (plus `bundle_id`
  overloaded for AUMIDs); macOS takes `bundle_id` / `urls`. `name` is the
  portable fallback. See the AUMID section below.

**Foreground polling restore.** A background `click({pid, x, y})` on a Chromium
target does not swap the foreground: a single left click is posted
(`WM_LBUTTONDOWN/UP`) and other buttons and counts are pen-injected. Foreground
clicks, drags and scrolls activate the target and do no synchronous restore. A
polling guard (`restore_foreground_polling_best_effort`, which `launch_app`
uses too) then gives the foreground back to the previous window: it sees a
window of the target's pid in front, asks Windows for the change, checks that
it worked, and tries up to five times. It stops as soon as the previous window
or another app is in front, so a user who switched away is left alone, as is
one who went to the target itself (Alt+Tab, a Windows key, or a click outside
their own app less than a second before). A later Chromium re-activation
(focus().activate() / WebContents::Activate()) is not undone either. After a
right click, the guard waits while the menu it opened is open (at most 15 s
after the last click on it), because a menu closes when another window comes to
the front. The click's result names the menu's window: read it with
`get_window_state`, then click an entry or press keys, and the guard gives the
foreground back once the menu has closed. `list_windows` leaves menus out,
because they have no title. There is no guard when the target was in front
before the action. The next foreground action on the same app stops a guard
that is still running and gives the foreground back to the window that guard
was for. A background click on a LibreOffice window starts a guard as well,
because LibreOffice can bring itself to the front for it; that one keeps
watching for up to 3 s while the previous window stays in front. The guard is
asynchronous and best-effort, so the tool response is not proof that the
previous foreground has already been restored.

## Transport

Follow [RUNTIME.md](RUNTIME.md) for CLI and MCP lifecycle ownership.
On PowerShell, prefer piping JSON to the CLI to avoid argument-quoting errors:

```powershell
'{"pid":6004,"session":"run-1"}' | pincer list_windows
```

Reuse the same explicit label for a multi-call CLI run and end it afterward.
For recording or browser preparation, use one persistent MCP connection.

### Intent → tool mapping

If you find yourself reaching for the right column, something has
gone wrong: re-read "Background window delivery" above.

| Intent                             | Use                                                                                             | Don't use                                                                            |
| ---------------------------------- | ----------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| Open / launch a Win32 app          | `launch_app({path: "C:\\Program Files\\…\\foo.exe"})` or `{name: "foo"}`                        | `Start-Process`, `cmd /c start`, `& "C:\\path\\foo.exe"`                             |
| Open / launch a UWP / packaged app | `launch_app({aumid: "Microsoft.Foo_8wekyb3d8bbwe!App"})`                                        | `explorer.exe shell:AppsFolder\\<AUMID>`, Start Menu typing                          |
| Open a URL in the default browser  | `launch_app({urls: ["https://example.com"]})`                                                   | `Start-Process "https://…"`, `explorer.exe ms-edge:…`, `cmd /c start "" "https://…"` |
| Find a pid                         | `list_apps` or `launch_app`'s return                                                            | `Get-Process`, `tasklist`, Win+S typing                                              |
| Enumerate an app's windows         | `list_windows({pid})`, or read the `windows` array `launch_app` already returns                | `Get-Process \| Where-Object { $_.MainWindowHandle }`                                |
| Move or resize one exact window    | `set_window_frame({pid, window_id, x, y, width, height})`                                       | PowerShell Add-Type wrappers, Win+Arrow, or title-bar dragging                       |
| Click / type / scroll / keys       | `click`, `type_text`, `scroll`, `press_key`, `hotkey`                                           | `SendInput`, `cliclick`-style C# add-types, AutoHotkey scripts                       |
| Drag / drag-and-drop               | `drag({pid, from_x, from_y, to_x, to_y})`                                                       | `SendInput` with `MOUSEEVENTF_MOVE`, mouse_event                                     |
| Screenshot                         | `get_window_state` (window) or authorized `get_desktop_state` (desktop)                         | `[System.Windows.Forms.Screen]::CopyFromScreen`, `nircmd savescreenshot`             |
| Quit an app                        | ask the user first, then `hotkey({pid, keys:["alt","f4"]})`                                     | `taskkill /F`, `Stop-Process -Force`, `Get-Process \| Stop-Process`                  |
| Hand a file/URL to an app          | `launch_app({urls:[<path>]})` (default app) or `{path: "...exe", additional_arguments:[<file>]}` (specific app) | `& "app.exe" "file"`, `Invoke-Item`, shell associations                              |

### The narrow carve-out

The **only** legitimate use of `SetForegroundWindow` or
`Start-Process` with a foreground app is when the user **explicitly**
asked for frontmost state ("bring Edge to the front", "make
Calculator visible", "I want to see it"). Reaching for it because a
tool call returned something confusing is wrong: diagnose first.

When a pincer surprises you, diagnose pincer first:

- **`Posted click to pid X` instead of `Performed UIA Invoke ...`?**
  The (x,y) UIA hit-test didn't find an `InvokePattern`-bearing
  element at that pixel inside the target HWND, so it fell through
  to `PostMessage(WM_LBUTTONDOWN)`. For UWP / WebView2 surfaces,
  PostMessage silently no-ops: re-snapshot via
  `get_window_state(pid, window_id)` and use `element_token` so the
  daemon can invoke the cached UIA element by identity instead of by
  point.
- **`stale_element_token`?** You either
  skipped `get_window_state` this turn or used a token from an older
  snapshot. Snapshots are keyed on `(pid, window_id)`: tokens don't carry across windows of
  the same app. Re-snapshot with the same window_id you're about to
  click in.
- **`Invalid window handle (0x80070578)`?** The HWND you passed is
  stale (window closed, recreated). Re-resolve via `list_windows`.
- **Large tree or repeated reads?** `get_window_state` returns one compact
  markdown tree capped at 250 nodes (`full_output:true` restores 5 000 nodes
  and both forms). Pass `since:<snapshot_id>` for added/changed/removed rows;
  the focused element is not reported on Windows yet, so an unchanged read
  says only `no change since …`.
- **Empty `tree_markdown` / sparse UIA tree?** Some apps populate
  their UIA tree lazily on first call; retry `get_window_state`
  once. If still empty, the app has no UIA provider: fall back to an
  element px action (x,y clicks off the screenshot) on visible content
  (acceptable for exploration; pair with screenshots).
- **Empty tree, or a snapshot with no image?** `get_window_state`
  returns **both** the UIA tree and a screenshot by default: there is no
  capture mode to pick. If the tree came back empty, the response is
  `degraded` (no UIA provider: retry once for lazy trees, see the note
  above); act by **px** off the screenshot in the same response.
- **`list_windows` returns Win32 windows but misses UWP / WebView2
  windows?** UIA desktop enumeration may be degraded because a provider
  is unresponsive. `list_windows` falls back to Win32-only output instead
  of hanging; run `pincer doctor` and retry after the provider
  recovers.
- **Need full-display capture?** Use `get_desktop_state` only for a desktop
  coordinate loop. To verify a specific window, use
  `get_window_state(pid, window_id)` instead; it works while backgrounded.
  Desktop actions use
  `target:{"kind":"desktop","display_id":"primary"}`. Don't reach for
  `get_desktop_state` as a casual screenshot: it is the desktop capture
  surface, not window inspection.
- **`Calc display stuck at 0 after my clicks`?** Almost always
  means UWP and you're on the PostMessage path. UWP processes
  pointer input via `Windows.UI.Input`, NOT through HWND message
  queues: PostMessage(WM_LBUTTONDOWN) gets ignored. Use
  `element_token` instead of (x,y) for UWP targets.

Only after those are ruled out should you fall through to the
activate fallback. Always name the focus steal in your response
("I'll briefly bring Edge to the front because …").

### Self-check pattern

Before every `Bash` call whose command line touches any Windows app
(launching, opening, clicking, typing, scripting, screenshotting),
run the self-check:

1. **Does this command foreground the target?** If yes, stop and
   translate to the pincer equivalent from the mapping table.
2. **Does this command move the user's real cursor?** (`SendInput`,
   `SetCursorPos` from inline C#, AutoHotkey scripts, `nircmd
sendmouse`.) If yes, stop; use `click({pid, x, y})` which, in the
   default background mode, routes per-element via UIA Invoke, per-HWND
   via PostMessage, or by pen injection, and leaves the cursor alone
   except in the cases under [Click semantics](#click-semantics-on-windows).
3. **Does this command bypass pincer entirely?** (PowerShell
   GUI scripts, AutoHotkey, `SendKeys`, AppleScript-equivalent
   automation tools.) If yes, stop; find the pincer tool that
   does the intent.

If all three are "no," the command is safe. If you can't answer,
default to stop and ask rather than proceed. A single `Start-Process`
run by accident steals the user's foreground and kills the trust
your prior tool calls earned.

## Prerequisites: check before starting

1. **`pincer` is on `$PATH`**: `Get-Command pincer` or
   `where.exe pincer`. A source build is at
   `rust\target\release\pincer.exe` in the user's checkout and is on
   PATH only if the user put it there; `scripts\install-local.ps1` installs
   it as `pincer-local.exe` instead.
   If it is missing, point the user at the build steps in the Pincer README
   (https://github.com/ModCritic/pincer) and stop. Do not suggest upstream
   Cua's installer; it installs a different build.
2. **The runtime owner must run in an interactive session (Session 1+),
   NOT Session 0.** This is the daemon for one-shot CLI/service mode and the
   MCP process for bare stdio MCP. Windows isolates services into Session 0 with no
   desktop. UIA enumeration, screenshot via PrintWindow, and
   `IApplicationActivationManager` all silently return empty /
   timeout in Session 0. Check:
   ```powershell
   Get-Process pincer | Select Id,SessionId
   ```
   `SessionId == 0` is refused before runtime actions. The autostart Scheduled Task uses
   `LogonType=Interactive` so the daemon lands in the user's logon
   session. If you started the daemon via SSH-into-Windows, that
   session is usually Session 0: kick the autostart task instead
   (`pincer-local-serve` when `scripts/install-local.ps1` registered it):
   ```powershell
   schtasks /Run /TN pincer-serve
   ```
3. **Run `pincer doctor`**: reports the version, install paths, the
   interactive session, visible-window enumeration and UI Automation
   reachability. If anything reads `false` / `error`, fix that before
   tool-calling.
4. **Permissions**: Windows has no TCC equivalent. pincer
   needs:
   - No admin elevation for Win32 apps (UIA, PostMessage, UWP
     activation all work from a standard user token). UWP /
     AppContainer apps differ: the code's comments record that a
     Medium-integrity process reads only a stub UIA tree from them,
     which is why the autostart task runs the daemon at RunLevel Highest
     (the user's elevated token).
   - UAC elevation for `pincer autostart enable`: it registers the
     per-user task at RunLevel Highest and shows a UAC prompt when run
     from a non-elevated shell. There is no system-wide task option.
   - SmartScreen: on a fresh install, Windows Defender SmartScreen
     may flag the unsigned binary on first run. Click "More info →
     Run anyway" once.

## Using Pincer from the shell

Tool names are `snake_case`, management subcommands are
`kebab-case`: no ambiguity. Tools invoked as `pincer
<tool-name>` with JSON via stdin or positional arg. Management
subcommands:

- **`pincer serve`**: start the persistent daemon used by one-shot CLI
  calls or by MCP clients that explicitly select it with `--socket`. Bare
  `pincer mcp` owns its runtime directly on Windows.
  Normally not run manually: the autostart Scheduled Task fires it
  at every interactive logon. If you stopped it (`Stop-Process`),
  re-run with `schtasks /Run /TN pincer-serve`, not by spawning
  `pincer serve` from SSH (Session 0 problem).
- **`pincer stop`** / **`status`**: daemon lifecycle.
- **`pincer doctor`**: full diagnostics.
- **`pincer list-tools`** / **`describe <tool>`**: tool surface
  discovery.
- **`pincer autostart {enable|disable|status|kick}`**: manage the
  Scheduled Task that auto-starts the daemon at logon. `enable`
  registers it (idempotent: replaces existing). `kick` runs it
  immediately without waiting for a fresh logon.
- **`pincer recording start|stop|status`**: see `RECORDING.md`.
  Windows video uses ffmpeg with `gdigrab`; trajectory evidence continues
  without video when ffmpeg is unavailable.

Over SSH, never use bare `pincer mcp`: the direct runtime rejects Session 0. Start the daemon in the interactive user session and run `pincer mcp
--socket \\.\pipe\pincer` from SSH.

For an ordered action loop, use the named CLI or persistent MCP examples in
[WORKFLOW.md](WORKFLOW.md), with an observed AUMID, PID, HWND, and fresh token.
Do not assume the window array is populated immediately on a cold launch.

## Observe before acting, verify at checkpoints

- **Before**: act with a token from the latest snapshot of the target
  window. Each read replaces that window's snapshot, keyed on
  `(pid, window_id)`, and lists the replaced ids in
  `invalidated_snapshot_ids`; a token from a replaced snapshot fails
  with `stale_element_token`, which names the current snapshots, and a
  token used with another window's `window_id` fails with
  `conflicting_element_target`.
- **Verify**: at each checkpoint, read the UIA tree change (new value,
  new window, disappeared menu, disabled button) with `run_steps`
  `observe` or a `since:"latest"` read. This matters on Windows because
  the layered click path can return `effect:"unverifiable"` after
  PostMessage even when the click did nothing (UWP silently no-ops):
  the action result reports the route, not the task outcome. A fresh
  read is what shows whether the state changed.

## Click semantics on Windows

Two click addressing modes, both gated by `pid`:

### Snapshot-bound element mode (preferred)

```json
{ "pid": 6004, "element_token": "s0000002a:22" }
```

Looks up the exact cached UIA element from the named snapshot and
acts on it directly: `IUIAutomationInvokePattern::Invoke()`, or if that
does not apply, Toggle, SelectionItem, then ExpandCollapse. On Chromium
windows the click skips UIA: a single left click is posted at the
element's center and other clicks are pen-injected there.

Properties:

- **The cursor usually stays put.** A UIA pattern call is an RPC, not
  an input event, so the user's cursor stays where it is. Exceptions: an
  element from an MSAA-only tree (LibreOffice) gets a SendInput click
  that moves the real cursor there and back; and a pen-injected fallback
  click (below) can leave the cursor on the element, see [Pen injection and the user's cursor](#pen-injection-and-the-users-cursor).
- **No window activates.** UIA Invoke does not foreground the
  target.
- **Z-order is irrelevant** to a UIA pattern call. Works on backgrounded, occluded,
  minimized-but-not-iconic, and cross-virtual-desktop windows.
- **Cross-process boundaries work.** UIA marshals across the
  `ApplicationFrameHost.exe` → inner UWP process boundary
  (CalculatorApp.exe, Notepad-Win11.exe, etc.): this is how it can
  click Win11 Calc buttons even though they live in a different
  process from the AppFrame HWND.
- **Falls back to `PostMessage(WM_LBUTTONDOWN/UP)` to the deepest
  child HWND** when none of those patterns applies (most edit fields,
  custom-drawn widgets, non-actionable elements); GTK, WPF and Tk
  windows get a pen-injected click at the element instead, which needs
  the window visible at that point. The PostMessage fallback works for
  plain Win32 but silently no-ops on UWP. Read the closed action `route`:
  `accessibility` means UIA/MSAA, `synthetic_events` means the posted
  fallback, and `global_input` means pen injection. Do not parse the
  human-readable text.

This is the right path for **any** "click button N" or "click checkbox Y"
intent. For a known application-menu hierarchy, prefer `invoke_menu`:

```json
{ "pid": 6004, "window_id": 459672, "path": ["Window", "Arrange", "Left"] }
```

It uses `ExpandCollapsePattern` at intermediate hops and `InvokePattern` or
`SelectionItemPattern` at the leaf, resolving the live UIA hierarchy again
after every expansion. That covers WPF menus and classic Win32 menus
(Notepad's, a WinForms `MainMenu`'s). A classic menu opens each level as a
popup that UIA lists beside the menu bar; `invoke_menu` reads the next level
from the popup the previous segment opened, waiting 1.5 s for it (and looking
at least three times), and compares a classic entry's label without the shortcut UIA puts after a tab, so
`["Edit", "Undo"]` finds Notepad's `Undo\tCtrl+Z`. It refuses ambiguous,
missing, or disabled segments (`menu_path_unavailable`) and never falls back
to pixels. A refused path closes the menu it opened (`WM_CANCELMODE` to the
window); if a classic menu is still open after that, the refusal says so, and
each `press_key` escape on the window closes one level, plus one press for the
menu bar. Verify the command's semantic effect afterward. On Windows it
activates the target window for the menu walk (unless it is already in front)
and then gives the previous foreground back, once a classic menu's loop has
ended. A menu bar that is a window of its own (a WinForms `MenuStrip`) can keep
the keyboard focus after its item ran; `invoke_menu` then puts it back on the
control that had it, unless the command moved it or opened a dialog.
LibreOffice's menus are walked through MSAA: each entry's default action opens
its submenu or runs it, and after a refused path Pincer presses Escape once for
each menu that is open. When Windows does not activate the target, the refusal
is `foreground_unavailable`, and when Windows does not give the foreground back,
the result says so and names that window. A pattern call that fails on a
segment it found is `menu_action_failed`.

### `(x, y)` mode (element px action / pixel)

```json
{ "pid": 6004, "window_id": 459672, "x": 446, "y": 671 }
```

Window screenshot coordinates (origin at the top-left of the screenshot
the agent saw, title bar included). The driver:

1. Scales them by the screenshot ratio and offsets them from the
   window's DWM frame (`DWMWA_EXTENDED_FRAME_BOUNDS`) to get screen
   coords; it does not use `ClientToScreen`.
2. **UIA hit-test in target HWND's subtree**: `ElementFromHandle`
   resolves the root, `FindAll(TreeScope_Subtree)` enumerates
   descendants, picks the smallest-area `InvokePattern`- or
   `ExpandCollapsePattern`-bearing
   element whose `CurrentBoundingRectangle` contains the screen
   point, calls `Invoke()` (or `Expand()`). This is the only path that lands on UWP
   / WebView2 / DirectComposition surfaces.
3. **PostMessage fallback**: only if step 2 completed and found no
   invokable element under the pixel inside `hwnd`, fires
   `PostMessage(WM_LBUTTONDOWN/UP)` against
   the deepest child HWND at the screen point. Covers plain Win32
   native controls. GTK, WPF and Tk windows get a pen-injected click
   instead. If the hit-test times out, finds the provider busy, or
   errors (for example `ElementFromHandle` fails), the tool returns
   `background_unavailable` and sends nothing. Chromium windows skip
   step 2: a single left click is posted, other clicks are pen-injected.
   A pen-injected click needs the window visible at the point; a covered
   window returns `background_occluded`.

Properties:

- **The cursor usually stays put.** UIA Invoke and PostMessage leave
  the OS cursor alone, and the agent overlay glides and pulses for
  visual confirmation. A pen-injected click can move it; see
  [Pen injection and the user's cursor](#pen-injection-and-the-users-cursor).
- **No focus steal.** Both UIA Invoke and PostMessage are async per-
  pid / per-element; the target's window does not activate.
- **Z-order independent.** UIA hit-test honors the HWND-rooted
  subtree regardless of what's covering it on screen. PostMessage
  goes directly to the message queue.

Use this when the agent doesn't have a UIA snapshot in scope (zero-
shot from a screenshot), or when the element it wants doesn't appear
in the UIA tree (custom-drawn elements, canvas content, browser
DOM nodes inside a WebView2 viewport).

### What `(x, y)` mode does NOT solve

Apps with **no useful UIA tree** AND that **ignore `WM_LBUTTONDOWN`**
on the HWND queue: primarily DirectX / OpenGL / Vulkan-rendered
surfaces (games, custom renderers). The click chain falls all the
way through and the click no-ops. For those, the only options are:

- Bring the window to top first (focus steal: ask the user before
  doing this, and document why), then synthesize input
- Use the app's keyboard interface via `hotkey` if available

`SendInput` is **not** a silent-fallback option here: it would
steal focus from whatever the user is doing.

### Right-click and multi-click

`button: "right"` and `count > 1` **skip the UIA Invoke step** and
go directly through the PostMessage path on ordinary targets. Reason: UIA has no clean
by-coord equivalent of `ShowContextMenu`, and `Invoke()` is single-
fire by definition. The action result reports `route:"synthetic_events"`
there even for UWP targets: this is expected and
**will not work for UWP context menus**. Chromium, GTK, WPF and Tk
windows get a pen-injected click instead (`route:"global_input"`). WinUI3
windows refuse them with `background_unavailable`, except a left
multi-click on an `element_token` whose element supports Invoke, which
becomes repeated UIA Invokes. LibreOffice windows refuse right clicks the
same way.
To open a UWP context menu,
prefer `hotkey({pid, keys: ["shift", "f10"]})` against the focused
UWP element.

### Pen injection and the user's cursor

A pen-injected click (`route:"global_input"`) and a background `drag` on
a Chromium window or WebView2 host (touch for the left button, a pen with
the barrel button held for the right) are routed by Windows to whatever
window is under the point.
Whether the user's real cursor moves depends on the window under the
point:

- A window that handles the `WM_POINTER` messages itself gets no mouse
  messages, and the cursor stays where the user left it. Chromium does
  this for pen input in its client area.
- A window that leaves them to Windows gets them turned into mouse
  messages, and Windows moves the cursor to the click point and leaves it
  there. A drag pulls the cursor along and leaves it at the end point;
  Pincer's attempt to put it back after a touch drag did not work in
  testing. WPF windows behave this way for pen-injected clicks.

Measured 2026-12-08 in a Windows 10 21H2 VM, polling the cursor position
in a 1 ms loop, with a test window of each kind and a WPF window. The
Chromium line comes from Chromium's source
(`ui/views/win/hwnd_message_handler.cc`); Chrome itself, GTK and Tk
were not tested, and neither was touch on Chromium.

## UWP / packaged apps: the AUMID layer

Modern Win11 apps (Calculator, Notepad, Settings, Photos, Edge UI
chrome, Microsoft Store) are **packaged apps** with an `App User
Model ID` (AUMID) rather than a plain `.exe` path. The AUMID looks
like `Microsoft.WindowsCalculator_8wekyb3d8bbwe!App`: package family
name + `!` + AppId.

Windows architectural quirks that matter:

1. **The `.exe` in `C:\Windows\System32\notepad.exe` is a 7 KB stub
   that exits immediately on Win11.** It exists for backward
   compatibility but the real Notepad lives in the
   `Microsoft.WindowsNotepad` AppX package. `Start-Process notepad`
   spawns the stub, which exits, which redirects through the AppX
   broker, which spawns the real process with a different pid. You
   end up holding a pid that's already gone. `launch_app` handles
   this transparently: it detects AUMID-looking strings and routes
   through `IApplicationActivationManager::ActivateApplication`. For an
   app hosted by `ApplicationFrameHost.exe` it then returns the pid of
   the `ApplicationFrameHost.exe` process that owns the app's window,
   together with that window, so the pair works directly in
   `get_window_state`. A packaged app that owns its own top-level window
   comes back with its own pid and window. If a hosted app's frame does
   not appear in time, the returned pid can be the packaged process's
   own pid, which owns no top-level window (see the failure modes below).
2. **UWP windows are hosted by `ApplicationFrameHost.exe`.** The
   outer top-level HWND (the one with the title bar, the one
   `EnumWindows` enumerates) is owned by `ApplicationFrameHost.exe`,
   pid varies, not the same as the UWP's own pid. The actual UWP
   content runs in a separate process (e.g. `CalculatorApp.exe`).
   `list_windows` reports the AppFrame's HWND because that's what
   `GetWindowRect`, `PostMessage`, `BitBlt` all target. UIA
   transparently crosses the boundary into the inner process when
   you walk the tree.
3. **AUMID resolution by name**: `launch_app({name: "calc"})` will
   first try a `shell:AppsFolder` lookup, matching against
   installed-package display names. On a hit it goes through the
   packaged-app path (same pid handling as in 1). Otherwise it falls back to
   `ShellExecuteEx`'s PATH search (which hits the stub `.exe`).
   **Prefer explicit `aumid` when you know it.**

### Known AUMIDs for common Win11 apps

```
Microsoft.WindowsCalculator_8wekyb3d8bbwe!App
Microsoft.WindowsNotepad_8wekyb3d8bbwe!App
Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe!App
Microsoft.WindowsTerminal_8wekyb3d8bbwe!App
Microsoft.Paint_8wekyb3d8bbwe!App
Microsoft.WindowsCamera_8wekyb3d8bbwe!App
Microsoft.WindowsAlarms_8wekyb3d8bbwe!App
Microsoft.MicrosoftStickyNotes_8wekyb3d8bbwe!App
windows.immersivecontrolpanel_cw5n1h2txyewy!Microsoft.Windows.ImmersiveControlPanel  # Settings
```

To find an AUMID at runtime:

```powershell
Get-StartApps | Where-Object Name -like "*Calculator*"
```

## Browsers and embedded webviews on Windows

Use the typed, exact-binding workflow in `BROWSER.md` for Chrome and Edge page
content. Windows has validated trusted background browser clicks when the
driver runs in an interactive user desktop. A daemon in Session 0 cannot
provide representative UIA, capture, focus, or browser evidence.

Ref- and coordinate-targeted `browser_click`, `browser_type` and
`browser_pointer` calls also drive the declared session's agent cursor. The adapter converts the live CDP page point into the
bound window's DPI-aware screen coordinates, pins the overlay above that
window, and keeps only the selected tab's session cursor visible. This visual
feedback never moves the physical pointer or changes browser input delivery.

Keep browser chrome and native dialogs on the normal UIA/PX ladder in this
file. This includes tabs, the address bar, menus, permission prompts,
downloads, file pickers, and authentication windows. Avoid `Ctrl+L`, tab
switching shortcuts, `Start-Process`, and shell activation paths when the user
expects background operation.

WebView2 inside a non-browser host is not automatically equivalent to a
standalone Edge target. Use typed browser mutation only when
`get_browser_state` returns an exact binding and `mutation_allowed:true` for
the selected `(pid, window_id)`. Otherwise use the native UIA/PX route or
accept the structured refusal. Firefox page mutation is not supported by the
typed browser tools yet.

## Showing the user something

`annotate_screen` draws over one window for the user to look at: `circle` and
`box` surround their target, `arrow` points at it, and `line`, `freehand` and
`text` go where you put them. Any shape but `text` takes a `text` label too.
Place shapes by `element_token` where you can; `x`, `y`, `width`, `height` and
`points` are pixels of the window's latest `get_window_state` screenshot. `color`
and `size` (brush width in pixels of the full-size window) apply to the whole
call or to one shape.

Clicks go through the drawing, it moves with the window, and the parts other
windows cover stay hidden. While the window is minimized or on another virtual
desktop, the drawing is hidden too. It ends when the user focuses a window that
is neither the drawn-on one nor the one that had the focus when it was drawn,
when the window closes or changes size, when the session ends, or when you call
the tool again (`add:true` keeps the earlier drawing, `shapes:[]` removes it).
A dialog of the drawn-on window, the taskbar, the Start menu and Alt+Tab do not
end it. The user's minimize button does when Windows then gives the focus to such
a third window. It does not follow content that scrolls, so draw again after
scrolling. A minimized window is refused; show it with `bring_to_front` first.

The result is a capture of the window with the drawing painted on it. Your
`get_window_state`, `zoom` and `get_desktop_state` leave the drawing out, but a
desktop capture by another Pincer process or a screen recorder shows it, and so
does the video of a Pincer recording.

## Common failure modes (Windows-specific)

- **`Session 0`**: `pincer serve` and bare `pincer mcp` refuse to
  start there ("Pincer requires an interactive Windows user session"),
  and `pincer doctor`'s interactive session check reports Session 0.
  Once the computer-history preview was admitted, bare `pincer mcp`
  proxies to the daemon instead, and with no daemon listening it starts
  `pincer serve` and fails with "daemon did not appear on ... within 10s".
  Fix: start the daemon in the user's session by kicking the autostart
  task with `schtasks /Run /TN pincer-serve`.
- **Stale HWND** (`Invalid window handle 0x80070578`): the window
  was closed, re-created (e.g. UWP shutdown-on-idle), or moved to
  a different desktop session. Re-resolve via `list_windows`.
- **Calc display stuck at "0" after pixel clicks**: the (x,y) UIA
  hit-test missed and PostMessage fell through (PostMessage is a
  silent no-op on UWP). Switch to `element_token` mode. Symptom:
  the action result reports `route:"synthetic_events"` instead of
  `route:"accessibility"`.
- **LibreOffice (VCL) in the background**: text and left clicks work, the
  rest is refused. Checked with Writer and Calc 26.8.4 on Windows Server 2025
  and Windows 11 ARM64 (2026-12-25):
  - **`type_text`** posts `WM_CHAR`, which reaches a Writer document and the
    selected Calc cell. LibreOffice then applies its own AutoCorrect, such as
    a capital letter at the start of a sentence, in either delivery mode.
  - **`hotkey` / `press_key`** return `background_unavailable`: VCL reads
    accelerators through `GetKeyState`, which a posted key does not update.
  - **Right clicks and drags** return `background_unavailable`: LibreOffice
    comes to the front for them; the menu closes, and in Writer the drag
    selects nothing.
  - **The tree** comes from MSAA. It has the menu bar, toolbars, sidebar and
    dialogs, but neither the document's text nor Calc's cells: use the
    screenshot and pixel clicks for those.
- **`type_text` or `hotkey` reported something other than success**:
  - **`hotkey` / `press_key`** (keystroke + key-combo): `delivery_mode:"background"`
    surfaces a `background_unavailable` error where posted keys are dropped.
  - **`type_text`** does a **UIA read-back** and returns the shared
    `ActionResult`. With an `element_token`, the ValuePattern path returns
    `effect:"confirmed"` with `evidence:[{"kind":"value_readback"}]` only
    when the complete expected value is synchronously visible and differs from
    the prior value. If SetValue succeeded but the provider still exposes the
    old or no value, the result is `effect:"unverifiable"` with no escalation.
    This is common for deferred providers such as AccessKit: take a fresh
    snapshot before retrying because the value may publish only after
    `type_text` returns and an immediate retry can duplicate text. On
    Chromium and Electron windows, background `type_text` returns
    `background_unavailable` even with an `element_token`; retry with
    `delivery_mode:"foreground"`. The PostMessage fallback keeps
    its separate delivery/read-back behavior. Even when the value changes and
    contains the requested text, the result stays `effect:"unverifiable"` because
    WM_CHAR does not expose the insertion point. Take a fresh snapshot before
    retrying. It may recommend foreground when a background insert appears
    dropped. Passing an `element_token` makes the
    read-back target that exact element by handle (ValuePattern → TextPattern),
    independent of foreground focus. Without one, PostMessage verification
    falls back to system-wide `GetFocusedElement`, which normally resolves only
    for the foreground app; an unreadable result is therefore not proof of
    failure.
    Escalate to `delivery_mode:"foreground"` for both (SendInput Unicode /
    accelerator). **But** foreground needs the swap to actually land: if the
    daemon lacks UIAccess and `bring_to_front` returns `landed_on_target:false`
    (or it reverts before the next call), you can't drive it by input at all:
    produce the artifact and `launch_app` it (build the `.xlsx` / `.docx` and
    open it) rather than typing into the GUI.
- **Edge / Chrome shows tab switching even though I used pid-scoped
  hotkey**: a background `hotkey` to a Chromium window returns
  `background_unavailable`, so this follows a `delivery_mode:"foreground"`
  hotkey, which activates the browser. `Ctrl+Tab` / `Ctrl+1..9` have no
  background route. Use the windows-per-URL pattern.
- **`Get-StartApps` returns no AUMID for an app I see in Start
  Menu**: the app might be a Win32 desktop app, not a packaged
  app. Use `{path: "..."}` instead of `{aumid}`. (Win11 Calculator
  IS packaged; Win10 classic Notepad was not.)
- **`launch_app` returns pid N but `list_windows({pid: N})` returns
  empty**: for a packaged app hosted by `ApplicationFrameHost` this means
  its frame did not appear in time, so N is the packaged process's own pid,
  which owns no top-level window: re-calling `list_windows({pid: N})`
  stays empty. Find the window by its title in `list_windows({})`
  output, where its `app_name` is the `ApplicationFrameHost` process.
- **Need a screenshot file**: use `get_window_state` with
  `screenshot_out_file`; the result is PNG. The removed standalone screenshot
  compatibility inputs (`format` and `quality`) are rejected by the live tool
  schema. Downsample or convert the saved PNG outside pincer if needed.

## Diagnostics

`pincer doctor` reports:

- Binary version and target, install dir and home dir
- Interactive session (Session 0 or an attached desktop)
- Visible top-level windows from `EnumWindows`
- UIA reachability (can we create `CUIAutomation`?)

`pincer autostart status` reports the autostart Scheduled Task.

Run it whenever a tool call returns unexpectedly. Most failures
trace back to one of these checks reading "false."

`pincer autostart status` reports whether the daemon is
registered to auto-start at logon AND whether it's currently running:

- `not-registered`: Task Scheduler explicitly reported that the named task
  does not exist. Re-register via `pincer autostart enable`.
- `registered (not running)`: autostart task exists but no daemon
  process. Kick it with `pincer autostart kick`.
- `registered (running)`: happy path.
- `permission-denied`: the current process cannot inspect Task Scheduler;
  registration is unknown. Re-run the status check from a context that can
  read the task rather than re-registering it blindly.
- `unknown`: the query failed for another reason. The command exits non-zero
  and includes the original `schtasks` diagnostic; do not treat this as an
  absent registration.

## Recording

Windows recording uses ffmpeg with `gdigrab` and writes the same trajectory
shape described in `RECORDING.md`. Install ffmpeg on `PATH` for MP4 capture.
When it is unavailable, per-turn state and screenshots continue and
`last_error` reports the missing dependency.
