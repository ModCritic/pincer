//! Client for the bundled **pincer WinRects** GNOME Shell extension
//! (`org.pincer.WinRects`, see `wayland-helper/winrects@pincer/`).
//!
//! On GNOME Mutter (and other non-wlroots compositors) a normal client cannot
//! query a window's on-screen origin (`org.gnome.Shell.Introspect.GetWindows`
//! is privacy-denied; Wayland exposes no global coordinates) nor position an
//! overlay surface at a screen coordinate (no `zwlr_layer_shell_v1`). Both are
//! solvable only from *inside* the compositor — which is what the extension is
//! for. It runs in the shell's privileged context and exposes:
//!
//! - `GetRects() -> json` — every window's `meta_window.get_frame_rect()` (screen
//!   geometry), so `screen_xy = window_origin + AT-SPI CoordType::Window xy`
//!   (the GNOME analogue of the X11 `_GTK_FRAME_EXTENTS` reconstruction).
//! - `MoveCursor(x,y)` / `ClickPulse(x,y)` / `HideCursor()` — draw the agent
//!   cursor as a Clutter actor on the compositor stage.
//! - `SetCursorState(...)` / `SetCursorColor(...)` — keep the compositor cursor
//!   aligned with the shared semantic theme and active session identity.
//! - `CaptureWindow(id,pid)` (API 9) / `CaptureWindowPreview(id,pid,max)`
//!   (API 10) — snapshot one window's own actor, so a covering window never
//!   shows; the preview variant downscales on the GPU first.
//! - `ShowMinimalChip(keys,mac,foreground)` (API 11): the minimal badge's
//!   brief chip, a key combo as keycaps or the "foreground" pill.
//! - `ShowAnnotation(...)` / `ClearAnnotation(...)` / `HasAnnotation(...)` (API
//!   12): a session's drawing on one window ([`annotation`]).
//!
//! Everything here is **best-effort**: if the extension isn't installed/enabled
//! the calls return `None` / no-op and callers keep the prior behaviour (no
//! screen coords, no Wayland cursor). Reuses one session-bus connection on a
//! dedicated runtime; preview frames do not spawn subprocesses or poll for exit.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
pub(crate) mod annotation;
mod transport;
use std::time::Duration;

use crate::x11::WindowInfo;

const DEST: &str = "org.pincer.WinRects";
const PATH: &str = "/org/pincer/WinRects";
const IFACE: &str = "org.pincer.WinRects";
const DBUS_DEST: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";
const BROWSER_HELPER_API_VERSION: u32 = 4;
const SEMANTIC_CURSOR_API_VERSION: u32 = 8;
/// `CaptureWindow(id, pid)`: per-window actor capture.
pub const WINDOW_CAPTURE_API_VERSION: u32 = 9;
/// `CaptureWindowPreview(id, pid, max_dimension)`: GPU-downscaled capture.
pub const WINDOW_PREVIEW_API_VERSION: u32 = 10;
/// `ShowMinimalChip(keys, mac, foreground)`: the minimal badge's brief chip,
/// with key combos drawn as keycaps.
pub const MINIMAL_CHIP_API_VERSION: u32 = 11;

#[derive(Debug, Clone)]
pub(crate) struct ShellWindow {
    pub(crate) info: WindowInfo,
    pub(crate) focused: bool,
    /// Its monitor's pixels per logical pixel; 1 from a helper before API 12.
    pub(crate) scale: f64,
}

pub fn available() -> bool {
    shell_owner(false).is_some()
}

pub fn semantic_cursor_available() -> bool {
    shell_owner_with_min_version(Some(SEMANTIC_CURSOR_API_VERSION)).is_some()
}

fn gdbus_call(method: &str, args: &[String]) -> Option<String> {
    let owner = shell_owner(false)?;
    gdbus_call_to(
        &owner,
        PATH,
        &format!("{IFACE}.{method}"),
        args,
        Duration::from_millis(800),
    )
}

fn gdbus_call_with_timeout(method: &str, args: &[String], timeout: Duration) -> Option<String> {
    let owner = shell_owner(false)?;
    gdbus_call_to(&owner, PATH, &format!("{IFACE}.{method}"), args, timeout)
}

fn trusted_gdbus_call(method: &str, args: &[String]) -> Option<String> {
    let owner = shell_owner(true)?;
    gdbus_call_to(
        &owner,
        PATH,
        &format!("{IFACE}.{method}"),
        args,
        Duration::from_millis(800),
    )
}

fn gdbus_call_to(
    destination: &str,
    object_path: &str,
    method: &str,
    args: &[String],
    timeout: Duration,
) -> Option<String> {
    transport::call(destination, object_path, method, args, timeout)
}

/// Resolve the helper's immutable unique bus name and prove that it is hosted
/// by this user's system-installed GNOME Shell process. Browser-sensitive
/// callers additionally require the current helper API. Calling the unique
/// name closes the race where another process replaces the well-known name
/// after ownership is checked.
fn shell_owner(require_browser_api: bool) -> Option<String> {
    shell_owner_with_min_version(require_browser_api.then_some(BROWSER_HELPER_API_VERSION))
}

fn shell_owner_with_min_version(min_version: Option<u32>) -> Option<String> {
    let owner_raw = gdbus_call_to(
        DBUS_DEST,
        DBUS_PATH,
        &format!("{DBUS_IFACE}.GetNameOwner"),
        &[DEST.to_owned()],
        Duration::from_millis(800),
    )?;
    let owner = parse_quoted_string(&owner_raw)?;
    if !owner.starts_with(':') {
        return None;
    }

    let pid_raw = gdbus_call_to(
        DBUS_DEST,
        DBUS_PATH,
        &format!("{DBUS_IFACE}.GetConnectionUnixProcessID"),
        std::slice::from_ref(&owner),
        Duration::from_millis(800),
    )?;
    let uid_raw = gdbus_call_to(
        DBUS_DEST,
        DBUS_PATH,
        &format!("{DBUS_IFACE}.GetConnectionUnixUser"),
        std::slice::from_ref(&owner),
        Duration::from_millis(800),
    )?;
    let pid = parse_first_u32(&pid_raw)?;
    let uid = parse_first_u32(&uid_raw)?;
    if uid != current_uid() || !is_trusted_gnome_shell(pid) {
        return None;
    }

    if let Some(min_version) = min_version {
        let version_raw = gdbus_call_to(
            &owner,
            PATH,
            &format!("{IFACE}.GetVersion"),
            &[],
            Duration::from_millis(800),
        )?;
        if parse_first_u32(&version_raw)? < min_version {
            return None;
        }
    }
    Some(owner)
}

fn parse_quoted_string(raw: &str) -> Option<String> {
    let start = raw.find('\'')? + 1;
    let end = raw[start..].find('\'')? + start;
    (end > start).then(|| raw[start..end].to_owned())
}

fn parse_first_u32(raw: &str) -> Option<u32> {
    // `gdbus call` renders typed scalars as `(uint32 6079,)`. Searching the
    // whole string would incorrectly return the `32` in the type annotation.
    let payload = raw.split_once("uint32").map_or(raw, |(_, payload)| payload);
    payload
        .split(|character: char| !character.is_ascii_digit())
        .find(|part| !part.is_empty())?
        .parse()
        .ok()
}

fn current_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|meta| meta.uid())
        .unwrap_or(u32::MAX)
}

fn is_trusted_gnome_shell(pid: u32) -> bool {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok();
    if comm.as_deref().map(str::trim) != Some("gnome-shell") {
        return false;
    }
    let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let metadata = executable
        .as_ref()
        .and_then(|path| std::fs::metadata(path).ok());
    executable
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        == Some("gnome-shell")
        && metadata
            .as_ref()
            .is_some_and(|meta| meta.uid() == 0 && meta.permissions().mode() & 0o022 == 0)
}

/// The outcome of a per-window capture through the GNOME helper.
pub enum WindowCapture {
    /// No verified helper, or one older than API 9: use another route.
    Unsupported,
    /// The helper can capture windows but refused this one (minimized,
    /// closed, wrong owner, locked screen). Do not fall back to a stage crop.
    Unavailable,
    Png(Vec<u8>),
}

/// The verified helper owner and its API version.
fn attested_owner_with_version() -> Option<(String, u32)> {
    let owner = shell_owner_with_min_version(None)?;
    let raw = gdbus_call_to(
        &owner,
        PATH,
        &format!("{IFACE}.GetVersion"),
        &[],
        Duration::from_millis(800),
    )?;
    Some((owner, parse_first_u32(&raw)?))
}

/// Capture one window's compositor actor without activating it. Covered
/// windows keep their own content, so no stage crop is involved.
pub fn screenshot_window(id: u64, pid: Option<u32>) -> WindowCapture {
    let Some((owner, version)) = attested_owner_with_version() else {
        return WindowCapture::Unsupported;
    };
    if version < WINDOW_CAPTURE_API_VERSION {
        return WindowCapture::Unsupported;
    }
    let Ok(id) = u32::try_from(id) else {
        return WindowCapture::Unavailable;
    };
    gdbus_call_to(
        &owner,
        PATH,
        &format!("{IFACE}.CaptureWindow"),
        &[id.to_string(), pid.unwrap_or(0).to_string()],
        Duration::from_secs(5),
    )
    .and_then(|raw| decode_capture(&raw))
    .map_or(WindowCapture::Unavailable, WindowCapture::Png)
}

/// Preview-sized pixels of one window, downscaled in the compositor, plus the
/// window's full-size dimensions. `None` when the helper is older than API 10
/// or refuses; callers then take the full-size capture path.
pub fn screenshot_window_preview(
    id: u64,
    pid: u32,
    max_dimension: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    let id = u32::try_from(id).ok()?;
    let owner = shell_owner_with_min_version(Some(WINDOW_PREVIEW_API_VERSION))?;
    let raw = gdbus_call_to(
        &owner,
        PATH,
        &format!("{IFACE}.CaptureWindowPreview"),
        &[id.to_string(), pid.to_string(), max_dimension.to_string()],
        Duration::from_secs(5),
    )?;
    let png = strip_preview_timestamp(decode_capture(&raw)?)?;
    let (width, height) = parse_preview_dimensions(&raw)?;
    Some((png, width, height))
}

/// The `uint32 W, uint32 H` after the PNG in a `CaptureWindowPreview` reply.
fn parse_preview_dimensions(raw: &str) -> Option<(u32, u32)> {
    let tail = &raw[raw.rfind('\'')? + 1..];
    let mut values = tail.split("uint32").skip(1).map(|part| {
        part.trim_matches(|c: char| !c.is_ascii_digit())
            .parse::<u32>()
    });
    let width = values.next()?.ok()?;
    let height = values.next()?.ok()?;
    (values.next().is_none() && width > 0 && height > 0).then_some((width, height))
}

/// GNOME embeds a wall-clock `Creation Time` text chunk even when the pixels
/// are identical. Remove only that chunk, so a host can drop unchanged
/// preview frames by comparing bytes, without decoding pixels.
fn strip_preview_timestamp(mut png: Vec<u8>) -> Option<Vec<u8>> {
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let mut offset = 8usize;
    loop {
        let header = png.get(offset..offset.checked_add(8)?)?;
        let size = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let end = offset.checked_add(12)?.checked_add(size)?;
        let chunk = png.get(offset..end)?;
        if &chunk[4..8] == b"tEXt" && chunk[8..8 + size].starts_with(b"Creation Time\0") {
            png.drain(offset..end);
        } else if &chunk[4..8] == b"IEND" {
            return (size == 0 && end == png.len()).then_some(png);
        } else {
            offset = end;
        }
    }
}

/// Capture the GNOME stage through the compositor helper.
///
/// Mutter does not expose wlroots screencopy protocols, and its one-shot
/// Screenshot portal may reject an unregistered command-line process. The
/// opt-in helper already runs inside Shell for geometry and activation, so it
/// can use Shell's screenshot API without confusing a stable Wayland window id
/// for an X11 drawable.
pub fn screenshot_display() -> Option<Vec<u8>> {
    let raw = gdbus_call_with_timeout("Capture", &[], Duration::from_secs(5))?;
    decode_capture(&raw)
}

/// Capture the GNOME stage only when the helper owner and current browser API
/// have passed the same compositor-attestation checks used for mutation.
pub fn trusted_screenshot_display() -> Option<Vec<u8>> {
    let owner = shell_owner(true)?;
    let raw = gdbus_call_to(
        &owner,
        PATH,
        &format!("{IFACE}.Capture"),
        &[],
        Duration::from_secs(5),
    )?;
    decode_capture(&raw)
}

fn decode_capture(raw: &str) -> Option<Vec<u8>> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};

    let start = raw.find('\'')? + 1;
    let end = raw.rfind('\'')?;
    if end <= start {
        return None;
    }
    B64.decode(&raw[start..end]).ok()
}

/// Screen origin of the compositor frame backing `pid`.
///
/// The window capture crops the Shell stage to this same frame
/// rectangle, and GTK's AT-SPI `CoordType::Window` coordinates are relative to
/// that frame. Using Mutter's larger surface-buffer rectangle here shifts
/// elements up and left by the client-side shadow extents whenever the window
/// is floating, so pixel actions derived from the returned screenshot miss
/// their target.
pub fn window_origin_for_pid(pid: u32) -> Option<(i32, i32)> {
    let raw = gdbus_call("GetRects", &[])?;
    parse_window_origin(&raw, pid)
}

fn parse_window_origin(raw: &str, pid: u32) -> Option<(i32, i32)> {
    let arr: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    for w in &arr {
        if w.get("pid").and_then(|p| p.as_u64()) == Some(pid as u64) {
            let x = w.get("x").and_then(serde_json::Value::as_i64)? as i32;
            let y = w.get("y").and_then(serde_json::Value::as_i64)? as i32;
            return Some((x, y));
        }
    }
    None
}

/// The boxes of a native Wayland window, `[x, y, width, height]` in logical
/// screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NativeWindow {
    pub(crate) id: u64,
    /// What the user sees as the window.
    pub(crate) frame: [i32; 4],
    /// Everything the app draws: the frame and the shadow around it.
    pub(crate) buffer: [i32; 4],
}

/// The boxes of window `id` of `pid`, or of the process's first window when
/// `id` is 0. `None` for an Xwayland client, and with a helper older than API
/// 12, which does not say which windows those are.
pub(crate) fn native_window(pid: u32, id: u64) -> Option<NativeWindow> {
    parse_native_window(&gdbus_call("GetRects", &[])?, pid, id)
}

fn parse_native_window(raw: &str, pid: u32, id: u64) -> Option<NativeWindow> {
    let windows: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    let window = windows
        .iter()
        .find(|window| window["pid"] == pid && (id == 0 || window["id"].as_u64() == Some(id)))?;
    if window["x11"].as_bool() != Some(false) {
        return None;
    }
    let number = |key: &str| i32::try_from(window[key].as_i64()?).ok();
    Some(NativeWindow {
        id: window["id"].as_u64()?,
        frame: [number("x")?, number("y")?, number("w")?, number("h")?],
        buffer: [
            number("buffer_x")?,
            number("buffer_y")?,
            number("buffer_w")?,
            number("buffer_h")?,
        ],
    })
}

/// Enumerate GNOME Shell toplevels when the compositor helper is available.
///
/// AT-SPI remains the source of accessibility elements, but it is a poor
/// source of truth for desktop window discovery: one unresponsive application
/// can exhaust the bounded registry walk and hide every healthy toplevel. The
/// shell already owns the authoritative stacking list, geometry, visibility,
/// title, and PID, so use that metadata directly for `list_windows`.
pub fn list_windows(filter_pid: Option<u32>) -> Option<Vec<WindowInfo>> {
    let raw = gdbus_call("GetRects", &[])?;
    parse_windows(&raw, filter_pid)
}

/// Return one compositor-attested GNOME window only when the current helper
/// API is hosted by the verified Shell owner.
pub fn trusted_window_for_id(pid: u32, window_id: u64) -> Option<WindowInfo> {
    trusted_shell_windows(Some(pid))?
        .into_iter()
        .find(|window| window.info.xid == window_id)
        .map(|window| window.info)
}

/// Enumerate exact browser-window ids for one process through the verified
/// GNOME Shell helper. `None` means no trusted helper is available; an empty
/// vector means the trusted helper found no owned windows.
pub fn trusted_window_ids_for_pid(pid: u32) -> Option<Vec<u64>> {
    Some(
        trusted_shell_windows(Some(pid))?
            .into_iter()
            .map(|window| window.info.xid)
            .collect(),
    )
}

/// Briefly activate an exact compositor-owned window, execute one bounded
/// focus-sensitive operation, and restore the prior exact Shell focus.
pub fn with_focused_window<T>(
    pid: u32,
    window_id: u64,
    body: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let before = trusted_shell_windows(None)
        .ok_or_else(|| anyhow::anyhow!("the verified GNOME Shell helper API is unavailable"))?;
    let target = before
        .iter()
        .find(|window| window.info.pid == Some(pid) && window.info.xid == window_id)
        .ok_or_else(|| anyhow::anyhow!("no exact GNOME Shell window owns the approved target"))?;
    let previous = before
        .iter()
        .find(|window| window.focused)
        .map(|window| window.info.xid)
        .ok_or_else(|| anyhow::anyhow!("GNOME Shell did not expose a restorable focused window"))?;

    if target.focused {
        return body();
    }
    trusted_activate_window(window_id)
        .then_some(())
        .ok_or_else(|| anyhow::anyhow!("GNOME Shell did not confirm exact target activation"))?;
    let body_result = body();
    let restored = trusted_activate_window(previous);
    match (body_result, restored) {
        (Ok(value), true) => Ok(value),
        (Err(error), true) => Err(error),
        (Ok(_), false) => {
            anyhow::bail!("GNOME Shell did not restore the previously focused window")
        }
        (Err(error), false) => Err(anyhow::anyhow!(
            "{error}; GNOME Shell also failed to restore the previously focused window"
        )),
    }
}

pub(crate) fn trusted_shell_windows(filter_pid: Option<u32>) -> Option<Vec<ShellWindow>> {
    let raw = trusted_gdbus_call("GetRects", &[])?;
    parse_shell_windows(&raw, filter_pid)
}

/// Ask GNOME Shell to focus and raise one stable-sequence window.
///
/// Returns `false` when the helper is absent, the id is unknown, or Shell did
/// not confirm focus. Callers must not inject global libei input unless this
/// returns true: portal input is focus-bound and otherwise targets whichever
/// application the user happened to be using.
pub fn activate_window(window_id: u64) -> bool {
    let Ok(window_id) = u32::try_from(window_id) else {
        return false;
    };
    let accepted = gdbus_call("Activate", &[window_id.to_string()])
        .is_some_and(|output| output.trim_start().starts_with("(true,"));
    if !accepted {
        return false;
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    loop {
        if window_is_focused(window_id) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn trusted_activate_window(window_id: u64) -> bool {
    let Ok(window_id) = u32::try_from(window_id) else {
        return false;
    };
    let accepted = trusted_gdbus_call("Activate", &[window_id.to_string()])
        .is_some_and(|output| output.trim_start().starts_with("(true,"));
    if !accepted {
        return false;
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    loop {
        if trusted_shell_windows(None).is_some_and(|windows| {
            windows
                .into_iter()
                .any(|window| window.info.xid == u64::from(window_id) && window.focused)
        }) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn window_is_focused(window_id: u32) -> bool {
    let Some(raw) = gdbus_call("GetRects", &[]) else {
        return false;
    };
    parse_shell_windows(&raw, None).is_some_and(|windows| {
        windows
            .into_iter()
            .any(|window| window.info.xid == u64::from(window_id) && window.focused)
    })
}

fn parse_windows(raw: &str, filter_pid: Option<u32>) -> Option<Vec<WindowInfo>> {
    Some(
        parse_shell_windows(raw, filter_pid)?
            .into_iter()
            .map(|window| window.info)
            .collect(),
    )
}

fn parse_shell_windows(raw: &str, filter_pid: Option<u32>) -> Option<Vec<ShellWindow>> {
    let windows: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;

    Some(
        windows
            .into_iter()
            .filter_map(|window| {
                let pid = u32::try_from(window.get("pid")?.as_u64()?).ok()?;
                if filter_pid.is_some_and(|wanted| wanted != pid) {
                    return None;
                }
                let id = window.get("id")?.as_u64()?.max(1);
                let x = i32::try_from(window.get("x")?.as_i64()?).ok()?;
                let y = i32::try_from(window.get("y")?.as_i64()?).ok()?;
                let width = u32::try_from(window.get("w")?.as_u64()?).ok()?;
                let height = u32::try_from(window.get("h")?.as_u64()?).ok()?;
                let visible = window
                    .get("visible")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(width > 0 && height > 0);
                let minimized = window
                    .get("minimized")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let title = window
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let z_index = window
                    .get("stacking")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok());

                Some(ShellWindow {
                    info: WindowInfo {
                        xid: id,
                        pid: Some(pid),
                        app_name: title.clone(),
                        title,
                        is_on_screen: visible && !minimized && width > 0 && height > 0,
                        z_index,
                        x,
                        y,
                        width,
                        height,
                    },
                    focused: window
                        .get("focused")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    scale: window
                        .get("scale")
                        .and_then(serde_json::Value::as_f64)
                        .filter(|scale| *scale > 0.0)
                        .unwrap_or(1.0),
                })
            })
            .collect(),
    )
}

/// Glide the agent cursor to screen `(x, y)`.
pub fn move_cursor(x: i32, y: i32) {
    let _ = gdbus_call("MoveCursor", &[x.to_string(), y.to_string()]);
}

/// Snap + pulse the agent cursor at screen `(x, y)` (a click indicator).
pub fn click_pulse(x: i32, y: i32) {
    let _ = gdbus_call("ClickPulse", &[x.to_string(), y.to_string()]);
}

/// Set the stable session-specific fill color for the compositor cursor.
pub fn set_cursor_color(fill_color: &str) {
    let _ = gdbus_call("SetCursorColor", &[fill_color.to_owned()]);
}

/// Update the compositor-owned cursor's semantic action state.
///
/// Callers gate this method on helper v8 so an older helper cannot silently
/// render the retired cursor artwork.
pub fn set_cursor_state(action: &str, delivery: &str, target: &str, active: bool) {
    let _ = gdbus_call(
        "SetCursorState",
        &[
            action.to_owned(),
            delivery.to_owned(),
            target.to_owned(),
            active.to_string(),
        ],
    );
}

/// Set the renderer-visible public session label for the compositor cursor.
pub fn set_session_label(label: &str) {
    let _ = gdbus_call("SetSessionLabel", &[label.to_owned()]);
}

/// Whether a helper at API `version` serves `ShowMinimalChip`.
fn serves_minimal_chip(version: u32) -> bool {
    version >= MINIMAL_CHIP_API_VERSION
}

/// Whether the verified helper serves `ShowMinimalChip`. An older helper
/// keeps the minimal badge it always had.
pub fn minimal_chip_available() -> bool {
    attested_owner_with_version().is_some_and(|(_, version)| serves_minimal_chip(version))
}

/// Transport arguments of `ShowMinimalChip`: `mac` and `foreground`, then
/// one argument per key, so a `+` key stays one key.
fn minimal_chip_args(keys: &[String], mac: bool, foreground: bool) -> Vec<String> {
    let mut args = vec![mac.to_string(), foreground.to_string()];
    args.extend(keys.iter().cloned());
    args
}

/// Show the minimal badge's chip: `keys` as keycaps (none when empty), with
/// the foreground mark when `foreground`. Callers gate this on
/// [`minimal_chip_available`]; an older helper refuses the unknown method.
pub fn show_minimal_chip(keys: &[String], mac: bool, foreground: bool) {
    let _ = gdbus_call("ShowMinimalChip", &minimal_chip_args(keys, mac, foreground));
}

/// Hide the agent cursor.
pub fn hide_cursor() {
    let _ = gdbus_call("HideCursor", &[]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_timestamp_does_not_change_pixels_or_frame_identity() {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        let first = B64.decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAE3RFWHRDcmVhdGlvbiBUaW1lAGZpcnN0muU4QwAAABl0RVh0U29mdHdhcmUAZ25vbWUtc2NyZWVuc2hvdO8Dvz4AAAAUSURBVHicY5SLqvjPwMDAwMQABQAczgHzr55lzgAAAABJRU5ErkJggg==").unwrap();
        let second = B64.decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAFHRFWHRDcmVhdGlvbiBUaW1lAHNlY29uZKzNUcIAAAAZdEVYdFNvZnR3YXJlAGdub21lLXNjcmVlbnNob3TvA78+AAAAFElEQVR4nGOUi6r4z8DAwMDEAAUAHM4B86+eZc4AAAAASUVORK5CYII=").unwrap();
        let stable = strip_preview_timestamp(first.clone()).unwrap();
        assert_eq!(stable, strip_preview_timestamp(second).unwrap());
        assert_eq!(
            image::load_from_memory(&stable).unwrap().to_rgba8(),
            image::load_from_memory(&first).unwrap().to_rgba8()
        );
        assert!(stable.windows(8).any(|bytes| bytes == b"Software"));
        assert_eq!(Some(stable.clone()), strip_preview_timestamp(stable));
        assert!(strip_preview_timestamp(first[..first.len() - 1].to_vec()).is_none());
        let mut malformed = first;
        malformed[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(strip_preview_timestamp(malformed).is_none());
    }

    #[test]
    fn preview_reply_carries_full_size_dimensions() {
        let raw = "('cG5n', uint32 1600, uint32 900)";
        assert_eq!(decode_capture(raw), Some(b"png".to_vec()));
        assert_eq!(parse_preview_dimensions(raw), Some((1600, 900)));
        assert_eq!(
            parse_preview_dimensions("('cG5n', uint32 0, uint32 900)"),
            None
        );
        assert_eq!(parse_preview_dimensions("('cG5n',)"), None);
        assert_eq!(
            parse_preview_dimensions("('cG5n', uint32 1, uint32 2, uint32 3)"),
            None
        );
    }

    const EXTENSION_SOURCE: &str =
        include_str!("../../../../../wayland-helper/winrects@pincer/extension.js");
    const EXTENSION_METADATA: &str =
        include_str!("../../../../../wayland-helper/winrects@pincer/metadata.json");

    #[test]
    fn rejects_malformed_or_display_formatted_snapshots() {
        for raw in ["not JSON", "{}", "('[{\"pid\":6079,\"x\":14,\"y\":12}]',)"] {
            assert!(parse_shell_windows(raw, None).is_none());
            assert!(parse_window_origin(raw, 6079).is_none());
        }
    }

    #[test]
    fn parses_and_filters_shell_windows() {
        let raw = r#"[{"id":46,"pid":6079,"title":"Sentinel's window","x":66,"y":32,"w":958,"h":736,"focused":true,"minimized":false,"visible":true,"stacking":2},{"id":47,"pid":6080,"title":"Hidden","x":0,"y":0,"w":100,"h":100,"minimized":true,"visible":false,"stacking":1}]"#;
        let windows = parse_windows(raw, Some(6079)).expect("valid helper response");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].xid, 46);
        assert_eq!(windows[0].pid, Some(6079));
        assert_eq!(windows[0].title, "Sentinel's window");
        assert_eq!((windows[0].x, windows[0].y), (66, 32));
        assert_eq!((windows[0].width, windows[0].height), (958, 736));
        assert!(windows[0].is_on_screen);
        assert_eq!(windows[0].z_index, Some(2));
    }

    #[test]
    fn accessibility_origin_matches_the_frame_cropped_screenshot() {
        let raw = r#"[{"id":46,"pid":6079,"title":"Floating GTK","x":14,"y":12,"w":560,"h":736,"buffer_x":0,"buffer_y":0}]"#;

        assert_eq!(parse_window_origin(raw, 6079), Some((14, 12)));
    }

    #[test]
    fn marks_minimized_shell_windows_off_screen() {
        let raw = r#"[{"id":47,"pid":6080,"title":"Hidden","x":0,"y":0,"w":100,"h":100,"minimized":true,"visible":false,"stacking":1}]"#;
        let windows = parse_windows(raw, None).expect("valid helper response");
        assert_eq!(windows.len(), 1);
        assert!(!windows[0].is_on_screen);
    }

    #[test]
    fn parses_dbus_owner_and_numeric_identity() {
        assert_eq!(
            parse_quoted_string("(':1.204',)"),
            Some(":1.204".to_owned())
        );
        assert_eq!(parse_first_u32("(uint32 6079,)"), Some(6079));
        assert_eq!(parse_first_u32("(uint32 4,)"), Some(4));
        assert_eq!(parse_first_u32("(6079,)"), Some(6079));
        assert_eq!(parse_quoted_string("(nothing,)"), None);
        assert_eq!(parse_first_u32("(nothing,)"), None);
    }

    #[test]
    fn preserves_exact_focus_from_shell_snapshot() {
        let raw = r#"[{"id":46,"pid":6079,"title":"Target","x":66,"y":32,"w":958,"h":736,"focused":false,"minimized":false,"visible":true,"stacking":2},{"id":47,"pid":6080,"title":"Sentinel","x":0,"y":0,"w":100,"h":100,"focused":true,"minimized":false,"visible":true,"stacking":3}]"#;
        let windows = parse_shell_windows(raw, None).expect("valid helper response");
        assert_eq!(windows.len(), 2);
        assert!(!windows[0].focused);
        assert!(windows[1].focused);
        assert_eq!(windows[1].info.xid, 47);
    }

    #[test]
    fn only_an_api_11_helper_serves_the_minimal_chip() {
        assert!(!serves_minimal_chip(WINDOW_PREVIEW_API_VERSION));
        assert!(!serves_minimal_chip(SEMANTIC_CURSOR_API_VERSION));
        assert!(serves_minimal_chip(11));
        assert!(serves_minimal_chip(12));
    }

    #[test]
    fn minimal_chip_args_lead_with_the_flags_and_keep_each_key() {
        let keys = ["Ctrl".to_owned(), "+".to_owned()];
        assert_eq!(
            minimal_chip_args(&keys, false, true),
            ["false", "true", "Ctrl", "+"]
        );
        assert_eq!(minimal_chip_args(&[], true, false), ["true", "false"]);
    }

    #[test]
    fn only_a_native_window_of_a_new_helper_has_boxes() {
        let raw = |more: &str| {
            format!(
                r#"[{{"id":3,"pid":41,"x":0,"y":0,"w":9,"h":9,"x11":true,
                      "buffer_x":0,"buffer_y":0,"buffer_w":9,"buffer_h":9}},
                    {{"id":4,"pid":42,"x":200,"y":150,"w":640,"h":497,
                      "buffer_x":174,"buffer_y":127{more}}}]"#
            )
        };
        let new = raw(r#","buffer_w":692,"buffer_h":549,"x11":false"#);
        let native = Some(NativeWindow {
            id: 4,
            frame: [200, 150, 640, 497],
            buffer: [174, 127, 692, 549],
        });
        assert_eq!(parse_native_window(&new, 42, 4), native);
        assert_eq!(parse_native_window(&new, 42, 0), native);
        assert_eq!(parse_native_window(&new, 42, 3), None, "another app's");
        assert_eq!(parse_native_window(&new, 41, 3), None, "Xwayland");
        assert_eq!(parse_native_window(&raw(""), 42, 4), None, "API 11");
    }

    #[test]
    fn bundled_helper_serves_api_12_on_gnome_51() {
        assert!(EXTENSION_SOURCE.contains(&format!(
            "GetVersion() {{\n    return {};",
            annotation::ANNOTATION_API_VERSION
        )));
        assert!(EXTENSION_SOURCE.contains(
            "<method name=\"ShowMinimalChip\"><arg type=\"as\" direction=\"in\" name=\"keys\"/>\
             <arg type=\"b\" direction=\"in\" name=\"mac\"/>\
             <arg type=\"b\" direction=\"in\" name=\"foreground\"/></method>"
        ));
        assert!(EXTENSION_SOURCE.contains("ShowMinimalChip(keys, mac, foreground) {"));
        assert!(EXTENSION_SOURCE.contains("function drawKeycapTray"));
        let metadata: serde_json::Value =
            serde_json::from_str(EXTENSION_METADATA).expect("valid bundled helper metadata");
        for method in ["ShowAnnotation", "ClearAnnotation", "HasAnnotation"] {
            assert!(EXTENSION_SOURCE.contains(&format!("<method name=\"{method}\">")));
            assert!(EXTENSION_SOURCE.contains(&format!("  {method}Async([")));
        }
        assert_eq!(metadata["version"], annotation::ANNOTATION_API_VERSION);
        assert!(metadata["shell-version"]
            .as_array()
            .expect("shell-version list")
            .contains(&serde_json::Value::from("51")));
    }

    #[test]
    fn bundled_helper_uses_host_owned_modifier_badge_chips() {
        assert!(EXTENSION_SOURCE.contains("GetVersion()"));
        assert!(EXTENSION_SOURCE.contains("SetCursorState"));
        assert!(EXTENSION_SOURCE.contains("SetCursorColor"));
        assert!(EXTENSION_SOURCE.contains("SetSessionLabel"));
        assert!(EXTENSION_SOURCE.contains("function drawBadgeChip"));
        assert!(EXTENSION_SOURCE.contains("function badgeStyle(fillColor)"));
        assert!(EXTENSION_SOURCE.contains("this._badge.add_child(this._badgeLabel)"));
        assert!(EXTENSION_SOURCE.contains("this._deliveryChip"));
        assert!(EXTENSION_SOURCE.contains("this._targetChip"));
        assert!(EXTENSION_SOURCE.contains("(labelAlpha > 0.001 || chipAlpha > 0.001)"));
        assert!(EXTENSION_SOURCE.contains("this._badgeLabel.hide()"));
        assert!(!EXTENSION_SOURCE.contains("this._badgeIdentity"));
        assert!(!EXTENSION_SOURCE.contains("this._badgeDot"));
        assert!(!EXTENSION_SOURCE.contains("function drawModifiers"));

        for action in [
            "idle", "observe", "click", "drag", "scroll", "text", "key", "navigate", "app",
            "transfer", "record", "system",
        ] {
            assert!(
                EXTENSION_SOURCE.contains(&format!("'{action}'")),
                "missing semantic cursor state {action}"
            );
        }

        assert!(!EXTENSION_SOURCE.contains("const VERTS"));
        assert!(!EXTENSION_SOURCE.contains("setSourceRGBA(0.10, 0.75, 1.00"));
    }

    /// `[[x, y], ...]` as the helper writes its path data.
    fn js_points(points: &[[f32; 2]]) -> String {
        let points: Vec<String> = points.iter().map(|[x, y]| format!("[{x}, {y}]")).collect();
        format!("[{}]", points.join(", "))
    }

    fn js_rgb(color: [u8; 4]) -> String {
        format!("[{}, {}, {}]", color[0], color[1], color[2])
    }

    /// The helper ports `pincer.default` by hand (build_default_theme.py says
    /// so too). Its dart, palette, scale and frame counts must stay those of
    /// the theme the Rust overlay draws.
    #[test]
    fn bundled_helper_draws_the_default_theme() {
        use cursor_overlay::CompiledGeometry;
        let theme = cursor_overlay::embedded_default_theme();
        assert!(EXTENSION_SOURCE.contains(&format!(
            "const HOTSPOT = [{}, {}];",
            theme.hotspot[0], theme.hotspot[1]
        )));
        assert!(EXTENSION_SOURCE.contains(&format!(
            "const DISPLAY_SIZE = {};",
            cursor_overlay::theme::DISPLAY_SIZE
        )));
        assert!(EXTENSION_SOURCE.contains(&format!(
            "const POINTER_ANCHOR_OFFSET = {};",
            cursor_overlay::POINTER_ANCHOR_OFFSET
        )));

        // The idle frame: the dart's shadow, then its body's fill and outline.
        let idle = &theme
            .animation_for_action(cursor_overlay::CursorAction::Idle)
            .expect("idle animation")
            .frames[0];
        let CompiledGeometry::Path {
            vertices,
            in_tangents,
            out_tangents,
            closed: true,
        } = &idle.commands[0].geometries[0]
        else {
            panic!("the dart is a closed path");
        };
        assert!(EXTENSION_SOURCE.contains(&format!("  v: {},\n", js_points(vertices))));
        assert!(EXTENSION_SOURCE.contains(&format!("  i: {},\n", js_points(in_tangents))));
        assert!(EXTENSION_SOURCE.contains(&format!("  o: {},\n", js_points(out_tangents))));
        let body = &idle.commands[idle.commands.len() - 2..];
        assert_eq!(body[0].fill, Some(cursor_overlay::DEFAULT_CURSOR_FILL));
        assert!(EXTENSION_SOURCE.contains(&format!(
            "const DEFAULT_CURSOR_FILL = {};",
            js_rgb(cursor_overlay::DEFAULT_CURSOR_FILL)
        )));
        let outline = body[1].stroke.expect("the dart's outline");
        assert!(
            EXTENSION_SOURCE.contains(&format!("const THEME_OUTLINE = {};", js_rgb(outline.color)))
        );
        assert!(EXTENSION_SOURCE.contains(&format!("const OUTLINE_WIDTH = {};", outline.width)));

        // The marks' color, from the click's last command, and every
        // action's length in frames.
        let click = theme
            .animation_for_action(cursor_overlay::CursorAction::Click)
            .expect("click animation");
        let mark = click.frames[8]
            .commands
            .last()
            .unwrap()
            .stroke
            .expect("a stroked mark");
        assert!(EXTENSION_SOURCE.contains(&format!("const THEME_ACCENT = {};", js_rgb(mark.color))));
        let actions = &EXTENSION_SOURCE[EXTENSION_SOURCE
            .find("const THEME_ACTIONS = {")
            .expect("the helper's theme actions")..];
        for action in cursor_overlay::CursorAction::ALL {
            let animation = theme.animation_for_action(action).expect("every action");
            let entry = &actions[actions
                .find(&format!("\n  {}: {{", action.as_str()))
                .unwrap_or_else(|| panic!("the helper draws {}", action.as_str()))..];
            let frames = &entry[entry.find("frames: ").unwrap() + "frames: ".len()..];
            let frames: usize = frames[..frames.find(',').unwrap()].parse().unwrap();
            assert_eq!(frames, animation.frames.len(), "{} frames", action.as_str());
        }

        // Nothing of the old artwork: a white outline and a session-colored glow.
        for retired in [
            "function glowPath",
            "createGlowSurface",
            "function strokePath",
            "setInk(",
        ] {
            assert!(!EXTENSION_SOURCE.contains(retired), "{retired}");
        }
    }

    /// The helper plans MoveCursor's glide by hand as `plan_move` plans the
    /// default motion (extension.js says so). Rebuilt from the helper's
    /// constants, a move must be the trajectory the Rust overlay plays:
    /// its timing, its path and its heading, sample by sample.
    #[test]
    fn bundled_helper_glides_like_the_default_motion() {
        use cursor_overlay::trajectory::{
            ease, natural_side, pincer_path, plan_move, wrap_angle, ArcShape, MoveRequest, Pt,
            DEFAULT_TARGET_PT, DT_MS, REST_HEADING,
        };
        let motion = cursor_overlay::MotionConfig::default();
        assert_eq!(motion.style, cursor_overlay::MotionStyle::SignatureArc);
        assert_eq!(motion.timing, cursor_overlay::MotionTiming::Steady);
        assert_eq!(motion.glide_duration_ms, 0.0);

        let (handle, arc_size, arc_flow) = (0.3, 0.16, 0.15);
        let (fitts_a, fitts_b, fitts_min, fitts_max, fitts_scale) =
            (150.0, 120.0, 300.0, 1000.0, 1.1);
        let (over_amount, over_max, over_at) = (0.018_f64, 8.0, 0.82);
        let floor = 600.0;
        let (tip_angle, rate, speed_min, speed_range, settle_steps) =
            (-0.75 * std::f64::consts::PI, 22.0, 40.0, 260.0, 36);
        assert_eq!(DT_MS, 1000.0 / 120.0);
        assert_eq!(REST_HEADING, std::f64::consts::FRAC_PI_4);
        for line in [
            "const MOTION_SAMPLE_MS = 1000 / 120;".to_owned(),
            format!("const MOTION_TARGET_WIDTH = {DEFAULT_TARGET_PT};"),
            format!("const MOTION_FLOOR_MS = {floor};"),
            format!(
                "const MOTION_FITTS = {{ a: {fitts_a}, b: {fitts_b}, minMs: {fitts_min}, \
                 maxMs: {fitts_max}, scale: {fitts_scale} }};"
            ),
            format!("const ARC_HANDLE = {handle};"),
            format!("const ARC_SIZE = {arc_size};"),
            format!("const ARC_FLOW = {arc_flow};"),
            format!(
                "const FOLLOW_THROUGH = {{ amount: {over_amount}, maxPt: {over_max}, at: {over_at} }};"
            ),
            "const REST_HEADING = Math.PI / 4;".to_owned(),
            "const TIP_ANGLE = -0.75 * Math.PI;".to_owned(),
            format!("const HEADING_RATE = {rate};"),
            format!("const HEADING_SPEED_MIN = {speed_min};"),
            format!("const HEADING_SPEED_RANGE = {speed_range};"),
            format!("const HEADING_SETTLE_STEPS = {settle_steps};"),
        ] {
            assert!(EXTENSION_SOURCE.contains(&line), "{line}");
        }

        // A short hop (the floor), a long throw (Fitts' cap) and moves
        // either way, one starting mid-turn.
        for (from, to, from_heading) in [
            ((100.0, 500.0), (500.0, 380.0), REST_HEADING),
            ((900.0, 300.0), (420.0, 640.0), 2.6),
            ((700.0, 500.0), (730.0, 480.0), REST_HEADING),
            ((0.0, 0.0), (3000.0, 1200.0), -2.9),
        ] {
            let (from, to) = (Pt::new(from.0, from.1), Pt::new(to.0, to.1));
            let traj = plan_move(
                &motion,
                &MoveRequest {
                    from_heading,
                    ..MoveRequest::new(from, to)
                },
            );
            let samples = &traj.samples;
            let d = (to.x - from.x).hypot(to.y - from.y);
            let width = DEFAULT_TARGET_PT;
            let ms = ((fitts_a + fitts_b * (d / width + 1.0).log2()).clamp(fitts_min, fitts_max)
                * fitts_scale)
                .max(floor);
            let n = ((ms / DT_MS).ceil() as usize).max(2);
            assert!(samples.len() > n && samples.len() <= n + 1 + settle_steps);
            assert!(
                (samples[n].t - ms / 1000.0).abs() < 1e-12,
                "{d} pt took {}",
                samples[n].t
            );
            let path = pincer_path(
                from,
                to,
                ArcShape {
                    start_handle: handle,
                    end_handle: handle,
                    arc_size: arc_size * natural_side(from, to),
                    arc_flow,
                },
            );
            let profile =
                ease::bump_profile(ease::in_out_sine, over_amount.min(over_max / d), over_at);
            let mut rot = wrap_angle(from_heading - REST_HEADING);
            for (i, sample) in samples.iter().enumerate().take(n + 1) {
                let tau = i as f64 / n as f64;
                let p = match i {
                    0 => from,
                    _ if i == n => to,
                    _ => path.at_fraction(profile(tau)),
                };
                assert!((sample.x - p.x).hypot(sample.y - p.y) < 1e-9, "sample {i}");
                let (a, b) = (&samples[i.saturating_sub(2)], &samples[(i + 2).min(n)]);
                let dt = (b.t - a.t).max(1e-3);
                let (vx, vy) = ((b.x - a.x) / dt, (b.y - a.y) / dt);
                let lead = ((vx.hypot(vy) - speed_min) / speed_range).clamp(0.0, 1.0);
                let want = wrap_angle(vy.atan2(vx) - tip_angle) * lead;
                let step = if i > 0 {
                    sample.t - samples[i - 1].t
                } else {
                    0.0
                };
                rot += wrap_angle(want - rot) * (1.0 - (-step * rate).exp());
                let heading = if i + 1 == samples.len() {
                    REST_HEADING
                } else {
                    REST_HEADING + rot
                };
                assert!(
                    wrap_angle(sample.heading - heading).abs() < 1e-9,
                    "heading {i}"
                );
            }
            // Then the heading settles back to rest at the destination.
            for sample in &samples[n + 1..] {
                assert_eq!((sample.x, sample.y), (to.x, to.y));
                assert!((sample.t - samples[n].t) / (DT_MS / 1000.0) <= settle_steps as f64 + 1e-6);
            }
            assert_eq!(samples.last().unwrap().heading, REST_HEADING);
        }
    }
}
