//! Shows a session's drawing ([`cursor_overlay::annotation`]) on the user's
//! screen.
//!
//! Each session has at most one drawing, on one marked window. It moves with
//! that window, hides with it, lets clicks through, and is cut where other
//! windows cover it. It ends when the user focuses a third window
//! ([`annotation::FocusRule`]), and when the marked window closes or changes
//! size, since what the drawing pointed at has moved then.
//!
//! [`x11`] draws on an X server, KWin's XWayland included, [`sway`] in layer
//! surfaces, and [`gnome`] through Pincer's GNOME Shell helper.

mod gnome;
mod owner;
mod sway;
mod x11;

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use anyhow::{anyhow, Result};
use cursor_overlay::annotation::{drawing_area, picture, Mark};
pub(crate) use cursor_overlay::annotation::{Focused, Shown, Visibility};
use x11rb::protocol::xproto::Rectangle;

/// The window to draw on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target {
    pub(crate) window_id: u64,
    pub(crate) pid: u32,
    /// Its size in the pixels the marks are given in, those of its picture.
    pub(crate) size: (u32, u32),
}

/// What draws in this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    X11,
    Gnome,
    Sway,
}

/// What this process draws with, once it has drawn.
static IN_USE: OnceLock<Backend> = OnceLock::new();

fn backend() -> Result<Backend, &'static str> {
    if let Some(backend) = IN_USE.get() {
        return Ok(*backend);
    }
    backend_for(
        crate::wayland::is_wayland(),
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var_os("DISPLAY").is_some(),
        crate::overlay::xwayland_wm_is_kwin,
        gnome::available,
        sway::available,
    )
}

fn backend_for(
    native_wayland: bool,
    wayland_display: bool,
    x_display: bool,
    xwayland_wm_is_kwin: impl FnOnce() -> bool,
    gnome_helper: impl FnOnce() -> bool,
    sway: impl FnOnce() -> bool,
) -> Result<Backend, &'static str> {
    if native_wayland {
        if gnome_helper() {
            return Ok(Backend::Gnome);
        }
        if sway() {
            return Ok(Backend::Sway);
        }
        Err(
            "with PINCER_ENABLE_WAYLAND=1, drawing on the screen needs Sway, or GNOME with \
             Pincer's Shell helper, version 12 or newer; on KDE Plasma it works without \
             PINCER_ENABLE_WAYLAND",
        )
    } else if !x_display {
        Err("drawing on the screen needs an X11 display, and DISPLAY is not set")
    } else if wayland_display && !xwayland_wm_is_kwin() {
        Err(
            "without PINCER_ENABLE_WAYLAND=1, drawing on the screen of a Wayland session needs \
             KDE Plasma",
        )
    } else {
        Ok(Backend::X11)
    }
}

/// Why drawings cannot be shown here, or `None` where they can.
pub(crate) fn unavailable_reason() -> Option<&'static str> {
    backend().err()
}

/// Show `marks` over `target` for `session`, in place of its earlier drawing.
/// With `add`, an earlier drawing on the same window keeps its marks. Blocking.
pub(crate) fn show(session: &str, target: Target, marks: Vec<Mark>, add: bool) -> Result<Shown> {
    let backend = backend().map_err(|reason| anyhow!(reason))?;
    let _ = IN_USE.set(backend);
    drawn_for().insert(session.to_owned());
    match backend {
        Backend::X11 => owner::show(x11::open, session, target, marks, add),
        Backend::Sway => owner::show(sway::open, session, target, marks, add),
        Backend::Gnome => gnome::show(session, target, marks, add),
    }
}

/// Remove `session`'s drawing; whether there was one. Blocking.
pub(crate) fn clear(session: &str) -> bool {
    match IN_USE.get() {
        Some(Backend::X11 | Backend::Sway) => owner::clear(session),
        Some(Backend::Gnome) => gnome::clear(session),
        None => false,
    }
}

/// The sessions that have drawn, whether or not their drawings are still up.
fn drawn_for() -> MutexGuard<'static, BTreeSet<String>> {
    static SESSIONS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Remove the drawings of a runtime that shuts down, whose sessions' names all
/// start with `prefix`, without waiting.
pub(crate) fn forget_all(prefix: &str) {
    let sessions: Vec<String> = drawn_for()
        .iter()
        .filter(|session| session.starts_with(prefix))
        .cloned()
        .collect();
    for session in sessions {
        forget(&session);
    }
}

/// Remove `session`'s drawing without waiting, when the session ends.
pub(crate) fn forget(session: &str) {
    drawn_for().remove(session);
    match IN_USE.get() {
        Some(Backend::X11 | Backend::Sway) => owner::forget(session),
        Some(Backend::Gnome) => gnome::forget(session),
        None => {}
    }
}

/// Take the drawings off the screen for a capture an agent will read, so it
/// does not mistake its own ink for the app's content. `reads_screen` says the
/// capture reads the screen and not a window's own pixels. `None` when nothing
/// had to be hidden, as on GNOME, where the helper leaves the drawings out of
/// its captures itself. Blocking.
pub(crate) fn hide_for_capture(reads_screen: bool) -> Option<impl Drop> {
    match IN_USE.get() {
        Some(Backend::X11) => x11::hide_for_capture(reads_screen),
        // Every capture there is cut out of the screen.
        Some(Backend::Sway) => owner::hide_for_capture(),
        Some(Backend::Gnome) | None => None,
    }
}

/// A run of pixels in one row of a drawing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    x: i16,
    y: i16,
    width: u16,
}

impl From<&Rectangle> for Run {
    fn from(rect: &Rectangle) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
        }
    }
}

impl From<&Run> for Rectangle {
    fn from(run: &Run) -> Self {
        Self {
            x: run.x,
            y: run.y,
            width: run.width,
            height: 1,
        }
    }
}

/// `frames`, windows in the desktop's logical pixels, as rects of the
/// drawing's own pixels. `origin` is where the marked window starts, `scale`
/// its pixels per logical one, and `area` the drawing's place in it.
fn covers(
    frames: impl Iterator<Item = [f64; 4]>,
    origin: (f64, f64),
    scale: f64,
    area: [i32; 4],
) -> Vec<[i32; 4]> {
    // Outward to whole pixels, so no ink is left on a covering window.
    let start = |from: f64, origin: f64| ((from - origin) * scale).floor() as i32;
    let end = |to: f64, origin: f64| ((to - origin) * scale).ceil() as i32;
    frames
        .map(|[x, y, w, h]| {
            let (x0, y0) = (start(x, origin.0), start(y, origin.1));
            let (x1, y1) = (end(x + w, origin.0), end(y + h, origin.1));
            [x0 - area[0], y0 - area[1], x1 - x0, y1 - y0]
        })
        .collect()
}

/// `runs` without the parts inside the `[x, y, width, height]` rects in `covers`.
fn uncovered(runs: &[Run], covers: &[[i32; 4]]) -> Vec<Run> {
    let mut left = Vec::with_capacity(runs.len());
    let mut parts = Vec::new();
    let mut rest = Vec::new();
    for run in runs {
        let y = i32::from(run.y);
        parts.clear();
        parts.push((i32::from(run.x), i32::from(run.x) + i32::from(run.width)));
        for [cx, cy, cw, ch] in covers {
            if y < *cy || y >= cy + ch {
                continue;
            }
            rest.clear();
            for (start, end) in parts.drain(..) {
                if start < *cx {
                    rest.push((start, end.min(*cx)));
                }
                if end > cx + cw {
                    rest.push((start.max(cx + cw), end));
                }
            }
            std::mem::swap(&mut parts, &mut rest);
        }
        left.extend(parts.iter().map(|(start, end)| Run {
            x: *start as i16,
            y: run.y,
            width: (end - start) as u16,
        }));
    }
    left
}

/// How much of `ink` is left in `shape`.
fn visibility(ink: &[Run], shape: &[Run]) -> Visibility {
    let pixels = |runs: &[Run]| runs.iter().map(|run| u64::from(run.width)).sum::<u64>();
    if shape.is_empty() {
        Visibility::Hidden
    } else if pixels(shape) == pixels(ink) {
        Visibility::Whole
    } else {
        Visibility::Partly
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_without_drawings_is_named() {
        let (yes, no) = (|| true, || false);
        let unasked = || -> bool { panic!("this session needs no answer") };
        let x11 = Ok(Backend::X11);
        assert_eq!(
            backend_for(false, false, true, unasked, unasked, unasked),
            x11
        );
        assert_eq!(backend_for(false, true, true, yes, unasked, unasked), x11);
        let gnome = Ok(Backend::Gnome);
        assert_eq!(backend_for(true, true, false, unasked, yes, unasked), gnome);
        let sway = Ok(Backend::Sway);
        assert_eq!(backend_for(true, true, true, unasked, no, yes), sway);
        for (backend, says) in [
            (backend_for(false, false, false, no, no, yes), "DISPLAY"),
            (backend_for(false, true, true, no, no, yes), "KDE Plasma"),
            (backend_for(true, true, true, yes, no, no), "Shell helper"),
        ] {
            assert!(backend.unwrap_err().contains(says), "{says}");
        }
    }

    #[test]
    fn covered_pixels_are_cut_out_of_a_run() {
        let run = |x, y, width| Run { x, y, width };
        let runs = [run(10, 0, 20), run(10, 1, 20)];
        // Nothing over it.
        assert_eq!(uncovered(&runs, &[]), runs);
        assert_eq!(uncovered(&runs, &[[0, 5, 100, 5]]), runs);
        // A cover inside the first row splits it; the second row is below.
        let split = uncovered(&runs, &[[15, -4, 5, 5]]);
        assert_eq!(split, [run(10, 0, 5), run(20, 0, 10), run(10, 1, 20)]);
        assert_eq!(visibility(&runs, &split), Visibility::Partly);
        // Two covers, one over each end.
        assert_eq!(
            uncovered(&runs[..1], &[[0, 0, 12, 1], [28, 0, 50, 1]]),
            [run(12, 0, 16)]
        );
        assert_eq!(uncovered(&runs, &[[0, 0, 100, 100]]), []);
        assert_eq!(visibility(&runs, &[]), Visibility::Hidden);
        assert_eq!(visibility(&runs, &runs), Visibility::Whole);
    }

    #[test]
    fn covers_grow_to_whole_pixels_of_a_scaled_window() {
        let frames = [[300.5, 60.0, 400.0, 100.0]].into_iter();
        assert_eq!(
            covers(frames, (100.0, 100.0), 1.5, [30, 10, 200, 200]),
            [[270, -70, 601, 150]]
        );
    }
}
