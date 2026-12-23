//! Drawings on GNOME, through Pincer's Shell helper (`wayland-helper/`).
//!
//! No Wayland client can place anything over another app's window there. The
//! helper adds the drawing to the window itself, so the Shell moves, covers
//! and hides it with the window, and the helper ends it.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use anyhow::{anyhow, Context as _, Result};
use cursor_overlay::annotation::Mark;

use super::{Focused, Run, Shown, Target, Visibility};
use crate::wayland::shell_helper::{self, annotation as helper};

pub(super) use crate::wayland::shell_helper::annotation::available;

/// A drawing as it was made; the helper may have ended it since.
struct Drawing {
    window: u64,
    size: (u32, u32),
    marks: Vec<Mark>,
}

/// Each session's latest drawing.
static DRAWINGS: Mutex<BTreeMap<String, Drawing>> = Mutex::new(BTreeMap::new());

pub(super) fn show(
    session: &str,
    target: Target,
    mut marks: Vec<Mark>,
    add: bool,
) -> Result<Shown> {
    let Target {
        window_id,
        pid,
        size,
    } = target;
    let id = u32::try_from(window_id).context("window_id is not a GNOME window id")?;
    // Held throughout, so two calls of one session do not mix their marks.
    let mut drawings = DRAWINGS.lock().unwrap_or_else(PoisonError::into_inner);
    let earlier = drawings
        .get(session)
        .filter(|earlier| add && earlier.window == window_id && earlier.size == size)
        .filter(|_| helper::exists(session).unwrap_or(false));
    let added = earlier.is_some();
    if let Some(earlier) = earlier {
        marks.splice(0..0, earlier.marks.iter().cloned());
    }
    let area = super::drawing_area(&marks, size)
        .ok_or_else(|| anyhow!("no part of the drawing is inside window {window_id}"))?;
    let windows = shell_helper::trusted_shell_windows(None)
        .ok_or_else(|| anyhow!("the GNOME Shell helper lists no windows"))?;
    let scale = windows
        .iter()
        .find(|window| window.info.xid == window_id)
        .map_or(1.0, |window| window.scale);
    // As sharp as the monitor.
    let picture = super::picture(&marks, area, scale)?;
    helper::show(
        session,
        id,
        pid,
        png(&picture)?,
        [
            f64::from(area[0]),
            f64::from(area[1]),
            f64::from(picture.width()) / scale,
            f64::from(picture.height()) / scale,
        ],
    )?;
    let picture = super::picture(&marks, area, 1.0)?;
    let (runs, _) = crate::overlay::visible_shape_and_pixels(&picture, true);
    let ink: Vec<Run> = runs.iter().map(Run::from).collect();
    let shown = Shown {
        marks: marks.clone(),
        area,
        visibility: visibility(&windows, window_id, area, &ink),
        focused: windows
            .into_iter()
            .find(|window| window.focused)
            .map(|window| Focused {
                window_id: Some(window.info.xid),
                title: Some(window.info.title),
            }),
        added,
    };
    drawings.insert(
        session.to_owned(),
        Drawing {
            window: window_id,
            size,
            marks,
        },
    );
    Ok(shown)
}

fn png(picture: &tiny_skia::Pixmap) -> Result<Vec<u8>> {
    let pixels = picture.pixels().iter().flat_map(|pixel| {
        let color = pixel.demultiply();
        [color.red(), color.green(), color.blue(), color.alpha()]
    });
    let image = image::RgbaImage::from_raw(picture.width(), picture.height(), pixels.collect())
        .ok_or_else(|| anyhow!("the drawing has the wrong size"))?;
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .context("encoding the drawing")?;
    Ok(png.into_inner())
}

/// How much of `ink` the user sees with `windows`, bottom to top, on the screen.
fn visibility(
    windows: &[shell_helper::ShellWindow],
    marked: u64,
    area: [i32; 4],
    ink: &[Run],
) -> Visibility {
    let Some(place) = windows.iter().position(|window| window.info.xid == marked) else {
        return Visibility::Hidden;
    };
    let marked = &windows[place].info;
    if !marked.is_on_screen {
        return Visibility::Hidden;
    }
    let above = windows[place + 1..]
        .iter()
        .map(|window| &window.info)
        .filter(|window| window.is_on_screen)
        .map(|window| {
            [
                f64::from(window.x),
                f64::from(window.y),
                f64::from(window.width),
                f64::from(window.height),
            ]
        });
    let origin = (f64::from(marked.x), f64::from(marked.y));
    let covers = super::covers(above, origin, 1.0, area);
    super::visibility(ink, &super::uncovered(ink, &covers))
}

pub(super) fn clear(session: &str) -> bool {
    let mut drawings = DRAWINGS.lock().unwrap_or_else(PoisonError::into_inner);
    drawings.remove(session);
    // Asked in any case: a call that timed out may have put one up.
    helper::clear(session).unwrap_or(false)
}

pub(super) fn forget(session: &str) {
    let session = session.to_owned();
    // Not on the caller's thread: a drawing being made holds the lock, and
    // finding the helper may block.
    std::thread::spawn(move || clear(&session));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x11::WindowInfo;

    #[test]
    fn the_shell_gets_the_colors_that_were_painted() {
        let mut picture = tiny_skia::Pixmap::new(2, 1).unwrap();
        // Half transparent: stored with its color already halved.
        picture.data_mut()[..4].copy_from_slice(&[128, 64, 0, 128]);
        let read = image::load_from_memory(&png(&picture).unwrap()).unwrap();
        assert_eq!(read.to_rgba8().as_raw(), &[255, 128, 0, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn what_the_user_sees_follows_the_stacking() {
        let window = |xid, x, on_screen| shell_helper::ShellWindow {
            info: WindowInfo {
                xid,
                pid: Some(1),
                app_name: String::new(),
                title: String::new(),
                is_on_screen: on_screen,
                z_index: None,
                x,
                y: 0,
                width: 100,
                height: 100,
            },
            focused: false,
            scale: 1.0,
        };
        // Ink on the screen from x 110 to 130.
        let (area, ink) = (
            [10, 10, 20, 1],
            [Run {
                x: 0,
                y: 0,
                width: 20,
            }],
        );
        let seen = |windows: &[_]| visibility(windows, 7, area, &ink);
        let marked = || window(7, 100, true);
        assert_eq!(seen(&[window(1, 100, true), marked()]), Visibility::Whole);
        assert_eq!(seen(&[marked(), window(1, 120, true)]), Visibility::Partly);
        assert_eq!(seen(&[marked(), window(1, 100, true)]), Visibility::Hidden);
        assert_eq!(seen(&[marked(), window(1, 100, false)]), Visibility::Whole);
        assert_eq!(seen(&[window(7, 100, false)]), Visibility::Hidden);
        assert_eq!(seen(&[window(1, 100, true)]), Visibility::Hidden);
    }
}
