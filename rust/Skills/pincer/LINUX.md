# Pincer: Linux

Start with `health_report` (or `pincer doctor`) in the graphical user's session. X11,
XWayland, and native Wayland expose different capture and input facilities;
successful discovery does not prove either input delivery or window capture.
Use [WORKFLOW.md](WORKFLOW.md) for exact targets and verification and
[RUNTIME.md](RUNTIME.md) for transport and permission ownership.

On X11, `set_window_frame({pid, window_id, x, y, width, height})` sends an
EWMH window-manager request and confirms it against `list_windows` geometry.
Wayland has no portable protocol for setting another application's top-level
geometry, so this tool refuses there unless a future compositor-owned adapter
can provide exact targeting and readback.

AT-SPI is talked to natively over D-Bus (the `atspi`/zbus crate): no
`pyatspi` or GObject-introspection typelibs are required at runtime.

## Delivery

Background window input must not activate or raise the target. AT-SPI actions
can reach semantic controls without raw pointer delivery; X11 pixel dispatch
can use AT-SPI hit-testing or a virtual-pointer route. Do not assume all input
uses XSendEvent or that every toolkit accepts it. Inspect the result's public
route and independently verify the application.

These targets cannot take background input and return `background_unavailable`
(the refusal's detail says why): Chromium and Electron windows and WebKitGTK
pointer input when the session has no focus-free virtual pointer (it needs Xorg
with a writable `/dev/uinput` and is off on KDE Plasma X11, so KDE Plasma X11,
XWayland and Xvfb have none),
WebKitGTK keys always (outside the nested `cua-compositor`), and toolkits
reachable only through the focused widget. On native Wayland, raw
input reaches only the focused window. The default build, and so the
installed binary, is compiled without the `portal-input` feature, so on KDE
Plasma and GNOME it has no raw input route at all: background window-targeted
calls refuse with `background_unavailable`; foreground pointer calls refuse
with `foreground_unavailable` or fail with "no input backend" before focusing
anything; foreground keys and key-event `type_text` refuse with
`foreground_unavailable` on KDE Plasma, and on GNOME activate the window, fail
with a wtype error and give the focus back. Desktop-scope pointer calls fail with "no input backend". AT-SPI actions
(element tokens, `set_value`) still work there.

`delivery_mode:"foreground"` is a user-visible takeover. Never select it automatically.
Use explicitly authorized `delivery_mode:"foreground"` only after evidence
that the chosen background route is unavailable or ineffective. Target-specific
activation and restoration depend on the compositor adapter. If activation
cannot be proven, accept the refusal instead of sending keys to whatever is focused.

The overlay is separate from the physical pointer; cursor-bearing and
keyboard actions re-show it automatically. Distinct overlays do not isolate
desktop input. Keep one controller for a global-input workflow.

## Capture recovery

`get_window_state` requests both AT-SPI and a window screenshot by default.
A valid image is not guaranteed. If `screenshot_error.code` is
`surface_identity_unproven`, the driver cannot attest that output pixels
belong to the requested surface. Preserve that distinction from an empty or
untrusted accessibility tree. Never crop a desktop image and label it an
attested window capture.

1. Read any returned tree and `degraded_reason`; semantic interaction may still
   be possible without pixels.
2. Do not retry a window-pixel action without a valid window image. Changing
   configuration, inventing bounds, or repeatedly increasing timeouts cannot
   establish surface identity.
3. If the task permits full-display capture and visible desktop control,
   explain the broader scope and obtain authorization if not already given.
   Use `get_desktop_state`, then
   `target:{"kind":"desktop","display_id":"primary"}` on input, and verify
   through another desktop snapshot. See [the desktop loop](WORKFLOW.md#desktop-loop).
4. If desktop scope is not admitted, report the limitation and stop that route.

A capture request may be waiting for an OS/portal permission dialog. Inspect
window discovery for a pending prompt, or ask the user to check the desktop.
Let the user approve or deny it. Do not repeatedly start captures, automate
approval, or change security settings as a workaround. After approval, take a
fresh capture and verify its dimensions/content before continuing. A timeout
alone does not prove which permission or backend failed.

## X11 observation and input details

**What is open over the window.** `get_window_state` lists the dialogs open
over the window (`dialogs: [{window_id, title, transient_for, modal, bounds}]`):
transient windows above it in `_NET_CLIENT_LIST_STACKING` whose
`WM_TRANSIENT_FOR` chain reaches it, so a window opened from a modal dialog is
never told that dialog is over it. Mapped override-redirect popups are listed
as `popups: [...]`. A `follow_up` sentence names the call that targets each one
(`get_window_state(pid, window_id=<that id>)`), and only the dialog that
pid-only keys go to is said to receive them. When one overlaps the window
the screenshot is taken from the screen (`screenshot_composited:true`) so the
menu or dialog is visible; the window's own drawable never shows them. The
payload states its frame (`coordinate_frame:"window"`, plus `frame_note` with `verbose:true`): `x`/`y`
of the pointer tools are pixels of this screenshot. Closed menus are listed
with a `description` ("closed menu with N items…") and are not walked;
click the menu (a real press) and read the popup by its window_id.
`press_key` / `hotkey` that map a new top-level say so in the result text ("the
key opened window ...") with `window_change` evidence. A dialog another process opened for the window
(xdg-desktop-portal-kde's file dialog for a Qt "Browse...") is listed with
`owning_pid`, and its follow-up names that pid: the window lives in the owner's
accessibility tree. `get_window_state` given the app's pid and such a window
reads it as its owner and says so (`requested_pid`). A click that opens a
window names it with its window_id, pid and title, including a dialog of
another process (transient for the app's window) or a new window that took the
focus during the click; a window that existed before is never called opened. Action results carry their first text block as
`summary` inside `structuredContent`, for clients that only show that; later
blocks (a focus change the focus guard saw, the focused grid cell, a
`type_text` read-back mismatch) are only in the text content.

**Screenshot scale.** The window screenshot is delivered at or below 1.15
megapixels (long edge ≤ `max_image_dimension`, 1568 by default), because
models and clients with smaller image limits downsize larger images before
the model reads them, which would make its pixel coordinates uniformly
short. Pointer `x`/`y` and each element's
`screenshot_frame` are pixels of the delivered image (the element's `frame`
stays in screen coordinates, as on every platform); `frame_scale` < 1 and
`screenshot_original_width` report the downsizing, and the driver scales your
pixels back to the window.
An explicit per-call `max_image_dimension` (0 = native) replaces this cap,
for a model and client that accept larger images.

**Budget the pixels before you aim.** The cap is a pixel budget, so on a
high-resolution window the delivered image is a small fraction of native and
fine controls stop being readable. Measured on a 3840x2342 window: `frame_scale`
0.357, so a 24px toolbar icon arrives at ~8.6px and a 1px border at ~0.36px:
sub-pixel for any reader, sighted or not. Check `frame_scale` in the
`get_window_state` payload and, when a target is smaller than roughly 30px, frame
it with `zoom` before choosing a coordinate. Zooming a 196x728 window-px region
returned a 235x873 image: the region plus up to 20% padding on each side
(clamped at the window's edge) at native size, since `zoom` crops native pixels and only scales
down, to at most 500 px wide. That restores a 24px icon to its native 24px. `zoom` takes screenshot pixels and the follow-up action needs
`from_zoom: true`. It also requires a screenshot-owning snapshot from the same
session first, and refuses with `screenshot_context_missing` otherwise, so
`get_window_state` with a screenshot must precede the first `zoom`.

**When the active model takes no images.** Some clients drop image content
entirely, so `get_window_state` and `zoom` return an image the reader never sees.
The loop still closes for most questions, and none of this needs a vision model:
`verify_state` proves state and returns a real `satisfied` / `unsatisfied` /
`unknown` verdict; `list_windows` shows which window is in front (highest
`z_index`); and, where the client reads files, scanning a saved capture for
color transitions proves coarse layout.
What none of them prove is that a specific small control was activated. For that
use an app that exposes a usable accessibility tree.

**Windows without `_NET_WM_PID`.** Tk, many Java/AWT builds, Wine, and legacy
Xlib/Xt clients do not publish `_NET_WM_PID`. On X11, `list_windows` then asks
the X server's X-Resource extension (XRes 1.2 `LocalClientPID`) which local
process created the window, so these windows still carry a `pid` and accept
`get_window_state` / `click` by `pid` + `window_id`. The driver never guesses:
`pid` stays `null` when XRes is missing or older than 1.2, when the client
is remote (TCP, or SSH-forwarded with a `WM_CLIENT_MACHINE` naming another
host), or when the X server cannot report the driver's own PID correctly
(remote `DISPLAY`, container PID namespace). A `pid: null` window can only be
reached through desktop scope. An SSH-forwarded client that publishes
neither `_NET_WM_PID` nor `WM_CLIENT_MACHINE` is attributed to the local
`ssh` process, because that is the socket peer the server sees.

**Keys while the app's own popup is open.** A Qt combo list / completer or a
GTK/VCL menu holds a keyboard grab that makes the X server drop keys from the
virtual keyboard. `press_key` / `hotkey` / `type_text` / `set_value` then go
through the core keyboard (the `press_key`, `hotkey` and `type_text` result
text says `path=xtest_core_grab`, names the popup and states whether the core
focus and active window were verified unchanged), or, when another application holds the core focus, are refused
with `code: "popup_keyboard_grab"` and a hint: dismiss the popup (click
outside it, or click one of its rows by element_token after
`get_window_state(pid, window_id=<popup>)`) and retry. Typing an absolute path
into a Qt file dialog opens its completer after the first `/`; prefer
`set_value` on the "File name" field, which writes the path in one go.

**Background keys without a virtual keyboard.** The focus-free virtual
keyboard needs Xorg with a writable `/dev/uinput`, and it is off on KDE Plasma
X11 and XWayland. Without it `press_key` / `hotkey` send synthetic X key
events: a GTK target is refused with `background_unavailable`, and Qt acts on
them only while its window is the active one (the result says when the target
is not). `type_text` with an element_token still types in the background
through AT-SPI; other keys need `delivery_mode:"foreground"`.

**Popup walks, labels, descriptions.** `get_window_state(pid, window_id=<popup>)`
returns the popup's own rows (list / tree / menu items), never the main
window's menubar. A window read walks only that window: a dialog or a message
box no longer costs a walk of the whole application. A Qt popup has no
top-level of its own, so Pincer asks Qt (AT-SPI Collection) for the shown list
or menu that fills the popup and walks only that. In a Qt app a `query` made of
role words ("button", "combo box") is also answered by Collection: every
showing element with that role in the window, without a walk, by role only
(names are not searched, rows are numbered for that read); other queries, and
any query when nothing has the role, filter a walk. Elements carry `description` when the toolkit publishes one
(Qt keeps a button's tooltip there: `push button "" (description "Pause")`;
`label` falls back to it). A control's `label` is never its value: a spin
button or slider nobody names is `unlabelled: true` with its place in
`description` (`unlabelled spin button; 3rd of 4 spin buttons in this window`,
counted among the window's showing controls of that role in walk order). `parent_index` is the nearest indexed real ancestor.

**Clicks inside a popup.** A popup is override-redirect, so the window manager
never makes it the active window (KWin clears `_NET_ACTIVE_WINDOW` when asked
to). A foreground click on a popup (`click(pid, window_id=<popup>, x, y)`, or a
token from the popup's read) sends no activation: it checks that the popup is
mapped and on top at the point, presses it with XTest, and the result text
says the popup took the input without activation. In both modes the result
says whether the popup closed, which a click on an item does. Qt runs a menu item's
accessible action without closing its menu, so a background click that ran
one says the menu is still open; close it with `press_key` Escape.

**Combo boxes.** `set_value` on a Qt combo box picks the option as a user
does: it opens the popup (a real click in the foreground, the combo box's
accessible action in the background, so no uinput is needed), presses the row
whose text is the value (exact text first, then ignoring case and surrounding
space; the result text says which) and reads the combo box back by its name, which
Qt keeps equal to the option it shows. `effect: confirmed` only when it shows
that option. A value it does not list is refused with
`code: "option_not_found"` and the options there are (`options`, at most 20):
before anything opens when Qt lists the options while the box is closed, and
otherwise after the popup it opened is closed again. Another open popup of the app (a menu) is refused with
`code: "other_popup_open"`. A Qt row's own accessible Toggle only marks the
row in the popup's list and never changes the combo box, so it is not used.
Other toolkits keep AT-SPI Selection, and without it the click-and-activate
fallback.

**Tokens of a closed window.** When a token's object is gone, its index is
looked up again in a fresh walk of its window. A window that has closed
(destroyed, or a popup that closed) gets no such walk: the call is refused
with "window N has closed ..." (`code: "stale_element_token"`) and never reads
the index in another window.

**Alt+F4.** In background mode `hotkey` / `press_key` alt+F4 on a window
target sends the window manager `_NET_CLOSE_WINDOW` (a virtual-keyboard
Alt+F4 never reaches the WM's grab) and watches the window unmap for 2 s:
`effect: confirmed` with `window_change` evidence when it closes; when it stays
mapped, `effect: unverifiable`, and a window the app opened instead (a save or
confirm dialog) is named in the text and as `window_change` evidence. A
Chromium target without a virtual pointer, a WebKitGTK target, or a GTK target
without the virtual keyboard is refused with `background_unavailable` before
any of this. The request waits for the X server to process it before the
connection closes.

**Password fields.** A password field reads back as mask characters, one per
character (Qt counts UTF-16 units, so an emoji is two). `set_value` and
`type_text` recognize one by its role (Qt names it "text" but its numeric
AT-SPI role is password text) and compare lengths instead of text: the same
number of masks as the value (or, for `type_text`, growth by the typed length)
is a masked-length match, `effect: confirmed`; any other count is
`unverifiable` (the result text says the field is masked and was not verified),
never `suspected_noop`. The result
does not repeat the value.

**Grid presses.** After a click that lands on a table cell (LibreOffice Calc),
the result's text content gets a separate block `focus: cell D2` read from the
focus log (it is not in `summary` or the structured result), so a one-row miss
is visible before you type.

**Multi-click.** `click` takes `count: 2` (double) or `count: 3` (triple, a
line/paragraph selection in editors) as one press train with real double-click
cadence in both delivery modes; there is no `triple_click` tool.

**Typing throughput.** Key-event typing waits 10 ms per character with XTest
in the foreground and 10 ms per key press or release with the virtual keyboard
in the background, so background typing runs at most 50 plain or 25 shifted
characters per second and a 1,300-character script takes 26 s or more there:
scale a client-side `type_text` deadline with the text length instead of using
a flat one (allow at least 0.05 s per character). A terminal can still be echoing when the call returns; read the
result again before retyping text that looks truncated.

**Pointer paths.** `move_along_path` glides the real pointer, by the same
route as `move_cursor` with `scope:"desktop"`, along `segments` (a
`start` plus line, quad, cubic and arc pieces), `points` (a polyline;
`smooth:true` makes it a Catmull-Rom curve), or `parametric` x(t), y(t) for
circles and spirals. `button` holds a button for the whole path (drawing in a
paint program, a curved drag); without it the glide only hovers, and
`click_at_end` can click at the last point. Samples sit at most `spacing_px`
(default 4) apart along the path, at most 4000 per call, timed by
`duration_ms` and `easing`; a path that leaves the screen is refused before
any input. `scope:"desktop"` takes `get_desktop_state` pixels; window scope
takes `pid` + `window_id` and that window's screenshot pixels, and brings the
window to front first. The reply is one sentence with the segments, samples,
length, measured duration, start and end. On native Wayland the glide goes
through the wlroots virtual pointer, or libei on GNOME and KDE in builds with
the `portal-input` feature, and takes only `scope:"desktop"` without
`pid`/`window_id`; `button` and `click_at_end` work there too.

**Change over time and partial captures.** `capture_series` takes timed
screenshots of the desktop or one window in one call (`count` frames
`interval_ms` apart, or `offsets_ms`), and `return_frames:"changed"` keeps
only the frames that differ. Use it to prove playback, an animation, or a
slow state change instead of polling with repeated reads. `get_desktop_state`
takes a `region` in the pixels of the last desktop image it returned
(`native_pixels:true` for full-size desktop pixels) for a closer look at part
of the screen; its `capture_id` maps the cropped pixels back for the next
desktop action.

**Showing the user something.** `annotate_screen` draws over one window for the
user to look at: `circle` and `box` surround their target,
`arrow` points at it, and `line`, `freehand` and `text` go where you put them.
Any shape but `text` takes a `text` label too. Place shapes by
`element_token` where you can; `x`, `y`, `width`, `height` and `points` are
pixels of the window's latest `get_window_state` screenshot. `color` and
`size` (brush width in pixels of the full-size window) apply to the whole call or
to one shape.
Clicks go through the drawing, it moves with the window, and the parts other
windows cover stay hidden. It ends when the user focuses a window that is
neither the drawn-on one nor the one that had the focus when it was drawn,
when the window closes or is resized, when the session ends, or when you call
the tool again (`add:true` keeps the earlier drawing, `shapes:[]` removes it).
It does not follow content that scrolls, so draw again after scrolling. The
result is a capture of the window with the drawing painted on it;
your `get_window_state`, `zoom` and `get_desktop_state` leave the drawing out,
but a desktop capture by another Pincer process shows it, except on GNOME.
It works on:

- X11.
- KDE Plasma 6 on Wayland without `PINCER_ENABLE_WAYLAND`, over X11 (XWayland)
  windows. Native windows in front of the drawing cover it like any other.
- Sway with `PINCER_ENABLE_WAYLAND=1`, over a window that is on a visible
  workspace.
- GNOME with `PINCER_ENABLE_WAYLAND=1` and the Shell helper, version 12 or newer.
  Overview thumbnails and the user's own screen sharing show the drawing too.

**Cross-application drops.** A background click or drag by the virtual pointer
(`mpx_pointer`) whose point lies over another application's window (a drag
dropped onto VLC) reports that window's title change and the windows its pid
opened in the result text. Such a change confirms the action and is its
`window_change` evidence, unless a popup that appeared or a window change of
the target came first: a result keeps one evidence item per kind. The focus
guard alone only watches the target pid.

## Launching apps

`launch_app` keeps the launched process's stdout and stderr in an anonymous
file (O_TMPFILE under `~/.cache/pincer`, emptied past 1 MiB while the driver
runs, freed when the app exits) and records how it exits. A window of the
launcher, of a process it started (an AppImage's app, a forking wrapper, a CLI
that starts its app detached and exits), or a new window matching the launch
is the launch's window. A process that ends without one is reported as it
ended: `code: "launch_exited"`, "exited with code N after X" or the signal,
and the last lines it printed, one second after the exit. It counts as a
hand-off (`code: "launch_handoff_timeout"`, after up to 8 s of waiting for a
window) only after a clean exit with evidence: a program whose job is to pass
a launch on (xdg-open, gio, gtk-launch, gapplication, kioclient, kde-open,
kstart, exo-open, dex, dbus-send, gdbus, busctl), a window of the app that
another process already owns (the running instance of a single-instance app,
named with its pid; its window class must be the program's or the desktop
entry's own name, so a desktop shell or another app never counts), or a
process the launcher started that is still running (named with its pid).

**AppImages without FUSE.** When the driver runs in a user namespace that does
not map root (the `unshare -rn ... --map-user=1000` no-network wrapper), the
setuid-root `fusermount` shows up owned by the overflow uid (65534) and a
type-2 AppImage can't mount itself (exit 127, "No suitable fusermount binary
found on the $PATH"). `launch_app` checks for that the way the AppImage
runtime does (a `fusermount` or `fusermountN` on `PATH` owned by root with the
setuid bit, `/dev/fuse`, no_new_privs; `FUSERMOUNT_PROG` overrides) and starts
an ELF with the "AI\x02" magic with `--appimage-extract-and-run` instead. The
image unpacks on every start, which takes time and disk: into a folder of its
own under `~/.cache/pincer/appimage-run/` (on disk, not a tmpfs /tmp), which is
also the app's `TMPDIR`. The runtime in one tested AppImage (type2-runtime
fedfad5) never deletes its 547 MB copy, so the driver does: once the launched
process has exited and nothing runs from the folder any more, the reaper
removes it, and folders a crash or an earlier driver left behind are swept at
startup and before the next AppImage launch. Each launch has its own folder
because the runtime names its copy after the file's md5, so launches sharing a
`TMPDIR` would share one copy. A command that sets `TMPDIR` itself
(`env TMPDIR=... app.AppImage`) keeps it, and that copy is not cleaned up. The
result says which (`appimage: {mode: "extract_and_run", reason, run_dir,
removed_after_exit}`). Starting the AppImage from a normal shell and driving it
by pid avoids the unpacking.

## Native application menus

Use `invoke_menu({pid, window_id, path:[...]})` for a known GTK/Qt application
menu command. On X11 it runs in the background by default and activates
nothing; `delivery_mode: "foreground"` activates the target for the menu walk,
then activates the window that had focus before. Native Wayland has no
background route: on Sway and GNOME every call focuses the exact target for
the walk, then gives focus back to the window that had it (GNOME refuses when
no window has focus, since there is none to give back). KWin and compositors
with no trusted adapter refuse with `foreground_unavailable` before focusing
anything, saying why; there, click each menu level by `element_token` instead,
which runs the item's accessibility action without focusing the window. On
Hyprland it works only while the target already has focus. It resolves each
labelled AT-SPI menu descendant again after the prior menu expands, and
refuses missing, duplicate, disabled, or non-actionable segments
(`menu_path_unavailable`). Other refusals name their cause: a window that is
closed or not the pid's (`window_not_found`, `owner_pid_mismatch`), an app
missing from the AT-SPI bus (`accessibility_unavailable`), an AT-SPI timeout
(`ax_timeout`), or an item whose action failed (`menu_action_failed`). It works
through AT-SPI and never falls back to coordinates. Verify the command's
semantic effect from fresh state; the native `do_action` acknowledgement alone
is not task completion. Qt runs the final item without closing the menus on
the way (they would keep a keyboard grab), so `invoke_menu` then closes the
menu it opened with the menu-bar entry's own `Show Menu` action, in the
background; GTK closes its menus itself. A menu that stays open is named in
the result with how to close it (`press_key` Escape on the window).

## AT-SPI needs the session bus (headless / containers / `runuser`)

AT-SPI (the accessibility tree behind `get_window_state`, `element_token`
clicks, and focus-free `type_text`) lives **entirely on the desktop
session's D-Bus**. pincer reaches it via `DBUS_SESSION_BUS_ADDRESS`. When
the daemon is started _inside_ a normal desktop login that variable is already
exported and everything works. When it is started **outside** the session
(a container entrypoint, a headless box, `runuser`/`su` into the desktop user,
a systemd _system_ unit, or a VNC session running its own ad-hoc bus), the
variable is unset, the AT-SPI registry walk comes back empty, and
`get_window_state` reports **every** window as having no elements.

pincer discovers the session bus at startup, as it does `XAUTHORITY`:
if `DBUS_SESSION_BUS_ADDRESS` is unset it adopts `/run/user/<uid>/bus`, or
reads the address out of a running desktop-session process's
`/proc/<pid>/environ` (`xfce4-session`, `gnome-session`, …), which covers the
common headless cases. Two things must still be true:

1. **An accessibility bus must be running** in that session, and
   **`toolkit-accessibility` must be on**: pincer switches accessibility on
   at startup to flip it (`IsEnabled` on GNOME and COSMIC, `IsEnabled` plus
   `ScreenReaderEnabled` on other desktops, nothing on Cinnamon;
   `PINCER_A11Y_ADVERTISE_MODE` overrides) and later puts the stored setting
   back, but a session with no a11y bus at all
   (`/usr/libexec/at-spi-bus-launcher`) can't expose a tree. `health_report`
   (or `pincer doctor`) checks that `org.a11y.Bus` has an owner on the session
   bus and that the AT-SPI registry answers, with a hint for each failure; it
   does not check whether `toolkit-accessibility` is on.
2. The daemon must run **as the desktop user** (so it can read that user's
   session-process environ and the `/run/user/<uid>/bus` socket). Running the
   daemon as root against a user session is the Linux analogue of the Windows
   "Session 0" isolation problem.

`get_window_state` returns one compact markdown tree capped at 250 actionable
nodes by default (`full_output:true` returns both forms with a 5 000-node
limit), and `since:<snapshot_id>` returns only added/changed/removed rows. The
focused element is not reported on Linux, so an unchanged read says only
`no change since …`.

An empty AT-SPI walk sets `degraded: true` and a `degraded_reason`, so a
caller can tell "this window genuinely has no controls" apart from "the a11y
bridge isn't up / the daemon isn't on the session bus".

## The validated modality matrix (X11 / XFCE)

Each input rung and its stable public route:

| Modality                        | `delivery_mode`           | `route`                                                              | Postcondition proof                                      |
| ------------------------------- | ------------------------- | -------------------------------------------------------------------- | -------------------------------------------------------- |
| Element click (`element_token`) | `background`              | `accessibility`; `global_input` when a virtual pointer clicks a focus-taking control or an on-screen menu entry; `synthetic_events` (XSendEvent) for a modified click; a pixel click at the element (`global_input`, or `synthetic_events` without a virtual pointer) when its AT-SPI action is missing or fails | Use `verify_state`; invocation alone is not confirmation |
| **element px action (x,y)**     | `background`              | `accessibility` when AT-SPI-at-point lands, otherwise `global_input`, or `synthetic_events` without a virtual pointer; `synthetic_events` (XSendEvent) for a modified click | Use `verify_state` or multimodal reading                 |
| Pixel (px) click, escalated     | `foreground`              | `global_input`                                                       | Use `verify_state` or multimodal reading                 |
| `type_text` into editable       | `background`              | `accessibility`                                                      | `confirmed` only with `value_readback` evidence          |
| `type_text`, non-editable focus | `background`/`foreground` | `synthetic_events` or `global_input`                                 | Use `verify_state` or multimodal reading                 |

**A background element px action does land on X11**: for an AX-exposing app it
takes the focus-free AT-SPI `do_action`-at-point path (`x11_atspi`), exactly
like the macOS/Windows background pixel click. It falls to the MPX
virtual-pointer path (`mpx_pointer`) for non-AX surfaces, for right, middle
and double clicks, and for a focus-taking control (an entry, spin button,
slider or table cell) under the point, **and that path
needs a real Xorg + `/dev/uinput`**: under Xvnc / minimal containers without
uinput, escalate to `delivery_mode:"foreground"`. A click with `modifier` skips
both: it goes out as a synthetic XSendEvent press that carries the modifier
state (`x11_xsendevent`). GTK 3/4 and LibreOffice drop synthetic presses, so
there a modified background click is refused (`background_unavailable`) before
anything is sent, with or without a virtual pointer; use
`delivery_mode:"foreground"`. The AT-SPI path only fires
a control under the point: when the hit test finds nothing deeper than the
application's own frame or window (Chromium page content before its AT-SPI
tree is populated), no action is fired. Chromium/Electron targets without a
real focus-free pointer return `background_unavailable` before the capture is
consumed, so retry the same capture-bound click with
`delivery_mode:"foreground"` when foreground input is authorized. (`type_text` in the
`background` rung is focus-dependent for non-editable widgets; that's the one
genuine background limitation, and `foreground` is the documented escalation.)

## Wayland

Set `PINCER_ENABLE_WAYLAND=1` to enable native Wayland support. The
driver selects a backend from compositor capabilities:

- Sway and other wlroots compositors use foreign-toplevel discovery,
  wlr-screencopy, virtual pointer, and virtual keyboard protocols.
- On Sway, screenshots, element frames and pointer coordinates are all in
  logical pixels, so a scaled output's pictures are smaller than its panel. A
  window screenshot joins the parts on different outputs and is black where the
  window is on none. `get_desktop_state` shows one output, the first that Sway
  advertises.
- A held button (`mouse_button_down`, `mouse_drag`, `mouse_button_up`) needs
  `delivery_mode:"foreground"`, the wlroots virtual pointer and Sway IPC, so
  on native Wayland it works on Sway only; a background press refuses with
  `background_unavailable` on every compositor, Sway included. The target
  keeps focus from the press until the release, so a
  drag-and-drop out of it can start; then the window that had focus before
  gets it back, unless focus moved during the hold. GNOME and KDE Plasma
  refuse a foreground held button with `foreground_unavailable` in every build, before
  focusing anything; `drag` does a press, move and release in one call.
- Hyprland has separate discovery and capture adapters. Its optional plugin
  defaults to discovery-only; the opt-in input v3 source candidate has the
  qualification and validation limits below. Do not inherit Sway coverage.
- GNOME/Mutter uses the bundled WinRects Shell helper for target geometry and
  activation. Window screenshots are in logical pixels there as well; a
  desktop screenshot keeps the panel's own. Foreground raw input goes through
  the portal and libei only in a build with the `portal-input` feature; the
  default build lacks it, so raw input there refuses or fails: pointer calls with "no input backend",
  and foreground keys and key-event `type_text` with a wtype error after the
  helper activates the window (it then gives the focus back). A window-targeted
  click, scroll or drag in the default build refuses before the helper
  activates the window, so focus never moves.
- KDE/KWin uses AT-SPI for discovery and actions. KWin target activation is
  always off: KWin offers no foreign-toplevel activation, and the optional
  KWin helper identifies windows but refuses every input call. So
  window-targeted raw input never reaches a KWin window, in any build: a
  foreground call refuses with `foreground_unavailable`, and so does
  `bring_to_front` (a background call gets `background_unavailable`). In
  the default build, desktop-scope pointer input fails with "no input
  backend" (KWin has no wlroots virtual pointer) and desktop-scope keys fail
  as well (KWin 6.7 offers no virtual keyboard protocol). Without the
  helper, window screenshots refuse with `surface_identity_unproven`.
- Upstream's optional `cua-compositor` is a separate nested session enabled
  explicitly for controlled automation. GNOME and KDE never switch into it.

Without `PINCER_ENABLE_WAYLAND=1`, Pincer runs in XWayland mode on a Wayland
session: it sees and drives X11 (XWayland) clients only. `list_windows` omits
native Wayland windows and ends with a line that says so; `launch_app` of a
native Wayland app returns its pid with no windows and `active` null, and a
pid-only action on it is refused with that reason. To reach an app in this
mode, start it as an X11 client (Qt: `QT_QPA_PLATFORM=xcb`). Xwayland runs
rootless there, so `get_desktop_state` has no pixels to capture: desktop-scope
points come from `list_windows` bounds plus window-local offsets, and
`get_cursor_position` reads the Xwayland pointer, which follows the real
pointer only over X11 windows.

Sway recording works through the wlroots recorder path and is exercised by the
canonical harness runner. GNOME recording does not use the portal: it encodes
frames from the WinRects Shell helper with FFmpeg. Capture and recording availability therefore depend on the compositor,
installed helpers, and portal grant.

Standard Wayland has no general client protocol for raw input to an arbitrary
occluded surface. Background AX actions by element token can still deliver
through AT-SPI; a background PX click refuses with `background_unavailable`
before the frame is read. Other focus-bound background pointer and keyboard shapes return an
exact `background_unavailable` result. They do not report success after a
silent drop.

Outside an explicitly enabled, qualified compositor-owned background route,
raw Wayland input requires explicitly authorized `delivery_mode:"foreground"`.
The driver activates the selected target through a verified compositor adapter
before dispatch. If
the compositor has no target-addressable activation or input backend, the call
refuses before sending input. Reconstructing coordinates alone does not make
raw background PX possible on a standard compositor.

### Hyprland input v3 source candidate

The input v3 candidate is experimental and opt-in. The default plugin build is
discovery-only, and the driver does not install or enable the plugin. Building
and loading it require the exact Hyprland ABI and compiler toolchain, with
`PINCER_HYPRLAND_INPUT=ON` (not the separate `PINCER_HYPRLAND_TEST_INPUT`
experiment).

Driver admits each action through its normal shared permission, resource, and
lifecycle policy. There is no additional Omarchy approval panel or external
signer. The plugin accepts the trusted desktop account over same-user local
sockets; this does not sandbox native code running as that user. Application
qualification is a compatibility check, not authorization.

The initial native qualification scope is Calc from `libreoffice-fresh 26.2.5-3`
and Inkscape `1.4.4-6`, subject to per-operation native evidence. Before each
action, Driver matches `/proc/<pid>/exe` to the canonical executable path
(`/usr/lib/libreoffice/program/soffice.bin` or `/usr/bin/inkscape`), checks the
exact package name and version in the local pacman database and its executable
file listing, and rechecks process identity. Unknown or unavailable package
identity refuses. Package eligibility does not certify every LibreOffice
application or operation.

The plugin separately binds the exact live native surface and checks geometry,
desktop availability, and primary-client and other-lane conflicts. Each
background lane publishes a private canonical `evdev`/`pc105`/`us` keymap, so
user options such as Caps Lock remapped to Ctrl or Super do not alter agent key
semantics. A physical keymap transition cancels existing authority; use a fresh
action afterward. Multiple agent layout groups, Unicode, IME input, arbitrary
held-key streams, and modified pointer gestures remain outside this scope.
Chromium, Electron, and XWayland raw background input are outside this scope.
AT-SPI routes retain their separate behavior.

Two compositor seats, `Pincer-Agent` and `Pincer-Agent-2`, persist across configuration
disable/re-enable. Each connection claims one lane, and each admitted action
requires a fresh target binding. Plugin replacement requires a desktop restart;
do not treat historical experiment reload workarounds as a supported lifecycle.
Refusals never authorize a hidden foreground fallback, display wake, or session
unlock. A dispatch acknowledgement is `effect:"unverifiable"`; verify the
application effect from fresh state. Do not replay canceled, partial, or unknown
actions.

The candidate also adds an explicitly requested foreground route, advertised
by the plugin as `foreground_target:true`. It binds the exact native top-level
surface on the compositor thread and intentionally changes primary focus and,
for pointer actions, cursor position. It does not restore the previous focus or
cursor. This route has no Calc/Inkscape background package gate. The canonical
native harness covers defined GTK3, Electron, and Tauri foreground cases. It refuses
held physical input, grabs, constraints, drag-and-drop, ambiguous primary seat
bindings, and non-neutral keyboard modifiers. Background refusal never selects
this route automatically. Driver expands bounded ASCII text under the exact
US keymap; Unicode and IME remain outside its raw-input scope. Foreground
pointer-only actions are layout-independent. Foreground keyboard actions leave
the user's Num Lock and Caps Lock untouched. They work with Num Lock on and with
keymap options that leave every typing and modifier key unchanged, such as
`compose:caps`. They refuse before any input under Caps Lock
(`foreground_keyboard_caps_lock`), for a keypad key that Num Lock changes
(`foreground_keyboard_numlock_keypad`), and for a different layout or remapped
key (`foreground_unsupported_layout`). Ask the user to turn Caps Lock off, or
use the equivalent non-keypad key, instead of retrying the same call.

## Quick triage

If a tool call surprises you on Linux:

1. `health_report` (or `pincer doctor`): reports the display server (X11 /
   Wayland), the X11 connection, and **whether `org.a11y.Bus` has an owner on
   the session bus and the AT-SPI registry answers** (not just "is there a
   bus"), with a hint for each failure.
2. Check `XDG_SESSION_TYPE`: X11 still has toolkit-specific delivery limits; `wayland`
   needs `PINCER_ENABLE_WAYLAND=1` for the native backend,
   else XWayland, which lists and drives X11 clients only.
3. **Empty AT-SPI tree** (`get_window_state` returns `degraded:true`): in
   order of likelihood: (a) the daemon isn't on the desktop session bus
   (headless / container / `runuser` / root-against-user-session; see
   _AT-SPI needs the session bus_ above; `health_report` will say
   `DBUS_SESSION_BUS_ADDRESS is unset`); (b) the a11y bridge is off (on
   GNOME-family desktops
   `gsettings set org.gnome.desktop.interface toolkit-accessibility true`;
   on KDE nothing needs switching on, but a Chromium or Electron app needs
   `--force-renderer-accessibility`: restart it with `launch_app`, which
   adds it; the `degraded_reason` gives the advice for the current desktop);
   (c) GTK4 / Qt6 / Chromium populate lazily: re-snapshot after an
   interaction or an AX-enable settle.

## Forbidden vectors

Same idea as macOS / Windows: don't shell out to anything that
foregrounds a target:

- `wmctrl -a <window>` / `wmctrl -R <window>`: activates / raises.
- `xdotool windowactivate <wid>`: activates.
- `xdotool key --window <wid> alt+Tab`: focus churn.

Prefer pincer tools with an explicit `window_id`. When in doubt,
ask the user.

## What to expect

| Environment             | Proven baseline                                                                                                                | Main limits                                                                                                                                                                                                    |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| X11/Openbox             | AT-SPI trees and actions, foreground pointer and keyboard input, window and desktop capture, and video                         | Raw background delivery remains toolkit-specific; unsupported shapes refuse                                                                                                                                    |
| Sway/wlroots            | AT-SPI, native discovery, full-display and cropped-window screencopy, foreground input, semantic background actions, and video | Raw background pointer and keyboard input remains focus-bound                                                                                                                                                  |
| Hyprland/Omarchy        | Experimental source candidate with separate discovery-foundation and bounded two-seat app evidence                             | Default plugin is discovery-only; raw background v3 qualification is limited to the exact native Calc/Inkscape packages and a private agent US keymap; user Caps-to-Ctrl/Super remaps do not alter agent semantics; complete native harness and release acceptance are separate gates |
| GNOME/Mutter            | AT-SPI, WinRects geometry and activation, capture, and portal/libei foreground input in `portal-input` builds                  | The default build has no `portal-input` and so no raw input; requires the helper and portal grant; video comes from the helper's frames through FFmpeg, not the portal                                                                            |
| KDE/KWin                | AT-SPI discovery and actions                                                                                                   | KWin activation is always off, so window-targeted raw input never reaches a window in any build; the default build has no raw input route at all                                                               |
| Nested `cua-compositor` | Versioned direct per-surface input, native GTK 31/31, capture/scope 5/5, and partial Electron coverage                         | The complete shared matrix remains experimental; do not infer standard-Wayland support                                                                                                                         |

See [WORKFLOW.md](WORKFLOW.md) for exact targeting and verification and `RECORDING.md` for session
recording.
