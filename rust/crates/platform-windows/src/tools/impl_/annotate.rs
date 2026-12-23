//! annotate_screen: draw over a window for the user to look at.

use super::*;

use crate::annotation_overlay::{self, Target};
use cursor_overlay::annotate_tool::{self as shared, refused, Request};
use pincer_core::tool_args::ArgsExt;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

/// How long the window and its elements may take to answer.
const BUDGET: std::time::Duration = std::time::Duration::from_secs(15);

pub struct AnnotateScreenTool {
    pub(super) state: Arc<ToolState>,
}
static ANNOTATE_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for AnnotateScreenTool {
    fn def(&self) -> &ToolDef {
        ANNOTATE_DEF.get_or_init(shared::definition)
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let session = resolve_cursor_key(&args);
        let (plans, add) = match shared::request(&args) {
            Ok(Request::Draw { plans, add }) => (plans, add),
            Ok(Request::Clear) => {
                let clear = move || annotation_overlay::clear(&session);
                let removed = tokio::task::spawn_blocking(clear).await.unwrap_or(false);
                return shared::removed(removed);
            }
            Err(refusal) => return refusal,
        };

        // The window: named, or the one the first element token was read from.
        let from_token = shared::first_token(&plans)
            .and_then(|token| self.state.snapshots.window_for_token(token));
        let Some(hwnd) = args.opt_u64("window_id").or(from_token.map(|(_, id)| id)) else {
            return shared::no_window();
        };
        let named = args.get("pid").and_then(Value::as_u64);
        let pid = match (named, from_token) {
            (Some(pid), _) => u32::try_from(pid).ok(),
            (None, Some((pid, id))) if id == hwnd => u32::try_from(pid).ok(),
            _ => crate::win32::window_owner_pid(hwnd),
        };
        let closed = || {
            refused(
                "window_not_found",
                format!("window {hwnd} is closed; refresh list_windows"),
            )
        };
        let Some(pid) = pid.filter(|_| unsafe { IsWindow(HWND(hwnd as *mut _)) }.as_bool()) else {
            return closed();
        };
        if crate::input::window_is_iconic(hwnd) {
            return refused(
                "window_minimized",
                format!("window {hwnd} is minimized; show it with bring_to_front first"),
            );
        }

        // Screenshot pixels to window pixels, once for the whole call.
        let mut pixels = shared::Pixels {
            offset: (0.0, 0.0),
            zoom: 1.0,
        };
        if shared::by_pixels(&plans) {
            if args.bool_or("from_zoom", false) {
                match self.state.zoom_context(&args, pid, Some(hwnd)) {
                    Ok(zoom) => {
                        pixels.offset = zoom.zoom_to_window(0.0, 0.0);
                        pixels.zoom = zoom.zoom_to_window(1.0, 0.0).0 - pixels.offset.0;
                    }
                    Err(refusal) => return refusal,
                }
            } else {
                match screenshot_scale(&self.state, &args, pid, Some(hwnd)) {
                    Ok(scale) => pixels.zoom = scale,
                    Err(refusal) => return refusal,
                }
            }
        }

        let mut elements = Vec::with_capacity(plans.len());
        for (index, plan) in plans.iter().enumerate() {
            let shared::Place::Element(token) = &plan.place else {
                elements.push(None);
                continue;
            };
            let mut token_args = args.clone();
            token_args["element_token"] = json!(token);
            token_args["window_id"] = json!(hwnd);
            match self.state.snapshots.resolve(pid as i32, &token_args) {
                Ok(pincer_core::element_token::ResolvedElement::Element {
                    element_index,
                    element,
                    ..
                }) => elements.push(Some((element_index, element))),
                Ok(pincer_core::element_token::ResolvedElement::None) => {
                    return refused(
                        "invalid_arguments",
                        format!("shapes[{index}]: element_token names no element"),
                    )
                }
                Err(refusal) => return refusal,
            }
        }

        let drawn = plans.clone();
        let progress = shared::Progress::default();
        let (drawing, owner) = (progress.clone(), session.clone());
        let draw = move || -> anyhow::Result<Result<_, ToolResult>> {
            let window = HWND(hwnd as *mut _);
            // Before the drawing goes up: some windows can only be captured
            // from the screen.
            let capture = crate::capture::screenshot_window_bytes(hwnd);
            let Some([x, y, width, height]) = crate::capture::picture_rect(window) else {
                anyhow::bail!("window {hwnd} has no size on the screen");
            };
            let targets: Vec<Option<shared::Target>> = elements
                .into_iter()
                .map(|element| {
                    let (index, element) = element?;
                    let (name, place) = element.describe_live(index);
                    let rect = place.map(|[left, top, width, height]| {
                        [left - x, top - y, width, height].map(f64::from)
                    });
                    Some(shared::Target { name, rect })
                })
                .collect();
            let size = (f64::from(width), f64::from(height));
            let marks = match shared::place(&drawn, &targets, pixels, size) {
                Ok(marks) => marks,
                Err(refusal) => return Ok(Err(refusal)),
            };
            let target = Target {
                hwnd,
                size: (width as u32, height as u32),
            };
            let shown = drawing.draw(|| annotation_overlay::show(&session, target, marks, add))?;
            let image =
                capture.and_then(|png| shared::preview(image::load_from_memory(&png)?, &shown));
            let names: Vec<Option<String>> = targets
                .into_iter()
                .map(|target| target.map(|target| target.name))
                .collect();
            let title = crate::win32::window_title(window);
            Ok(Ok((title, names, shown, image)))
        };
        let result = tokio::time::timeout(BUDGET, tokio::task::spawn_blocking(draw)).await;
        if !matches!(result, Ok(Ok(Ok(_)))) {
            // The work may still be running, and a later call may draw again as
            // soon as this one answers.
            let undo = move || {
                if progress.give_up() {
                    annotation_overlay::forget(&owner);
                }
            };
            let _ = tokio::task::spawn_blocking(undo).await;
        }
        let (title, names, shown, image) = match result {
            Ok(Ok(Ok(Ok(done)))) => done,
            Ok(Ok(Ok(Err(refusal)))) => return refusal,
            Ok(Ok(Err(error))) => return refused("annotation_failed", error),
            Ok(Err(error)) => return ToolResult::error(format!("Task error: {error}")),
            Err(_) => {
                return refused(
                    "annotation_failed",
                    format!("window {hwnd} did not answer within {BUDGET:?}"),
                )
            }
        };
        shared::reply(shared::Drawn {
            pid,
            window_id: hwnd,
            title: &title,
            plans: &plans,
            names: &names,
            shown: &shown,
            image,
        })
    }
}
