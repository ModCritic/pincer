//! annotate_screen: draw over a window for the user to look at.

use super::*;

use crate::annotation_overlay::{self, Visibility};
use cursor_overlay::annotation::{self, Mark, Shape};

// ── annotate_screen ───────────────────────────────────────────────────────────

const TOOL: &str = "annotate_screen";
/// Most shapes one call takes.
const MAX_SHAPES: usize = 50;
/// Most points one shape takes.
const MAX_POINTS: usize = 2_000;
/// Widest preview image, in pixels.
const PREVIEW_WIDTH: u32 = 700;

pub struct AnnotateScreenTool {
    pub(super) state: Arc<ToolState>,
}
static ANNOTATE_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    #[serde(alias = "ellipse", alias = "oval")]
    Circle,
    #[serde(alias = "rectangle", alias = "rect")]
    Box,
    Arrow,
    Line,
    #[serde(alias = "path", alias = "stroke", alias = "pen")]
    Freehand,
    #[serde(alias = "label")]
    Text,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Circle => "circle",
            Self::Box => "box",
            Self::Arrow => "arrow",
            Self::Line => "line",
            Self::Freehand => "freehand",
            Self::Text => "text",
        }
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ShapeInput {
    #[serde(rename = "type")]
    kind: Kind,
    element_token: Option<String>,
    points: Option<Vec<[f64; 2]>>,
    x: Option<f64>,
    y: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
    text: Option<String>,
    color: Option<String>,
    size: Option<f64>,
}

/// Where a shape goes, before the element is looked up.
#[derive(Debug, Clone, PartialEq)]
enum Place {
    Element(String),
    /// `[x, y, width, height]` in the caller's screenshot pixels.
    Area([f64; 4]),
    Points(Vec<(f64, f64)>),
}

/// A checked shape.
#[derive(Debug, Clone, PartialEq)]
struct Plan {
    kind: Kind,
    place: Place,
    text: Option<String>,
    color: [u8; 3],
    size: f64,
}

fn parse_color(value: Option<&str>, fallback: [u8; 3]) -> Result<[u8; 3], String> {
    let Some(value) = value else {
        return Ok(fallback);
    };
    annotation::parse_color(value).ok_or_else(|| {
        let names: Vec<&str> = annotation::NAMED_COLORS
            .iter()
            .map(|(name, _)| *name)
            .collect();
        format!("color must be #rrggbb or one of {}", names.join(", "))
    })
}

fn check_size(value: Option<f64>, fallback: f64) -> Result<f64, String> {
    let size = value.unwrap_or(fallback);
    if annotation::SIZE_RANGE.contains(&size) {
        Ok(size)
    } else {
        Err(format!(
            "size must be {} to {} pixels",
            annotation::SIZE_RANGE.start(),
            annotation::SIZE_RANGE.end()
        ))
    }
}

/// Text a label can show: one line without control characters.
fn check_text(text: &str) -> Result<String, String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return Err("text is empty".to_owned());
    }
    if text.chars().any(char::is_control) {
        return Err("text has control characters".to_owned());
    }
    if text.chars().count() > annotation::MAX_TEXT_CHARS {
        return Err(format!(
            "text is longer than {} characters",
            annotation::MAX_TEXT_CHARS
        ));
    }
    let missing = annotation::missing_glyphs(&text);
    if !missing.is_empty() {
        return Err(format!(
            "the label font has no glyph for {}; it covers Latin, Greek and Cyrillic",
            missing
                .iter()
                .take(5)
                .map(|character| format!("{character:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(text)
}

fn plan(shape: ShapeInput, color: [u8; 3], size: f64) -> Result<Plan, String> {
    let kind = shape.kind;
    let corner = match (shape.x, shape.y) {
        (Some(x), Some(y)) => Some((x, y)),
        (None, None) => None,
        _ => return Err("x and y go together".to_owned()),
    };
    let extent = match (shape.width, shape.height) {
        (Some(width), Some(height)) if width > 0.0 && height > 0.0 => Some((width, height)),
        (None, None) => None,
        (Some(_), Some(_)) => return Err("width and height must be above 0".to_owned()),
        _ => return Err("width and height go together".to_owned()),
    };
    let points = shape
        .points
        .map(|points| points.into_iter().map(|[x, y]| (x, y)).collect::<Vec<_>>());
    if points
        .as_ref()
        .is_some_and(|points| points.len() > MAX_POINTS)
    {
        return Err(format!("at most {MAX_POINTS} points per shape"));
    }
    let place = match (kind, shape.element_token, points, corner, extent) {
        (Kind::Circle | Kind::Box | Kind::Arrow | Kind::Text, Some(token), None, None, None) => {
            Place::Element(token)
        }
        (Kind::Circle | Kind::Box, None, None, Some((x, y)), Some((width, height))) => {
            Place::Area([x, y, width, height])
        }
        (Kind::Text, None, None, Some(at), None) => Place::Points(vec![at]),
        (Kind::Arrow | Kind::Line, None, Some(points), None, None) if points.len() >= 2 => {
            Place::Points(points)
        }
        (Kind::Freehand, None, Some(points), None, None) if !points.is_empty() => {
            Place::Points(points)
        }
        _ => {
            return Err(match kind {
                Kind::Circle | Kind::Box => {
                    "takes either element_token, or x, y, width and height of what to surround"
                }
                Kind::Arrow => {
                    "takes either element_token (what it points at), or 2 or more points, the \
                     head at the last one"
                }
                Kind::Line => "takes 2 or more points",
                Kind::Freehand => "takes points",
                Kind::Text => "takes text, and either element_token or x and y",
            }
            .to_owned())
        }
    };
    let text = shape.text.as_deref().map(check_text).transpose()?;
    if kind == Kind::Text && text.is_none() {
        return Err("takes text".to_owned());
    }
    Ok(Plan {
        kind,
        place,
        text,
        color: parse_color(shape.color.as_deref(), color)?,
        size: check_size(shape.size, size)?,
    })
}

/// Read and check the `shapes` argument.
fn plans(args: &Value) -> Result<Vec<Plan>, String> {
    let shapes = args
        .get("shapes")
        .and_then(Value::as_array)
        .ok_or("shapes must be an array; [] removes the drawing")?;
    if shapes.len() > MAX_SHAPES {
        return Err(format!("at most {MAX_SHAPES} shapes per call"));
    }
    let color = parse_color(
        args.get("color").and_then(Value::as_str),
        annotation::DEFAULT_COLOR,
    )?;
    let size = check_size(
        args.get("size").and_then(Value::as_f64),
        annotation::DEFAULT_SIZE,
    )?;
    shapes
        .iter()
        .enumerate()
        .map(|(index, shape)| {
            serde_json::from_value::<ShapeInput>(shape.clone())
                .map_err(|error| error.to_string())
                .and_then(|shape| {
                    let kind = shape.kind.name();
                    plan(shape, color, size).map_err(|error| format!("{kind}: {error}"))
                })
                .map_err(|error| format!("shapes[{index}]: {error}"))
        })
        .collect()
}

/// The marks of one planned shape in window pixels. `target` is the element's
/// rect for a shape placed by element.
fn marks(plan: &Plan, target: Option<[f64; 4]>, window: (f64, f64)) -> Vec<Mark> {
    let mark = |shape| Mark {
        shape,
        color: plan.color,
        size: plan.size,
    };
    let plate = |text: &str| annotation::text_plate(text, plan.size).unwrap_or_default();
    // Clear of the target by the brush and a little air.
    let gap = plan.size / 2.0 + 4.0;
    let (shape, label_at): (Option<Shape>, Option<(f64, f64)>) =
        match (plan.kind, &plan.place, target) {
            (Kind::Circle | Kind::Box, place, target) => {
                let area = match (place, target) {
                    (Place::Area(area), _) => *area,
                    (_, Some(target)) => target,
                    _ => return Vec::new(),
                };
                let around = if plan.kind == Kind::Circle {
                    annotation::ellipse_around(area, gap)
                } else {
                    annotation::box_around(area, gap)
                };
                let shape = if plan.kind == Kind::Circle {
                    Shape::Ellipse(around)
                } else {
                    Shape::Box(around)
                };
                let label = plan
                    .text
                    .as_deref()
                    .map(|text| annotation::label_beside(around, plate(text), window));
                (Some(shape), label)
            }
            (Kind::Arrow, place, target) => {
                let points = match (place, target) {
                    (Place::Points(points), _) => points.clone(),
                    (_, Some(target)) => annotation::arrow_to(target, window),
                    _ => return Vec::new(),
                };
                let label = plan
                    .text
                    .as_deref()
                    .map(|text| annotation::label_at_tail(&points, plate(text), window));
                (Some(Shape::Arrow(points)), label)
            }
            (Kind::Line | Kind::Freehand, Place::Points(points), _) => {
                let label = plan
                    .text
                    .as_deref()
                    .map(|text| annotation::label_at_tail(points, plate(text), window));
                let shape = if plan.kind == Kind::Line {
                    Shape::Line(points.clone())
                } else {
                    Shape::Freehand(points.clone())
                };
                (Some(shape), label)
            }
            (Kind::Text, Place::Points(points), _) => (None, points.first().copied()),
            (Kind::Text, _, Some(target)) => (
                None,
                plan.text
                    .as_deref()
                    .map(|text| annotation::label_beside(target, plate(text), window)),
            ),
            _ => return Vec::new(),
        };
    let label = plan.text.clone().zip(label_at);
    shape
        .into_iter()
        .chain(label.map(|(text, at)| Shape::Text { at, text }))
        .map(mark)
        .collect()
}

fn refused(code: &str, message: impl std::fmt::Display) -> ToolResult {
    ToolResult::error(format!("{TOOL}: {message}")).with_structured(json!({ "code": code }))
}

/// The drawing painted onto a capture of its window, cropped to it.
fn preview(
    image: pincer_core::image_utils::CapturedImage,
    shown: &annotation_overlay::Shown,
) -> anyhow::Result<Vec<u8>> {
    let rgba = image.into_dynamic()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut pixmap = tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| anyhow::anyhow!("the capture is empty"))?;
    for (to, from) in pixmap
        .data_mut()
        .chunks_exact_mut(4)
        .zip(rgba.as_raw().chunks_exact(4))
    {
        to.copy_from_slice(&[from[0], from[1], from[2], 255]);
    }
    annotation::paint(&shown.marks, &mut pixmap, (0.0, 0.0), 1.0);
    let painted = image::RgbaImage::from_raw(width, height, pixmap.take())
        .ok_or_else(|| anyhow::anyhow!("the painted capture has the wrong size"))?;
    let [x, y, w, h] = shown.area.map(f64::from);
    // Room around the drawing to see what it points at.
    let pad = 60.0;
    let crop = cursor_overlay::capture_utils::crop_image_to_jpeg(
        &image::DynamicImage::ImageRgba8(painted),
        (x - pad).max(0.0),
        (y - pad).max(0.0),
        x + w + pad,
        y + h + pad,
        PREVIEW_WIDTH,
    )?;
    Ok(crop.jpeg_bytes)
}

fn summary(plans: &[Plan], names: &[Option<String>]) -> String {
    const LISTED: usize = 6;
    let mut parts: Vec<String> = plans
        .iter()
        .zip(names)
        .take(LISTED)
        .map(|(plan, name)| {
            let on = match (plan.kind, name) {
                (Kind::Circle | Kind::Box, Some(name)) => format!(" around {name}"),
                (Kind::Arrow, Some(name)) => format!(" to {name}"),
                (_, Some(name)) => format!(" beside {name}"),
                (_, None) => String::new(),
            };
            format!("{}{on}", plan.kind.name())
        })
        .collect();
    if plans.len() > LISTED {
        parts.push(format!("{} more", plans.len() - LISTED));
    }
    parts.join(", ")
}

#[async_trait]
impl Tool for AnnotateScreenTool {
    fn def(&self) -> &ToolDef {
        ANNOTATE_DEF.get_or_init(|| {
            let colors: Vec<&str> = annotation::NAMED_COLORS.iter().map(|(name, _)| *name).collect();
            let color = format!("{} or #rrggbb", colors.join(", "));
            ToolDef {
                name: TOOL.into(),
                description: "Draw on the user's screen, over one window, to show them something: \
                    circle a button, point an arrow at it, underline or sketch freehand, add short \
                    labels. For example {\"shapes\":[{\"type\":\"circle\",\"element_token\":\
                    \"s0000002a:11\",\"text\":\"Click this\"}]}. Clicks go through the drawing, \
                    and it moves with the window.\n\n\
                    It stays until the user focuses another window (switching between the drawn-on \
                    window and the one that had the focus when it was drawn keeps it), the window \
                    closes or is resized, the session ends, or you call this again: a new call \
                    replaces the drawing, `add:true` adds to it, and `shapes:[]` removes it. It \
                    does not follow content that scrolls inside the window.\n\n\
                    Place shapes by element_token where you can. x, y, width, height and points are \
                    pixels of the window's latest get_window_state screenshot. The result shows the \
                    drawing on a capture of the window, so check that it is in the right place; \
                    get_window_state and get_desktop_state leave it out."
                    .into(),
                input_schema: json!({"type":"object","required":["shapes"],"properties":{
                    "session": pincer_core::tool_schema::session_schema(),
                    "pid":{"type":"integer","description":"Process id of the window's app."},
                    "window_id":{"type":"integer","description":"Window to draw over, from list_windows. Optional when a shape has an element_token (the token carries it)."},
                    "shapes":{"type":"array","maxItems":MAX_SHAPES,"description":"What to draw, in order. [] removes the drawing.","items":{
                        "type":"object","required":["type"],"additionalProperties":false,"properties":{
                            "type":{"type":"string","enum":["circle","box","arrow","line","freehand","text"],"description":"circle and box surround their target. An arrow's head is at its target or last point."},
                            "element_token": pincer_core::tool_schema::element_token_schema(),
                            "x":{"type":"number","description":"Left edge of what a circle or box surrounds, or of a text."},
                            "y":{"type":"number","description":"Top edge; see x."},
                            "width":{"type":"number","description":"Width of what a circle or box surrounds."},
                            "height":{"type":"number","description":"Height of what a circle or box surrounds."},
                            "points":{"type":"array","maxItems":MAX_POINTS,"items":{"type":"array","items":{"type":"number"},"minItems":2,"maxItems":2},"description":"[[x,y],...] of an arrow, line or freehand stroke. Freehand is smoothed; one point is a dot."},
                            "text":{"type":"string","description":"The text of a text shape; on any other shape, a label placed beside it. One line, at most 120 characters."},
                            "color":{"type":"string","description":format!("{color}. Default: the call's color.")},
                            "size":{"type":"number","minimum":1,"maximum":60,"description":"Brush width in screenshot pixels; labels grow with it. Default: the call's size."}
                        }}},
                    "color":{"type":"string","description":format!("Color of shapes that name none: {color}. Default red.")},
                    "size":{"type":"number","minimum":1,"maximum":60,"description":"Brush width of shapes that name none (default 5)."},
                    "add":{"type":"boolean","description":"Keep this session's earlier drawing on the same window and add to it. Default false: replace it."},
                    "from_zoom":{"type":"boolean","description":"True when the coordinates come from a zoom image; maps them back to window pixels."}
                },"additionalProperties":false}),
                read_only: false, destructive: false, idempotent: true, open_world: false,
            }
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let session = resolve_cursor_key(&args);
        let plans = match plans(&args) {
            Ok(plans) => plans,
            Err(message) => return refused("invalid_arguments", message),
        };
        let add = args.bool_or("add", false);
        if plans.is_empty() {
            if add {
                return refused("invalid_arguments", "add:true needs at least one shape");
            }
            let removed = tokio::task::spawn_blocking(move || annotation_overlay::clear(&session))
                .await
                .unwrap_or(false);
            return ToolResult::text(if removed {
                "Removed the drawing."
            } else {
                "This session has no drawing on the screen."
            })
            .with_structured(json!({ "removed": removed, "shapes": 0 }));
        }
        if let Some(reason) = annotation_overlay::unavailable_reason() {
            return refused("annotation_unavailable", reason);
        }

        // The window: named, or the one the first element token was read from.
        let from_token = plans.iter().find_map(|plan| match &plan.place {
            Place::Element(token) => self.state.snapshots.window_for_token(token),
            _ => None,
        });
        let Some(xid) = args.opt_u64("window_id").or(from_token.map(|(_, id)| id)) else {
            return refused(
                "invalid_arguments",
                "name the window with pid and window_id, or place a shape with a current \
                 element_token from get_window_state",
            );
        };
        let pid = match args.get("pid").and_then(Value::as_u64) {
            Some(pid) => u32::try_from(pid).ok(),
            None => from_token
                .filter(|(_, id)| *id == xid)
                .and_then(|(pid, _)| u32::try_from(pid).ok())
                .or_else(|| {
                    if crate::wayland::is_wayland() {
                        return None;
                    }
                    crate::x11::window_pid(xid)
                }),
        };
        let Some(pid) = pid else {
            return refused("invalid_arguments", "pass the window's pid");
        };

        // Screenshot pixels to window pixels, once for the whole call.
        let by_pixels = plans
            .iter()
            .any(|plan| !matches!(plan.place, Place::Element(_)));
        let (offset, zoom) = if by_pixels {
            match resolve_window_points(
                &self.state,
                &args,
                TOOL,
                (pid, xid),
                [(0.0, 0.0), (1.0, 1.0)],
                None,
            )
            .await
            {
                Ok([zero, one]) => (zero, one.0 - zero.0),
                Err(refusal) => return refusal,
            }
        } else {
            ((0.0, 0.0), 1.0)
        };
        let to_window = move |(x, y): (f64, f64)| (offset.0 + x * zoom, offset.1 + y * zoom);

        let mut elements = Vec::with_capacity(plans.len());
        for (index, plan) in plans.iter().enumerate() {
            let Place::Element(token) = &plan.place else {
                elements.push(None);
                continue;
            };
            let mut token_args = args.clone();
            token_args["element_token"] = json!(token);
            token_args["window_id"] = json!(xid);
            match self.state.snapshots.resolve(pid as i32, &token_args) {
                Ok(pincer_core::element_token::ResolvedElement::Element {
                    element_index,
                    element,
                    ..
                }) => elements.push(Some((element_index, element.described(element_index)))),
                Ok(pincer_core::element_token::ResolvedElement::None) => {
                    return refused(
                        "invalid_arguments",
                        format!("shapes[{index}]: element_token names no element"),
                    )
                }
                Err(refusal) => return refusal,
            }
        }
        let names: Vec<Option<String>> = elements
            .iter()
            .map(|element| element.as_ref().map(|(_, name)| name.clone()))
            .collect();

        let drawn = plans.clone();
        let result =
            spawn_blocking_bounded("drawing on the screen", ELEMENT_AX_BUDGET, move || {
                let native = crate::wayland::is_wayland();
                let info = if native {
                    crate::wayland::list_windows_dispatch(Some(pid))
                        .into_iter()
                        .find(|window| window.xid == xid)
                } else {
                    crate::x11::window_info(xid)
                };
                let Some(info) = info else {
                    return Ok(Err(refused(
                        "window_not_found",
                        format!("window {xid} is closed; refresh list_windows"),
                    )));
                };
                // Before the drawing goes up: on a screen without a compositing
                // manager the capture would hold it already.
                let overlays = if native {
                    WindowOverlays::default()
                } else {
                    window_overlays(pid, xid)
                };
                let capture = capture_window_image(xid, pid, &overlays);
                let size = (info.width, info.height);
                let window = (f64::from(size.0), f64::from(size.1));
                let origin = (f64::from(info.x), f64::from(info.y));
                let mut all = Vec::new();
                for (index, (plan, element)) in drawn.iter().zip(&elements).enumerate() {
                    let target = match element {
                        None => None,
                        Some((element_index, name)) => {
                            let bounds = crate::atspi::get_element_bounds_for_window(
                                pid,
                                xid,
                                *element_index,
                            );
                            let rect = bounds.ok().map(|(x, y, w, h)| {
                                [
                                    f64::from(x) - origin.0,
                                    f64::from(y) - origin.1,
                                    f64::from(w),
                                    f64::from(h),
                                ]
                            });
                            let inside = |[x, y, w, h]: &[f64; 4]| {
                                *w > 0.0
                                    && *h > 0.0
                                    && x + w > 0.0
                                    && y + h > 0.0
                                    && *x < window.0
                                    && *y < window.1
                            };
                            match rect.filter(inside) {
                                Some(rect) => Some(rect),
                                None => {
                                    return Ok(Err(refused(
                                        "element_bounds_unavailable",
                                        format!(
                                        "shapes[{index}]: {name} has no place on the screen now \
                                         (scrolled away, or in a closed menu); use screenshot \
                                         pixels instead"
                                    ),
                                    )))
                                }
                            }
                        }
                    };
                    let mut plan = plan.clone();
                    match &mut plan.place {
                        Place::Points(points) => {
                            points.iter_mut().for_each(|at| *at = to_window(*at))
                        }
                        Place::Area(area) => {
                            let (x, y) = to_window((area[0], area[1]));
                            *area = [x, y, area[2] * zoom, area[3] * zoom];
                        }
                        Place::Element(_) => {}
                    }
                    let marks = marks(&plan, target, window);
                    let inside = annotation::bounds(&marks).is_some_and(|[x, y, w, h]| {
                        x + w > 0.0 && y + h > 0.0 && x < window.0 && y < window.1
                    });
                    if !inside {
                        return Ok(Err(refused(
                            "point_outside_window",
                            format!(
                                "shapes[{index}]: the {} is outside the window; coordinates are \
                             pixels of its latest get_window_state screenshot",
                                plan.kind.name()
                            ),
                        )));
                    }
                    all.extend(marks);
                }
                let target = annotation_overlay::Target {
                    window_id: xid,
                    pid,
                    size,
                };
                let shown = annotation_overlay::show(&session, target, all, add)?;
                let image = capture.and_then(|capture| preview(capture, &shown));
                Ok(Ok((info.title, shown, image)))
            })
            .await;
        let (title, shown, image) = match result {
            Ok(Ok(Ok(done))) => done,
            Ok(Ok(Err(refusal))) => return refusal,
            Ok(Err(error)) => return refused("annotation_failed", error),
            Err(error) => return ToolResult::error(format!("Task error: {error}")),
        };

        let mut text = format!(
            "{} on window {xid} {}: {}.",
            if shown.added {
                "Added to the drawing"
            } else {
                "Drew"
            },
            quoted_title(&title),
            summary(&plans, &names)
        );
        text.push_str(match shown.visibility {
            Visibility::Whole => " All of it is on the user's screen.",
            Visibility::Partly => " Other windows cover part of it.",
            Visibility::Hidden => {
                " The user can't see it now: the window is covered, minimized or on another \
                 virtual desktop. bring_to_front shows the window."
            }
        });
        let focused_id = shown.focused.as_ref().and_then(|focused| focused.window_id);
        let other = shown
            .focused
            .as_ref()
            .filter(|_| focused_id != Some(xid))
            .and_then(|focused| focused.title.as_deref());
        text.push_str(&match (other, &shown.focused) {
            (Some(other), _) => format!(
                " It stays while the focus is on this window or on {}, which has it now.",
                quoted_title(other)
            ),
            (None, Some(_)) => " It stays while the focus is on this window.".to_owned(),
            (None, None) => {
                " No window has the focus now; it stays until a window other than this one \
                 gets it."
                    .to_owned()
            }
        });
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        use pincer_core::protocol::Content;
        let mut content = Vec::new();
        match image {
            Ok(jpeg) => {
                text.push_str(
                    " The image is a capture of the window with the drawing painted on it.",
                );
                content.push(Content::image_jpeg(B64.encode(jpeg)));
            }
            Err(error) => text.push_str(&format!(" No preview: {error}.")),
        }
        content.push(Content::text(text));
        ToolResult {
            content,
            is_error: None,
            structured_content: Some(json!({
                "pid": pid,
                "window_id": xid,
                "shapes": plans.len(),
                "added": shown.added,
                "visible": match shown.visibility {
                    Visibility::Whole => "whole",
                    Visibility::Partly => "partly",
                    Visibility::Hidden => "hidden",
                },
                "focused_window_id": focused_id,
            })),
            action_record: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: (f64, f64) = (800.0, 600.0);

    fn one(shape: Value) -> Result<Plan, String> {
        plans(&json!({ "shapes": [shape] })).map(|mut plans| plans.remove(0))
    }

    #[test]
    fn shapes_are_read_with_the_calls_color_and_size() {
        let plans = plans(&json!({"color": "blue", "size": 8, "shapes": [
            {"type": "circle", "element_token": "s0000002a:11", "text": " Click \n this "},
            {"type": "ellipse", "x": 1, "y": 2, "width": 30, "height": 40, "color": "#00ff00"},
            {"type": "freehand", "points": [[1, 2]], "size": 2},
        ]}))
        .unwrap();
        assert_eq!(plans[0].place, Place::Element("s0000002a:11".into()));
        assert_eq!(plans[0].text.as_deref(), Some("Click this"));
        assert_eq!((plans[0].color, plans[0].size), ([0x1e, 0x7b, 0xff], 8.0));
        assert_eq!(plans[1].kind, Kind::Circle);
        assert_eq!(plans[1].place, Place::Area([1.0, 2.0, 30.0, 40.0]));
        assert_eq!((plans[1].color, plans[1].size), ([0, 0xff, 0], 8.0));
        assert_eq!(plans[2].size, 2.0);
    }

    #[test]
    fn a_wrong_shape_is_refused_with_what_it_takes() {
        for (shape, says) in [
            (
                json!({"type": "circle"}),
                "element_token, or x, y, width and height",
            ),
            (
                json!({"type": "circle", "x": 1, "y": 2}),
                "element_token, or x, y",
            ),
            (
                json!({"type": "box", "element_token": "s0000002a:1", "x": 1, "y": 2, "width": 3, "height": 4}),
                "either element_token",
            ),
            (
                json!({"type": "box", "x": 1, "y": 2, "width": 0, "height": 4}),
                "above 0",
            ),
            (
                json!({"type": "arrow", "points": [[1, 2]]}),
                "2 or more points",
            ),
            (
                json!({"type": "line", "element_token": "s0000002a:1"}),
                "2 or more points",
            ),
            (json!({"type": "text", "x": 1, "y": 2}), "takes text"),
            (
                json!({"type": "text", "x": 1, "y": 2, "text": " "}),
                "text is empty",
            ),
            (
                json!({"type": "text", "x": 1, "y": 2, "text": "日本"}),
                "no glyph",
            ),
            (
                json!({"type": "text", "x": 1, "y": 2, "text": "a".repeat(121)}),
                "120",
            ),
            (
                json!({"type": "line", "points": [[1, 2], [3, 4]], "color": "teal"}),
                "#rrggbb",
            ),
            (
                json!({"type": "line", "points": [[1, 2], [3, 4]], "size": 61}),
                "1 to 60",
            ),
            (json!({"type": "blob"}), "circle"),
            (
                json!({"type": "line", "points": [[1, 2], [3, 4]], "width_px": 3}),
                "width_px",
            ),
        ] {
            let error = one(shape.clone()).expect_err(&shape.to_string());
            assert!(error.starts_with("shapes[0]: "), "{error}");
            assert!(error.contains(says), "{shape}: {error}");
        }
        assert!(plans(&json!({})).is_err());
        assert_eq!(plans(&json!({"shapes": []})), Ok(Vec::new()));
        let many = vec![json!({"type": "freehand", "points": [[1, 2]]}); MAX_SHAPES + 1];
        assert!(plans(&json!({ "shapes": many })).is_err());
    }

    #[test]
    fn circles_boxes_and_arrows_leave_their_target_readable() {
        let target = [300.0, 200.0, 80.0, 24.0];
        let contains = |[x, y, w, h]: [f64; 4]| {
            x < target[0] && y < target[1] && x + w > 380.0 && y + h > 224.0
        };
        for kind in ["circle", "box"] {
            let plan =
                one(json!({"type": kind, "element_token": "s0000002a:1", "text": "Here"})).unwrap();
            let marks = marks(&plan, Some(target), WINDOW);
            let [outline, label] = &marks[..] else {
                panic!("an outline and its label")
            };
            let (Shape::Ellipse(around) | Shape::Box(around)) = &outline.shape else {
                panic!("{:?}", outline.shape)
            };
            assert!(contains(*around), "{kind} {around:?}");
            let Shape::Text { at, .. } = &label.shape else {
                panic!("{:?}", label.shape)
            };
            assert!(
                at.1 >= around[1] + around[3],
                "the label is below the outline"
            );
        }
        let plan = one(json!({"type": "arrow", "element_token": "s0000002a:1"})).unwrap();
        let marks = marks(&plan, Some(target), WINDOW);
        let Shape::Arrow(points) = &marks[0].shape else {
            panic!("{:?}", marks[0].shape)
        };
        let tip = points.last().unwrap();
        let inside = tip.0 >= 300.0 && tip.0 <= 380.0 && tip.1 >= 200.0 && tip.1 <= 224.0;
        assert!(!inside, "the head stops beside the target: {tip:?}");
    }

    #[test]
    fn the_preview_shows_the_drawing_and_its_surroundings_only() {
        let image = image::RgbaImage::from_pixel(800, 600, image::Rgba([10, 20, 30, 255]));
        let marks = vec![Mark {
            shape: Shape::Line(vec![(300.0, 300.0), (400.0, 300.0)]),
            color: [255, 0, 0],
            size: 10.0,
        }];
        let shown = annotation_overlay::Shown {
            marks,
            area: [292, 292, 116, 16],
            visibility: Visibility::Whole,
            focused: None,
            added: false,
        };
        let jpeg = preview(pincer_core::image_utils::CapturedImage::Rgba(image), &shown).unwrap();
        let crop = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert!(
            crop.width() < 500 && crop.height() < 300,
            "{:?}",
            crop.dimensions()
        );
        let reds = crop.pixels().filter(|p| p[0] > 200 && p[1] < 60).count();
        assert!(reds > 700, "{reds}");
    }

    #[test]
    fn the_definition_follows_the_shared_schema_rules() {
        let tool = AnnotateScreenTool {
            state: ToolState::new(),
        };
        let def = tool.def();
        assert_eq!(
            pincer_core::tool_schema::shared_schema_violations(TOOL, &def.input_schema),
            Vec::<String>::new()
        );
        // The schema's limits are the ones the parser enforces.
        let shape = &def.input_schema["properties"]["shapes"]["items"]["properties"];
        for size in [&shape["size"], &def.input_schema["properties"]["size"]] {
            assert_eq!(
                size["minimum"].as_f64(),
                Some(*annotation::SIZE_RANGE.start())
            );
            assert_eq!(
                size["maximum"].as_f64(),
                Some(*annotation::SIZE_RANGE.end())
            );
        }
        assert!(shape["text"]["description"]
            .as_str()
            .unwrap()
            .contains(&annotation::MAX_TEXT_CHARS.to_string()));
        for kind in shape["type"]["enum"].as_array().unwrap() {
            let parsed: Kind = serde_json::from_value(kind.clone()).unwrap();
            assert_eq!(json!(parsed.name()), *kind);
        }
    }
}
