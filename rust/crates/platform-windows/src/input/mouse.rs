//! Background mouse injection via PostMessage.
//!
//! All clicks target the **deepest child** HWND at the click point
//! (via ChildWindowFromPointEx), so the message never reaches the top-level
//! chrome that would call SetForegroundWindow in response to WM_LBUTTONDOWN.

use anyhow::{bail, Result};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChildWindowFromPointEx, EnumChildWindows, EnumWindows, GetAncestor, GetClassLongPtrW,
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindow, GetWindowLongW,
    GetWindowTextLengthW, GetWindowThreadProcessId, IsChild, IsIconic, IsWindowVisible,
    PostMessageW, SetCursorPos, WindowFromPoint, CS_DBLCLKS, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE,
    CWP_SKIPTRANSPARENT, GA_ROOT, GCL_STYLE, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDBLCLK,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WS_CAPTION, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT,
};

const MK_LBUTTON: u32 = 0x0001;
const MK_MBUTTON: u32 = 0x0010;
const MK_RBUTTON: u32 = 0x0002;

const CLICK_DELAY_MS: u64 = 35;

fn posted_press_message(down: u32, double: u32, click_index: usize, wants_double: bool) -> u32 {
    if wants_double && click_index % 2 == 1 {
        double
    } else {
        down
    }
}

/// Walk from `root` down to the deepest visible child that contains
/// `screen_pt`.
///
/// Posting to the deepest child avoids the top-level window responding to
/// WM_LBUTTONDOWN by activating itself (focus-steal).
fn deepest_child(root: HWND, screen_pt: POINT) -> (HWND, POINT) {
    let mut current = root;
    for _ in 0..16 {
        let mut client = screen_pt;
        unsafe {
            let _ = ScreenToClient(current, &mut client);
        }
        let child = unsafe {
            ChildWindowFromPointEx(
                current,
                client,
                CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
            )
        };
        // No deeper child, or same window, or outside root's subtree.
        if child.is_invalid() || child == current {
            break;
        }
        // Verify the child is actually a descendant of root.
        let is_child = unsafe { windows::Win32::UI::WindowsAndMessaging::IsChild(root, child) };
        if !is_child.as_bool() && child != root {
            break;
        }
        current = child;
    }
    // Return child-local client coordinates for `current`.
    let mut client = screen_pt;
    unsafe {
        let _ = ScreenToClient(current, &mut client);
    }
    (current, client)
}

/// Post a click at **client-area** coordinates of `root_hwnd`.
///
/// Resolves to the deepest child HWND at the click point before posting,
/// so top-level browser/chrome windows don't activate in response.
pub fn post_click(root: u64, x: i32, y: i32, count: usize, button: &str) -> Result<()> {
    let root_hwnd = HWND(root as *mut _);

    // Convert root-local client → screen.
    let mut screen_pt = POINT { x, y };
    unsafe {
        let _ = ClientToScreen(root_hwnd, &mut screen_pt);
    }

    // Find deepest child and its local client coordinates.
    let (target, client) = deepest_child(root_hwnd, screen_pt);

    post_click_on(target, client.x, client.y, count, button)
}

/// Post a click at **screen** coordinates, resolving the deepest child of
/// `root_hwnd` at that point.  Call this when you already have screen coords.
pub fn post_click_screen(root: u64, sx: i32, sy: i32, count: usize, button: &str) -> Result<()> {
    let root_hwnd = HWND(root as *mut _);
    let screen_pt = POINT { x: sx, y: sy };
    let (target, client) = deepest_child(root_hwnd, screen_pt);
    post_click_on(target, client.x, client.y, count, button)
}

/// Internal: post click messages to `hwnd` using its own client coordinates.
fn post_click_on(hwnd: HWND, x: i32, y: i32, count: usize, button: &str) -> Result<()> {
    // UIPI check — Medium-IL daemon → High-IL target silently drops mouse
    // messages just like keyboard ones. Surface an actionable error before
    // PostMessage returns its misleading TRUE. See post_message_blocked_by_uipi.
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(hwnd.0 as u64) {
        anyhow::bail!(msg);
    }

    let (down_msg, double_msg, up_msg, mk_flag) = match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP, MK_RBUTTON),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, MK_LBUTTON),
    };
    let lparam = make_lparam(x, y);
    let wdown = WPARAM(mk_flag as usize);
    let wup = WPARAM(0);
    let wants_double = unsafe { (GetClassLongPtrW(hwnd, GCL_STYLE) as u32 & CS_DBLCLKS.0) != 0 };
    let prev_fg = unsafe { GetForegroundWindow() };
    let target_root = unsafe {
        let root = GetAncestor(hwnd, GA_ROOT);
        if root.0.is_null() {
            hwnd
        } else {
            root
        }
    };

    // Posted pointer messages are normally non-activating, but WebView hosts can
    // call SetForegroundWindow from their event handlers. Keep the top-level
    // categorically non-activatable until the complete burst has settled.
    let _noact = crate::input::NoActivateGuard::arm(hwnd);
    for i in 0..count {
        let press_msg = posted_press_message(down_msg, double_msg, i, wants_double);
        unsafe {
            // WM_MOUSEMOVE first so hover state is correct before the click.
            PostMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), lparam)?;
            // Win32 controls do not infer a double-click from two posted DOWN
            // messages. The second press must use WM_*BUTTONDBLCLK.
            PostMessageW(hwnd, press_msg, wdown, lparam)?;
            sleep(Duration::from_millis(CLICK_DELAY_MS));
            PostMessageW(hwnd, up_msg, wup, lparam)?;
        }
        if i + 1 < count {
            sleep(Duration::from_millis(80));
        }
    }
    sleep(Duration::from_millis(50));
    unsafe {
        if !prev_fg.0.is_null() && prev_fg != target_root && GetForegroundWindow() == target_root {
            crate::input::force_foreground_attached(prev_fg);
            sleep(Duration::from_millis(12));
            crate::input::force_foreground_attached(prev_fg);
        }
    }
    Ok(())
}

/// Post a press-drag-release gesture via PostMessage.
///
/// Coordinates are root-hwnd client-area relative.
pub fn post_drag(
    hwnd: u64,
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
) -> Result<()> {
    let root = HWND(hwnd as *mut _);
    let (down_msg, up_msg, mk_flag) = match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
    };
    let wparam = WPARAM(mk_flag as usize);
    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        duration_ms
    };

    unsafe {
        PostMessageW(root, down_msg, wparam, make_lparam(from_x, from_y))?;
    }
    sleep(Duration::from_millis(CLICK_DELAY_MS));

    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let ix = from_x + ((to_x - from_x) as f64 * t).round() as i32;
        let iy = from_y + ((to_y - from_y) as f64 * t).round() as i32;
        unsafe {
            PostMessageW(root, WM_MOUSEMOVE, wparam, make_lparam(ix, iy))?;
        }
        if step_delay_ms > 0 {
            sleep(Duration::from_millis(step_delay_ms));
        }
    }

    unsafe {
        PostMessageW(root, up_msg, WPARAM(0), make_lparam(to_x, to_y))?;
    }
    Ok(())
}

/// Press-drag-release via PostMessage, resolving the **deepest child** at the
/// drag-start screen point and posting in that child's client coordinates.
///
/// `post_drag` (above) posts to the top-level frame, so a child-windowed
/// control (a WinForms `Panel`, a Win32 child canvas, …) never sees the drag —
/// the frame gets messages over a region it doesn't own and ignores them. This
/// variant mirrors `post_click`: it hit-tests down to the deepest descendant
/// under the start point and targets that HWND for the whole gesture (a drag
/// stays within one control), with each point converted to the child's own
/// client space. Endpoints are given in **screen** coordinates.
pub fn post_drag_screen(
    root: u64,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
) -> Result<()> {
    let root_hwnd = HWND(root as *mut _);
    let (target, c_from) = deepest_child(
        root_hwnd,
        POINT {
            x: sx_from,
            y: sy_from,
        },
    );
    let mut c_to = POINT { x: sx_to, y: sy_to };
    unsafe {
        let _ = ScreenToClient(target, &mut c_to);
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target.0 as u64) {
        anyhow::bail!(msg);
    }
    let (down_msg, up_msg, mk_flag) = match button {
        "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
        "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
    };
    let wparam = WPARAM(mk_flag as usize);
    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        duration_ms
    };
    unsafe {
        // Pre-drag MOUSEMOVE (wParam=0, no buttons down yet) then DOWN at from.
        PostMessageW(
            target,
            WM_MOUSEMOVE,
            WPARAM(0),
            make_lparam(c_from.x, c_from.y),
        )?;
        PostMessageW(target, down_msg, wparam, make_lparam(c_from.x, c_from.y))?;
    }
    sleep(Duration::from_millis(CLICK_DELAY_MS));
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let ix = c_from.x + ((c_to.x - c_from.x) as f64 * t).round() as i32;
        let iy = c_from.y + ((c_to.y - c_from.y) as f64 * t).round() as i32;
        unsafe {
            PostMessageW(target, WM_MOUSEMOVE, wparam, make_lparam(ix, iy))?;
        }
        if step_delay_ms > 0 {
            sleep(Duration::from_millis(step_delay_ms));
        }
    }
    unsafe {
        PostMessageW(target, up_msg, WPARAM(0), make_lparam(c_to.x, c_to.y))?;
    }
    Ok(())
}

/// Pack two 16-bit integers into a LPARAM (low word = x, high word = y).
///
/// Delegates the bit-math to [`crate::lparam::pack_xy`] so the
/// receiver-side `GET_X_LPARAM` / `GET_Y_LPARAM` sign-extension contract is
/// covered by cross-platform unit tests (see #1979's audit: the PostMessage
/// path packing was a suspect for the multi-monitor wrong-screen symptom,
/// turned out to be correct, and now has regression coverage).
///
/// On the (currently unreachable) out-of-range path we log + clamp rather
/// than panic — every existing call site passes post-`ScreenToClient`
/// window-local coords that fit in `i16` by construction, but if a future
/// caller passes a raw screen coord on a >32k-px virtual desktop, clamping
/// is at least visible in the log instead of silently wrapping.
fn make_lparam(x: i32, y: i32) -> LPARAM {
    match crate::lparam::pack_xy(x, y) {
        Ok(packed) => LPARAM(packed as isize),
        Err(err) => {
            tracing::warn!(
                target: "click",
                "make_lparam: {err}; clamping to i16 range. \
                 If you see this, the caller is passing non-window-local coords."
            );
            let clamp = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32);
            let cx = clamp(x);
            let cy = clamp(y);
            let packed =
                crate::lparam::pack_xy(cx, cy).expect("clamped values always fit in i16 range");
            LPARAM(packed as isize)
        }
    }
}

/// Returns `true` when `hwnd` is a top-level frame of a Chromium-based browser
/// — Edge, Chrome, Brave, Vivaldi, Opera, Chromium, Arc, Thorium, Iridium,
/// Yandex, or any other Chromium-derivative. Matches by window class name,
/// which is stable across versions and consistent across Chromium forks.
///
/// Chromium uses the window class `Chrome_WidgetWin_1` (or `Chrome_WidgetWin_0`
/// for in-process child frames; both should be treated the same way). Electron
/// apps that embed Chromium also use this class, so Electron app coord clicks
/// will route through the SendInput path too — that's intentional, same root
/// cause (#1623).
///
/// Cheap call: one `GetClassNameW` to a 32-char buffer + a `matches!` against
/// the known prefixes. Suitable to call inline in the click dispatch hot path.
pub fn is_chromium_target_window(hwnd: u64) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    if hwnd == 0 {
        tracing::debug!(target: "click", "is_chromium_target_window: hwnd=0 short-circuit");
        return false;
    }
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(HWND(hwnd as *mut _), &mut buf) };
    if n <= 0 {
        tracing::debug!(
            target: "click",
            "is_chromium_target_window: GetClassNameW returned {n} for hwnd=0x{hwnd:x}"
        );
        return false;
    }
    let class_name = String::from_utf16_lossy(&buf[..n as usize]);
    // Chromium-family classes. Match by prefix because Chromium suffixes a
    // 0/1 digit; future Chromium forks may use other suffixes.
    let is_chromium = class_name.starts_with("Chrome_WidgetWin_")
        // Electron sometimes uses CefBrowserWindow or similar — be permissive.
        || class_name.starts_with("CefBrowser");
    tracing::debug!(
        target: "click",
        "is_chromium_target_window: hwnd=0x{hwnd:x} class={class_name:?} → {is_chromium}"
    );
    is_chromium
}

/// Return true when `hwnd` hosts a Chromium/WebView2 renderer child even if
/// its own top-level class is framework-specific (for example a Tauri host).
/// Keep this separate from [`is_chromium_target_window`]: embedded WebView2
/// surfaces support some UIA/top-level background routes that direct Chromium
/// frames do not, so delivery policy needs to distinguish the two shapes.
pub fn has_chromium_descendant(hwnd: u64) -> bool {
    use windows::Win32::Foundation::{BOOL, FALSE, LPARAM, TRUE};
    use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetClassNameW};

    if hwnd == 0 {
        return false;
    }
    struct Scan {
        found: bool,
    }
    unsafe extern "system" fn child_cb(child: HWND, lparam: LPARAM) -> BOOL {
        let scan = &mut *(lparam.0 as *mut Scan);
        let mut buf = [0u16; 64];
        let n = GetClassNameW(child, &mut buf);
        if n > 0 {
            let class = String::from_utf16_lossy(&buf[..n as usize]);
            if class.starts_with("Chrome_WidgetWin_") || class.starts_with("CefBrowser") {
                scan.found = true;
                return FALSE;
            }
        }
        TRUE
    }

    let mut scan = Scan { found: false };
    unsafe {
        let _ = EnumChildWindows(
            HWND(hwnd as *mut _),
            Some(child_cb),
            LPARAM(&mut scan as *mut Scan as isize),
        );
    }
    scan.found
}

/// `target` as a handle, unless it is null or its process runs at a higher
/// integrity level, where Windows would drop the input without an error.
fn pointer_target(target: u64) -> Result<HWND> {
    if target == 0 {
        bail!("invalid target hwnd");
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target) {
        bail!(msg);
    }
    Ok(HWND(target as *mut _))
}

/// How long the window order may take to follow an activation. On GitHub's
/// Windows 11 ARM64 and Windows Server 2025 machines the target became the
/// foreground window 1 to 7 ms before the point under the pointer was its own
/// (2026-12-24).
const RAISE_TIMEOUT: Duration = Duration::from_millis(500);

/// When the window order has not followed an activation after this long, the
/// target had the foreground before while another window covered it, and has to
/// be raised separately.
const ORDER_FOLLOWS: Duration = Duration::from_millis(50);

/// How long pointer input has to wait after its target came to the front:
/// Windows keeps sending it by the old window order for a moment, although
/// `WindowFromPoint` already names the target. In runs of five foreground
/// actions without a pause, a click or drag sent 7 to 17 ms after the raise
/// reached no window and took the foreground from the target, in 8 of 9 runs
/// on Windows 11 ARM64 and 1 of 18 on Windows Server 2025 (2026-12-25). Wheel
/// events sent right after an activation were lost 24 of 24 times on each, 1
/// of 12 after 30 ms, and 0 of 72 from 60 ms on.
const INPUT_AFTER_RAISE: Duration = Duration::from_millis(100);

/// How long after its press a drag checks that the target is still in front.
/// Every press that went astray had taken the foreground from it by then.
const PRESS_CHECK: Duration = Duration::from_millis(40);

/// How long the target keeps the foreground and the pointer after the input.
/// Retained-mode frameworks establish capture and focus on mouse-down, and can
/// lose the click if the pointer or the foreground moves away while those
/// messages are still queued.
const ACTIVE_SETTLE: Duration = Duration::from_millis(120);

/// Bring `target` to the front for input at screen point (`sx`, `sy`), and
/// check that input there reaches it. Windows sends pointer input to the
/// window it finds at the point, so without the check it could land in a
/// window that covers the target. The caller gives the foreground back.
fn activate_for_pointer(target: HWND, sx: i32, sy: i32) -> Result<crate::win32::ForegroundTarget> {
    if unsafe { IsIconic(target) }.as_bool() {
        bail!(
            "foreground_unavailable: window_id {} is minimized, so it has no point on the screen \
             to act on; no mouse input was sent. Restore it with bring_to_front first",
            target.0 as usize
        );
    }
    if takes_no_input_at(target, sx, sy) {
        bail!(unreachable_point(target, sx, sy));
    }
    // A return that is still running could take the target from the front
    // between this look and the activation below.
    crate::input::stop_foreground_return_from(target);
    let raised = unsafe { GetForegroundWindow() } != target || !pointer_reaches(target, sx, sy);
    if !unsafe { crate::input::force_foreground_assisted(target) }.0 {
        let actual = unsafe { GetForegroundWindow() };
        bail!(
            "foreground_unavailable: Windows did not activate exact target HWND {:?} \
             (actual foreground HWND {:?}); no mouse input was sent",
            target.0,
            actual.0
        );
    }
    let Some(identity) = crate::win32::capture_foreground_target(target.0 as usize as u64) else {
        bail!(
            "foreground_unavailable: exact target HWND {:?} disappeared before mouse \
             input could be sent",
            target.0
        );
    };
    let activated = Instant::now();
    let deadline = activated + RAISE_TIMEOUT;
    let mut lifted = false;
    loop {
        let reaches = pointer_reaches(target, sx, sy);
        let front = unsafe { GetForegroundWindow() };
        if reaches && front == target {
            break;
        }
        if !reaches && !lifted && activated.elapsed() >= ORDER_FOLLOWS {
            crate::input::raise_in_window_order(target);
            lifted = true;
        }
        if Instant::now() >= deadline {
            if reaches {
                bail!(
                    "foreground_unavailable: exact target HWND {:?} lost the foreground to HWND \
                     {:?} before any mouse input was sent",
                    target.0,
                    front.0
                );
            }
            bail!(unreachable_point(target, sx, sy));
        }
        sleep(Duration::from_millis(2));
    }
    if raised {
        crate::input::note_raise();
    }
    crate::input::wait_after_raise(INPUT_AFTER_RAISE);
    Ok(identity)
}

/// Whether (`sx`, `sy`) is on `target` itself while it is disabled: Windows
/// drops pointer input there, although `WindowFromPoint` names the window.
fn takes_no_input_at(target: HWND, sx: i32, sy: i32) -> bool {
    !unsafe { IsWindowEnabled(target) }.as_bool()
        && unsafe { crate::input::inject::target_visible_at_point(target, sx, sy) }
}

/// Whether pointer input at (`sx`, `sy`) goes to `target` or to a popup of its
/// own: a menu, a drop-down, a dialog.
fn pointer_reaches(target: HWND, sx: i32, sy: i32) -> bool {
    if unsafe { crate::input::inject::target_visible_at_point(target, sx, sy) } {
        return !takes_no_input_at(target, sx, sy);
    }
    let top = unsafe { GetAncestor(WindowFromPoint(POINT { x: sx, y: sy }), GA_ROOT) };
    !top.0.is_null() && is_popup_of(target, top)
}

/// Whether the top-level window `popup` belongs to `target`. Another window of
/// the same app does not: a browser's picture-in-picture window covers the
/// page below it like any other app's would.
///
/// Checked with real popups on GitHub's Windows Server 2025 machine
/// (2026-12-25). WinForms, WPF, Notepad, Chrome and File Explorer menus and
/// drop-downs were owned by their app's window. A classic context menu
/// (`#32768`) and a combo box list (`ComboLBox`) had no owner; both were
/// untitled tool windows without a caption, on the thread of their app's
/// window.
fn is_popup_of(target: HWND, popup: HWND) -> bool {
    let mut owner = unsafe { GetWindow(popup, GW_OWNER) }.unwrap_or_default();
    // The bound only matters if another process rebuilds the chain meanwhile.
    for _ in 0..32 {
        if owner.0.is_null() {
            break;
        }
        // A packaged app's own window is a child of its frame.
        if owner == target || unsafe { IsChild(target, owner) }.as_bool() {
            return true;
        }
        owner = unsafe { GetWindow(owner, GW_OWNER) }.unwrap_or_default();
    }
    let style = unsafe { GetWindowLongW(popup, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongW(popup, GWL_EXSTYLE) } as u32;
    ex_style & WS_EX_TOOLWINDOW.0 != 0
        && style & WS_CAPTION.0 != WS_CAPTION.0
        && unsafe { GetWindowTextLengthW(popup) } == 0
        && has_window_on_thread(target, unsafe { GetWindowThreadProcessId(popup, None) })
}

/// Whether `popup` is a menu, a drop-down or a similar window that is open over
/// `window`. A dialog is not, with or without a title bar, and neither is a
/// tooltip or a shadow.
pub(crate) fn is_open_popup_of(window: HWND, popup: HWND) -> bool {
    if window.0.is_null() || popup.0.is_null() || window == popup {
        return false;
    }
    let style = unsafe { GetWindowLongW(popup, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongW(popup, GWL_EXSTYLE) } as u32;
    let class = crate::input::delivery::read_class_name(popup.0 as usize as u64);
    // #32768 is Windows' own menu, SALTMPSUBFRAME LibreOffice's menus and
    // drop-downs. Other toolkits mark theirs as tool windows.
    let like_a_menu = class == "#32768"
        || class.starts_with("SALTMPSUBFRAME")
        || ex_style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) != 0;
    unsafe { IsWindowVisible(popup) }.as_bool()
        && like_a_menu
        && style & WS_CAPTION.0 != WS_CAPTION.0
        && ex_style & WS_EX_TRANSPARENT.0 == 0
        && !matches!(class.as_str(), "SysShadow" | "tooltips_class32")
        && is_popup_of(window, popup)
}

/// The windows for which [`is_open_popup_of`] holds.
pub(crate) fn open_popups(window: HWND) -> Vec<usize> {
    unsafe extern "system" fn visit(candidate: HWND, all: LPARAM) -> BOOL {
        let all = unsafe { &mut *(all.0 as *mut Vec<usize>) };
        all.push(candidate.0 as usize);
        BOOL::from(true)
    }
    let mut popups: Vec<usize> = Vec::new();
    let _ = unsafe {
        EnumWindows(
            Some(visit),
            LPARAM(std::ptr::from_mut(&mut popups) as isize),
        )
    };
    popups.retain(|&candidate| is_open_popup_of(window, HWND(candidate as *mut _)));
    popups
}

/// Whether `target` or one of its child windows runs on `thread`.
fn has_window_on_thread(target: HWND, thread: u32) -> bool {
    struct Search {
        thread: u32,
        found: bool,
    }
    unsafe extern "system" fn visit(child: HWND, search: LPARAM) -> BOOL {
        let search = unsafe { &mut *(search.0 as *mut Search) };
        search.found = unsafe { GetWindowThreadProcessId(child, None) } == search.thread;
        BOOL::from(!search.found)
    }
    if unsafe { GetWindowThreadProcessId(target, None) } == thread {
        return true;
    }
    let mut search = Search {
        thread,
        found: false,
    };
    let _ = unsafe {
        EnumChildWindows(
            target,
            Some(visit),
            LPARAM(std::ptr::from_mut(&mut search) as isize),
        )
    };
    search.found
}

/// Why [`activate_for_pointer`] refused although `target` is in front.
fn unreachable_point(target: HWND, sx: i32, sy: i32) -> String {
    let window_id = target.0 as usize;
    if !unsafe { IsWindowEnabled(target) }.as_bool() {
        return format!(
            "foreground_unavailable: window_id {window_id} is disabled, usually by a dialog it \
             opened, so it takes no mouse input; no mouse input was sent. Act on that dialog first"
        );
    }
    let top = unsafe { GetAncestor(WindowFromPoint(POINT { x: sx, y: sy }), GA_ROOT) };
    let top_id = top.0 as usize;
    let owner = crate::win32::window_owner_pid(top_id as u64).unwrap_or_default();
    format!(
        "foreground_unavailable: screen point ({sx},{sy}) belongs to window_id {top_id} (pid \
         {owner}) even with window_id {window_id} in front, so the input would reach that window; \
         no mouse input was sent. Either that window stays above the target, and has to be moved \
         or closed, or the point is outside the target"
    )
}

/// Click at a screen point through `SendInput`, for an explicit foreground
/// request. It activates and raises `target` first, so the click reaches
/// Chromium, which takes button events only from the system input queue, and
/// retained-mode frameworks such as WPF. The named modifier keys
/// (cmd/shift/option/ctrl) are held for the clicks. The pointer stays at the
/// point, and the caller gives the foreground back.
///
/// `SetForegroundWindow` is restricted for processes without UIAccess, so
/// Windows can refuse the activation; then nothing is sent and this fails.
pub fn send_click_synthesized_active_mods(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
) -> Result<()> {
    let target = crate::input::window_to_activate(pointer_target(target)?);
    let identity = activate_for_pointer(target, sx, sy)?;
    press_at(sx, sy, count, button, modifiers, ACTIVE_SETTLE)?;
    let actual = unsafe { GetForegroundWindow() };
    if !crate::win32::foreground_matches_target_or_owned_window(identity, actual.0 as usize as u64)
    {
        bail!(
            "foreground_unavailable: exact target HWND {:?} or a verified same-process \
             post-action window was not foreground after the click \
             (actual foreground HWND {:?})",
            target.0,
            actual.0
        );
    }
    Ok(())
}

/// Click at a screen point through `SendInput` for a background request, for
/// controls that only take real pointer input (LibreOffice's). It neither
/// raises nor activates `target`, so it fails when another window covers the
/// point. The real pointer moves there and back.
pub fn send_click_synthesized_background(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
) -> Result<()> {
    let target = pointer_target(target)?;
    if !unsafe { crate::input::inject::target_visible_at_point(target, sx, sy) } {
        bail!(
            "the target is occluded by another window at ({sx},{sy}), and a background click \
             does not raise it"
        );
    }
    let mut prev_cursor = POINT::default();
    let _ = unsafe { GetCursorPos(&mut prev_cursor) };
    let result = {
        let _noactivate = crate::input::NoActivateGuard::arm(target);
        press_at(sx, sy, count, button, &[], Duration::from_millis(40))
    };
    let _ = unsafe { SetCursorPos(prev_cursor.x, prev_cursor.y) };
    result
}

/// A pointer event at a screen point, or at the pointer when `at` is `None`.
///
/// Absolute coordinates always span the whole virtual desktop (`VIRTUALDESK`);
/// without that flag they cover the primary monitor only. The math is in
/// `crate::virtualdesk`, where tests on any platform cover it (issue #1979 has
/// the case of a monitor left of the primary one).
fn pointer_event(at: Option<(i32, i32)>, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    let (dx, dy, position) = match at {
        Some((sx, sy)) => {
            let (vd_x, vd_y, vd_w, vd_h) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
                )
            };
            let (dx, dy) =
                crate::virtualdesk::to_virtualdesk_absolute(sx, sy, vd_x, vd_y, vd_w, vd_h);
            (dx, dy, MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)
        }
        None => (0, 0, MOUSE_EVENT_FLAGS(0)),
    };
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: flags | position,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn button_flags(button: &str) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match button {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    }
}

/// Press and release `button` `count` times at a screen point, with the named
/// modifiers held, then wait `settle` for the window there to process it.
fn press_at(
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
    modifiers: &[&str],
    settle: Duration,
) -> Result<()> {
    let (down_flag, up_flag) = button_flags(button);
    // Move the pointer first, so the window's hover state matches; the move
    // event gives Chromium's input filter a coordinated move before the press.
    let _ = unsafe { SetCursorPos(sx, sy) };

    // Modifiers go through the system input queue, so apps that poll
    // GetKeyState (WPF, Chromium) see them held.
    let (mod_downs, mod_ups) = crate::input::keyboard::modifier_hold_inputs(modifiers);
    let mut sent_ok = true;
    if !mod_downs.is_empty() {
        let sent = crate::input::send_input(&mod_downs);
        sent_ok = sent as usize == mod_downs.len();
        sleep(Duration::from_millis(5));
    }

    let count = count.max(1);
    for i in 0..count {
        if !sent_ok {
            break;
        }
        // Only the move record carries absolute coordinates. Button-only
        // records act at the current pointer position; adding ABSOLUTE to
        // them can prevent retained-mode controls from seeing the press.
        let events = [
            pointer_event(Some((sx, sy)), MOUSEEVENTF_MOVE),
            pointer_event(None, down_flag),
            pointer_event(None, up_flag),
        ];
        let sent = crate::input::send_input(&events);
        if sent as usize != events.len() {
            sent_ok = false;
            break;
        }
        if i + 1 < count {
            sleep(Duration::from_millis(80));
        }
    }

    if !mod_ups.is_empty() {
        let released = crate::input::send_input(&mod_ups);
        if released as usize != mod_ups.len() {
            // A second release attempt is safe and reduces the chance of a
            // partially inserted chord leaving system modifier state held.
            let _ = crate::input::send_input(&mod_ups);
            sent_ok = false;
        }
    }
    sleep(settle);
    if !sent_ok {
        bail!(
            "SendInput inserted fewer modifier or mouse events than expected for the \
             click."
        );
    }
    Ok(())
}

/// Press, move and release through `SendInput`: the `drag` tool's
/// `delivery_mode:"foreground"` path.
///
/// A posted `WM_LBUTTONDOWN` / `WM_MOUSEMOVE` stream does not update the
/// per-thread keyboard state that `GetKeyState(VK_LBUTTON)` reads, so
/// frameworks that poll the button during a drag (WPF's `Thumb`, through
/// `Mouse.LeftButton`) never see it held and the drag does nothing. `SendInput`
/// goes through the system input queue, which updates it.
///
/// `target` is brought to the front first and must own the start point; the
/// caller gives the foreground back. `None` is a desktop-scope drag: the
/// points mean whatever is on the screen there, and nothing is raised.
#[allow(clippy::too_many_arguments)]
pub fn send_drag_synthesized(
    target: Option<u64>,
    sx_from: i32,
    sy_from: i32,
    sx_to: i32,
    sy_to: i32,
    duration_ms: u64,
    steps: usize,
    button: &str,
) -> Result<()> {
    let start = POINT {
        x: sx_from,
        y: sy_from,
    };
    let identity = match target {
        Some(target) => Some(activate_for_pointer(
            pointer_target(target)?,
            sx_from,
            sy_from,
        )?),
        None => {
            pointer_target(unsafe { WindowFromPoint(start) }.0 as usize as u64)?;
            None
        }
    };
    let (down_flag, up_flag) = button_flags(button);
    let steps = steps.max(1);
    let step_delay_ms = if steps > 1 {
        duration_ms / steps as u64
    } else {
        0
    };

    let mut prev_cursor = POINT::default();
    let _ = unsafe { GetCursorPos(&mut prev_cursor) };
    let send = |events: &[INPUT]| crate::input::send_input(events) as usize == events.len();

    // SetCursorPos and MOUSEEVENTF_MOVE in lockstep, so both the visible
    // pointer and the system input queue follow the same path: WPF's drag
    // handler reads GetKeyState during each move event.
    let _ = unsafe { SetCursorPos(sx_from, sy_from) };
    let from = Some((sx_from, sy_from));
    if !send(&[
        pointer_event(from, MOUSEEVENTF_MOVE),
        pointer_event(from, down_flag),
    ]) {
        // The press may be the part that got in.
        let _ = send(&[pointer_event(None, up_flag)]);
        let _ = unsafe { SetCursorPos(prev_cursor.x, prev_cursor.y) };
        bail!("SendInput did not insert the start of the drag");
    }
    if let Some(identity) = identity {
        sleep(PRESS_CHECK);
        let actual = unsafe { GetForegroundWindow() }.0 as usize as u64;
        if !crate::win32::foreground_matches_target_or_owned_window(identity, actual) {
            let _ = send(&[pointer_event(None, up_flag)]);
            let _ = unsafe { SetCursorPos(prev_cursor.x, prev_cursor.y) };
            bail!(
                "foreground_unavailable: the target lost the foreground to window_id {actual} \
                 right after the drag's button press, so the press may have reached another \
                 window; the button was released there and nothing was dragged"
            );
        }
    }
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let x = sx_from + ((sx_to - sx_from) as f64 * t).round() as i32;
        let y = sy_from + ((sy_to - sy_from) as f64 * t).round() as i32;
        let _ = unsafe { SetCursorPos(x, y) };
        let _ = send(&[pointer_event(Some((x, y)), MOUSEEVENTF_MOVE)]);
        if step_delay_ms > 0 {
            sleep(Duration::from_millis(step_delay_ms));
        }
    }
    let released = send(&[pointer_event(Some((sx_to, sy_to)), up_flag)])
        || send(&[pointer_event(None, up_flag)]);

    sleep(if target.is_some() {
        ACTIVE_SETTLE
    } else {
        Duration::from_millis(40)
    });
    let _ = unsafe { SetCursorPos(prev_cursor.x, prev_cursor.y) };
    if !released {
        bail!("SendInput did not insert the button release at the end of the drag");
    }
    Ok(())
}

/// Standard wheel notch delta. A `mouseData` value of `±WHEEL_DELTA` is one
/// detent of the physical mouse wheel.
const WHEEL_DELTA: i32 = 120;

/// Compute the `MOUSEINPUT::mouseData` value for a wheel event of `ticks`
/// detents. Positive ticks = wheel forward/up (vertical) or right (horizontal);
/// negative = down / left. `mouseData` is a `u32` field carrying a signed
/// 32-bit delta, so we compute as `i32` then bit-cast to `u32` (this is what
/// the Win32 docs mean by "the value is a multiple of WHEEL_DELTA").
///
/// Factored out of [`send_wheel_synthesized`] so the sign/magnitude encoding is
/// unit-testable without a live display / `SendInput`.
fn wheel_mouse_data(ticks: i32) -> u32 {
    (WHEEL_DELTA * ticks) as u32
}

/// Synthesize a single mouse-wheel event at screen coordinates `(sx, sy)` via
/// `SendInput`.
///
/// `ticks` encodes both magnitude and direction: positive scrolls up
/// (vertical) / right (horizontal), negative scrolls down / left, matching the
/// `MOUSEEVENTF_WHEEL` / `MOUSEEVENTF_HWHEEL` convention where
/// `mouseData = WHEEL_DELTA * ticks`.
///
/// Windows routes the wheel to the window under the pointer, not to the
/// foreground window. So `target` is brought to the front first and must own
/// the point, and the pointer goes there for the event and back afterward. The
/// caller gives the foreground back. `None` is a desktop-scope scroll: it goes
/// to whatever is at the point, and nothing is raised.
pub fn send_wheel_synthesized(
    target: Option<u64>,
    sx: i32,
    sy: i32,
    ticks: i32,
    horizontal: bool,
) -> Result<()> {
    if let Some(target) = target {
        activate_for_pointer(pointer_target(target)?, sx, sy)?;
    }
    let mut wheel = pointer_event(
        None,
        if horizontal {
            MOUSEEVENTF_HWHEEL
        } else {
            MOUSEEVENTF_WHEEL
        },
    );
    wheel.Anonymous.mi.mouseData = wheel_mouse_data(ticks);

    let mut prev_cursor = POINT::default();
    let _ = unsafe { GetCursorPos(&mut prev_cursor) };
    let _ = unsafe { SetCursorPos(sx, sy) };
    let sent = crate::input::send_input(&[wheel]);
    if sent == 1 {
        sleep(if target.is_some() {
            ACTIVE_SETTLE
        } else {
            Duration::from_millis(20)
        });
    }
    let _ = unsafe { SetCursorPos(prev_cursor.x, prev_cursor.y) };
    if sent != 1 {
        bail!("SendInput did not insert the wheel event");
    }
    Ok(())
}

/// Return the current foreground window for desktop-scope keyboard and drag
/// operations, which intentionally target whatever the user can currently see.
pub fn foreground_window() -> Result<u64> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        bail!("no foreground window is available");
    }
    Ok(hwnd.0 as u64)
}

/// Move the real OS pointer to a desktop coordinate.
pub fn move_cursor_desktop(x: i32, y: i32) -> Result<()> {
    unsafe { SetCursorPos(x, y) }
        .map_err(|error| anyhow::anyhow!("SetCursorPos({x}, {y}) failed: {error}"))
}

/// Classify a `WM_NCHITTEST` result into the non-client regions where a
/// posted-message drag can NEVER work: the OS handles caption and border
/// drags with its interactive move/resize modal loop
/// (`WM_NCLBUTTONDOWN` → `DefWindowProc` → `WM_SYSCOMMAND SC_MOVE/SC_SIZE`),
/// which only real pointer input off the system input queue can drive.
/// Posted `WM_MOUSEMOVE` streams are simply discarded, so background
/// delivery must refuse with `background_unavailable` instead of reporting
/// a success that moved nothing.
pub fn classify_nc_move_resize_hit(hit: isize) -> Option<&'static str> {
    // Constant values per winuser.h; kept as literals because the windows
    // crate exposes hit-test codes as u32 while SendMessage returns LRESULT.
    match hit {
        2 => Some("caption / title bar"), // HTCAPTION
        4 => Some("size box"),            // HTGROWBOX / HTSIZE
        10..=17 => Some("resize border"), // HTLEFT..HTBOTTOMRIGHT
        _ => None,
    }
}

/// Screen-coordinate `WM_NCHITTEST` against the drag target's top-level
/// window. Returns the human-readable region name when the point falls on a
/// caption / resize border (the regions a posted drag cannot actuate), else
/// `None`. Uses `SendMessageTimeoutW(SMTO_ABORTIFHUNG)` so a hung target
/// cannot wedge the daemon; timeouts fail open (`None`) — the posted drag
/// then proceeds exactly as before this check existed.
pub fn non_client_move_resize_hit(root: u64, sx: i32, sy: i32) -> Option<&'static str> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_NCHITTEST,
    };
    if root == 0 {
        return None;
    }
    let hwnd = HWND(root as *mut _);
    // Hit-test the top-level frame: the caption belongs to the root window
    // even when the caller resolved a child HWND as the drag target.
    let top = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let top = if top.0.is_null() { hwnd } else { top };
    // WM_NCHITTEST takes SCREEN coordinates packed in LPARAM (signed 16-bit
    // each — correct for any virtual-desktop position within ±32767).
    let lp = LPARAM((((sy as i16 as u16 as u32) << 16) | (sx as i16 as u16 as u32)) as isize);
    let mut result: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            top,
            WM_NCHITTEST,
            WPARAM(0),
            lp,
            SMTO_ABORTIFHUNG,
            200, // ms — a live window answers this in microseconds
            Some(&mut result),
        )
    };
    if ok.0 == 0 {
        return None; // timed out / hung target: fail open, post as before
    }
    classify_nc_move_resize_hit(result as isize)
}

#[cfg(test)]
mod nc_hit_tests {
    use super::classify_nc_move_resize_hit;

    #[test]
    fn caption_and_borders_refuse_posted_drags_client_area_does_not() {
        assert_eq!(
            classify_nc_move_resize_hit(2), // HTCAPTION
            Some("caption / title bar")
        );
        assert_eq!(classify_nc_move_resize_hit(4), Some("size box")); // HTGROWBOX
        for border in 10..=17 {
            // HTLEFT..HTBOTTOMRIGHT
            assert_eq!(classify_nc_move_resize_hit(border), Some("resize border"));
        }
        assert_eq!(classify_nc_move_resize_hit(1), None); // HTCLIENT
        assert_eq!(classify_nc_move_resize_hit(0), None); // HTNOWHERE
        assert_eq!(classify_nc_move_resize_hit(3), None); // HTSYSMENU (click, not drag-move)
        assert_eq!(classify_nc_move_resize_hit(-1), None); // HTERROR
        assert_eq!(classify_nc_move_resize_hit(18), None); // HTBORDER (non-resizable edge)
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::{posted_press_message, wheel_mouse_data};
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONDBLCLK, WM_LBUTTONDOWN};

    #[test]
    fn posted_double_click_uses_the_win32_double_click_message() {
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 0, true),
            WM_LBUTTONDOWN
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 1, true),
            WM_LBUTTONDBLCLK
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 2, true),
            WM_LBUTTONDOWN
        );
        assert_eq!(
            posted_press_message(WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, 1, false),
            WM_LBUTTONDOWN
        );
    }

    #[test]
    fn wheel_data_is_signed_wheel_delta_per_tick_bit_cast_to_u32() {
        // +ticks scroll up / right; -ticks down / left. The signed notch count
        // is carried as a two's-complement u32 in `mouseData`.
        for (ticks, expected) in [
            (0, 0u32),
            (1, 120),
            (3, 360),
            (-1, 0xFFFF_FF88),
            (-3, 0xFFFF_FE98),
        ] {
            assert_eq!(wheel_mouse_data(ticks), expected, "ticks={ticks}");
        }
    }
}
