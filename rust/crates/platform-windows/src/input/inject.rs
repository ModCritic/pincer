//! Universal background mouse actuator: coordinate-routed pen/touch injection
//! that delivers a click or drag to whatever window sits under a screen point
//! **without** `SetForegroundWindow`. Whether the user's mouse cursor moves
//! depends on that window; see [`inject_click_screen`].
//!
//! Why this exists: the PostMessage path (`mouse::post_click`) is invisible and
//! never raises, but Chromium/Electron/GTK/WPF content silently ignore posted
//! synthetic `WM_*BUTTON` messages — their input arrives through the *system
//! input queue*, not the per-window message queue. The other way to reach them is
//! a foreground click (SendInput after bringing the window to the front), which
//! the user sees as a flash.
//!
//! Touch injection routes by coordinate through the system input queue (so
//! Chromium et al. accept it; the OS promotes it to `WM_*BUTTON` for legacy
//! Win32 windows that don't consume `WM_POINTER`), and (per the RE in
//! upstream's `docs/windows-background-input-re-plan.md` §4.4) the kernel injection path
//! (`NtUserInjectMouseInput`/`NtUserInjectTouchInput`) gates only on a
//! per-process injection-enable, NOT on the target being foreground. The one
//! residual is that a tap on an *inactive* top-level window can still trigger
//! click-activation; we contain that with `NoActivateGuard` (WS_EX_NOACTIVATE)
//! plus a `force_foreground_attached(prev_fg)` re-assertion of the USER's
//! foreground afterward. Per the macOS-aligned contract a background actuation
//! never raises/restacks the target: when coordinate-routed input can't reach
//! it (occluded at the point), the caller returns `background_unavailable`
//! rather than raising it (see `target_visible_at_point`).
//!
//! Scope: left and right clicks of any count (pen taps, with the barrel button
//! held for right) and drags (touch for left, barrel pen for right). Middle has
//! no pen or touch mapping, so those calls return an error.

use crate::foreground_return::{
    ForegroundReturns, MenuWatch, Pressed, ReturnAfter, ReturnStep, Ticket, MENU_APPEARS,
    RETURN_ATTEMPTS,
};
use anyhow::{bail, Result};
use core::ffi::c_void;
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, GetAsyncKeyState, SendInput, INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_ESCAPE, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RBUTTON, VK_RWIN, VK_TAB,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
    POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, IsWindow, LockSetForegroundWindow, SendMessageTimeoutW, SetCursorPos,
    SetForegroundWindow, SetWindowLongPtrW, WindowFromPoint, GA_ROOT, GWL_EXSTYLE, LSFW_LOCK,
    LSFW_UNLOCK, PT_PEN, PT_TOUCH, SMTO_ABORTIFHUNG, WM_NULL, WS_EX_NOACTIVATE,
};

#[derive(Default)]
struct ForegroundLockState {
    holders: usize,
    locked: bool,
}

static FOREGROUND_LOCK_STATE: Mutex<ForegroundLockState> = Mutex::new(ForegroundLockState {
    holders: 0,
    locked: false,
});

/// Prevent other processes from taking the foreground during a background
/// launch. Windows automatically clears this lock on genuine user input; Drop
/// still balances the documented unlock call and overlapping driver launches.
pub struct ForegroundLockGuard {
    held: bool,
}

impl ForegroundLockGuard {
    pub fn acquire() -> Self {
        let mut state = FOREGROUND_LOCK_STATE.lock().unwrap();
        if state.holders == 0 {
            state.locked = unsafe { LockSetForegroundWindow(LSFW_LOCK) }.is_ok();
            if state.locked {
                tracing::debug!(target: "launch_app.focus_lock", "locked foreground changes during background launch");
            } else {
                tracing::warn!(target: "launch_app.focus_lock", "could not lock foreground changes during background launch");
            }
        }
        if state.locked {
            state.holders += 1;
        }
        Self { held: state.locked }
    }

    pub fn acquired(&self) -> bool {
        self.held
    }
}

impl Drop for ForegroundLockGuard {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        let mut state = FOREGROUND_LOCK_STATE.lock().unwrap();
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 {
            let _ = unsafe { LockSetForegroundWindow(LSFW_UNLOCK) };
            state.locked = false;
            tracing::debug!(target: "launch_app.focus_lock", "unlocked foreground changes after background launch");
        }
    }
}

/// Bring `target` to the foreground using the AttachThreadInput trick, which
/// inherits the current foreground thread's FG-lock token so the swap is
/// honored even on a foreground-locked session without UIAccess (mirrors the
/// `bring_to_front` tool). Single attach, no retry loop — bounded. Returns
/// whether `target` actually became foreground.
pub(crate) unsafe fn force_foreground_attached(target: HWND) -> bool {
    let cur = GetForegroundWindow();
    if cur == target {
        return true;
    }
    let my_tid = GetCurrentThreadId();
    let mut pid = 0u32;
    let cur_tid = GetWindowThreadProcessId(cur, Some(&mut pid));
    let attached = cur_tid != 0 && cur_tid != my_tid;
    if attached {
        let _ = AttachThreadInput(my_tid, cur_tid, true);
    }
    let _ = SetForegroundWindow(target);
    if attached {
        let _ = AttachThreadInput(my_tid, cur_tid, false);
    }
    note_raise();
    GetForegroundWindow() == target
}

/// When Pincer last changed which window is in front.
static LAST_RAISE: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn note_raise() {
    *LAST_RAISE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
}

/// Sleep until `wait` has passed since Pincer last changed which window is in
/// front, whichever call did it.
pub(crate) fn wait_after_raise(wait: Duration) {
    let last = *LAST_RAISE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(rest) = last.and_then(|at| wait.checked_sub(at.elapsed())) {
        sleep(rest);
    }
}

/// Whether the thread of `window` handles messages. Attaching to the input
/// queue of one that does not could block Pincer for as long.
fn answers(window: HWND) -> bool {
    let answered = unsafe {
        SendMessageTimeoutW(
            window,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            100,
            None,
        )
    };
    answered.0 != 0
}

/// Move `target` above the other normal windows without changing which window
/// has the foreground. For a target that has the foreground but is covered:
/// activating it again changes nothing.
pub(crate) fn raise_in_window_order(target: HWND) {
    let my_tid = unsafe { GetCurrentThreadId() };
    let target_tid = unsafe { GetWindowThreadProcessId(target, None) };
    let attached = target_tid != 0
        && target_tid != my_tid
        && answers(target)
        && unsafe { AttachThreadInput(my_tid, target_tid, true) }.as_bool();
    let _ = unsafe { BringWindowToTop(target) };
    if attached {
        let _ = unsafe { AttachThreadInput(my_tid, target_tid, false) };
    }
    note_raise();
}

static FOREGROUND_RETURNS: Mutex<ForegroundReturns> = Mutex::new(ForegroundReturns::new());

fn foreground_returns() -> std::sync::MutexGuard<'static, ForegroundReturns> {
    FOREGROUND_RETURNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The window that has to get the foreground back after a foreground action on
/// `target` (0 for a launch, whose window does not exist yet), or 0 for none.
/// That is the window in front, unless an earlier action put that one there
/// and is still giving the foreground back. When it is `target` itself, or the
/// window whose open menu `target` is, there is nothing to give back, and a return would only take the foreground from a
/// dialog the action opened. Call it before [`force_foreground_assisted`],
/// which ends the earlier return.
pub(crate) fn foreground_to_return_to(target: u64) -> usize {
    // While the foreground moves, no window has it for some milliseconds (up
    // to 10 on GitHub's Windows Server 2025 and Windows 11 ARM64 machines,
    // 2026-12-25). An earlier action may be giving it back right now.
    let deadline = Instant::now() + Duration::from_millis(100);
    while unsafe { GetForegroundWindow() }.0.is_null() && Instant::now() < deadline {
        sleep(Duration::from_millis(2));
    }
    let front = unsafe { GetForegroundWindow() }.0 as usize;
    let front_pid = crate::win32::window_owner_pid(front as u64).unwrap_or_default();
    let owed = foreground_returns().owed(front, front_pid, |root| {
        crate::win32::is_descendant(front_pid, root)
    });
    let prior = if unsafe { IsWindow(HWND(owed as *mut _)) }.as_bool() {
        owed
    } else {
        front
    };
    let own_menu = prior == front
        && crate::input::is_open_popup_of(HWND(front as *mut _), HWND(target as usize as *mut _));
    if prior as u64 == target || own_menu {
        0
    } else {
        prior
    }
}

/// What to watch for the menu that a right click on `target` is about to open.
pub(crate) fn watch_for_menu(target: HWND) -> MenuWatch {
    MenuWatch {
        window: target.0 as usize,
        known: crate::input::open_popups(target),
    }
}

/// The menu that a running return from `pid` waits for.
pub(crate) fn held_menu(pid: u32) -> Option<MenuWatch> {
    foreground_returns().menu_of(pid)
}

/// The menu `watch` is about, if it is open now.
pub(crate) fn open_menu(watch: &MenuWatch) -> Option<u64> {
    crate::input::open_popups(HWND(watch.window as *mut _))
        .into_iter()
        .find(|popup| !watch.known.contains(popup))
        .map(|popup| popup as u64)
}

/// The same, with some time for the menu to open.
pub(crate) fn wait_for_menu(watch: &MenuWatch) -> Option<u64> {
    let deadline = Instant::now() + MENU_APPEARS;
    loop {
        let menu = open_menu(watch);
        if menu.is_some() || Instant::now() >= deadline {
            return menu;
        }
        sleep(Duration::from_millis(10));
    }
}

/// Keeps all returns from acting while it exists.
pub(crate) struct ReturnPause(());

impl ReturnPause {
    /// For a key to `target`, when `target` has the foreground and a return
    /// leaves it there because a right click's menu is open. That key needs no
    /// activation, and giving the foreground back after it would close the
    /// menu, so the return goes on instead of ending. `None` otherwise.
    pub(crate) fn for_open_menu(target: HWND) -> Option<Self> {
        foreground_returns().pause();
        let pause = Self(());
        let menu_is_open = unsafe { GetForegroundWindow() } == target
            && crate::win32::window_owner_pid(target.0 as usize as u64)
                .and_then(held_menu)
                .is_some_and(|watch| open_menu(&watch).is_some());
        menu_is_open.then_some(pause)
    }
}

impl Drop for ReturnPause {
    fn drop(&mut self) {
        foreground_returns().resume();
    }
}

/// The window to bring to the front for input to `target`: the one in front
/// when `target` is a menu or drop-down open over it. Activating the menu
/// itself would close it.
pub(crate) fn window_to_activate(target: HWND) -> HWND {
    let front = unsafe { GetForegroundWindow() };
    if crate::input::is_open_popup_of(front, target) {
        front
    } else {
        target
    }
}

/// Ask Windows once to give the foreground to `prior`. From the second attempt
/// on this first presses a key that no application uses: that makes Pincer the
/// sender of the last input, one of the conditions Windows has for this change.
/// When Windows had refused the plain request, it granted this one 13 of 13
/// times, and one with `AttachThreadInput` 1 of 14 times (GitHub's Windows
/// Server 2025 and Windows 11 ARM64 machines, 2026-12-25).
pub(crate) fn try_give_foreground(prior: HWND, attempt: u32) {
    if attempt > 0 {
        press_no_name_key();
    }
    let _ = unsafe { SetForegroundWindow(prior) };
    note_raise();
    tracing::debug!(
        target: "launch_app.focus_restore",
        "attempt {attempt} to give the foreground back to {prior:?}: {:?} has it",
        unsafe { GetForegroundWindow() }
    );
}

fn press_no_name_key() {
    const VK_NONAME: u8 = 0xFC;
    unsafe {
        keybd_event(VK_NONAME, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(VK_NONAME, 0, KEYEVENTF_KEYUP, 0);
    }
}

/// When Pincer last sent keys or mouse buttons itself.
static LAST_OWN_INPUT: Mutex<Option<Instant>> = Mutex::new(None);

/// Pincer is sending keys or mouse buttons, so they are not the user's.
fn note_own_input() {
    *LAST_OWN_INPUT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
}

/// `SendInput`, for Pincer's own keys and mouse events. Returns how many were
/// inserted.
pub(crate) fn send_input(events: &[INPUT]) -> u32 {
    note_own_input();
    unsafe { SendInput(events, std::mem::size_of::<INPUT>() as i32) }
}

/// `InjectSyntheticPointerInput` for one pen or touch event. Windows can turn
/// it into a mouse button.
unsafe fn inject_pointer(
    device: HSYNTHETICPOINTERDEVICE,
    event: POINTER_TYPE_INFO,
) -> windows::core::Result<()> {
    note_own_input();
    InjectSyntheticPointerInput(device, &[event])
}

/// Whether the user pressed something since the last call that can bring
/// another app than that of the window `prior` to the front. It also sees a key
/// or button that is up again, unless another program asked Windows about it
/// first. The answer is no for a moment after Pincer's own input.
pub(crate) fn user_goes_elsewhere(prior: usize) -> bool {
    let pressed = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(key.0)) } != 0;
    // Every key is read each time, since reading one clears its "pressed
    // since" bit.
    let left = pressed(VK_LBUTTON);
    let right = pressed(VK_RBUTTON);
    let left_windows = pressed(VK_LWIN);
    let right_windows = pressed(VK_RWIN);
    let mut now = Pressed {
        alt: pressed(VK_MENU),
        tab: pressed(VK_TAB),
        escape: pressed(VK_ESCAPE),
        windows_key: left_windows || right_windows,
        mouse_button: left || right,
        over_own_app: false,
    };
    let own = LAST_OWN_INPUT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some_and(|at| at.elapsed() < Duration::from_millis(100));
    if own {
        return false;
    }
    if now.mouse_button {
        let mut at = POINT::default();
        let _ = unsafe { GetCursorPos(&mut at) };
        let under = unsafe { WindowFromPoint(at) };
        let owner = |window: usize| crate::win32::window_owner_pid(window as u64);
        now.over_own_app = owner(under.0 as usize) == owner(prior);
    }
    now.switches_apps()
}

/// Whether `window` is a part of Windows that people switch apps with: the
/// taskbar, the Alt+Tab list, Start or Search.
pub(crate) fn is_app_switcher(window: HWND) -> bool {
    matches!(
        crate::input::delivery::read_class_name(window.0 as usize as u64).as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
            | "TaskSwitcherWnd"
            | "ForegroundStaging"
            | "Windows.UI.Core.CoreWindow"
    )
}

/// Give the foreground back to `prior` right away after an action on a window
/// of `from_pid`, and return whether it has it. `SetForegroundWindow` alone
/// left the target in front after 1 of 3 typing calls on GitHub's Windows 11
/// ARM64 machine (2026-12-25), so this checks and tries again. It does nothing
/// while another app has the foreground: the user went there, or the action
/// opened it.
pub(crate) fn give_foreground_back(prior: HWND, from_pid: u32) -> bool {
    let settled = || {
        let front = unsafe { GetForegroundWindow() };
        if front == prior {
            return Some(true);
        }
        crate::win32::window_owner_pid(front.0 as usize as u64)
            .filter(|pid| *pid != from_pid)
            .map(|_| false)
    };
    for attempt in 0..RETURN_ATTEMPTS {
        if let Some(has_it) = settled() {
            return has_it;
        }
        try_give_foreground(prior, attempt);
        let deadline = Instant::now() + Duration::from_millis(60);
        while Instant::now() < deadline {
            if let Some(has_it) = settled() {
                return has_it;
            }
            sleep(Duration::from_millis(5));
        }
    }
    false
}

/// End the returns that would take the foreground from `target`'s process.
/// One that is acting right now finishes its step first.
pub(crate) fn stop_foreground_return_from(target: HWND) {
    let pid = crate::win32::window_owner_pid(target.0 as usize as u64).unwrap_or_default();
    foreground_returns().activate(pid, |root| crate::win32::is_descendant(pid, root));
}

/// A foreground return that a later foreground action can stop.
pub(crate) struct ForegroundReturn(Ticket);

impl ForegroundReturn {
    /// Start giving the foreground back to `prior` when `from_pid` has it.
    pub(crate) fn begin(
        prior: usize,
        from_pid: u32,
        after: ReturnAfter,
        menu: Option<MenuWatch>,
    ) -> Self {
        Self(foreground_returns().begin(prior, from_pid, after, menu))
    }

    /// Run `step`, or return `None` when a later action took over. That action
    /// waits for a step that is already running, so a step never undoes an
    /// activation newer than its check. The same holds for a [`ReturnPause`].
    pub(crate) fn step(&self, step: impl FnOnce() -> ReturnStep) -> Option<ReturnStep> {
        let returns = foreground_returns();
        if !returns.is_running(self.0) {
            return None;
        }
        if returns.is_paused() {
            return Some(ReturnStep::Watch);
        }
        Some(step())
    }

    /// The user went to `window`, which gets the foreground back from now on.
    pub(crate) fn follow_user(&self, window: usize) {
        foreground_returns().follow_user(self.0, window);
    }
}

impl Drop for ForegroundReturn {
    fn drop(&mut self) {
        foreground_returns().finish(self.0);
    }
}

/// Retry an explicit visible foreground transition after a reserved no-name
/// key grants this process the most-recent-input token. The key has no
/// application meaning; the retry count keeps the transition bounded. An
/// earlier action's return from the same app stops first, or it would undo
/// this.
pub(crate) unsafe fn force_foreground_assisted(target: HWND) -> (bool, bool) {
    stop_foreground_return_from(target);
    if unsafe { force_foreground_attached(target) } {
        return (true, false);
    }

    press_no_name_key();
    for _ in 0..3 {
        if unsafe { force_foreground_attached(target) } {
            return (true, true);
        }
        sleep(Duration::from_millis(25));
    }
    (false, true)
}

/// RAII guard that keeps a click from activating a specific target window for
/// the duration of an actuation, by adding the `WS_EX_NOACTIVATE` extended
/// style to its top-level window.
///
/// Why this and not a global foreground-lock: our own injected/posted input
/// (or a UIA-Invoke) legitimizes the target's foreground claim, so even a
/// maxed `SPI_*FOREGROUNDLOCKTIMEOUT` won't stop the steal. With
/// `WS_EX_NOACTIVATE` a click does not bring the window to the foreground,
/// while the window still RECEIVES the click/key. It does not stop an explicit
/// `SetForegroundWindow`, which Microsoft's extended-window-styles page gives
/// as the way to activate such a window. In the Windows 10 21H2 VM
/// (2026-12-11), a WPF window's `SetForegroundWindow` on itself and Pincer's
/// cross-process `bring_to_front` both activated a window with the style,
/// while WPF's `UIElement.Focus()` did not (it did without the style). So it
/// covers that WPF self-activation, which the EnableWindow/UWP bypass does
/// not; for an explicit self-`SetForegroundWindow` (Chromium's click handler)
/// callers re-assert the user's foreground afterward. It is per-window (no
/// session side effects) and reversed on drop.
pub struct NoActivateGuard {
    // Store the handle as an integer so the guard is `Send` and can be held
    // across `.await` in the async tools.
    root_addr: isize,
    applied: bool,
}

impl NoActivateGuard {
    /// Arm on the top-level (GA_ROOT) ancestor of `hwnd`.
    pub fn arm(hwnd: HWND) -> Self {
        unsafe {
            let root = {
                let r = GetAncestor(hwnd, GA_ROOT);
                if r.0.is_null() {
                    hwnd
                } else {
                    r
                }
            };
            let prev = GetWindowLongPtrW(root, GWL_EXSTYLE);
            let want = WS_EX_NOACTIVATE.0 as isize;
            // Apply WS_EX_NOACTIVATE if not already set (prev can be 0, so don't
            // gate on it — we just need to check the bit and set it if absent).
            let applied = (prev & want) == 0 && {
                SetWindowLongPtrW(root, GWL_EXSTYLE, prev | want);
                // Confirm it took (cross-process SetWindowLongPtr can be denied
                // by UIPI on higher-integrity targets).
                (GetWindowLongPtrW(root, GWL_EXSTYLE) & want) != 0
            };
            Self {
                root_addr: root.0 as isize,
                applied,
            }
        }
    }
}

impl Drop for NoActivateGuard {
    fn drop(&mut self) {
        if self.applied {
            unsafe {
                let root = HWND(self.root_addr as *mut _);
                let current = GetWindowLongPtrW(root, GWL_EXSTYLE);
                let noactivate = WS_EX_NOACTIVATE.0 as isize;
                // Clear only the bit this guard added. Restoring the full
                // captured value can clobber unrelated style changes the app
                // made while the background action was in flight.
                SetWindowLongPtrW(root, GWL_EXSTYLE, current & !noactivate);
            }
        }
    }
}

/// PEN_FLAG_BARREL (winuser.h) — pen barrel button held == secondary (right)
/// button. `penFlags` is a raw u32 in the bindings, so use the literal.
const PEN_FLAG_BARREL: u32 = 0x00000001;

// (Removed ZorderGuard.) The macOS-aligned contract forbids a `background`
// actuation from raising/restacking the target: coordinate-routed pen/touch
// only lands on the topmost VISIBLE window, so an occluded target is reported
// as `background_unavailable` (see `target_visible_at_point`) and the agent
// escalates to `delivery_mode:"foreground"` instead of the driver raising it.

/// `count` down→up **pen** taps at screen `(sx, sy)`. When `barrel` is set the
/// pen's barrel button is held for the contact. Windows' pen-to-mouse promotion
/// turns a barrel tap into a right click; a window that handles pen messages
/// itself gets the barrel flag in the pen info. One synthetic pen device is
/// created for the call and destroyed after its last tap.
fn pen_taps(sx: i32, sy: i32, barrel: bool, count: usize) -> Result<()> {
    unsafe {
        let dev = CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT)
            .map_err(|e| anyhow::anyhow!("CreateSyntheticPointerDevice(PEN): {e}"))?;
        let pen_flags = if barrel { PEN_FLAG_BARREL } else { 0 };
        let mk = |flags| POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 {
                penInfo: POINTER_PEN_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_PEN,
                        pointerId: 0,
                        pointerFlags: flags,
                        sourceDevice: HANDLE::default(),
                        hwndTarget: HWND::default(),
                        ptPixelLocation: POINT { x: sx, y: sy },
                        ..Default::default()
                    },
                    penFlags: pen_flags,
                    penMask: 0,
                    pressure: 512,
                    rotation: 0,
                    tiltX: 0,
                    tiltY: 0,
                },
            },
        };
        let down = mk(POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT);
        let up = mk(POINTER_FLAG_UP);
        // Reuse the SAME synthetic device for every tap. A double/triple click
        // is two/three down-up cycles from one digitizer; creating a fresh
        // device per tap (the old loop) fails the next
        // CreateSyntheticPointerDevice in quick succession — which is exactly
        // why background double_click on Chromium errored. See #1984.
        let mut result: Result<()> = Ok(());
        let n = count.max(1);
        for i in 0..n {
            let r1 = inject_pointer(dev, down);
            sleep(Duration::from_millis(25));
            let r2 = inject_pointer(dev, up);
            if let Err(e) = r1.and(r2) {
                result = Err(anyhow::anyhow!("InjectSyntheticPointerInput(pen): {e}"));
                break;
            }
            if i + 1 < n {
                sleep(Duration::from_millis(70));
            }
        }
        let _ = DestroySyntheticPointerDevice(dev);
        result?;
    }
    Ok(())
}

/// Inject a click at **screen** coordinates `(sx, sy)`, routed by the system to
/// whatever window is under that point, without a foreground swap. The target
/// is held non-activatable ([`NoActivateGuard`]) for the taps, then the user's
/// foreground is restored.
///
/// Whether the user's cursor moves depends on the window under the point. One
/// that handles the pen's `WM_POINTER*` messages itself gets no mouse messages,
/// and the cursor stays where the user left it. Chromium does this for pen
/// input in its client area (`HandlePointerEventTypePen` in
/// `ui/views/win/hwnd_message_handler.cc`), except during a drag-and-drop it
/// started. One that leaves them to `DefWindowProc` gets them promoted to mouse
/// messages, and Windows moves the cursor to the tap point and leaves it there.
/// A WPF window behaved this way. Measured 2026-12-08 in a Windows 10 21H2 VM,
/// polling the cursor position in a 1 ms loop.
///
/// - `left`  → synthetic-pen primary tap (promoted to a left click for a window
///   that leaves pen messages to `DefWindowProc`).
/// - `right` → synthetic-pen tap with the barrel button held (secondary click).
/// - `middle`→ unsupported (no clean pointer mapping); returns `Err` so the
///   caller can fall back to its existing routing / structured error.
///
/// We use the same `CreateSyntheticPointerDevice`/`InjectSyntheticPointerInput`
/// path for both buttons — `InjectTouchInput` proved unreliable for left-clicks
/// on Chromium content (returned errors), whereas synthetic-pen injection lands
/// reliably and routes by coordinate with no foreground dependency.
pub fn inject_click_screen(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
) -> Result<()> {
    if target == 0 {
        bail!("inject_click_screen: null target window");
    }
    let target_h = HWND(target as *mut _);
    unsafe {
        if !IsWindow(target_h).as_bool() {
            bail!("inject_click_screen: invalid or stale target HWND");
        }
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target) {
        // Higher-integrity target: injection into its queue is blocked too.
        bail!(msg);
    }

    let barrel = match button {
        "left" => false,
        "right" => true,
        other => bail!("background injection supports left/right buttons only (got {other:?})"),
    };

    // macOS-aligned contract: a `background` actuation NEVER fronts or raises
    // (mirrors macOS CGEvent-to-pid, which never touches z-order/focus). Synthetic
    // pen/touch is coordinate-routed to the TOP-MOST VISIBLE window at the point,
    // so if the target is occluded there we'd silently click the occluder. We do
    // NOT raise to win the hit-test (that's the foreground rung's job, which the
    // agent opts into). Instead bail — the caller surfaces `background_unavailable`
    // and the agent escalates to `delivery_mode:"foreground"`.
    if unsafe { !target_visible_at_point(target_h, sx, sy) } {
        bail!(
            "background coordinate injection cannot reach this target at ({sx},{sy}) \
             — it is occluded by another window (raising it would break the \
             no-foreground contract). Escalate to delivery_mode:\"foreground\"."
        );
    }
    // Remember who the user had in front so we can re-assert it below.
    let prev_fg = unsafe { GetForegroundWindow() };
    // Make the target non-activatable for the click so click-activation can't
    // steal foreground. No z-order raise.
    let result = {
        let _noact = NoActivateGuard::arm(target_h);
        // One synthetic device does all `count` taps (single/double/triple click).
        pen_taps(sx, sy, barrel, count)
    };
    // `WS_EX_NOACTIVATE` is NOT categorical against a Chromium/Electron content
    // window that calls `SetForegroundWindow(self)` from its (async) click
    // handler. Re-assert the USER's foreground (this restores focus where the
    // user left it — it never raises the target). Short settle + repeat to win
    // the race against the async self-activation.
    unsafe {
        if result.is_ok() && !prev_fg.0.is_null() && prev_fg != target_h {
            force_foreground_attached(prev_fg);
            sleep(Duration::from_millis(12));
            force_foreground_attached(prev_fg);
        }
    }
    result
}

/// True when `target`'s top-level root is the window actually visible at screen
/// point `(sx, sy)` — i.e. coordinate-routed pen/touch there would land on it
/// rather than an occluder. Used to enforce the macOS-aligned rule that a
/// `background` actuation never raises: when this is false the injection bails
/// and the tool returns `background_unavailable` (escalate to foreground).
pub(crate) unsafe fn target_visible_at_point(target: HWND, sx: i32, sy: i32) -> bool {
    let top = WindowFromPoint(POINT { x: sx, y: sy });
    if top.0.is_null() {
        return false;
    }
    let top_root = GetAncestor(top, GA_ROOT);
    let target_root = GetAncestor(target, GA_ROOT);
    !top_root.0.is_null() && top_root == target_root
}

/// True when screen point `(x, y)` lies within `hwnd`'s window rectangle.
///
/// Guards **element_index** clicks: an element's cached center can fall outside
/// its own window when the element is scrolled out of a ScrollViewer or pushed
/// off-screen (e.g. a tall form on a small display). Tapping the raw coordinate
/// then lands on whatever is actually there — the taskbar, the desktop, another
/// window — instead of the intended element. The click tool turns a `false`
/// here into a clear error rather than clicking the wrong target. Returns `true`
/// (fail-open) when the rect can't be read, so legitimate clicks are never
/// blocked by a transient query failure.
pub fn point_in_window_bounds(hwnd: u64, x: i32, y: i32) -> bool {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    if hwnd == 0 {
        return true;
    }
    let mut r = RECT::default();
    let ok = unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut r).is_ok() };
    if !ok {
        return true;
    }
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn point_in_rect(x: i32, y: i32, left: i32, top: i32, width: i32, height: i32) -> bool {
    if width <= 0 || height <= 0 {
        return false;
    }
    let (x, y, left, top, width, height) = (
        i64::from(x),
        i64::from(y),
        i64::from(left),
        i64::from(top),
        i64::from(width),
        i64::from(height),
    );
    x >= left && x < left + width && y >= top && y < top + height
}

/// True when `(x, y)` belongs to the live Windows virtual desktop.
///
/// Unlike a fixed negative-coordinate threshold, this admits every layout the
/// OS actually reports. It also rejects the iconic `(-32000, -32000)` region
/// when a transient `IsIconic` query races with UIA/GetWindowRect state.
pub fn point_on_virtual_desktop(x: i32, y: i32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    unsafe {
        point_in_rect(
            x,
            y,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// True when `hwnd` is minimized (iconic).
///
/// Authoritative counterpart to [`point_on_virtual_desktop`]: the capture path
/// already refuses iconic windows outright (see `capture.rs`), and the input
/// path needs the same signal so an element action can fail loudly instead of
/// posting into the off-screen iconic region.
pub fn window_is_iconic(hwnd: u64) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::IsIconic;
    if hwnd == 0 {
        return false;
    }
    unsafe { IsIconic(HWND(hwnd as *mut _)).as_bool() }
}

#[cfg(test)]
mod iconic_sentinel_tests {
    use super::*;

    /// The exact rect Win32 hands back for a minimized window, as documented on
    /// the capture-path guard in `capture.rs`.
    const ICONIC_RECT: (i32, i32, i32, i32) = (-32000, -32000, -31840, -31972);

    #[test]
    fn virtual_desktop_membership_has_no_magic_negative_ceiling() {
        assert!(point_in_rect(-31920, 50, -40000, 0, 50000, 2000));
    }

    #[test]
    fn iconic_center_is_outside_an_ordinary_virtual_desktop() {
        let (left, top, right, bottom) = ICONIC_RECT;
        let (cx, cy) = ((left + right) / 2, (top + bottom) / 2);
        assert!(!point_in_rect(cx, cy, -2560, -1080, 6400, 3240));
    }

    #[test]
    fn iconic_value_on_either_axis_is_outside_the_desktop() {
        assert!(!point_in_rect(640, -32000, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(-32000, 480, -2560, -1080, 6400, 3240));
    }

    #[test]
    fn real_negative_origin_monitor_points_remain_valid() {
        for (x, y) in [
            (-1920, 0),
            (-1795, 383),
            (-2560, 0),
            (0, -1080),
            (-1920, -1080),
            (0, 0),
            (1920, 1080),
        ] {
            assert!(point_in_rect(x, y, -2560, -1080, 6400, 3240));
        }
    }

    #[test]
    fn virtual_desktop_edges_and_invalid_extents_fail_closed() {
        assert!(point_in_rect(-1795, 383, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(-2561, 383, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(3840, 0, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(0, 0, 0, 0, 0, 1080));
        assert!(!point_in_rect(0, 0, 0, 0, 1920, -1));
    }
}

/// One pen press-drag-release from screen `(sx0,sy0)` to `(sx1,sy1)`, with
/// `steps` interpolated in-contact UPDATE points between the down and the up.
/// A single synthetic pen device is created for the whole stroke. The barrel
/// button is held when `barrel` is set (secondary-button drag).
fn pen_drag(sx0: i32, sy0: i32, sx1: i32, sy1: i32, steps: usize, barrel: bool) -> Result<()> {
    unsafe {
        let dev = CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT)
            .map_err(|e| anyhow::anyhow!("CreateSyntheticPointerDevice(PEN): {e}"))?;
        let pen_flags = if barrel { PEN_FLAG_BARREL } else { 0 };
        let mk = |flags, x: i32, y: i32| POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 {
                penInfo: POINTER_PEN_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_PEN,
                        pointerId: 0,
                        pointerFlags: flags,
                        sourceDevice: HANDLE::default(),
                        hwndTarget: HWND::default(),
                        ptPixelLocation: POINT { x, y },
                        ..Default::default()
                    },
                    penFlags: pen_flags,
                    penMask: 0,
                    pressure: 512,
                    rotation: 0,
                    tiltX: 0,
                    tiltY: 0,
                },
            },
        };
        // Press at the start.
        let down = mk(
            POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
            sx0,
            sy0,
        );
        let mut res = inject_pointer(dev, down);
        // Interpolated in-contact moves so frameworks that gate drag-tracking on
        // motion (rather than a single down→up) see a continuous stroke.
        let steps = steps.max(1);
        for i in 1..=steps {
            sleep(Duration::from_millis(8));
            let t = i as f64 / steps as f64;
            let x = sx0 + ((sx1 - sx0) as f64 * t).round() as i32;
            let y = sy0 + ((sy1 - sy0) as f64 * t).round() as i32;
            let mv = mk(
                POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                x,
                y,
            );
            res = res.and(inject_pointer(dev, mv));
        }
        // Release at the end.
        sleep(Duration::from_millis(8));
        let up = mk(POINTER_FLAG_UP, sx1, sy1);
        res = res.and(inject_pointer(dev, up));
        let _ = DestroySyntheticPointerDevice(dev);
        res.map_err(|e| anyhow::anyhow!("InjectSyntheticPointerInput(pen drag): {e}"))?;
    }
    Ok(())
}

/// A **persistent** synthetic touch digitizer, created once and never
/// destroyed. This is load-bearing: a transient (per-stroke) device is gone
/// before WPF's WISP stylus stack can bind to it, so the OS falls back to
/// legacy touch→mouse promotion — which drags the user's cursor to the
/// contact. A *standing* digitizer is enumerated as a real tablet, so WPF (and
/// other stylus/pointer-aware frameworks) consume the contact as touch/stylus
/// and promote it to mouse INTERNALLY, without the OS moving the system cursor.
static TOUCH_DEV: Mutex<isize> = Mutex::new(0);

/// One **touch** press-drag-release from screen `(sx0,sy0)` to `(sx1,sy1)` with
/// `steps` interpolated in-contact moves, via the persistent [`TOUCH_DEV`].
/// The cursor behaves as it does for a pen tap (see [`inject_click_screen`]):
/// it stays put on a window that handles `WM_POINTER*` itself and moves to the
/// contact on one that leaves them to `DefWindowProc`. Serialized on the
/// single shared device (one stroke at a time across all sessions).
fn touch_drag(sx0: i32, sy0: i32, sx1: i32, sy1: i32, steps: usize) -> Result<()> {
    let mut dev_guard = TOUCH_DEV.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        // A window that leaves WM_POINTER* to DefWindowProc gets the PRIMARY
        // touch contact promoted to mouse messages, and Windows moves the system
        // cursor to the contact. Pinning or clipping the cursor to stop the move
        // reportedly drops the input instead (not re-tested). The SetCursorPos
        // calls after the stroke try to put the cursor back where the user left
        // it. In the 2026-12-08 VM test they did not: on such a window the cursor
        // was still at the stroke's end a second later. On a window that handles
        // WM_POINTER* itself the cursor never moved, and the restore does nothing.
        let mut cpos = POINT::default();
        let have_cpos = GetCursorPos(&mut cpos).is_ok();
        let dev = if *dev_guard != 0 {
            HSYNTHETICPOINTERDEVICE(*dev_guard as *mut c_void)
        } else {
            let d = CreateSyntheticPointerDevice(PT_TOUCH, 1, POINTER_FEEDBACK_DEFAULT)
                .map_err(|e| anyhow::anyhow!("CreateSyntheticPointerDevice(TOUCH): {e}"))?;
            *dev_guard = d.0 as isize;
            d
        };
        let mk = |flags, x: i32, y: i32| POINTER_TYPE_INFO {
            r#type: PT_TOUCH,
            Anonymous: POINTER_TYPE_INFO_0 {
                touchInfo: POINTER_TOUCH_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_TOUCH,
                        pointerId: 0,
                        pointerFlags: flags,
                        sourceDevice: HANDLE::default(),
                        hwndTarget: HWND::default(),
                        ptPixelLocation: POINT { x, y },
                        ..Default::default()
                    },
                    touchFlags: 0,
                    touchMask: 0,
                    rcContact: RECT {
                        left: x - 2,
                        top: y - 2,
                        right: x + 2,
                        bottom: y + 2,
                    },
                    rcContactRaw: RECT {
                        left: x - 2,
                        top: y - 2,
                        right: x + 2,
                        bottom: y + 2,
                    },
                    orientation: 0,
                    pressure: 512,
                },
            },
        };
        // Fast stroke: line-tool canvases only need down→up (the segment is the
        // straight line between them), so a few in-contact frames with a tiny
        // dwell is plenty — and the shorter the stroke, the briefer the cursor
        // excursion before we snap it back.
        let down = mk(
            POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
            sx0,
            sy0,
        );
        let mut res = inject_pointer(dev, down);
        let steps = steps.clamp(1, 3);
        for i in 1..=steps {
            sleep(Duration::from_millis(2));
            let t = i as f64 / steps as f64;
            let x = sx0 + ((sx1 - sx0) as f64 * t).round() as i32;
            let y = sy0 + ((sy1 - sy0) as f64 * t).round() as i32;
            let mv = mk(
                POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                x,
                y,
            );
            res = res.and(inject_pointer(dev, mv));
        }
        sleep(Duration::from_millis(2));
        let up = mk(POINTER_FLAG_UP, sx1, sy1);
        res = res.and(inject_pointer(dev, up));
        // Try to put the cursor back where the user left it (see the note at the
        // top of this function: in the 2026-12-08 test it stayed at the stroke's
        // end). The OS processes the promoted mouse messages slightly after
        // injection, so this restores, settles briefly, and restores once more.
        if have_cpos {
            let _ = SetCursorPos(cpos.x, cpos.y);
            sleep(Duration::from_millis(12));
            let _ = SetCursorPos(cpos.x, cpos.y);
        }
        // device intentionally NOT destroyed — see TOUCH_DEV.
        res.map_err(|e| anyhow::anyhow!("InjectSyntheticPointerInput(touch drag): {e}"))?;
    }
    Ok(())
}

/// Inject a press-drag-release at **screen** coordinates, routed by the system
/// to whatever window is under the path, without a foreground swap. This is the
/// background fallback for windows that drop a PostMessage drag. `left` is a
/// touch stroke (`touch_drag`), `right` a pen stroke with the barrel button
/// held (`pen_drag`); WPF targets are refused below. The target is held
/// non-activatable for the stroke. As with [`inject_click_screen`], the cursor
/// stays put on a window that handles `WM_POINTER*` itself; on one that leaves
/// them to `DefWindowProc`, the cursor follows the stroke and stays at its end.
pub fn inject_drag_screen(
    target: u64,
    sx0: i32,
    sy0: i32,
    sx1: i32,
    sy1: i32,
    steps: usize,
    button: &str,
) -> Result<()> {
    if target == 0 {
        bail!("inject_drag_screen: null target window");
    }
    let target_h = HWND(target as *mut _);
    unsafe {
        if !IsWindow(target_h).as_bool() {
            bail!("inject_drag_screen: invalid or stale target HWND");
        }
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target) {
        bail!(msg);
    }
    let barrel = match button {
        "left" => false,
        "right" => true,
        other => bail!("background injection supports left/right buttons only (got {other:?})"),
    };
    // macOS-aligned contract: a `background` drag NEVER fronts/raises. WPF's
    // Wisp stylus stack only PROCESSES injected input while the window is the
    // ACTIVE foreground (verified by RE) — and background is not allowed to
    // force that — so a WPF drag is simply undeliverable in background. Bail so
    // the tool returns background_unavailable (escalate to foreground).
    if crate::input::delivery::is_wpf_target_window(target) {
        bail!(
            "background drag is not deliverable to a WPF target — its Wisp stylus \
             stack only processes injected input while the window is foreground, \
             which background must not force. Escalate to delivery_mode:\"foreground\"."
        );
    }
    // Coordinate-routed touch/pen lands on the topmost VISIBLE window at the
    // start point. If the target is occluded there, bail rather than raise it.
    if unsafe { !target_visible_at_point(target_h, sx0, sy0) } {
        bail!(
            "background drag cannot reach this target at the start point ({sx0},{sy0}) \
             — it is occluded by another window. Escalate to delivery_mode:\"foreground\"."
        );
    }
    let prev_fg = unsafe { GetForegroundWindow() };
    // Left drag → touch contact (coordinate-routed). Right/barrel drag has no
    // touch equivalent, so fall back to a pen (rare).
    let stroke = |()| {
        if barrel {
            pen_drag(sx0, sy0, sx1, sy1, steps, true)
        } else {
            touch_drag(sx0, sy0, sx1, sy1, steps)
        }
    };
    // Chromium/GTK: pointer-aware, process injection in the background — hold
    // non-activatable (no raise), inject, then re-assert the user's foreground.
    let r = {
        let _noact = NoActivateGuard::arm(target_h);
        stroke(())
    };
    unsafe {
        if !prev_fg.0.is_null() && prev_fg != target_h {
            force_foreground_attached(prev_fg);
        }
    }
    r
}

// (Removed inject_key_cloaked / inject_text_cloaked.) The macOS-aligned
// contract forbids a `background` actuation from grabbing focus — even a
// *cloaked* (hidden) one. Keyboard/text that the target's input stack would
// drop in the background (VCL/classic-Win32 accelerators, Chromium key-combos,
// WPF/terminal text) is now reported as `background_unavailable`; the agent
// escalates to `delivery_mode:"foreground"`, which uses the explicit
// SetForegroundWindow path (send_key_synthesized / send_text_synthesized).
