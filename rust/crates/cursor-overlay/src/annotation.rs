//! Drawings a model puts on the user's screen to point something out: circles,
//! arrows, freehand strokes and short labels over one window.
//!
//! This module holds what every platform shares: the shapes, their painter and
//! the rule that says when a focus change ends a drawing. Coordinates are
//! pixels of the marked window, with its top-left corner at (0, 0), so a
//! drawing follows its window when the window moves. A platform adapter owns the
//! window the drawing is shown in, which is separate from the agent cursor's:
//! that one is stacked over whichever window the agent acted on last.

use tiny_skia::{
    Color, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Rect, Shader, Stroke, Transform,
};

use crate::session_badge::{
    centered_origin_y, fill, font, paint_text, rounded_rect, text_bounds, text_layout,
};

/// Brush width in screen pixels when the caller names none.
pub const DEFAULT_SIZE: f64 = 5.0;
/// Narrowest and widest brush.
pub const SIZE_RANGE: std::ops::RangeInclusive<f64> = 1.0..=60.0;
/// The color used when the caller names none.
pub const DEFAULT_COLOR: [u8; 3] = [0xff, 0x2d, 0x2d];
/// Color names accepted besides `#rrggbb`.
pub const NAMED_COLORS: &[(&str, [u8; 3])] = &[
    ("red", DEFAULT_COLOR),
    ("orange", [0xff, 0x8c, 0x00]),
    ("yellow", [0xff, 0xd6, 0x00]),
    ("green", [0x1f, 0xb8, 0x4f]),
    ("blue", [0x1e, 0x7b, 0xff]),
    ("purple", [0x9b, 0x4d, 0xff]),
    ("pink", [0xff, 0x4d, 0xb8]),
    ("white", [0xff, 0xff, 0xff]),
    ("black", [0x00, 0x00, 0x00]),
];
/// Most characters a label draws.
pub const MAX_TEXT_CHARS: usize = 120;

/// Width of the light or dark edge around every stroke. It keeps a stroke
/// visible over content of its own color.
const EDGE: f64 = 1.5;
const EDGE_ALPHA: u8 = 200;
const TEXT_PADDING: (f32, f32) = (8.0, 4.0);
const TEXT_RADIUS: f32 = 6.0;

/// One shape, in pixels of the marked window.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    /// A freehand stroke, smoothed through its points.
    Freehand(Vec<(f64, f64)>),
    /// Straight segments through the points.
    Line(Vec<(f64, f64)>),
    /// Straight segments with a head at the last point.
    Arrow(Vec<(f64, f64)>),
    /// The outline of `[x, y, width, height]`.
    Box([f64; 4]),
    /// The ellipse inside `[x, y, width, height]`.
    Ellipse([f64; 4]),
    /// A label with its top-left corner at `at`.
    Text { at: (f64, f64), text: String },
}

/// A shape with its color and brush width.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    pub shape: Shape,
    pub color: [u8; 3],
    pub size: f64,
}

/// `#rgb`, `#rrggbb` or a name from [`NAMED_COLORS`].
pub fn parse_color(value: &str) -> Option<[u8; 3]> {
    let value = value.trim();
    if let Some((_, rgb)) = NAMED_COLORS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(value))
    {
        return Some(*rgb);
    }
    let hex = value.strip_prefix('#')?;
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |at: usize, len: usize| u8::from_str_radix(&hex[at..at + len], 16).ok();
    match hex.len() {
        3 => Some([byte(0, 1)? * 17, byte(1, 1)? * 17, byte(2, 1)? * 17]),
        6 => Some([byte(0, 2)?, byte(2, 2)?, byte(4, 2)?]),
        _ => None,
    }
}

/// The characters of `text` the label font has no glyph for.
pub fn missing_glyphs(text: &str) -> Vec<char> {
    let Some(font) = font() else {
        return Vec::new();
    };
    let mut missing: Vec<char> = text
        .chars()
        .filter(|character| !character.is_whitespace() && font.lookup_glyph_index(*character) == 0)
        .collect();
    missing.sort_unstable();
    missing.dedup();
    missing
}

/// Label height in pixels for a brush width: 20 px text for the default brush.
fn font_size(size: f64) -> f32 {
    (10.0 + 2.0 * size) as f32
}

/// Width and height of a label's plate.
pub fn text_plate(text: &str, size: f64) -> Option<(f64, f64)> {
    let font = font()?;
    let font_size = font_size(size);
    let bounds = text_bounds(&text_layout(font, text, font_size))?;
    let line = text_bounds(&text_layout(font, "Hg", font_size))?;
    Some((
        f64::from(bounds.width + 2.0 * TEXT_PADDING.0),
        f64::from(line.height + 2.0 * TEXT_PADDING.1),
    ))
}

/// Length of an arrow head's sides for a brush width.
fn head_length(size: f64) -> f64 {
    8.0 + 3.0 * size
}

fn luminance([r, g, b]: [u8; 3]) -> f64 {
    (0.299 * f64::from(r) + 0.587 * f64::from(g) + 0.114 * f64::from(b)) / 255.0
}

/// Black or white, whichever stands out more against `color`.
fn contrast(color: [u8; 3]) -> [u8; 3] {
    if luminance(color) > 0.6 {
        [0, 0, 0]
    } else {
        [255, 255, 255]
    }
}

impl Mark {
    /// `[x, y, width, height]` of every pixel the mark can paint, or `None`
    /// for a mark with nothing to paint.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let pad = |points: &[(f64, f64)], by: f64| {
            let (first, rest) = points.split_first()?;
            let start = [first.0, first.1, first.0, first.1];
            let [x0, y0, x1, y1] = rest.iter().fold(start, |[x0, y0, x1, y1], (x, y)| {
                [x0.min(*x), y0.min(*y), x1.max(*x), y1.max(*y)]
            });
            Some([x0 - by, y0 - by, x1 - x0 + 2.0 * by, y1 - y0 + 2.0 * by])
        };
        // Half the brush, its edge, and one pixel of antialiasing.
        let brush = self.size / 2.0 + EDGE + 1.0;
        match &self.shape {
            Shape::Freehand(points) | Shape::Line(points) => pad(points, brush),
            Shape::Arrow(points) => pad(points, brush + head_length(self.size)),
            Shape::Box([x, y, w, h]) | Shape::Ellipse([x, y, w, h]) => {
                pad(&[(*x, *y), (x + w, y + h)], brush)
            }
            Shape::Text { at, text } => {
                let (w, h) = text_plate(text, self.size)?;
                pad(&[*at, (at.0 + w, at.1 + h)], EDGE + 1.0)
            }
        }
    }

    fn outline(&self) -> Option<Path> {
        let mut path = PathBuilder::new();
        let at = |(x, y): (f64, f64)| (x as f32, y as f32);
        match &self.shape {
            Shape::Freehand(points) => {
                let (first, rest) = points.split_first()?;
                path.move_to(at(*first).0, at(*first).1);
                // Curves between the midpoints, with each given point as the
                // control, so the stroke has no corners.
                for pair in rest.windows(2) {
                    let (cx, cy) = at(pair[0]);
                    let (mx, my) =
                        at(((pair[0].0 + pair[1].0) / 2.0, (pair[0].1 + pair[1].1) / 2.0));
                    path.quad_to(cx, cy, mx, my);
                }
                let (x, y) = at(*rest.last().unwrap_or(first));
                // A zero-length segment with round caps is a dot.
                path.line_to(x, y);
            }
            Shape::Line(points) | Shape::Arrow(points) => {
                let (first, rest) = points.split_first()?;
                path.move_to(at(*first).0, at(*first).1);
                for point in rest {
                    path.line_to(at(*point).0, at(*point).1);
                }
                if rest.is_empty() {
                    path.line_to(at(*first).0, at(*first).1);
                }
                if let (Shape::Arrow(_), Some(tip)) = (&self.shape, rest.last()) {
                    let from = points
                        .iter()
                        .rev()
                        .find(|point| *point != tip)
                        .unwrap_or(first);
                    let heading = (tip.1 - from.1).atan2(tip.0 - from.0);
                    let length = head_length(self.size);
                    let side = |turn: f64| {
                        at((
                            tip.0 - length * (heading + turn).cos(),
                            tip.1 - length * (heading + turn).sin(),
                        ))
                    };
                    let spread = std::f64::consts::FRAC_PI_6;
                    path.move_to(side(spread).0, side(spread).1);
                    path.line_to(at(*tip).0, at(*tip).1);
                    path.line_to(side(-spread).0, side(-spread).1);
                }
            }
            Shape::Box([x, y, w, h]) => {
                let rect = Rect::from_xywh(*x as f32, *y as f32, *w as f32, *h as f32)?;
                return rounded_rect(rect, 4.0);
            }
            Shape::Ellipse([x, y, w, h]) => {
                path.push_oval(Rect::from_xywh(*x as f32, *y as f32, *w as f32, *h as f32)?);
            }
            Shape::Text { .. } => return None,
        }
        path.finish()
    }

    /// Paint the mark onto `pixmap`, whose top-left pixel shows the window
    /// pixel `origin` at `scale` pixmap pixels per window pixel.
    fn paint(&self, pixmap: &mut Pixmap, origin: (f64, f64), scale: f64) {
        if let Shape::Text { at, text } = &self.shape {
            self.paint_text(pixmap, *at, text, origin, scale);
            return;
        }
        let Some(outline) = self.outline() else {
            return;
        };
        let transform = Transform::from_scale(scale as f32, scale as f32)
            .pre_translate(-origin.0 as f32, -origin.1 as f32);
        for (rgb, alpha, width) in [
            (contrast(self.color), EDGE_ALPHA, self.size + 2.0 * EDGE),
            (self.color, 255, self.size),
        ] {
            let paint = Paint {
                shader: Shader::SolidColor(Color::from_rgba8(rgb[0], rgb[1], rgb[2], alpha)),
                anti_alias: true,
                ..Default::default()
            };
            let stroke = Stroke {
                width: width as f32,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            pixmap.stroke_path(&outline, &paint, &stroke, transform, None);
        }
    }

    fn paint_text(
        &self,
        pixmap: &mut Pixmap,
        at: (f64, f64),
        text: &str,
        origin: (f64, f64),
        scale: f64,
    ) {
        let (Some(font), Some((w, h))) = (font(), text_plate(text, self.size)) else {
            return;
        };
        let scale = scale as f32;
        let x = (at.0 - origin.0) as f32 * scale;
        let y = (at.1 - origin.1) as f32 * scale;
        let (w, h) = (w as f32 * scale, h as f32 * scale);
        let edge = EDGE as f32 * scale;
        let plate = |grow: f32| {
            let rect = Rect::from_xywh(x - grow, y - grow, w + 2.0 * grow, h + 2.0 * grow)?;
            rounded_rect(rect, TEXT_RADIUS * scale + grow)
        };
        let ink = contrast(self.color);
        if let Some(path) = plate(edge) {
            fill(pixmap, &path, ink, f32::from(EDGE_ALPHA));
        }
        if let Some(path) = plate(0.0) {
            fill(pixmap, &path, self.color, 255.0);
        }
        let font_size = font_size(self.size) * scale;
        let Some(bounds) = text_bounds(&text_layout(font, text, font_size)) else {
            return;
        };
        let baseline = centered_origin_y(font, bounds, font_size, y + h * 0.5, true);
        let left = x + (w - bounds.width) * 0.5 - bounds.min_x;
        paint_text(pixmap, font, text, font_size, (left, baseline), ink, 255.0);
    }
}

/// The rect every mark together can paint, or `None` when nothing would show.
pub fn bounds(marks: &[Mark]) -> Option<[f64; 4]> {
    marks.iter().filter_map(Mark::bounds).reduce(|a, b| {
        let (x, y) = (a[0].min(b[0]), a[1].min(b[1]));
        [
            x,
            y,
            (a[0] + a[2]).max(b[0] + b[2]) - x,
            (a[1] + a[3]).max(b[1] + b[3]) - y,
        ]
    })
}

/// Paint `marks` in order onto `pixmap`, whose top-left pixel shows the window
/// pixel `origin` at `scale` pixmap pixels per window pixel.
pub fn paint(marks: &[Mark], pixmap: &mut Pixmap, origin: (f64, f64), scale: f64) {
    for mark in marks {
        mark.paint(pixmap, origin, scale);
    }
}

/// Space between a target and what is drawn beside it.
const GAP: f64 = 8.0;
/// Longest arrow drawn to a target whose start the caller did not name.
const ARROW_LENGTH: f64 = 110.0;

/// The smallest-margin ellipse around `[x, y, width, height]`: its box, `gap`
/// further out than the ellipse through the rect's corners.
pub fn ellipse_around([x, y, w, h]: [f64; 4], gap: f64) -> [f64; 4] {
    // Of the ellipses through the corners, the one that adds the least width
    // plus height: a wide button gets a wide, flat ellipse.
    let (a, b) = ((w / 2.0).max(1.0), (h / 2.0).max(1.0));
    let (a23, b23) = (a.powf(2.0 / 3.0), b.powf(2.0 / 3.0));
    let reach = (a23 + b23).sqrt();
    let (rx, ry) = (a23 * reach + gap, b23 * reach + gap);
    [x + a - rx, y + b - ry, 2.0 * rx, 2.0 * ry]
}

/// `[x, y, width, height]` grown by `gap` on every side.
pub fn box_around([x, y, w, h]: [f64; 4], gap: f64) -> [f64; 4] {
    [x - gap, y - gap, w + 2.0 * gap, h + 2.0 * gap]
}

/// The points of an arrow that ends beside the `target` rect and starts on the
/// side of it where the window has the most room.
pub fn arrow_to([x, y, w, h]: [f64; 4], window: (f64, f64)) -> Vec<(f64, f64)> {
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    // Room beyond each side, the outward direction, and the middle of the side.
    let sides = [
        (window.1 - (y + h), (0.0, 1.0), (cx, y + h)),
        (y, (0.0, -1.0), (cx, y)),
        (window.0 - (x + w), (1.0, 0.0), (x + w, cy)),
        (x, (-1.0, 0.0), (x, cy)),
    ];
    let (room, (dx, dy), edge) = sides
        .into_iter()
        .reduce(|best, side| if side.0 > best.0 { side } else { best })
        .unwrap_or_default();
    let length = (room - 2.0 * GAP).clamp(24.0, ARROW_LENGTH);
    let tip = (edge.0 + dx * GAP, edge.1 + dy * GAP);
    vec![(tip.0 + dx * length, tip.1 + dy * length), tip]
}

/// Keep a `plate` at `at` inside the window, as far as it fits.
fn keep_inside(at: (f64, f64), plate: (f64, f64), window: (f64, f64)) -> (f64, f64) {
    let fit = |start: f64, length: f64, limit: f64| start.min(limit - length - 2.0).max(2.0);
    (fit(at.0, plate.0, window.0), fit(at.1, plate.1, window.1))
}

/// Where a label's `plate` goes for the `target` rect: centered under it, or
/// over it when the window ends first.
pub fn label_beside([x, y, w, h]: [f64; 4], plate: (f64, f64), window: (f64, f64)) -> (f64, f64) {
    let below = y + h + GAP;
    let top = if below + plate.1 <= window.1 || y < plate.1 + GAP {
        below
    } else {
        y - GAP - plate.1
    };
    keep_inside((x + w / 2.0 - plate.0 / 2.0, top), plate, window)
}

/// Where a label's `plate` goes for an arrow: past its first point, on the
/// side away from the head.
pub fn label_at_tail(points: &[(f64, f64)], plate: (f64, f64), window: (f64, f64)) -> (f64, f64) {
    let Some(tail) = points.first() else {
        return keep_inside((0.0, 0.0), plate, window);
    };
    let next = points.iter().find(|point| *point != tail).unwrap_or(tail);
    let (dx, dy) = (tail.0 - next.0, tail.1 - next.1);
    let length = dx.hypot(dy).max(1.0);
    let (dx, dy) = (dx / length, dy / length);
    let center = (
        tail.0 + dx * (plate.0 / 2.0 + GAP),
        tail.1 + dy * (plate.1 / 2.0 + GAP),
    );
    keep_inside(
        (center.0 - plate.0 / 2.0, center.1 - plate.1 / 2.0),
        plate,
        window,
    )
}

/// Which focus changes end a drawing.
///
/// A person who follows a drawing usually starts in the agent's own app and
/// switches to the marked window, so both may hold the focus. Focus on any
/// third window means they moved on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusRule {
    /// The window the drawing is on.
    pub marked: u64,
    /// The window that had the focus when the drawing appeared, if any.
    pub at_draw: Option<u64>,
}

impl FocusRule {
    /// Whether focus on `focused` ends the drawing. `None` never does: window
    /// managers report no focused window for a moment while they switch.
    pub fn ends(&self, focused: Option<u64>) -> bool {
        focused.is_some_and(|window| window != self.marked && Some(window) != self.at_draw)
    }
}

/// How much of a drawing is on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Whole,
    Partly,
    /// Its window is minimized, on another virtual desktop, or covered there.
    Hidden,
}

/// The window that had the focus when a drawing was made, which keeps the
/// drawing when it gets the focus back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Focused {
    /// `None` for a window that `list_windows` does not list, as a native
    /// Wayland one in Pincer's XWayland mode.
    pub window_id: Option<u64>,
    pub title: Option<String>,
}

/// What a drawing call put on the screen.
#[derive(Debug, Clone)]
pub struct Shown {
    /// Every mark of the drawing, earlier ones included when the call added to it.
    pub marks: Vec<Mark>,
    /// The part of the marked window the drawing uses, `[x, y, width, height]`.
    pub area: [i32; 4],
    pub visibility: Visibility,
    pub focused: Option<Focused>,
    /// Whether this call kept marks of an earlier one.
    pub added: bool,
}

/// The whole-pixel part of a `size` window that `marks` paint on, or `None`
/// when they miss it.
pub fn drawing_area(marks: &[Mark], size: (u32, u32)) -> Option<[i32; 4]> {
    let [x, y, w, h] = bounds(marks)?;
    let clamp = |value: f64, limit: u32| value.clamp(0.0, f64::from(limit)) as i32;
    let (x0, y0) = (clamp(x.floor(), size.0), clamp(y.floor(), size.1));
    let (x1, y1) = (clamp((x + w).ceil(), size.0), clamp((y + h).ceil(), size.1));
    (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
}

/// `marks` painted on a picture of the window's `area`, at `scale` picture
/// pixels per window pixel.
pub fn picture(marks: &[Mark], area: [i32; 4], scale: f64) -> anyhow::Result<Pixmap> {
    let pixels = |size: i32| (f64::from(size) * scale).ceil() as u32;
    let mut pixmap = Pixmap::new(pixels(area[2]), pixels(area[3]))
        .ok_or_else(|| anyhow::anyhow!("the drawing has no size"))?;
    let origin = (f64::from(area[0]), f64::from(area[1]));
    paint(marks, &mut pixmap, origin, scale);
    Ok(pixmap)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: [u8; 4] = [255, 255, 255, 255];

    fn mark(shape: Shape) -> Mark {
        Mark {
            shape,
            color: DEFAULT_COLOR,
            size: 6.0,
        }
    }

    fn canvas(marks: &[Mark], width: u32, height: u32) -> Pixmap {
        let mut pixmap = Pixmap::new(width, height).unwrap();
        pixmap.fill(Color::WHITE);
        paint(marks, &mut pixmap, (0.0, 0.0), 1.0);
        pixmap
    }

    fn pixel(pixmap: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let p = pixmap.pixel(x, y).unwrap();
        [p.red(), p.green(), p.blue(), p.alpha()]
    }

    const RED: [u8; 4] = [0xff, 0x2d, 0x2d, 255];

    fn every_shape() -> Vec<Mark> {
        let points = vec![(60.0, 60.0), (90.0, 130.0), (140.0, 70.0)];
        vec![
            mark(Shape::Freehand(points.clone())),
            mark(Shape::Freehand(vec![(80.0, 80.0)])),
            mark(Shape::Line(points.clone())),
            mark(Shape::Line(vec![(80.0, 80.0)])),
            mark(Shape::Arrow(points)),
            mark(Shape::Arrow(vec![(140.0, 140.0), (60.0, 60.0)])),
            mark(Shape::Box([60.0, 60.0, 80.0, 40.0])),
            mark(Shape::Ellipse([60.0, 60.0, 80.0, 40.0])),
            mark(Shape::Text {
                at: (60.0, 60.0),
                text: "Click here".into(),
            }),
        ]
    }

    #[test]
    fn colors_parse_from_names_and_hex_only() {
        assert_eq!(parse_color("red"), Some(DEFAULT_COLOR));
        assert_eq!(parse_color(" Blue "), Some([0x1e, 0x7b, 0xff]));
        assert_eq!(parse_color("#0f8"), Some([0x00, 0xff, 0x88]));
        assert_eq!(parse_color("#1E7Bff"), Some([0x1e, 0x7b, 0xff]));
        for bad in ["", "#", "#12", "#12345", "#gggggg", "1e7bff", "teal", "#éa"] {
            assert_eq!(parse_color(bad), None, "{bad:?}");
        }
    }

    /// The window a drawing is shown in is only as large as its bounds, so a
    /// pixel painted outside them would be cut off.
    #[test]
    fn every_shape_paints_something_and_only_inside_its_bounds() {
        for size in [1.0, 6.0, 20.0] {
            for mut mark in every_shape() {
                mark.size = size;
                let [x, y, w, h] = mark.bounds().unwrap();
                let pixmap = canvas(std::slice::from_ref(&mark), 400, 300);
                let mut painted = 0;
                for py in 0..300 {
                    for px in 0..400 {
                        if pixel(&pixmap, px, py) == WHITE {
                            continue;
                        }
                        painted += 1;
                        let (fx, fy) = (f64::from(px), f64::from(py));
                        assert!(
                            fx + 1.0 > x && fy + 1.0 > y && fx < x + w && fy < y + h,
                            "{mark:?} painted ({px},{py}) outside {:?}",
                            [x, y, w, h]
                        );
                    }
                }
                assert!(painted > 0, "{mark:?} painted nothing");
            }
        }
    }

    #[test]
    fn an_outline_leaves_the_content_inside_it_readable() {
        for shape in [
            Shape::Box([40.0, 40.0, 100.0, 60.0]),
            Shape::Ellipse([40.0, 40.0, 100.0, 60.0]),
        ] {
            let pixmap = canvas(&[mark(shape)], 200, 150);
            assert_eq!(pixel(&pixmap, 90, 70), WHITE, "the middle is untouched");
            assert_eq!(pixel(&pixmap, 90, 40), RED, "the outline has the color");
        }
    }

    #[test]
    fn an_arrow_has_its_head_at_the_last_point() {
        let pixmap = canvas(
            &[mark(Shape::Arrow(vec![(40.0, 100.0), (240.0, 100.0)]))],
            300,
            200,
        );
        // The colored height of a column: the shaft's, or more at the head.
        let height = |x: u32| (0..200).filter(|y| pixel(&pixmap, x, *y) == RED).count();
        assert!(height(140) >= 5 && height(140) <= 7, "{}", height(140));
        assert!(height(225) > height(140), "head near the last point");
        assert!(height(55) <= height(140), "no head at the first point");
    }

    #[test]
    fn a_stroke_stays_visible_over_its_own_color() {
        let mut pixmap = Pixmap::new(200, 100).unwrap();
        let [r, g, b] = DEFAULT_COLOR;
        pixmap.fill(Color::from_rgba8(r, g, b, 255));
        let line = mark(Shape::Line(vec![(20.0, 50.0), (180.0, 50.0)]));
        paint(&[line], &mut pixmap, (0.0, 0.0), 1.0);
        // The light edge: far from the color, not a rounding step off it.
        assert!((0..100).any(|y| pixel(&pixmap, 100, y)[1] > 150));
    }

    #[test]
    fn a_label_is_a_filled_plate_with_contrasting_text() {
        for (color, ink) in [([0, 0, 0], [255u8, 255, 255]), ([255, 255, 255], [0, 0, 0])] {
            let label = Mark {
                shape: Shape::Text {
                    at: (20.0, 20.0),
                    text: "HHHH".into(),
                },
                color,
                size: 10.0,
            };
            let pixmap = canvas(&[label], 200, 100);
            let count = |rgb: [u8; 3]| {
                pixmap
                    .pixels()
                    .iter()
                    .filter(|p| [p.red(), p.green(), p.blue()] == rgb)
                    .count()
            };
            assert!(count(ink) > 50 && count(color) > 50);
        }
    }

    #[test]
    fn the_origin_and_scale_move_the_drawing() {
        let marks = [mark(Shape::Line(vec![(100.0, 100.0), (120.0, 100.0)]))];
        let mut moved = Pixmap::new(80, 80).unwrap();
        paint(&marks, &mut moved, (90.0, 80.0), 2.0);
        // Window pixel (110, 100) is pixmap pixel (40, 40).
        assert_eq!(pixel(&moved, 40, 40), RED);
        assert_eq!(pixel(&moved, 40, 10), [0, 0, 0, 0]);
    }

    #[test]
    fn bounds_cover_every_mark() {
        assert_eq!(bounds(&[]), None);
        assert_eq!(bounds(&[mark(Shape::Freehand(Vec::new()))]), None);
        let left = mark(Shape::Line(vec![(10.0, 50.0), (20.0, 50.0)]));
        let right = mark(Shape::Line(vec![(300.0, 90.0), (310.0, 90.0)]));
        let [x, y, w, h] = bounds(&[left, right]).unwrap();
        assert!(x < 10.0 && y < 50.0 && x + w > 310.0 && y + h > 90.0);
        assert!(w < 330.0 && h < 70.0);
    }

    #[test]
    fn characters_the_label_font_lacks_are_named() {
        assert!(missing_glyphs("Klicken Sie hier, größer…").is_empty());
        assert_eq!(missing_glyphs("a 日 本 日"), vec!['日', '本']);
    }

    #[test]
    fn focus_may_move_between_the_two_windows_the_person_needs() {
        let rule = FocusRule {
            marked: 7,
            at_draw: Some(3),
        };
        assert!(!rule.ends(Some(7)));
        assert!(!rule.ends(Some(3)));
        assert!(!rule.ends(None));
        assert!(rule.ends(Some(9)));
        // Without a focused window at the start, only the marked one may take it.
        let unknown = FocusRule {
            marked: 7,
            at_draw: None,
        };
        assert!(!unknown.ends(Some(7)));
        assert!(unknown.ends(Some(3)));
    }

    #[test]
    fn an_ellipse_around_a_rect_holds_its_corners() {
        for (w, h) in [(24.0, 24.0), (200.0, 30.0), (30.0, 400.0)] {
            let [x, y, ew, eh] = ellipse_around([100.0, 100.0, w, h], 0.0);
            let corner = |cx: f64, cy: f64| {
                ((cx - x - ew / 2.0) / (ew / 2.0)).powi(2)
                    + ((cy - y - eh / 2.0) / (eh / 2.0)).powi(2)
            };
            for (cx, cy) in [(100.0, 100.0), (100.0 + w, 100.0 + h)] {
                assert!((corner(cx, cy) - 1.0).abs() < 1e-6, "{w}x{h}");
            }
        }
        // A wide button gets little extra width.
        let [_, _, ew, _] = ellipse_around([0.0, 0.0, 200.0, 30.0], 0.0);
        assert!(ew < 240.0, "{ew}");
    }

    #[test]
    fn an_arrow_to_a_target_starts_where_the_window_has_room() {
        let window = (800.0, 600.0);
        // Top-left target: the most room is to the right.
        let [tail, tip] = arrow_to([10.0, 10.0, 60.0, 20.0], window)[..] else {
            panic!("two points");
        };
        assert!(tail.0 > tip.0 && tail.1 == tip.1 && tip.0 > 70.0);
        // Bottom-right target: to the left.
        let [tail, tip] = arrow_to([700.0, 560.0, 60.0, 20.0], window)[..] else {
            panic!("two points");
        };
        assert!(tail.0 < tip.0 && tip.0 < 700.0);
    }

    #[test]
    fn labels_stay_inside_the_window_and_off_their_target() {
        let window = (400.0, 300.0);
        let plate = (120.0, 24.0);
        for target in [
            [150.0, 100.0, 80.0, 30.0],
            [0.0, 0.0, 20.0, 20.0],
            [380.0, 270.0, 20.0, 28.0],
            [340.0, 5.0, 50.0, 280.0],
        ] {
            let (x, y) = label_beside(target, plate, window);
            assert!(x >= 0.0 && y >= 0.0, "{target:?}");
            assert!(x + plate.0 <= 400.0 && y + plate.1 <= 300.0, "{target:?}");
        }
        let (_, below) = label_beside([150.0, 100.0, 80.0, 30.0], plate, window);
        assert!(below >= 130.0);
        let (_, above) = label_beside([380.0, 270.0, 20.0, 28.0], plate, window);
        assert!(above + plate.1 <= 270.0);
        // Past the tail, away from the head.
        let (x, _) = label_at_tail(&[(200.0, 150.0), (100.0, 150.0)], plate, window);
        assert!(x > 200.0);
        let (_, y) = label_at_tail(&[(200.0, 150.0), (200.0, 50.0)], plate, window);
        assert!(y > 150.0);
    }

    #[test]
    fn a_drawing_never_leaves_the_marked_window() {
        let line = |from, to| {
            [Mark {
                shape: Shape::Line(vec![from, to]),
                color: [255, 0, 0],
                size: 4.0,
            }]
        };
        assert_eq!(
            drawing_area(&line((-50.0, 20.0), (900.0, 20.0)), (300, 200)),
            Some([0, 15, 300, 10])
        );
        assert_eq!(
            drawing_area(&line((400.0, 20.0), (500.0, 20.0)), (300, 200)),
            None
        );
    }
}
