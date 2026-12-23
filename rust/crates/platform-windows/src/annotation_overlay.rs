//! Shows a session's drawing ([`cursor_overlay::annotation`]) on the user's
//! screen.
//!
//! Each session has at most one drawing, on one marked window: a layered window
//! that lets clicks through, as large as the drawing and kept directly above
//! the marked window in the z-order, so whatever covers that window covers the
//! drawing too. It moves and hides with the marked window. It ends when the
//! user focuses a third window ([`FocusRule`]), and when the marked window
//! closes or changes size, since what the drawing pointed at has moved then.
//!
//! It is not owned by the marked window: an owner in another process ties the
//! input queues of both together, so a hung app would hang Pincer's thread.
//!
//! One thread owns the drawing windows. Windows reports moves and focus changes
//! to it, and it looks at the marked windows itself every [`TICK`] for the rest:
//! nothing reports that a window was raised without getting the focus.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use cursor_overlay::annotation::{
    drawing_area, picture, FocusRule, Focused, Mark, Shown, Visibility,
};
use tiny_skia::Pixmap;
use windows::core::w;
use windows::Win32::Foundation::{
    BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    DIB_RGB_COLORS, HDC, HMONITOR,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::input::delivery::read_class_name;
use crate::win32::{frame_rect, insert_above, is_pincer_overlay, window_title, DRAWING_CLASS};

/// How often a drawing is brought in line with its window when no event does it.
const TICK: Duration = Duration::from_millis(50);
/// How long a third window must keep the focus before a drawing ends. The focus
/// can pass through other windows on its way.
const FOCUS_SETTLE: Duration = Duration::from_millis(300);
/// How long a caller waits for the thread.
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);

/// The window to draw on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target {
    pub(crate) hwnd: u64,
    /// The size of its picture, whose pixels the marks are given in.
    pub(crate) size: (u32, u32),
}

enum Command {
    Show {
        session: String,
        target: Target,
        marks: Vec<Mark>,
        /// Keep the marks of an earlier drawing on the same window.
        add: bool,
        reply: mpsc::Sender<Result<Shown>>,
    },
    Clear {
        session: String,
        reply: Option<mpsc::Sender<bool>>,
    },
    /// Remove the drawings of every session whose name starts with `prefix`.
    ClearAll {
        prefix: String,
    },
    /// Take every drawing off the screen until as many `Release`s followed.
    Hold {
        reply: mpsc::Sender<()>,
    },
    Release,
}

/// The thread that owns the drawings. It stays once started; without drawings
/// it sleeps until the next command.
struct Owner {
    thread: u32,
    commands: mpsc::Sender<Command>,
}

static OWNER: Mutex<Option<Owner>> = Mutex::new(None);
/// How many drawings there are, for callers that skip the thread without one.
static DRAWINGS: AtomicUsize = AtomicUsize::new(0);

/// Send `command`, starting the thread when `start` allows it. Whether there
/// was a thread to take it.
fn send(command: Command, start: bool) -> Result<bool> {
    let mut owner = OWNER.lock().unwrap_or_else(PoisonError::into_inner);
    if owner.is_none() {
        if !start {
            return Ok(false);
        }
        let (commands, received) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        std::thread::Builder::new()
            .name("pincer-drawing".into())
            .spawn(move || {
                // Makes the thread's message queue, which the wake-ups need.
                let mut message = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut message, None, WM_USER, WM_USER, PM_NOREMOVE);
                }
                let _ = ready.send(unsafe { GetCurrentThreadId() });
                Desk::default().serve(&received);
            })?;
        *owner = Some(Owner {
            thread: started.recv()?,
            commands,
        });
    }
    let Some(running) = owner.as_ref() else {
        return Ok(false);
    };
    if running.commands.send(command).is_err() {
        // The thread panicked; the next drawing starts a new one.
        *owner = None;
        DRAWINGS.store(0, Ordering::Release);
        bail!("the drawing thread ended");
    }
    let _ = unsafe { PostThreadMessageW(running.thread, WM_NULL, WPARAM(0), LPARAM(0)) };
    Ok(true)
}

/// Show `marks` over `target` for `session`, in place of its earlier drawing.
/// With `add`, an earlier drawing on the same window keeps its marks. Blocking.
pub(crate) fn show(session: &str, target: Target, marks: Vec<Mark>, add: bool) -> Result<Shown> {
    let (reply, answer) = mpsc::channel();
    let command = Command::Show {
        session: session.to_owned(),
        target,
        marks,
        add,
        reply,
    };
    send(command, true)?;
    let shown = answer.recv_timeout(REPLY_TIMEOUT);
    if shown.is_err() {
        // The caller hears that nothing was drawn, so nothing may show up later.
        forget(session);
    }
    shown.context("the drawing thread did not answer")?
}

/// Remove `session`'s drawing; whether there was one. Blocking.
pub(crate) fn clear(session: &str) -> bool {
    let (reply, answer) = mpsc::channel();
    let command = Command::Clear {
        session: session.to_owned(),
        reply: Some(reply),
    };
    matches!(send(command, false), Ok(true)) && answer.recv_timeout(REPLY_TIMEOUT).unwrap_or(false)
}

/// Remove `session`'s drawing without waiting, when the session ends.
pub(crate) fn forget(session: &str) {
    let command = Command::Clear {
        session: session.to_owned(),
        reply: None,
    };
    let _ = send(command, false);
}

/// Remove the drawings of a runtime that shuts down, whose sessions' names all
/// start with `prefix`, without waiting.
pub(crate) fn forget_all(prefix: String) {
    let _ = send(Command::ClearAll { prefix }, false);
}

/// Take the drawings off the screen for a capture an agent will read, so it
/// does not mistake its own ink for the app's content. `None` when there are
/// none. Blocking.
pub(crate) fn hide_for_capture() -> Option<HiddenForCapture> {
    if DRAWINGS.load(Ordering::Acquire) == 0 {
        return None;
    }
    let (reply, answer) = mpsc::channel();
    if !matches!(send(Command::Hold { reply }, false), Ok(true)) {
        return None;
    }
    match answer.recv_timeout(REPLY_TIMEOUT) {
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
        answer => Some(HiddenForCapture {
            confirmed: answer.is_ok(),
        }),
    }
}

/// Keeps the drawings off the screen until dropped.
pub(crate) struct HiddenForCapture {
    /// Whether the thread said in time that they are.
    pub(crate) confirmed: bool,
}

impl Drop for HiddenForCapture {
    fn drop(&mut self) {
        let _ = send(Command::Release, false);
    }
}

/// A drawing on the screen.
struct Drawing {
    window: Window,
    marked: HWND,
    /// The marked window's thread, to tell it from a later window that got the
    /// same handle.
    thread: u32,
    /// The size of its picture.
    size: (u32, u32),
    marks: Vec<Mark>,
    area: [i32; 4],
    /// The marked window's size with its invisible border, and where the
    /// drawing starts in that. One `GetWindowRect` answers for both place and
    /// size; a picture's place takes two reads, between which a dragged window
    /// moves.
    outer: (i32, i32),
    offset: (i32, i32),
    focus: FocusRule,
    /// Since when a third window has the focus.
    left_at: Option<Instant>,
    /// Wakes the thread when a window of the marked window's thread moves.
    _moves: Hook,
}

/// A window to paint a drawing in, closed with this value.
struct Window(HWND);

impl Drop for Window {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

thread_local! {
    /// An event came that a drawing may have to follow.
    static STIRRED: Cell<bool> = const { Cell::new(false) };
}

/// A registered event hook, whose callback marks the thread as [`STIRRED`].
struct Hook(HWINEVENTHOOK);

impl Hook {
    fn new(event: u32, (process, thread): (u32, u32)) -> Self {
        unsafe extern "system" fn woken(
            _: HWINEVENTHOOK,
            _: u32,
            _: HWND,
            object: i32,
            _: i32,
            _: u32,
            _: u32,
        ) {
            // An app reports every move of its caret and controls here too.
            if object == OBJID_WINDOW.0 {
                STIRRED.set(true);
            }
        }
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        Self(unsafe { SetWinEventHook(event, event, None, Some(woken), process, thread, flags) })
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { UnhookWinEvent(self.0) };
        }
    }
}

/// The drawing thread's state.
#[derive(Default)]
struct Desk {
    drawings: BTreeMap<String, Drawing>,
    /// Captures that need the drawings off the screen.
    holds: usize,
    /// Wakes the thread when the focus changes, while there are drawings.
    focus: Option<Hook>,
}

impl Desk {
    fn serve(&mut self, commands: &mpsc::Receiver<Command>) {
        let mut refreshed = Instant::now();
        loop {
            let mut due = STIRRED.take() || refreshed.elapsed() >= TICK;
            loop {
                match commands.try_recv() {
                    Ok(command) => self.handle(command),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
                due = true;
            }
            if due {
                self.refresh();
                refreshed = Instant::now();
            }
            let wait = if self.drawings.is_empty() {
                u32::MAX // INFINITE
            } else {
                // Rounded up, or the last part of a millisecond would spin.
                TICK.saturating_sub(refreshed.elapsed()).as_millis() as u32 + 1
            };
            let mut message = MSG::default();
            unsafe {
                MsgWaitForMultipleObjects(None, false, wait, QS_ALLINPUT);
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
            }
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Show {
                session,
                target,
                marks,
                add,
                reply,
            } => {
                let shown = self.show(session, target, marks, add);
                self.counted();
                let _ = reply.send(shown);
            }
            Command::Clear { session, reply } => {
                let removed = self.drawings.remove(&session).is_some();
                self.counted();
                if let Some(reply) = reply {
                    let _ = reply.send(removed);
                }
            }
            Command::ClearAll { prefix } => {
                self.drawings
                    .retain(|session, _| !session.starts_with(&prefix));
                self.counted();
            }
            Command::Hold { reply } => {
                self.holds += 1;
                for drawing in self.drawings.values() {
                    let _ = unsafe { ShowWindow(drawing.window.0, SW_HIDE) };
                }
                let _ = reply.send(());
            }
            Command::Release => self.holds = self.holds.saturating_sub(1),
        }
    }

    /// Note how many drawings there are now.
    fn counted(&mut self) {
        DRAWINGS.store(self.drawings.len(), Ordering::Release);
        if self.drawings.is_empty() {
            self.focus = None;
        } else {
            self.focus
                .get_or_insert_with(|| Hook::new(EVENT_SYSTEM_FOREGROUND, (0, 0)));
        }
    }

    fn show(
        &mut self,
        session: String,
        target: Target,
        mut marks: Vec<Mark>,
        add: bool,
    ) -> Result<Shown> {
        let Target { hwnd: id, size } = target;
        let marked = HWND(id as *mut _);
        let earlier = self
            .drawings
            .get(&session)
            .filter(|earlier| add && earlier.marked == marked && earlier.size == size);
        let added = earlier.is_some();
        if let Some(earlier) = earlier {
            marks.splice(0..0, earlier.marks.iter().cloned());
        }
        let area = drawing_area(&marks, size)
            .ok_or_else(|| anyhow!("no part of the drawing is inside window {id}"))?;
        let picture = picture(&marks, area, 1.0)?;
        let changed = || anyhow!("window {id} closed or changed size while it was drawn on");
        let (outer, [x, y, width, height]) =
            crate::capture::picture_place(marked).ok_or_else(changed)?;
        if (width as u32, height as u32) != size {
            return Err(changed());
        }
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(marked, Some(&mut process)) };
        let focused = focused();
        let mut drawing = Drawing {
            window: paint(&picture)?,
            marked,
            thread,
            size,
            marks: marks.clone(),
            area,
            outer: (outer.right - outer.left, outer.bottom - outer.top),
            offset: (x - outer.left + area[0], y - outer.top + area[1]),
            focus: FocusRule {
                marked: root_owner(marked),
                at_draw: focused.map(root_owner),
            },
            left_at: None,
            _moves: Hook::new(EVENT_OBJECT_LOCATIONCHANGE, (process, thread)),
        };
        // The new drawing goes up before the earlier one comes down, so
        // redrawing does not flash.
        if !drawing.follow(self.holds > 0) {
            return Err(changed());
        }
        let visibility = drawing.visibility(&picture);
        self.drawings.insert(session, drawing);
        Ok(Shown {
            marks,
            area,
            visibility,
            focused: focused.map(|window| Focused {
                window_id: Some(window.0 as u64),
                title: Some(window_title(window)),
            }),
            added,
        })
    }

    /// Bring every drawing in line with the screen and end the ones that are over.
    fn refresh(&mut self) {
        if self.drawings.is_empty() {
            return;
        }
        let focused = focused().map(root_owner);
        let now = Instant::now();
        let held = self.holds > 0;
        self.drawings.retain(|_, drawing| {
            drawing.left_at = drawing
                .focus
                .ends(focused)
                .then(|| drawing.left_at.unwrap_or(now));
            let left = drawing
                .left_at
                .is_some_and(|since| now >= since + FOCUS_SETTLE);
            !left && drawing.follow(held)
        });
        self.counted();
    }
}

impl Drawing {
    /// Move the drawing to its window, show it directly above it or hide it
    /// with it. `false` when the window closed or changed size.
    fn follow(&mut self, held: bool) -> bool {
        let mine = self.window.0;
        unsafe {
            if GetWindowThreadProcessId(self.marked, None) != self.thread {
                return false;
            }
            let root = GetAncestor(self.marked, GA_ROOT);
            // A minimized window reports a place and size far off the screen.
            let gone = IsIconic(root).as_bool() || !shows(self.marked);
            if held || gone {
                let _ = ShowWindow(mine, SW_HIDE);
            }
            if gone {
                return true;
            }
            let mut outer = RECT::default();
            if GetWindowRect(self.marked, &mut outer).is_err()
                || (outer.right - outer.left, outer.bottom - outer.top) != self.outer
            {
                return false;
            }
            let (x, y) = (outer.left + self.offset.0, outer.top + self.offset.1);
            let mut now = RECT::default();
            if GetWindowRect(mine, &mut now).is_err() || (now.left, now.top) != (x, y) {
                let keep = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
                let _ = SetWindowPos(mine, None, x, y, 0, 0, keep);
            }
            if !held && !(IsWindowVisible(mine).as_bool() && directly_above(mine, root)) {
                insert_above(mine, root);
            }
        }
        true
    }

    /// How much of `picture`, this drawing's, the user can see, or will once a
    /// capture that hides the drawings is done.
    fn visibility(&self, picture: &Pixmap) -> Visibility {
        let root = unsafe { GetAncestor(self.marked, GA_ROOT) };
        if unsafe { IsIconic(root) }.as_bool() || !shows(self.marked) {
            return Visibility::Hidden;
        }
        let mut place = RECT::default();
        let _ = unsafe { GetWindowRect(self.window.0, &mut place) };
        let mut above = Vec::new();
        let mut window = root;
        while let Ok(next) = unsafe { GetWindow(window, GW_HWNDPREV) } {
            window = next;
            // A click-through window is another program's overlay, not a cover.
            let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
            if shows(window) && !is_pincer_overlay(window) && style & WS_EX_TRANSPARENT.0 == 0 {
                above.push(frame_rect(window));
            }
        }
        visibility(picture, (place.left, place.top), &screens(), &above)
    }
}

/// How much of `picture` shows with its corner at `origin`, on `screens` and
/// under the windows `above` it, all `[x, y, width, height]` on the desktop.
fn visibility(
    picture: &Pixmap,
    origin: (i32, i32),
    screens: &[[i32; 4]],
    above: &[[i32; 4]],
) -> Visibility {
    let within = |x: i32, y: i32, rects: &[[i32; 4]]| {
        let inside = |[left, top, width, height]: &[i32; 4]| {
            x >= *left && y >= *top && x < left + width && y < top + height
        };
        rects.iter().any(inside)
    };
    let (mut ink, mut seen) = (0_usize, 0_usize);
    for (index, pixel) in picture.pixels().iter().enumerate() {
        if pixel.alpha() == 0 {
            continue;
        }
        let x = origin.0 + (index as u32 % picture.width()) as i32;
        let y = origin.1 + (index as u32 / picture.width()) as i32;
        ink += 1;
        seen += usize::from(within(x, y, screens) && !within(x, y, above));
    }
    if seen == 0 {
        Visibility::Hidden
    } else if seen == ink {
        Visibility::Whole
    } else {
        Visibility::Partly
    }
}

/// Every monitor's place on the desktop.
fn screens() -> Vec<[i32; 4]> {
    unsafe extern "system" fn add(_: HMONITOR, _: HDC, rect: *mut RECT, list: LPARAM) -> BOOL {
        let (rect, list) = (&*rect, &mut *(list.0 as *mut Vec<[i32; 4]>));
        list.push([
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        ]);
        true.into()
    }
    let mut list: Vec<[i32; 4]> = Vec::new();
    let _ =
        unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut list as *mut _ as isize)) };
    list
}

/// Whether the user can see `window` where nothing covers it: not hidden, and
/// not cloaked, as a window on another virtual desktop is.
fn shows(window: HWND) -> bool {
    let mut cloaked = 0_u32;
    unsafe {
        let _ = DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        IsWindowVisible(window).as_bool() && cloaked == 0
    }
}

/// Whether nothing the user can see is between `mine` and `root` below it,
/// Pincer's own windows aside.
unsafe fn directly_above(mine: HWND, root: HWND) -> bool {
    let mut window = root;
    while let Ok(next) = GetWindow(window, GW_HWNDPREV) {
        if next == mine {
            return true;
        }
        if shows(next) && !is_pincer_overlay(next) {
            return false;
        }
        window = next;
    }
    false
}

/// The window at the top of `window`'s owner chain, so an app's dialog counts
/// as the app's window.
fn root_owner(window: HWND) -> u64 {
    let root = unsafe { GetAncestor(window, GA_ROOTOWNER) };
    if root.is_invalid() { window } else { root }.0 as u64
}

/// The window the user has in front, or `None` while that is a part of the
/// Windows shell. The shell gets the focus when no other window is left, from a
/// click on the taskbar, during Alt-Tab and while Start is open, none of which
/// leaves the marked window for another.
fn focused() -> Option<HWND> {
    let window = unsafe { GetForegroundWindow() };
    let process = |window| {
        let mut process = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        process
    };
    if window.is_invalid() {
        return None;
    }
    let explorer = process(window) == process(unsafe { GetShellWindow() });
    (!is_shell(&read_class_name(window.0 as u64), explorer)).then_some(window)
}

/// Whether a window of this class, of the Explorer process that runs the
/// taskbar or of another one, is a part of the Windows shell.
///
/// Explorer's folder windows are the app windows among its own. A store app's
/// window is an `ApplicationFrameWindow`, so a `CoreWindow` in front is Start,
/// Search or the calendar. `ControlCenterWindow` is Quick Settings on Windows
/// 11, by <https://github.com/nvaccess/nvda/issues/16348>; it did not run here.
fn is_shell(class: &str, explorer: bool) -> bool {
    match class {
        "Windows.UI.Core.CoreWindow" | "ControlCenterWindow" => true,
        "CabinetWClass" | "ExploreWClass" => false,
        _ => explorer,
    }
}

/// A hidden window that shows `picture`.
fn paint(picture: &Pixmap) -> Result<Window> {
    unsafe extern "system" fn procedure(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(window, message, wparam, lparam)
    }
    let (width, height) = (picture.width() as i32, picture.height() as i32);
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        // Fails from the second drawing on, when the class exists.
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            lpszClassName: DRAWING_CLASS,
            ..Default::default()
        });
        let window = Window(CreateWindowExW(
            WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            DRAWING_CLASS,
            w!(""),
            WS_POPUP,
            0,
            0,
            width,
            height,
            None,
            None,
            instance,
            None,
        )?);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let canvas = CreateCompatibleDC(None);
        let mut bits = std::ptr::null_mut();
        let painted = CreateDIBSection(canvas, &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(anyhow::Error::from)
            .and_then(|bitmap| {
                let to = std::slice::from_raw_parts_mut(bits as *mut u8, picture.data().len());
                for (to, from) in to.chunks_exact_mut(4).zip(picture.data().chunks_exact(4)) {
                    to.copy_from_slice(&[from[2], from[1], from[0], from[3]]);
                }
                let before = SelectObject(canvas, bitmap);
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                    ..Default::default()
                };
                let painted = UpdateLayeredWindow(
                    window.0,
                    None,
                    None,
                    Some(&SIZE {
                        cx: width,
                        cy: height,
                    }),
                    canvas,
                    Some(&POINT::default()),
                    COLORREF::default(),
                    Some(&blend),
                    ULW_ALPHA,
                );
                SelectObject(canvas, before);
                let _ = DeleteObject(bitmap);
                painted.map_err(anyhow::Error::from)
            });
        let _ = DeleteDC(canvas);
        painted.context("Windows did not take the drawing")?;
        Ok(window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_third_app_window_counts_as_leaving() {
        for class in ["Shell_TrayWnd", "MultitaskingViewFrame", "LauncherTipWnd"] {
            assert!(is_shell(class, true), "{class}");
        }
        assert!(is_shell("Windows.UI.Core.CoreWindow", false));
        assert!(!is_shell("CabinetWClass", true));
        for class in ["Notepad", "ApplicationFrameWindow", "CabinetWClass"] {
            assert!(!is_shell(class, false), "{class}");
        }
    }

    #[test]
    fn covers_and_screen_edges_hide_ink() {
        let mut picture = Pixmap::new(20, 10).unwrap();
        // Ink in the left half only.
        let ink = tiny_skia::PremultipliedColorU8::from_rgba(255, 0, 0, 255).unwrap();
        for (index, pixel) in picture.pixels_mut().iter_mut().enumerate() {
            if index % 20 < 10 {
                *pixel = ink;
            }
        }
        let seen = |screens: &[[i32; 4]], above: &[[i32; 4]]| {
            visibility(&picture, (100, 50), screens, above)
        };
        let screen = [[0, 0, 500, 500]];
        assert_eq!(seen(&screen, &[]), Visibility::Whole);
        // Over the part without ink.
        assert_eq!(seen(&screen, &[[110, 0, 300, 300]]), Visibility::Whole);
        assert_eq!(seen(&screen, &[[105, 0, 300, 300]]), Visibility::Partly);
        assert_eq!(seen(&screen, &[[0, 0, 300, 300]]), Visibility::Hidden);
        // Half off one screen, then continued on the next.
        assert_eq!(seen(&[[0, 0, 105, 500]], &[]), Visibility::Partly);
        let two = [[0, 0, 105, 500], [105, 0, 500, 500]];
        assert_eq!(seen(&two, &[]), Visibility::Whole);
    }
}
