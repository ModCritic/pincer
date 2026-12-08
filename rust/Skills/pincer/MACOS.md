# Pincer: macOS specifics

This file is the macOS-specific extension to `SKILL.md`.
The cross-platform core is in `SKILL.md` (loop, rules, failure map),
`WORKFLOW.md` (observation, pixel coordinates, verification) and
`RUNTIME.md` (CLI and MCP ownership). Read this in addition to `SKILL.md` when
you're driving an app on macOS.

## The no-foreground contract

**Background window actions must preserve the user's frontmost app.**
Foreground and desktop actions follow the authorization boundary in
[RUNTIME.md](RUNTIME.md#foreground-boundary). This is the whole
reason pincer exists. Users pay for the right to keep typing in
their editor while an agent drives another app in the background.
Violate this rule and every other nice property the driver gives
you (no cursor warp, no Space switch, no window raise) stops
mattering: you just shipped the Accessibility Inspector with extra
steps.

Before running any shell command, ask: **"does this raise,
activate, foreground, or make-key any app?"** If yes, don't run it.
Every one of the commands below activates the target on macOS and
is therefore forbidden unless the user **explicitly** asked for
frontmost state:

- **Every form of the `open` CLI: `open -a <App>`, `open -b
<bundle-id>`, `open <file>`, `open <path-to-App.app>`, `open
<url>`: always activates.** macOS routes all forms through
  LaunchServices, which unhides and foregrounds the target
  regardless of whether you passed an app name, a bundle id, a
  document, a URL, or the bundle path itself. The activation
  happens even when the only intent was "start the process."
  **Never use `open` to launch or hand files to the target app; use
  `launch_app`.** This includes launching
  a just-built .app from a local build dir (e.g. `open
build/Build/Products/Debug/MyApp.app`): resolve the
  `CFBundleIdentifier` from `Info.plist` and use `launch_app`
  with that id. The one exception is starting Pincer's own daemon with
  `open -n -g -a Pincer --args serve` (see "Prerequisites: macOS").
  See "Open \<app\>" below for why
  `launch_app` is safe even when the app internally calls
  `NSApp.activate`.
- `osascript -e 'tell application "X" to activate'`:
  activates by design. Same for `... to open <file>`,
  `... to launch`, and anything with `activate` in the tell block.
- `osascript -e 'tell application "System Events" to ... frontmost'`
  in a mutating form (setting `frontmost` rather than reading it).
- AppleScript files that invoke `activate`, `launch`, or `open`
  against the target app.
- `cliclick` (moves the user's real cursor to the target coords
  before clicking: a focus-steal-equivalent even if the app's
  window state is unchanged).
- `CGEventPost` with `cghidEventTap` targeting a coordinate over
  a different app's window (warps the cursor, possibly activates
  on hit).
- `AppleScriptTask`, `NSAppleScript`, `Process` wrapping `osascript`
  that contains any of the above.
- `NSRunningApplication.activate(options:)` called from your own
  helper binary: same class.
- Dock clicks and any `open` invocation (see the first bullet;
  every form of `open` goes through LaunchServices which
  activates, full stop).
- **Keyboard shortcuts that semantically mean "focus here":
  most notably Chrome / Safari / Arc's `⌘L` (focus omnibox) and
  Finder's `⌘⇧G` (Go to Folder).** These aren't pure key events:
  the receiving app interprets "user wants to type here" as
  activation intent and raises its window to be key. Even when
  delivered to a backgrounded pid via `hotkey`, the downstream app
  pulls focus. For an exactly bound Chromium page, use
  `browser_navigate`; otherwise use `launch_app({bundle_id, urls})`
  to hand the URL to the browser. Pincer does not ask for a new window
  (the browser picks a window or a tab), so find the one that shows it
  with `list_windows`. Do not emulate navigation
  by writing the omnibox and pressing Return in a background window.
- **Tab-switching shortcuts in browsers (`⌘1..⌘9`, `⌘]`, `⌘[`,
  `⌘⇧[`, `⌘⇧]`) are visibly disruptive even when delivered to a
  backgrounded pid.** The app's key handler processes the shortcut,
  the window re-renders the new tab's content, and the user sees their
  tabs flipping. The typed browser route can inspect and mutate a returned
  `tab_id` without driving this native shortcut. For unsupported browsers,
  prefer separately addressable windows over visible tab switching.

Reading frontmost state is fine (`osascript -e 'tell application
"System Events" to get name of first application process whose
frontmost is true'`). Mutating it is not.

**Corollary: the AXMenuBar rule.** Do not manually drive a background
application's `AXMenuBarItem`: the visible macOS menu bar belongs to the
frontmost app, and command items may be disabled otherwise. Use `invoke_menu`
for a known application-menu path. With the app in the background it resolves
the whole path without opening a menu and never activates the app; if macOS
keeps the item unavailable to a background app it refuses with
`background_unavailable` (then, if the user allows it, `bring_to_front` first).
One exception: a disabled Save (the ⌘S item) of a document window is saved
through the app's scripting interface instead, still in the background, and the
result says so; TextEdit disables Save whenever it is behind the user's window.
A Save is verified on disk. A background `hotkey` whose combo is a menu item's
key equivalent (⌘S, ⌘W, ⌘C, ...) in a native app takes the same route, because
background key events never reach an app's menus; no keys are sent. macOS asks
the user once to allow Pincer to control the app (Automation) the first
time a scripting route runs; when that is off, the call refuses and nothing is
saved.
With the app already in front it resolves every AX level live. Prefer an in-window
element action when the same command has an ordinary control, and prefer
`set_window_frame` for exact geometry. Full rationale is in “Navigating native
menu bars” below.

**"Open \<app\>" in user speech means launch, not activate.**
`pincer launch_app` is the one correct path for process
startup: it returns the pid (of the running instance when the app is
already running, unless `creates_new_application_instance` is true),
though it still sends a running app the launch request or the `urls`;
whether a given app then opens another window was not verified. It arms
an internal focus-steal suppressor that sees the target activate itself
during the launch (for example `NSApp.activate(ignoringOtherApps:)` in
`application(_:open:)`) and re-activates the app that was frontmost
before the launch. That suppressor is why `launch_app` with `urls`
(e.g. `{"bundle_id": "com.colliderli.iina", "urls": ["~/video.mp4"]}`)
is safe even for apps that normally foreground on media-load
(Chrome, Electron, media players).

## Intent → tool mapping (macOS-specific)

| Intent                                | Use                                                                                    | Don't use                                                   |
| ------------------------------------- | -------------------------------------------------------------------------------------- | ----------------------------------------------------------- |
| Open / launch an app                  | `launch_app({bundle_id})` or `launch_app({bundle_id, urls:[...]})`                     | `open -a`, `osascript 'tell app … to launch/activate/open'` |
| Find a pid                            | `list_apps` or `launch_app`'s return                                                   | `pgrep`, `ps`, `osascript frontmost`                        |
| Enumerate an app's windows            | `list_windows({pid})`: or read the `windows` array `launch_app` already returns       | `osascript 'every window of app …'`                         |
| Move or resize one exact window       | `set_window_frame({pid, window_id, x, y, width, height})`                              | `osascript` position/size writes or title-bar dragging      |
| Click / type / scroll / keys          | `click`, `type_text`, `scroll`, `press_key`, `hotkey`                                  | `osascript`, `cliclick`, raw `CGEvent`, `open <url>`        |
| Loop, branch or retry over app actions | `run_script({script})` (sandboxed JavaScript over the `pincer` API, one call); `run_steps` for a fixed list | an AppleScript or shell loop around `osascript` or `pincer` calls |
| Drag / drag-and-drop / marquee select | `drag({pid, window_id, from_x, from_y, to_x, to_y, delivery_mode:"foreground"})` (pixel-only and foreground-only: macOS AX has no semantic drag, and there is no background drag) | `cliclick dd:`, `osascript drag`                            |
| Hover (reveal a hover-only control)   | Window-targeted `move_cursor`; its result says whether it hovered (AX alternate UI or an Electron page). A web page in Chrome, Edge or Brave: `browser_pointer` hover after `get_browser_state`. If not, look for the same command elsewhere (menu item, context menu, shortcut, help text in `get_window_state`); only `move_cursor({scope:"desktop", delivery_mode:"foreground"})` (moves the user's pointer) or `bring_to_front` reveals it, and only if the user allows it | assuming a window-targeted `move_cursor` hovered when its result says the app sees no hover; a desktop `move_cursor` over a background browser page |
| Screenshot                            | `get_window_state` (window) or authorized `get_desktop_state` (desktop)                | `screencapture`                                             |
| Quit an app                           | ask the user first, then `hotkey({pid, keys:["cmd","q"]})`                             | `kill`, `killall`, `pkill`                                  |
| Hand a file/URL to an app             | `launch_app({bundle_id, urls:[<path>]})`                                               | `open -a <App> <path>`, `open <url>`                        |
| View a local file in the GUI          | `launch_app({bundle_id, urls:["file:///…"]})`                                          | typing `file://` into the omnibox                           |

### The narrow carve-out

For authorized foreground input, use the Pincer action's
`delivery_mode:"foreground"`. For requested persistent foreground state, use
`bring_to_front`. Neither requires a shell activation workaround.

When a pincer call surprises you, diagnose pincer first:

- **Large tree or repeated reads?** `get_window_state` returns one compact
  markdown tree capped at 250 nodes; pass `since:"latest"` for a diff
  (`no change since …; focused element is …` names the focused row on macOS)
  and `tree_format:"elements"` for structured rows. `full_output:true` restores
  the old payload (both forms, `_note`, `background_input`, 2 000 nodes).
- **Empty `tree_markdown`?** `get_window_state` returns **both** the
  AX tree and a screenshot by default: there's nothing to configure and
  no capture mode to pick. An empty tree carries `degraded: true` and a
  `degraded_reason`. With `ax_tree_empty` the surface isn't AX (canvas,
  custom-drawn) or its tree was not ready yet (Electron/Chromium): re-snapshot
  if the app just launched, otherwise act by **`px`** off the screenshot that's
  already in the same response. With `ax_app_launching` or
  `ax_window_unresolved`, background input (including `px`) is refused:
  re-snapshot after the app settles, or use `delivery_mode:"foreground"`. Don't reach for `get_config` to
  "switch modes," there is no mode to switch.
- **`screenshot_frame_valid: false`?** The window capture failed or its
  frame could not be proven (transient race against a close, or the window
  has no backing store yet): the image is omitted and `screenshot_error.code`
  says why (`px_capture_unavailable`, `px_window_not_found` or
  `px_frame_mismatch`). Re-snapshot; if persistent, pick a different `window_id` via
  `list_windows`.
- **`stale_element_token` / no cached AX state?**
  Re-snapshot the exact window and use the new `element_token`. A new
  snapshot of that window invalidates older targets immediately; the refusal
  names the current snapshots so you can tell whether you already hold one.
- **Sparse Chromium AX tree?** The first read of a Chromium or Electron
  app turns on its accessibility tree and waits up to 4 s for the web
  content; if the tree is still sparse, retry `get_window_state` once
  before falling back to pixels.

Only after those are ruled out, and only if the user's action
genuinely needs frontmost state, fall through to the activate
fallback. Always name the focus steal in your response ("I'll
briefly bring Chrome to the front because …").

### Verifying actions: cross-check the tree against the pixels you already have

There is no `ax`/`vision` capture toggle. **Every `get_window_state`
returns both the AX tree and a screenshot** (default), so verifying that
an action **landed** never means "go grab a screenshot": it means
cross-check the tree diff against the pixels you already have in the same
response, and only switch _dispatch rung_ on a real signal:

1. **Re-snapshot and read the tree diff**: a changed `AXValue`, a new
   element, a collapsed menu, a disabled button. If the tree shows the
   change, you're done. When you only need the tree diff and don't need
   fresh pixels, pass `since:"latest"` and `include_screenshot:false` to
   skip the grab: a **perf** knob, not a mode flip. The window keeps its
   last screenshot's pixel frame while its size is unchanged, so `x,y`
   from that screenshot still work afterwards.
2. **Trust the screenshot and do an element px action** when the tree
   **lies**: the action response carried `effect:"suspected_noop"`, the
   re-snapshot came back `degraded` with `ax_tree_empty`, or the tree looks
   unchanged/unreadable / disagrees with the pixels on a surface where
   it's known to lie:
   - **Canvas-backed editors**: Monaco (VSCode, Cursor), xterm, Figma,
     WebGL. The AX tree shows the chrome but nothing for the canvas
     content; a snapshot's tree can look unchanged after a successful
     edit while the pixels show it landed.
   - **Catalyst / iOS-on-Mac text views**: see "Known text-input
     limits" below. `AXValue` can lag the rendered pixels or report the
     placeholder while the field is actually populated.

On these surfaces you read the result off the screenshot already in the
response, then address the target by `x,y`: an **element px action**.
`px` is your **conscious switch to the pixel addressing path**, not a
different capture: the screenshot was always there, you just change _how
you address_ the target. The point is to catch the "type → AX-check
succeeds → believe the lie → find out three calls later" trap on exactly
the surfaces that warrant it.

Rule of thumb:

- **element ax action** (default): the element lookup before a click
  AND the first verify after it; you address by the `[N]` row's `element_token`
  and read the tree diff.
- **element px action**: when the tree is unreadable / `suspected_noop`
  / `degraded` (`ax_tree_empty`) / disagrees with the pixels, or for pure visual
  inspection (reading a chart). You address by `x,y` off the screenshot
  that's already in the snapshot response.

### Self-check pattern

Before every `Bash` call whose command line touches any macOS app
(launching, opening, clicking, typing, scripting, screenshotting),
run the self-check:

1. **Does this command foreground the target?** If yes: stop and
   translate to the pincer equivalent from the mapping table.
2. **Does this command move the user's real cursor?** (`cliclick`,
   any `CGEventPost` at `cghidEventTap` over another app's window).
   If yes: stop; use `click({pid, x, y})` which routes per-pid
   via SkyLight and never warps the cursor.
3. **Does this command bypass pincer entirely?** (`osascript`
   mutating GUI state, AppleScript files, external helpers.) If
   yes: stop; find the pincer tool that does the intent.

If all three are "no," the command is safe. If you can't answer,
default to stop and ask rather than proceed. A single `open -a`
run by accident kills the demo, the trust, and the user's in-flight
editor state.

## Prerequisites: macOS

1. `pincer` is on `$PATH` (`which pincer`), or `pincer-local`, the name
   `scripts/install-local.sh` gives a source build (`which pincer-local`).
   If neither is, point the user at `scripts/install-local.sh` and stop.
2. Start the daemon with `open -n -g -a Pincer --args serve` (the
   recommended form: goes through LaunchServices so TCC attributes
   the process to Pincer.app). `pincer serve &` also starts one, but only
   a binary outside Pincer.app re-runs itself as its own responsible process,
   so TCC does not attribute it to the terminal or IDE that started it; a
   `pincer` that resolves inside Pincer.app (as the install script's link
   does) does not re-run itself.
   `pincer mcp` starts the daemon with `open -n -g -a Pincer --args serve`
   when none is listening. Verify with `pincer status`.
3. Run `pincer permissions status --json`. This
   path is read-only: it checks Accessibility and Screen Recording but
   deliberately does not run Tahoe's prompt-capable direct-capture probe.
   Therefore `screen_recording_capturable` is `null` and
   `direct_capture_status` is `"not_checked"` until the explicit grant flow.
   - If it prints `"status": "unknown"` with no grant booleans, no daemon
     answered under its own TCC identity. A daemon whose permission gate
     (on by default) still waits for both grants refuses tool calls from the
     CLI and the default `pincer mcp` proxy with `permissions_pending`; if
     the grants do not arrive within the gate's 10 minutes, it keeps
     refusing until it is restarted. Stop and
     ask the user to run `pincer permissions grant`.
   - If Accessibility is `false`, stop. AX reads and actions cannot work;
     tell the user to run `pincer permissions grant` and approve it.
   - If Screen Recording is `false`, continue only when the task can be
     completed and verified from the AX tree. Call `get_window_state` with
     `include_screenshot:false` and use `element_token` AX actions. Do not use
     screenshots, pixel coordinates, or pixel-based verification.
   - If the task materially needs pixels, stop and ask the user to run
     `pincer permissions grant`. That command explains and deliberately
     triggers the additional private-window-picker bypass dialog before
     verifying live capture. macOS mentions screen and audio in the combined
     consent, although Pincer's current recorder does not enable audio.
     If the installed app is absent from **Screen & System Audio Recording**,
     the user should click **+**, add `/Applications/Pincer.app` (or
     `/Applications/PincerLocal.app`), enable it, and rerun the command.

## Resolve the requested application

Reuse a discovered live target when available. Otherwise use `launch_app`
when launch is requested or implied, then select the returned window. If the
window has not appeared yet, bound retries of `list_windows`.

- `launch_app({bundle_id: "com.apple.finder"})`, preferred, unambiguous.
- `launch_app({name: "Calculator"})`, when bundle_id isn't known.

`launch_app` is a **background-launch primitive by design**: that's the
entire point of pincer: agents drive apps in the background while
the user keeps typing in their real foreground app. The target's
window is initialized (AX tree fully populated, clickable via
`element_token`, the pid appears in `list_apps`) but Pincer launches it
without activating it and, if the target comes forward anyway during the
launch, re-activates the app that was in front; Pincer does not hide
the app either. The driver never activates or unhides apps on its own; that
would violate the no-foreground contract the whole driver exists to
protect.

If the user explicitly wants the window visible (usually for a demo
or recording), they bring it forward themselves: Dock click, Cmd-Tab, or
Spotlight. Do not reach for `open` / `osascript activate` as a
shortcut to make the window visible; those paths break the backgrounded
invariant on every call, not just the call that "needed" the
foreground. Say out loud what the user needs to do ("click the
Todo app in your Dock to bring it forward") and let them do it.

Never shell out to **any** form of `open` (including `open
<path-to-App.app>` for a just-built binary: resolve the bundle id
from `Info.plist` and use `launch_app` with that), `osascript 'tell
app … to launch/open'`, or similar; starting Pincer's own daemon (see
"Prerequisites: macOS") is the one exception. Those paths activate the target,
bypass the driver's focus-steal suppressor, and require a Bash
permission prompt the agent loop shouldn't be burning on app launch.

## Pixel-click dispatch (macOS)

The pixel click is routed through SkyLight's per-pid event path
(`SLEventPostToPid`), not the system HID stream. The dispatch recipe
is the backgrounded "noraise" sequence: a focus-without-raise
SLPS event record to the target window, followed by an off-screen
user-activation primer and the real click. The target window becomes
AppKit-key for event routing, but it does **not** rise to the front of
the z-stack, macOS's "switch to Space with windows for app" follow is
suppressed, and the user's front window keeps key status, so their
typing keeps landing there.

### Menus opened in the background keep the user's keyboard

A popup button, a `<select>`, or a context menu opened in a background
app takes key focus from the user's front window for as long as the menu
is open (AppKit's menu tracking steals it). While a background action
runs, Pincer watches for that and hands key focus straight back, so
the user's window never loses it. The menu stays open and its items are
chosen with `click` on the `AXMenuItem` (or in one call with
`set_value` on the popup). Keyboard navigation of such a menu with
`press_key` is not the route; pick the item by element.

### Apps that activate themselves

Some apps activate themselves in answer to input, even in the background:
Chrome when `cmd+L` focuses its address bar, GnuCash on a double-click in
its account tree. No client can stop that. After a background
action Pincer checks WindowServer's front process and, if the target
made itself frontmost, re-activates the user's app and hands its window
key focus back within a few tens of milliseconds. Prefer routes that do
not ask the app to come forward: `set_value` on the address field or
`browser_navigate` instead of `cmd+L`, and `AXOpen` through
`double_click` on an element instead of a pixel double-click.
### Hover in the background

macOS apps track hover and show tooltips (help tags) from the real
pointer. Pointer-move and enter events posted to a background app reach
the app but never its tracking areas, so most hover-only controls and all
native tooltips cannot be revealed in the background. A window-targeted
`move_cursor` on a background app tries the two routes that leave the
real pointer, focus and z-order alone. Its result says whether it hovered
and how:

- `ax_alternate_ui`: the element under the point (or an ancestor) lists
  `showalternateui`, as sidebar section headers in Finder, Mail, Music and
  System Settings do. The hover-only controls appear in the next
  `get_window_state`; hovering elsewhere hides them. The same element can
  be driven directly with `click` and `action:"show_alternate_ui"` /
  `"show_default_ui"`.
- `electron_input`: an Electron page gets `mouseEnter`/`mouseMove` through
  the app's main process, so page hover effects update. Native tooltips do
  not show.

For a web page in Chrome, Edge or Brave use `browser_pointer` hover: a
window-target `move_cursor` there says the page saw no hover and names
`get_browser_state` as the next call. Otherwise `move_cursor` moves only the
agent cursor and says so. Look for the same command elsewhere first: a menu
item, a context menu, a keyboard shortcut, or the control's help text in
`get_window_state` (toolbar tooltips are usually there as `help=`).
Otherwise the step needs the user's pointer (`move_cursor` with
`scope:"desktop"` and `delivery_mode:"foreground"`) or the app in front
(`bring_to_front`); use either only if the user allows it, and say which.

### Desktop-target pointer input over a background app

`move_cursor`, `click`, `drag` and `scroll` with a desktop target move the
user's real pointer. When the point lands on a window of an app that is not
in front, they refuse with `background_unavailable` before sending anything,
unless the call passes `delivery_mode:"foreground"`. Over a web browser the
refusal names the browser tools (`get_browser_state`, then
`browser_pointer`, `browser_click` or `browser_type`) instead of foreground.
Points over the app in front, or over no window, behave as before.

### `delivery_mode` on the pointer family (macOS)

`click`, `double_click`, `right_click`, `drag`, and `scroll` accept
`delivery_mode` (`"background"` default / `"foreground"`): matching the
breadth Windows and Linux already exposed (`type_text` / `press_key` /
`hotkey` carry it too). `"background"` is the SkyLight per-pid path above:
no raise, no focus steal. `"foreground"` briefly fronts the owning app,
acts, then restores the prior frontmost: the explicit last resort for a
surface that only accepts events while frontmost (the canvas/viewport/game
case below). Unmodified `element_token` (AX) actions remain background-capable
and hold the no-foreground contract without the flag.

`drag` is the exception: macOS has no background drag. A window-scoped
`drag` needs `delivery_mode:"foreground"`; otherwise it refuses with
`background_unavailable` and sends nothing. Pass `window_id`: a call with only
`pid` uses that pid's one eligible window, or refuses with
`ambiguous_window_target` (several) or `window_target_not_found` (none). The foreground drag
fronts the exact window, moves the physical pointer along the path, and then
restores the prior frontmost app. Use it only when a drag is the task, and
expect the hardware pointer to move.

A foreground window-scoped **pixel** `click`, `double_click`, or
`right_click` (`x`/`y` with `window_id`) is delivered like a desktop-scope click, not through the per-pid path: Pincer
activates the exact window (refusing with `foreground_unavailable` when that
window never becomes focused), moves the hardware pointer to the mapped
screen point, and posts through the HID event tap. The pointer stays at the
target afterward, matching Windows `SendInput` and X11 XTest foreground
clicks, and the prior frontmost app is restored. The result reports
`route: "global_input"` and says the pointer moved.

Modified clicks are the deliberate exception: pass
`delivery_mode:"foreground"` and a concrete `window_id`. macOS applications
can discard PID-routed modifier state after initially publishing a transient
selection, so Pincer refuses that background combination. The foreground
rung holds physical HID modifier keys around the click, restores the prior
foreground app, and confirms list-like selection changes with a stable AX
readback. Element-addressed modified clicks also restore the hardware cursor;
pixel modified clicks leave it at the target like other foreground pixel
clicks.

macOS-specific residuals worth knowing (the rest of the capture/dispatch/
addressing params are a shared cross-platform contract: see
[WORKFLOW.md](WORKFLOW.md)):

- **`check_permissions.prompt` only means something on macOS (Linux and
  Windows have no permission prompts), and public calls are status-only.** Omitted `prompt` defaults to `false`; explicit `true` is
  refused before platform dispatch in every mode, except on macOS in a runtime
  whose host owns permission UX (listed below), which accepts and ignores it.
  For a signed standalone
  install, the human-run `pincer permissions grant` command launches a
  short-lived Pincer app instance through LaunchServices so macOS owns the
  approval UI and direct ScreenCaptureKit probe. In an in-process SDK runtime,
  private embedded host, or `pincer mcp --direct`, the embedding host owns
  permission UX. There is no Windows/Linux equivalent.
- **`target`** selects the action coordinate space uniformly on all platforms.
  Use `target:{"kind":"desktop","display_id":"primary"}` for
  screen-absolute pointer actions or foreground keyboard actions, and
  `target:{"kind":"window","pid":PID,"window_id":WINDOW_ID}` for exact
  window coordinates. Legacy flat `scope`, `pid`, and `window_id` fields remain
  compatibility inputs, but do not combine them with `target`.

### Canvases, viewports, games (Blender, Unity, GHOST, Qt, wxWidgets)

Apps whose main surface is an OpenGL / Metal / Qt / wxWidgets
viewport expose **no useful AX tree**: the whole surface is one
opaque `AXGroup` or `AXWindow` from AX's perspective. Per-pid event
paths (`SLEventPostToPid`, `CGEvent.postToPid`) are filtered by the
viewport's own event-source check and silently dropped: the event
loop wants "real HID origin".

The working pattern:

1. Observe the target and the background route's refusal or lack of effect.
2. Obtain authorization for visible foreground control if not already given.
3. Retry only the necessary Pincer action with `delivery_mode:"foreground"`,
   then verify from fresh state. Do not inject raw CGEvents or use shell activation.

There is no backgrounded path that reaches these apps today.

### Known pixel-click limits

- **Toolkits that read the hardware pointer (Tk, some Java and game
  toolkits)** derive a click's location from the real pointer position, not
  from the delivered event. Background delivery never moves the pointer, so a
  background pixel click lands wherever the pointer happens to be. When the
  target maps a Tk library or Python's `_tkinter`, a background window pixel
  click returns `background_unavailable` with `reason:
  "pointer_reading_toolkit"`. Other pointer-reading apps cannot be detected
  cheaply; their background result stays "not driver-verified" and says the
  pointer was not moved. Retry with `delivery_mode:"foreground"`, which moves
  the pointer first.

- **Chromium `<video>` play/pause**: pixel click is often rejected
  by HTML5's click-to-play handler on some builds. Use keyboard
  instead: `press_key({pid, key: "k"})` (YouTube) or
  `press_key({pid, key: "space"})` (generic). Keyboard events
  travel through a different auth envelope.
- **Pixel right-click on Chromium web content** coerces to a
  left-click: a known Chromium renderer-IPC limitation that affects
  every non-HID-tap synthesis path. For context menus on
  AX-addressable elements (links, buttons, toolbar items), use
  `right_click({pid, element_token})` instead.

### A value write the app does not apply (LibreOffice)

Some apps accept an accessibility value write and ignore it. LibreOffice
Calc cells do: `set_value` returns success at the AX level and the cell
keeps its old content. `set_value` re-reads the value, and when it has
not moved it fails with `code:"write_not_applied"` and
`effect:"not_applied"`, so a `run_script` stops there. LibreOffice also
drops background pointer input, so its cells cannot be edited in the
background at all: the edit needs the window in front (`bring_to_front`,
then `type_text`), only if the user allows it. Otherwise stop and report
the step as blocked.

### Known text-input limits (Catalyst + Electron)

On **Catalyst** apps (Messages, Reminders, Notes-via-Catalyst,
anything in `/Applications` that's actually `iOSAppOnMac.app`) and
**Electron** apps (VS Code's Monaco editor, Slack composer, Discord,
Linear), an AX `type_text` can't reach the rendered text view: the
`AXSetAttribute(kAXSelectedText)` write succeeds on the AX shim, but
the UIKit/Chromium view that owns the input never observes it. On
Electron the shim _echoes the value straight back through `AXValue`_,
so a naive read-back "confirms" a value that isn't really there.

The driver **detects Electron and refuses to trust that echo**: an
AX-path `type_text` into Electron web content returns `effect:"unverifiable"` +
`escalation:{recommended:"px"}`, **never** a
false `effect:"confirmed"`. A background call with an `element_token` there
(or one whose ancestry cannot be proven native) is refused with
`background_unavailable` before anything is typed.
(On Catalyst the AX value reads back unreadable, so it reports
unverified too.) Bottom line: on these surfaces **do not trust the AX
confirm. The screenshot in the same response is the only truth.**

Fix, in **one call**: `type_text({pid, window_id, x, y, text})`. Passing
`x,y` (no `element_token`) is the **element px action** form of
`type_text`: the tool pixel-clicks at `(x,y)` to give the Chromium /
UIKit renderer the real keyboard focus the AX layer can't, then types
into the now-focused field. Read `x,y` straight off the screenshot in
the `get_window_state` response (same convention as `click`). This is
the one-call replacement for the old two-step "pixel-click then
`type_text`". Prefer this direct route. If an application only accepts paste,
call `clipboard_write`, then `clipboard_read` and verify the returned types
(and text when applicable) **before** selecting or replacing existing editor
content. Send Cmd+V only after that read-back succeeds.

0. **If the control is CLOSED, open it first.** A px focus-click won't
   reliably _open and focus_ a closed control (a search button, a
   collapsed field): it lands on whatever is already focused (e.g.
   the message composer), so your text leaks there. **AX-press to
   open/activate the control first** (AX actions work in the
   background), then px-type into the now-open field.
1. **`type_text({pid, window_id, x, y, text})`**: focus + type in a
   single call. Re-snapshot and read the text off the screenshot to
   confirm; the AX value can still lag on Catalyst/Electron.
2. Only if the keystrokes _still_ drop (a focus-polling app), escalate
   that one `type_text` with `delivery_mode:"foreground"`.

The `x,y` (px) form is **mutually exclusive** with `element_token`
(ax): pass one or the other, not both. Why not `Cmd+V` / `hotkey`: a
keyboard combo does **not** focus a text field, and `hotkey` /
`press_key` no longer raise the window on their own (raising is gated
on `delivery_mode:"foreground"`, like every other tool). The reliable
move is the px form of `type_text`: focus and type in one call.

## Navigating native menu bars (AXMenuBar)

Use `invoke_menu({pid, window_id, path:[...]})` when the desired command has a
known native application-menu path. With the app in the background, the tool
resolves the whole path from the live menu bar without opening a menu, presses
the final item through AX and never activates the app; when macOS keeps the
item unavailable to a background app it refuses with `background_unavailable`
(a disabled Save of a document window is the exception; see "the AXMenuBar
rule" above). With the app already in front, it makes the
exact target window key, resolves each immediate child from live AX state, uses
only `AXPress`/`AXPick`-class actions, and restores the prior key window
afterward on a best-effort basis.
It refuses missing, duplicate, disabled, or non-actionable segments and never
falls back to pixels.
When a path fails after the tool already opened a menu, it cancels that menu
and the refusal says whether any menu window it opened is still on screen. If
the refusal says the menu may still be open, press `escape` on the window
before other input.

A `get_window_state` read lists only the menu bar's titles and says
`menus collapsed`; pass `query` to find an item in any menu, or run it with
`invoke_menu`. A missed path segment lists the items at that level.

```bash
pincer invoke_menu \
  '{"pid":844,"window_id":10725,"path":["Window","Move & Resize","Left"]}'
```

The native action acknowledgement does not prove the application's semantic
postcondition, so re-snapshot or use `list_windows`/`verify_state` afterward.
For geometry commands, prefer `set_window_frame` because its independent frame
readback is stronger and avoids menu state entirely.

Do not manually reproduce the old open → snapshot → reuse-index sequence.
Menu expansion mutates the accessibility tree, and closed AppKit submenus may
remain present in `AXChildren`; disabled descendants are now non-addressable,
but their presence is not a visibility guarantee. `invoke_menu` re-resolves the
live path after every expansion, so it never carries a snapshot index across
that mutation.

## Browsers on macOS

Use `BROWSER.md` for the typed browser capability workflow. Chrome and Edge
support exact native-window binding, page refs, navigation, typing, and an
explicit synthetic DOM click. Existing-profile preparation is separately
approved and may automate the exact product-specific remote-debugging control;
it does not depend on System Events or direct profile-file edits. When Chrome
withholds the setup page's web AX subtree, the adapter uses only a temporary
tab it created and navigated, proves the committed native URL and expected
selected internal-tab title with no omnibox edit in progress, revalidates the
window, and PID-routes its bounded checkbox-pixel fallback. The same control's
state must verify after mutation; unsupported appearance, scale, zoom,
window-size, or toolbar geometry refuses without a click.

CDP's trusted pointer route (the `browser_click` and `browser_pointer`
default) stays in the background on macOS Chrome: it delivers trusted events
to the bound tab, even an inactive one, without activating or raising the
browser window. Use `input_route:"dom_event"` only when synthetic events are
acceptable; controls that check `event.isTrusted` ignore it. Embedded Electron has a separately bounded route;
do not infer that route for arbitrary WKWebView or Tauri hosts.

For a declared session, typed browser click, type, and pointer mutations animate
the macOS agent-cursor overlay at the live main-page target. This is a
recording/observation aid only: the physical pointer stays put and the overlay
does not deliver input or foreground Chrome. Navigation itself has no pointer
target and therefore does not synthesize cursor motion.

Before drawing, the browser route checks the target page's live visibility
without selecting it. An inactive tab's cursor stays hidden. For concurrent
recordings, assign one session to each tab; the active tab's session color is
the only browser cursor displayed in that Chrome window.

Browser chrome, permission prompts, downloads, file pickers, Safari, Firefox,
and unbound embedded webviews remain native surfaces. Inspect them with
`get_window_state` and use the AX/PX ladder in this file.

## macOS common error patterns

| Error text                                                    | Meaning                                                                                                           | Fix                                                                                                                                                                                                                                 |
| ------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| macOS system-alert beep on `press_key` with no visible change | Target window is minimized; Return / Space / Tab commits don't establish real renderer focus on minimized windows | AX-click a clickable equivalent (Go button, Submit button, checkbox) instead of pressing the key; see "Act once" in WORKFLOW.md                                                             |
| `permissions_pending: macOS Accessibility or Screen Recording permission is still pending` | The daemon's permission gate has not confirmed the Accessibility and Screen Recording grants; no action started | Stop and ask the user to run `pincer permissions grant`; if the gate already timed out, the daemon must be restarted |
| `AX action failed: ... returned -25200` (or -25205, -25206)   | The app may have acted anyway: some AppKit controls return these after a press they performed                     | Re-read with `get_window_state` before retrying; a second press on a checkbox toggles it back. A radio button or checkbox whose AXValue settles on the pressed state is reported as performed, naming the error                     |
| `set_value refused (file_name_needs_rename)`                  | A file's name in Finder's Get Info window (AXIdentifier `Name`), or a file's name cell in a list outside Finder (or in Finder when the cell's file URL gives no path): an AXValue write changes only the field. Also returned, with a `cause` such as `automation_denied`, `name_taken` or `rename_unconfirmed`, when a Finder rename through its scripting interface did not complete or was not confirmed          | Follow the route the refusal names. For Get Info: `set_value` the full new name on the file's name cell in a Finder window that lists it (renamed through Finder in the background and read back from disk). For a Finder rename that did not complete or was not confirmed, read `cause` and `reason`, then re-read the folder before retrying |
| `Background input refused (no_focused_text_input)`           | Untargeted background `type_text` while the window's focused element is not a text input; keys would drive the view (Finder type-to-select) | pass the field's `element_token`, or `x,y` to pixel-focus it first; to rename a Finder file, `set_value` its name cell |

## Example end-to-end task (macOS)

**User:** "Open the Downloads folder in Finder."

1. `launch_app({bundle_id: "com.apple.finder", urls: ["~/Downloads"]})`
   → `{pid: 844, windows: [{window_id: 6123, title: "Downloads", ...}]}`.
   Finder normally runs already, so this returns its pid; Finder opens a
   window rooted at `~/Downloads` (asked through
   `selectFile:inFileViewerRootedAtPath:`). Finder may activate briefly
   while it does, and `launch_app` then re-activates the app that was in
   front. The `windows` array lets you skip a `list_windows` hop.
2. `get_window_state({pid: 844, window_id: 6123})` → verify an
   `AXWindow` whose title contains "Downloads" is present with a
   populated AX subtree (sidebar, list view, files).
3. Done.

If the user instead asks to navigate _within_ an already-open Finder
window, use the menu-bar flow from "Navigating native menu bars"
above (`invoke_menu` with a path such as `["Go", "Downloads"]`).
