//! annotate_screen: draw over a window for the user to look at.

use super::*;

use crate::annotation_overlay;
use cursor_overlay::annotate_tool::{self as shared, refused, Request, TOOL};

// ── annotate_screen ───────────────────────────────────────────────────────────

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
        if let Some(reason) = annotation_overlay::unavailable_reason() {
            return refused("annotation_unavailable", reason);
        }

        // The window: named, or the one the first element token was read from.
        let from_token = shared::first_token(&plans)
            .and_then(|token| self.state.snapshots.window_for_token(token));
        let Some(xid) = args.opt_u64("window_id").or(from_token.map(|(_, id)| id)) else {
            return shared::no_window();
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
        let (offset, zoom) = if shared::by_pixels(&plans) {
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
        let pixels = shared::Pixels { offset, zoom };

        let mut elements = Vec::with_capacity(plans.len());
        for (index, plan) in plans.iter().enumerate() {
            let shared::Place::Element(token) = &plan.place else {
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
        let progress = shared::Progress::default();
        let (drawing, owner) = (progress.clone(), session.clone());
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
                let targets: Vec<Option<shared::Target>> = elements
                    .into_iter()
                    .map(|element| {
                        let (index, name) = element?;
                        let bounds =
                            crate::atspi::get_element_bounds_for_window(pid, xid, index).ok();
                        let rect = bounds.map(|(x, y, w, h)| {
                            [
                                f64::from(x) - origin.0,
                                f64::from(y) - origin.1,
                                f64::from(w),
                                f64::from(h),
                            ]
                        });
                        Some(shared::Target { name, rect })
                    })
                    .collect();
                let marks = match shared::place(&drawn, &targets, pixels, window) {
                    Ok(marks) => marks,
                    Err(refusal) => return Ok(Err(refusal)),
                };
                let target = annotation_overlay::Target {
                    window_id: xid,
                    pid,
                    size,
                };
                let shown =
                    drawing.draw(|| annotation_overlay::show(&session, target, marks, add))?;
                let image =
                    capture.and_then(|capture| shared::preview(capture.into_dynamic()?, &shown));
                Ok(Ok((info.title, shown, image)))
            })
            .await;
        if !matches!(result, Ok(Ok(_))) {
            // The work may still be running, and a later call may draw again as
            // soon as this one answers.
            let undo = move || {
                if progress.give_up() {
                    annotation_overlay::forget(&owner);
                }
            };
            let _ = tokio::task::spawn_blocking(undo).await;
        }
        let (title, shown, image) = match result {
            Ok(Ok(Ok(done))) => done,
            Ok(Ok(Err(refusal))) => return refusal,
            Ok(Err(error)) => return refused("annotation_failed", error),
            Err(error) => return ToolResult::error(format!("Task error: {error}")),
        };

        shared::reply(shared::Drawn {
            pid,
            window_id: xid,
            title: &title,
            plans: &plans,
            names: &names,
            shown: &shown,
            image,
        })
    }
}
