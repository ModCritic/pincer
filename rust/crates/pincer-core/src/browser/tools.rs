//! Browser state, preparation, navigation, input, and page-owned dialog tools.
//!
//! Schemas, annotations, and exact-or-refused semantics live here; OS
//! identity comes from the [`BrowserPlatform`] adapter; CDP mechanics
//! from [`super::engine`]. All structured outputs share the shape
//! `{"status": "ok" | "refused", ...}`.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::protocol::{Content, ToolResult};
use crate::tool::{ProtectedResourceOwnership, Tool, ToolDef, ToolRegistry};
use crate::tool_args::ArgsExt;
use crate::untrusted_text;

use super::cdp_ws::{CallOrDialog, CdpConnection, CdpDialogState};
use super::download::BrowserDownloadTool;
use super::engine::{enable_dialog_events, BrowserEngine, BrowserTabScreenshot};
use super::platform::{
    BrowserVisualActionKind, PrepareAction, PrepareProfile, PrepareProfileMode, PrepareRequest,
    PrepareStrategy,
};
use super::pointer::BrowserPointerTool;
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::session_schema as schema_session;
use super::store::BrowserActionKind;
use super::types::BindingQuality;

/// Register the complete browser surface against one shared engine. Platform
/// crates call this from their `register_all` after constructing the
/// engine with their adapter.
///
/// Every browser tool's input schema is closed (`additionalProperties:
/// false`), so dispatch refuses an unknown or misspelled argument the way it
/// does for desktop tools; at bfc42c0 `"snapshot-format"` or
/// `"delivery-mode"` was dropped and the call ran with the default. Nothing
/// passes extra public fields to these tools: run_steps and run_script cannot
/// call them, and the fields transports add start with `_`, which dispatch
/// strips before the check.
pub fn register_browser_tools(engine: &Arc<BrowserEngine>, registry: &mut ToolRegistry) {
    registry.register(Box::new(GetBrowserStateTool::new(engine.clone())));
    registry.register(Box::new(BrowserPrepareTool::new(engine.clone())));
    registry.register(Box::new(BrowserNavigateTool::new(engine.clone())));
    registry.register(Box::new(BrowserClickTool::new(engine.clone())));
    registry.register(Box::new(BrowserTypeTool::new(engine.clone())));
    registry.register(Box::new(BrowserDialogTool::new(engine.clone())));
    registry.register(Box::new(BrowserSetInputFilesTool::new(engine.clone())));
    registry.register(Box::new(BrowserDownloadTool::new(engine.clone())));
    registry.register(Box::new(BrowserPointerTool::new(engine.clone())));
}

// ── Shared helpers ───────────────────────────────────────────────────────────

// Bounds for page-authored strings in results (survey finding BROWSE-7). A
// page sets its own URL through `history.pushState` (Chrome accepts about
// 2 MB), its title, and the attributes a dom_refs_v1 label joins; a bind
// result lists every tab, background tabs included.
const MAX_RESULT_URL_CHARS: usize = 1_000;
const MAX_SUMMARY_URL_CHARS: usize = 200;
const MAX_RESULT_TITLE_CHARS: usize = 300;
const MAX_REF_LABEL_CHARS: usize = 1_000;
const MAX_REF_NODE_NAME_CHARS: usize = 100;

/// Page-authored text for one result field: cut to `max_chars` with the
/// original length stated, then controls and invisible characters shown as
/// `\u{hex}` escapes.
fn page_text(text: &str, max_chars: usize) -> String {
    untrusted_text::invisible(&untrusted_text::clip(text, max_chars)).into_owned()
}

/// The public caller session id, falling back to the daemon's internal mirror.
fn session_of(args: &Value) -> String {
    args.opt_str("session")
        .or_else(|| args.opt_str("_session_id"))
        .unwrap_or_else(|| "default".into())
}

/// Target/ref minting requires an explicit (non-default) session so the
/// capability namespace has a real owner whose end event cleans it up.
fn require_explicit_session(args: &Value) -> Result<String, ToolResult> {
    let sid = session_of(args);
    if sid.is_empty() || sid == "default" {
        return Err(ToolResult::error(
            "Browser targets and page refs are session-scoped capabilities — declare an \
             explicit session (start_session) and pass its id on this call.",
        ));
    }
    Ok(sid)
}

/// `delivery_mode` of a trusted page mutation: `background` (default)
/// refuses trusted input that would activate the browser window on platforms
/// where the trusted route cannot stay in the background; `foreground`
/// accepts that activation. Returns true for `foreground`.
pub(crate) fn parse_delivery_mode(args: &Value) -> Result<bool, String> {
    match args.get("delivery_mode").and_then(Value::as_str) {
        None => Ok(false),
        Some(mode) if mode.eq_ignore_ascii_case("background") => Ok(false),
        Some(mode) if mode.eq_ignore_ascii_case("foreground") => Ok(true),
        Some(other) => Err(format!(
            "delivery_mode must be \"background\" or \"foreground\", got {other:?}"
        )),
    }
}

fn schema_delivery_mode() -> Value {
    json!({
        "type": "string",
        "enum": ["background", "foreground"],
        "default": "background",
        "description": "background (default) refuses trusted input where it would activate the browser window, including Linux Chromium configurations whose trusted route cannot stay in the background. foreground accepts that activation, for a browser whose window nobody else is using (for example inside a sandbox)."
    })
}

fn schema_target_id() -> Value {
    json!({
        "type": "string",
        "description": "Opaque browser target id minted by get_browser_state \
            (session-scoped; never a CDP id)."
    })
}

fn schema_tab_id() -> Value {
    json!({
        "type": "string",
        "description": "Opaque tab id from get_browser_state (session-scoped)."
    })
}

/// Tail for a page action whose effect Pincer cannot see (trusted input
/// reports delivery, not what the page did). Round 3 and 4 testers each
/// asked what `effect: unverifiable` meant for a click that worked.
pub(crate) const PAGE_EFFECT_UNVERIFIED: &str =
    "not verified: read the page with get_browser_state to check";

fn schema_ref() -> Value {
    json!({
        "type": "string",
        "description": "Page element ref in the p<snapshot>:<index> namespace from \
            get_browser_state. Refs are invalidated by navigation and by every newer \
            snapshot of the same tab, a `query` read included, and indexes are renumbered \
            each time: take the ref from the latest snapshot by its name."
    })
}

/// The session a protected-resource check is for, as the caller names it and
/// as the runtime stores it. A call without a `session` label belongs to the
/// connection's default session, whose private key dispatch puts in
/// `_session_id` for these checks.
fn attested_session(args: &Value) -> Option<(&str, String)> {
    let named = |key| {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty())
    };
    if let Some(session) = named("session") {
        let runtime_session = crate::tool::current_dispatch_authorization_context()
            .map(|context| context.runtime_session_key(session))
            .unwrap_or_else(|| session.to_owned());
        return Some((session, runtime_session));
    }
    named("_session_id").map(|session| (session, session.to_owned()))
}

pub(crate) fn browser_resource_ownership(
    engine: &BrowserEngine,
    args: &Value,
) -> ProtectedResourceOwnership {
    let Some((session, runtime_session)) = attested_session(args) else {
        return ProtectedResourceOwnership::UserOwned;
    };
    let pid = args.get("pid").and_then(Value::as_i64).or_else(|| {
        args.get("target_id")
            .and_then(Value::as_str)
            .and_then(|target_id| engine.store.get_target(&runtime_session, target_id).ok())
            .map(|target| target.pid)
    });
    if pid.is_some_and(|pid| {
        engine.is_driver_owned_pid_for_session(&runtime_session, pid)
            || engine.is_driver_owned_pid_for_session(session, pid)
    }) {
        ProtectedResourceOwnership::DriverOwned
    } else {
        ProtectedResourceOwnership::UserOwned
    }
}

pub(crate) async fn browser_protected_resource_scope(
    engine: &BrowserEngine,
    args: &Value,
    tool_name: &str,
) -> Result<Option<Value>, String> {
    let (_, runtime_session) = attested_session(args)
        .ok_or_else(|| "the browser operation requires a session".to_owned())?;
    let target_id = args
        .get("target_id")
        .and_then(Value::as_str)
        .filter(|target| !target.is_empty())
        .ok_or_else(|| "the browser operation requires an exact target_id".to_owned())?;
    let tab_id = args
        .get("tab_id")
        .and_then(Value::as_str)
        .filter(|tab| !tab.is_empty())
        .ok_or_else(|| "the browser operation requires an exact tab_id".to_owned())?;
    let (validated, live_origin) = engine
        .attest_protected_tab(&runtime_session, target_id, tab_id)
        .await
        .map_err(|error| error.message)?;
    let target = validated.record;
    let tab = validated.tab;
    let requested_origin = if tool_name == "browser_navigate" {
        let requested = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "browser_navigate requires a destination URL".to_owned())?;
        if requested.to_ascii_lowercase().starts_with("about:") {
            Some("about:".to_owned())
        } else {
            let parsed = url::Url::parse(requested)
                .map_err(|_| "the destination URL is invalid".to_owned())?;
            Some(parsed.origin().ascii_serialization())
        }
    } else {
        None
    };
    let action_class = match tool_name {
        "get_browser_state" => "page_observation",
        "browser_navigate" => "navigation",
        "browser_dialog" => "page_dialog_resolution",
        _ => "page_input",
    };
    let mut resource = json!({
        "kind": "authenticated_browser_tab",
        "target_id": target_id,
        "tab_id": tab_id,
        "pid": target.pid,
        "process_fingerprint": target.fingerprint,
        "binding_generation": target.generation,
        "cdp_target_id": tab.cdp_target_id,
        "tab_generation": tab.generation,
        "live_origin": live_origin,
        "requested_origin": requested_origin,
        "action_class": action_class,
    });
    if tool_name == "browser_dialog" {
        resource["dialog_id"] = args.get("dialog_id").cloned().unwrap_or(Value::Null);
        resource["dialog_action"] = args.get("action").cloned().unwrap_or(Value::Null);
        resource["delivery_mode"] = Value::String(
            args.get("delivery_mode")
                .and_then(Value::as_str)
                .unwrap_or("background")
                .to_owned(),
        );
        resource["prompt_text_present"] =
            Value::Bool(args.get("prompt_text").and_then(Value::as_str).is_some());
    }
    Ok(Some(resource))
}

fn semantic_ref_value(listed: &super::engine::SemanticListedRef) -> Value {
    json!({
        "ref": listed.external,
        "role": listed.node.role,
        "name": listed.node.name,
        "value": listed.node.value,
        "states": listed.node.states,
        "actions": listed.node.actions.iter().map(|action| action.as_str()).collect::<Vec<_>>(),
        "frame": listed.node.frame.kind.as_str(),
        "visibility": listed.node.visibility.as_str(),
    })
}

/// Said when a semantic query selects nothing, so an empty ref list is not
/// mistaken for an empty page.
fn no_query_match_note(query: &str) -> String {
    format!(
        "no node matches query {}; query matches words in roles, accessible names, values and \
         page text, so retry with words shown on the page, or omit query to read the viewport",
        serde_json::to_string(query.trim()).unwrap_or_default()
    )
}

fn with_tab_screenshot(mut result: ToolResult, screenshot: BrowserTabScreenshot) -> ToolResult {
    if let Some(structured) = result.structured_content.as_mut() {
        structured["screenshot"] = json!({
            "source": "cdp_tab",
            "scope": "viewport",
            "mime_type": "image/png",
            "width": screenshot.width,
            "height": screenshot.height,
            "coordinate_space": "viewport_css_px",
            "viewport_css_width": screenshot.viewport_css_width,
            "viewport_css_height": screenshot.viewport_css_height,
            "pixel_to_css_scale_x": screenshot.pixel_to_css_scale_x,
            "pixel_to_css_scale_y": screenshot.pixel_to_css_scale_y,
            "tab_activation": "not_requested",
            "window_foregrounding": "not_requested",
        });
        structured["screenshot_width"] = json!(screenshot.width);
        structured["screenshot_height"] = json!(screenshot.height);
        structured["screenshot_mime_type"] = json!("image/png");
    }
    result
        .content
        .insert(0, Content::image_png(screenshot.data_base64));
    result
}

// ── get_browser_state ────────────────────────────────────────────────────────

pub struct GetBrowserStateTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl GetBrowserStateTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "get_browser_state".into(),
            description: "Read-only browser inspection. Mode 1 (bind): pass pid + \
                window_id of a native browser window to classify it, correlate it to \
                a CDP target (exact-or-refuse), and mint a session-scoped target id \
                plus tab ids. Mode 2 (snapshot): pass target_id + tab_id. The \
                dom_refs_v1 compatibility format returns composed DOM refs. \
                semantic_v2 joins accessibility, DOM, layout, and viewport state; \
                ranks visible content before retained/offscreen state; and returns a \
                semantic outline, typed action refs, content refs, scoped reads, and \
                opaque continuation. Never performs setup: a browser that is not \
                attached yet refuses with browser_consent_required, whose detail.next_call \
                names the browser_prepare call that attaches it, or browser_requires_setup \
                (run browser_prepare). Use this route for any web page in Chrome, Edge or Brave; \
                desktop pointer tools move the user's pointer."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pid": { "type": "integer", "description": "Native browser process id (bind mode)." },
                    "window_id": { "type": "integer", "description": "Native window id owned by pid (bind mode)." },
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "session": schema_session(),
                    "snapshot_format": {
                        "type": "string",
                        "enum": ["dom_refs_v1", "semantic_v2"],
                        "description": "\"dom_refs_v1\" (default) lists interactive elements, often labeled by raw attributes such as id=... or href=...; \"semantic_v2\" adds roles, accessible names and page text, and is required for query, scope_ref and continuation (pass query to keep it short)."
                    },
                    "scope_ref": {
                        "type": "string",
                        "description": "Requires snapshot_format \"semantic_v2\". A current semantic or content ref whose subtree to read."
                    },
                    "query": {
                        "type": "string",
                        "description": "Requires snapshot_format \"semantic_v2\". Read-only, case-insensitive substring match over role, accessible name and visible text."
                    },
                    "continuation": {
                        "type": "string",
                        "description": "Requires snapshot_format \"semantic_v2\". The continuation token from an earlier semantic_v2 response."
                    },
                    "include_screenshot": {
                        "type": "boolean",
                        "default": false,
                        "description": "Capture the exact tab viewport as PNG through CDP without selecting the tab or foregrounding its native window. The request refuses if capture cannot be completed."
                    },
                },
                "additionalProperties": false
            }),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for GetBrowserStateTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if adapter_id == "private_observation" {
            browser_resource_ownership(&self.engine, args)
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, String> {
        if adapter_id == "private_observation"
            && args.get("target_id").and_then(Value::as_str).is_some()
        {
            browser_protected_resource_scope(&self.engine, args, "get_browser_state").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        // Snapshot mode: target_id (+ tab_id) — uses existing capabilities.
        if let Some(target_id) = args.opt_str("target_id") {
            let session = match require_explicit_session(&args) {
                Ok(s) => s,
                Err(e) => return e,
            };
            let tab_id = match args.opt_str("tab_id") {
                Some(t) => t,
                None => {
                    return BrowserRefusal::new(
                        BrowserRefusalCode::BrowserTabRequired,
                        "snapshot mode requires a tab_id from a prior bind",
                    )
                    .to_tool_result()
                }
            };
            let snapshot_format = args
                .opt_str("snapshot_format")
                .unwrap_or_else(|| "dom_refs_v1".into());
            let include_screenshot = match args.get("include_screenshot") {
                None => false,
                Some(Value::Bool(include)) => *include,
                Some(_) => {
                    return ToolResult::error(
                        "Field include_screenshot has wrong type: expected boolean",
                    )
                }
            };
            if snapshot_format != "dom_refs_v1" && snapshot_format != "semantic_v2" {
                return ToolResult::error(format!(
                    "snapshot_format must be \"dom_refs_v1\" or \"semantic_v2\", got {snapshot_format:?}"
                ));
            }
            if snapshot_format == "dom_refs_v1"
                && (args.opt_str("scope_ref").is_some()
                    || args.opt_str("query").is_some()
                    || args.opt_str("continuation").is_some())
            {
                return ToolResult::error(
                    "scope_ref, query, and continuation require snapshot_format=\"semantic_v2\"",
                );
            }
            if snapshot_format == "semantic_v2" {
                let snapshot = match self
                    .engine
                    .snapshot_tab_semantic(
                        &session,
                        &target_id,
                        &tab_id,
                        args.opt_str("scope_ref").as_deref(),
                        args.opt_str("query").as_deref(),
                        args.opt_str("continuation").as_deref(),
                    )
                    .await
                {
                    Ok(outcome) => {
                        let refs = outcome
                            .refs
                            .iter()
                            .map(semantic_ref_value)
                            .collect::<Vec<_>>();
                        let content_refs = outcome
                            .content_refs
                            .iter()
                            .map(semantic_ref_value)
                            .collect::<Vec<_>>();
                        let no_match_note = args
                            .opt_str("query")
                            .filter(|query| !query.trim().is_empty())
                            .filter(|_| refs.is_empty() && content_refs.is_empty())
                            .map(|query| no_query_match_note(&query));
                        let mut summary = format!(
                            "semantic snapshot p{} of {}: {} action ref(s), {} content ref(s)",
                            outcome.snapshot_id,
                            page_text(&outcome.url, MAX_SUMMARY_URL_CHARS),
                            refs.len(),
                            content_refs.len()
                        );
                        if let Some(note) = &no_match_note {
                            summary.push_str("; ");
                            summary.push_str(note);
                        }
                        let mut result = ToolResult::text(summary).with_structured(json!({
                            "status": "ok",
                            "mode": "snapshot",
                            "target_id": target_id,
                            "tab_id": tab_id,
                            "snapshot": {
                                "id": format!("p{}", outcome.snapshot_id),
                                "format": "semantic_v2",
                                "complete": outcome.complete,
                                "scope": outcome.scope,
                                "selected_nodes": outcome.selected_nodes,
                                "total_nodes": outcome.total_nodes,
                                "node_budget": super::semantic::DEFAULT_SEMANTIC_NODE_BUDGET,
                                "omitted": {
                                    "css_hidden": outcome.omissions.css_hidden,
                                    "offscreen": outcome.omissions.offscreen,
                                    "page_occluded": outcome.omissions.page_occluded,
                                    "no_layout": outcome.omissions.no_layout,
                                    "unknown": outcome.omissions.unknown,
                                    "budget": outcome.omissions.budget,
                                    "unprovable_frame": outcome.omissions.unprovable_frame,
                                },
                                "continuation": outcome.continuation,
                            },
                            "page": {
                                "url": page_text(&outcome.url, MAX_RESULT_URL_CHARS),
                                "title": page_text(&outcome.title, MAX_RESULT_TITLE_CHARS),
                            },
                            "outline": outcome.outline,
                            "refs": refs,
                            "content_refs": content_refs,
                            "oopif": {
                                "status": outcome.oopif.as_str(),
                                "frames": outcome.oopif.frames(),
                            },
                        }));
                        if let (Some(note), Some(structured)) =
                            (no_match_note, result.structured_content.as_mut())
                        {
                            structured["note"] = json!(note);
                        }
                        result
                    }
                    Err(refusal) => return refusal.to_tool_result(),
                };
                if include_screenshot {
                    return match self
                        .engine
                        .capture_tab_screenshot(&session, &target_id, &tab_id)
                        .await
                    {
                        Ok(screenshot) => with_tab_screenshot(snapshot, screenshot),
                        Err(refusal) => refusal.to_tool_result(),
                    };
                }
                return snapshot;
            }
            let snapshot = match self
                .engine
                .snapshot_tab(&session, &target_id, &tab_id)
                .await
            {
                Ok(outcome) => {
                    let ref_list: Vec<Value> = outcome
                        .refs
                        .iter()
                        .map(|(ext, entry)| {
                            json!({
                                "ref": ext,
                                "node": page_text(&entry.node_name, MAX_REF_NODE_NAME_CHARS),
                                "label": entry
                                    .label
                                    .as_deref()
                                    .map(|label| page_text(label, MAX_REF_LABEL_CHARS)),
                                "frame": entry.frame.kind.as_str(),
                            })
                        })
                        .collect();
                    ToolResult::text(format!(
                        "snapshot p{} of {}: {} interactive element(s)",
                        outcome.snapshot_id,
                        page_text(&outcome.url, MAX_SUMMARY_URL_CHARS),
                        ref_list.len()
                    ))
                    .with_structured(json!({
                        "status": "ok",
                        "mode": "snapshot",
                        "target_id": target_id,
                        "tab_id": tab_id,
                        "snapshot_id": format!("p{}", outcome.snapshot_id),
                        "url": page_text(&outcome.url, MAX_RESULT_URL_CHARS),
                        "refs": ref_list,
                        "truncated": outcome.truncated,
                        "oopif": {
                            "status": outcome.oopif.as_str(),
                            "frames": outcome.oopif.frames(),
                        },
                    }))
                }
                Err(refusal) => return refusal.to_tool_result(),
            };
            if include_screenshot {
                return match self
                    .engine
                    .capture_tab_screenshot(&session, &target_id, &tab_id)
                    .await
                {
                    Ok(screenshot) => with_tab_screenshot(snapshot, screenshot),
                    Err(refusal) => refusal.to_tool_result(),
                };
            }
            return snapshot;
        }

        // Bind mode: pid + window_id.
        let pid = match args.require_i64("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let window_id = match args.require_u64("window_id") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return e,
        };

        let transport_session = args.opt_str("_transport_session_id");
        match self
            .engine
            .bind_native(&session, transport_session.as_deref(), pid, window_id)
            .await
        {
            Ok((target_id, record)) => {
                let tabs: Vec<Value> = record
                    .tabs
                    .values()
                    .map(|t| {
                        json!({
                            "tab_id": t.tab_id,
                            "title": page_text(&t.title, MAX_RESULT_TITLE_CHARS),
                            "url": page_text(&t.url, MAX_RESULT_URL_CHARS),
                            "active": t.active,
                        })
                    })
                    .collect();
                let quality = match record.quality {
                    BindingQuality::Exact => "exact",
                    BindingQuality::Heuristic => "heuristic",
                };
                let binding_route = if record.cdp_window_id.is_some() {
                    "native_cdp_window"
                } else {
                    "embedded_single_page"
                };
                ToolResult::text(format!(
                    "bound target {target_id} ({quality}) with {} tab(s)",
                    tabs.len()
                ))
                .with_structured(json!({
                    "status": "ok",
                    "mode": "bind",
                    "target_id": target_id,
                    "binding_quality": quality,
                    "binding_route": binding_route,
                    "endpoint_transport": record.endpoint_transport,
                    "endpoint_access_class": record.endpoint_access_class,
                    "mutation_allowed": record.quality == BindingQuality::Exact,
                    "native_title": page_text(&record.native_title, MAX_RESULT_TITLE_CHARS),
                    "tabs": tabs,
                }))
            }
            Err(refusal) => refusal.to_tool_result(),
        }
    }
}

// ── browser_prepare ──────────────────────────────────────────────────────────

pub struct BrowserPrepareTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserPrepareTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_prepare".into(),
            description: "Attach the browser tools to a browser. If the task does not need the \
                user's logins, prefer a driver-owned isolated profile: allow_launch=true and \
                profile {\"mode\":\"isolated_new\"}. Attaching to the user's running Chrome, \
                Edge or Brave (pid, window_id, session and strategy \
                {\"kind\":\"existing_profile\"}, as in get_browser_state's detail.next_call) \
                reaches their logged-in profile, so ask the user first. Then find the \
                browser window with list_windows({pid: <prepared_pid>}), call \
                get_browser_state({pid, window_id}), and act with browser_click, browser_type \
                or browser_pointer. The call attaches, or refuses with nothing changed and says \
                why.\n\n\
                Isolated launch follows the runtime permission mode, starts a separate browser, \
                and never copies, modifies or ends the user's profile. Without pid, only a \
                platform-attested system Chrome/Edge install (on Linux, a root-owned package) is \
                used. The result's lifecycle object says when the browser ends: with the \
                session after idle_expires_in_seconds idle, or earlier on end, disconnect, \
                revocation or shutdown. An isolated_named profile persists after the session; \
                an isolated_new one does not.\n\n\
                Existing profile: refused unless the runtime authorizes it (standard mode: a \
                --grant existing-profile launch grant or an embedding authorization host; \
                bounded: a launch-approved resource manifest; unrestricted: explicit trusted \
                startup risk acceptance). MCP transport approval is not authorization. Once \
                authorized, it may open the browser's remote-debugging page, tick its \
                per-instance checkbox and close that tab; every visible effect is reported."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pid": { "type": "integer", "description": "Browser process id. Required except for an isolated_new/isolated_named launch with allow_launch=true." },
                    "window_id": { "type": "integer", "description": "Exact native window approval anchor; required for strategy.kind=existing_profile." },
                    "allow_launch": {
                        "type": "boolean",
                        "description": "Allow a separate driver-owned isolated Chromium process to be launched (default false)."
                    },
                    "profile": {
                        "type": "object",
                        "description": "Isolated profile to launch with allow_launch=true: mode isolated_new is a fresh throwaway profile, isolated_named reuses the named driver-owned one. Never a user profile.",
                        "properties": {
                            "mode": { "type": "string", "enum": ["isolated_new", "isolated_named"] },
                            "name": { "type": "string", "description": "Required only for isolated_named; 1-64 path-safe ASCII characters." }
                        },
                        "required": ["mode"],
                        "additionalProperties": false
                    },
                    "strategy": {
                        "type": "object",
                        "description": "Attach to a running browser instead of launching: an object {\"kind\":\"existing_profile\"}, not a string. Attaches to the user's profile at pid/window_id, subject to profile authorization.",
                        "properties": {
                            "kind": { "type": "string", "enum": ["existing_profile"] }
                        },
                        "required": ["kind"],
                        "additionalProperties": false
                    },
                    "delivery_mode": {
                        "type": "string",
                        "enum": ["background", "foreground"],
                        "default": "background",
                        "description": "Existing-profile attachment only. background (default) refuses with background_unavailable, before any visible effect, where attaching would bring the browser in front of the user's app (a window on another Space attaches in the background). foreground accepts that, for an unused screen or when the user agreed; the previous front app is restored after."
                    },
                    "session": schema_session(),
                },
                // Keep the top-level input schema a plain object. Bedrock rejects
                // anyOf/oneOf/allOf at this level, so the conditional pid/profile
                // contract is described above and enforced by invoke instead.
                "required": [],
                "additionalProperties": false
            }),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserPrepareTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let session = match require_explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
        };
        let profile = match args.get("profile") {
            None | Some(Value::Null) => None,
            Some(value) => match serde_json::from_value::<PrepareProfile>(value.clone()) {
                Ok(profile) => Some(profile),
                Err(error) => {
                    return ToolResult::error(format!("invalid browser profile request: {error}"))
                }
            },
        };
        let strategy = match args.get("strategy") {
            None | Some(Value::Null) => None,
            Some(value) => match serde_json::from_value::<PrepareStrategy>(value.clone()) {
                Ok(strategy) => Some(strategy),
                Err(error) => {
                    return ToolResult::error(format!(
                        "invalid browser preparation strategy ({error}). Pass an object: \
                         \"strategy\": {{\"kind\": \"existing_profile\"}}, with pid and \
                         window_id from list_windows."
                    ))
                }
            },
        };
        let allow_launch = args.opt_bool("allow_launch").unwrap_or(false);
        let foreground = match parse_delivery_mode(&args) {
            Ok(foreground) => foreground,
            Err(error) => return ToolResult::error(error),
        };
        let pid = match args.get("pid") {
            None => None,
            Some(_) => match args.require_i64("pid") {
                Ok(pid) => Some(pid),
                Err(error) => return error,
            },
        };
        let pid_optional = strategy.is_none() && profile.is_some() && allow_launch;
        if pid.is_none() && !pid_optional {
            return match args.require_i64("pid") {
                Ok(_) => unreachable!("pid was already parsed"),
                Err(error) => error,
            };
        }
        let profile_mode = profile.as_ref().map(|profile| profile.mode);
        let transport_session = args.opt_str("_transport_session_id");
        let owner_transport = transport_session
            .clone()
            .filter(|owner| !owner.is_empty())
            .unwrap_or_else(|| session.clone());
        let request = PrepareRequest {
            pid,
            window_id: args.opt_u64("window_id"),
            session: session.clone(),
            transport_session,
            strategy,
            profile,
            allow_launch,
            foreground,
        };
        match self.engine.prepare_browser(request).await {
            Ok(outcome) => {
                let prepared = outcome.endpoint.is_some();
                let lifecycle = profile_mode
                    .filter(|_| outcome.action == PrepareAction::LaunchedIsolatedBrowser)
                    .and_then(|mode| isolated_session_lifecycle(&session, &owner_transport, mode));
                let text = format!(
                    "browser_prepare: {} — {}",
                    if prepared {
                        "endpoint available"
                    } else {
                        "no endpoint"
                    },
                    outcome.message
                );
                let mut structured = json!({
                    "status": "ok",
                    "prepared": prepared,
                    "action": outcome.action,
                    "message": outcome.message,
                    // The ws_url itself stays internal; expose only proof metadata.
                    "endpoint_ownership": outcome.endpoint.map(|e| e.ownership),
                    "prepared_pid": outcome.prepared_pid,
                    "side_effects": outcome.side_effects,
                    "attachment": outcome.attachment,
                });
                if let Some(lifecycle) = lifecycle {
                    structured["lifecycle"] = lifecycle;
                }
                ToolResult::text(text).with_structured(structured)
            }
            Err(refusal) if refusal.code == BrowserRefusalCode::BackgroundUnavailable => {
                let reason = refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.get("limitation"))
                    .and_then(Value::as_str)
                    .unwrap_or("attaching would bring the browser to the front")
                    .to_owned();
                crate::delivery::background_unavailable_result(
                    format!("browser_prepare refused: {}", refusal.message),
                    refusal.code.as_str(),
                    reason,
                    json!({
                        "status": "refused",
                        "refusal": refusal,
                    }),
                )
            }
            Err(refusal) => refusal.to_tool_result(),
        }
    }
}

fn isolated_session_lifecycle(
    session: &str,
    owner_transport: &str,
    mode: PrepareProfileMode,
) -> Option<Value> {
    let snapshot = crate::session::session_snapshot(
        session,
        owner_transport,
        crate::session::configured_session_idle_ttl(),
    )
    .filter(|snapshot| !snapshot.ending)?;
    Some(json!({
        "owner": "session",
        "idle_expires_in_seconds": snapshot.idle_ttl.as_secs(),
        "process_ends_with_session": true,
        "profile_persists_after_session": mode == PrepareProfileMode::IsolatedNamed,
    }))
}

// ── browser_navigate ─────────────────────────────────────────────────────────

pub struct BrowserNavigateTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserNavigateTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_navigate".into(),
            description: "Navigate one tab of an exactly-bound browser target to a \
                new URL: http, https or about: only (file: and data: are refused). about: pages \
                that map to chrome:// are blocked and load as about:blank#blocked even when \
                the call reports ok. Refused for heuristic bindings. \
                Navigation invalidates all p<snapshot>:<index> refs for the tab."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "url": { "type": "string", "description": "Destination URL (http:, https:, or about:)." },
                    "session": schema_session(),
                },
                "required": ["target_id", "tab_id", "url"],
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserNavigateTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if adapter_id == "browser_bound_input" {
            browser_resource_ownership(&self.engine, args)
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, String> {
        if adapter_id == "browser_bound_input" {
            browser_protected_resource_scope(&self.engine, args, "browser_navigate").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, url) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("url"),
        ) {
            (Ok(t), Ok(tab), Ok(u)) => (t, tab, u),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return e,
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("about:"))
        {
            return ToolResult::error(format!(
                "browser_navigate only accepts http/https/about URLs, got: {url}"
            ));
        }

        let _mutation = match self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await
        {
            Ok(guard) => guard,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let validated = match self
            .engine
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(v) => v,
            Err(refusal) => return refusal.to_tool_result(),
        };

        match validated
            .conn
            .call(
                Some(&validated.cdp_session),
                "Page.navigate",
                json!({ "url": url }),
            )
            .await
        {
            Ok(result) => {
                if let Some(err_text) = result.get("errorText").and_then(Value::as_str) {
                    return ToolResult::error(format!("navigation failed: {err_text}"));
                }
                // Refs die with the old document.
                self.engine
                    .store
                    .invalidate_tab_snapshots(&session, &target_id, &tab_id);
                ToolResult::text(format!("navigated {tab_id} to {url}")).with_structured(json!({
                    "status": "ok",
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "url": url,
                    "refs_invalidated": true,
                }))
            }
            Err(e) => ToolResult::error(format!("Page.navigate failed: {e}")),
        }
    }
}

// ── browser_click ────────────────────────────────────────────────────────────

pub struct BrowserClickTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserClickTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_click".into(),
            description: "Click a page element (by ref) or viewport coordinates in an \
                exactly-bound tab. On Linux the default route refuses in background delivery \
                for a standalone Chromium: pass input_route \"dom_event\" (with a ref) or \
                delivery_mode \"foreground\". The default route is trusted hardware-like input \
                (Input.dispatchMouseEvent); it refuses wherever it cannot keep a standalone \
                browser in the background, unless delivery_mode=\"foreground\" accepts that \
                the browser window may activate (for example a browser inside a sandbox). \
                input_route=\"dom_event\" (synthetic pointer and mouse \
                down/up/click sequence at the element's center, ref required) is never picked \
                automatically; it clicks without activating the window, but proves dispatch, \
                not control activation, because trust-gated \
                controls may ignore synthetic events. \
                Refused for heuristic bindings."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "session": schema_session(),
                    "ref": schema_ref(),
                    "x": { "type": "number", "description": "Viewport x (CSS px) — alternative to ref." },
                    "y": { "type": "number", "description": "Viewport y (CSS px) — alternative to ref." },
                    "delivery_mode": schema_delivery_mode(),
                    "input_route": {
                        "type": "string",
                        "enum": ["trusted", "dom_event"],
                        "description": "\"trusted\" (default): Input.dispatchMouseEvent. \
                            It refuses rather than foregrounding a standalone browser. \
                            \"dom_event\": synthetic full-background DOM click, never \
                            picked automatically; use it when the trusted route is \
                            refused in background. Dispatch does not prove the \
                            control activated; refresh page state and verify the \
                            expected postcondition."
                    },
                },
                "required": ["target_id", "tab_id"],
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserClickTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if adapter_id == "browser_bound_input" {
            browser_resource_ownership(&self.engine, args)
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, String> {
        if adapter_id == "browser_bound_input" {
            browser_protected_resource_scope(&self.engine, args, "browser_click").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id) = match (args.require_str("target_id"), args.require_str("tab_id"))
        {
            (Ok(t), Ok(tab)) => (t, tab),
            (Err(e), _) | (_, Err(e)) => return e,
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let route = args
            .opt_str("input_route")
            .unwrap_or_else(|| "trusted".into());
        if route != "trusted" && route != "dom_event" {
            return ToolResult::error(format!(
                "input_route must be \"trusted\" or \"dom_event\", got {route:?}"
            ));
        }
        let ext_ref = args.opt_str("ref");
        let coords = match (args.opt_f64("x"), args.opt_f64("y")) {
            (Some(x), Some(y)) => Some((x, y)),
            (None, None) => None,
            _ => return ToolResult::error("pass both x and y, or neither"),
        };
        if ext_ref.is_none() && coords.is_none() {
            return ToolResult::error("browser_click needs a ref or x/y coordinates");
        }
        if route == "dom_event" && ext_ref.is_none() {
            return ToolResult::error("input_route=dom_event requires a ref");
        }
        let foreground = match parse_delivery_mode(&args) {
            Ok(f) => f,
            Err(e) => return ToolResult::error(e),
        };

        // Resolve the ref BEFORE revalidation? No — revalidate first so a
        // stale binding refuses before we touch the page at all.
        let _mutation = match self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await
        {
            Ok(guard) => guard,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let validated = match self
            .engine
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(v) => v,
            Err(refusal) => return refusal.to_tool_result(),
        };
        if let Some(dialog) = validated.conn.dialog_state(&validated.tab.cdp_target_id) {
            return open_dialog_refusal(&tab_id, &dialog);
        }
        if route == "trusted" && !foreground && validated.record.cdp_window_id.is_some() {
            if let Some(limitation) = self
                .engine
                .platform
                .standalone_trusted_input_background_limitation()
            {
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserInputTrustUnavailable,
                    format!(
                        "{limitation}; use input_route=\"dom_event\" with a ref for a synthetic full-background click, or delivery_mode=\"foreground\" to accept that the browser window may activate"
                    ),
                )
                .with_detail(json!({
                    "requested_route": "trusted",
                    "limitation": limitation,
                    "alternative_route": "dom_event",
                    "alternative_requires_ref": true,
                    "alternative_delivery_mode": "foreground",
                    "trusted_delivery_attempted": false,
                }))
                .to_tool_result();
            }
        }

        // Ref path: re-prove the ref's frame/document identity and get
        // the session (tab or contained OOPIF child) its node lives in.
        let (backend_node_id, frame_kind, cdp_session) = match &ext_ref {
            Some(r) => {
                let entry = match self
                    .engine
                    .store
                    .resolve_ref(&session, &target_id, &tab_id, r)
                {
                    Ok(entry) => entry,
                    Err(refusal) => return refusal.to_tool_result(),
                };
                if entry.semantic && !entry.actions.contains(&BrowserActionKind::Click) {
                    return BrowserRefusal::new(
                        BrowserRefusalCode::BrowserActionUnavailable,
                        format!("semantic ref {r} does not declare the click action"),
                    )
                    .to_tool_result();
                }
                let frame_session = match self
                    .engine
                    .frame_session_for_mutation(
                        &session,
                        &target_id,
                        &tab_id,
                        &validated,
                        &entry.frame,
                    )
                    .await
                {
                    Ok(s) => s,
                    Err(refusal) => return refusal.to_tool_result(),
                };
                (
                    Some(entry.backend_node_id),
                    Some(entry.frame.kind.as_str()),
                    frame_session,
                )
            }
            None => (None, None, validated.cdp_session.clone()),
        };

        let conn = &validated.conn;
        let cdp = cdp_session.as_str();

        // dom_event route: explicit opt-in only.
        if route == "dom_event" {
            let backend = backend_node_id.expect("checked above");
            let resolved = match conn
                .call(
                    Some(cdp),
                    "DOM.resolveNode",
                    json!({ "backendNodeId": backend }),
                )
                .await
            {
                Ok(v) => v,
                Err(_) => {
                    return BrowserRefusal::new(
                        BrowserRefusalCode::BrowserRefStale,
                        "the ref's node no longer resolves in the live page",
                    )
                    .to_tool_result()
                }
            };
            let object_id = match resolved
                .get("object")
                .and_then(|o| o.get("objectId"))
                .and_then(Value::as_str)
            {
                Some(o) => o.to_owned(),
                None => {
                    return BrowserRefusal::new(
                        BrowserRefusalCode::BrowserRefStale,
                        "the ref's node has no live object in the page",
                    )
                    .to_tool_result()
                }
            };
            // Cursor feedback is best-effort and visual-only. A missing box
            // must not turn a valid DOM-event action into a refusal.
            let _ = conn
                .call(
                    Some(cdp),
                    "DOM.scrollIntoViewIfNeeded",
                    json!({ "backendNodeId": backend }),
                )
                .await;
            if let Ok(box_model) = conn
                .call(
                    Some(cdp),
                    "DOM.getBoxModel",
                    json!({ "backendNodeId": backend }),
                )
                .await
            {
                if let Some((x, y)) = quad_center(&box_model) {
                    self.engine
                        .visualize_browser_action(
                            &session,
                            &validated,
                            cdp,
                            x,
                            y,
                            BrowserVisualActionKind::Click,
                        )
                        .await;
                }
            }
            let dispatched = conn
                .call_until_dialog(
                    Some(cdp),
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "functionDeclaration": DOM_EVENT_CLICK_SEQUENCE,
                    }),
                    &validated.tab.cdp_target_id,
                )
                .await;
            return match dispatched {
                Ok(CallOrDialog::Dialog(dialog)) => ToolResult::text(format!(
                    "dispatched synthetic DOM click on {} in {tab_id}; {}",
                    ext_ref.as_deref().unwrap_or("?"),
                    dialog_opened_note(&dialog)
                ))
                .with_structured(json!({
                    "status": "ok",
                    "effect": "confirmed",
                    "route": "dom_event",
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "ref": ext_ref,
                    "frame": frame_kind,
                    "dialog": dialog_json(&dialog),
                    "evidence": dialog_evidence(&dialog),
                })),
                Ok(CallOrDialog::Reply(_)) => ToolResult::text(format!(
                    "dispatched synthetic DOM click on {} in {tab_id}; application effect not \
                     verified (trust-gated controls may ignore untrusted events). Refresh page \
                     state and verify the expected postcondition",
                    ext_ref.as_deref().unwrap_or("?")
                ))
                .with_structured(json!({
                    "status": "ok",
                    "effect": "unverifiable",
                    "route": "dom_event",
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "ref": ext_ref,
                    "frame": frame_kind,
                    "escalation": {
                        "recommended": "page",
                        "reason": "synthetic DOM dispatch cannot prove control activation; refresh page state and verify the expected postcondition",
                    },
                })),
                Err(e) => ToolResult::error(format!("DOM click failed: {e}")),
            };
        }

        // Trusted route: resolve a click point, then Input.dispatchMouseEvent.
        let (x, y) = match (backend_node_id, coords) {
            (Some(backend), _) => {
                // Best effort scroll-into-view; ignore failure (older Chromium).
                let _ = conn
                    .call(
                        Some(cdp),
                        "DOM.scrollIntoViewIfNeeded",
                        json!({ "backendNodeId": backend }),
                    )
                    .await;
                let box_model = match conn
                    .call(
                        Some(cdp),
                        "DOM.getBoxModel",
                        json!({ "backendNodeId": backend }),
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(_) => {
                        return BrowserRefusal::new(
                            BrowserRefusalCode::BrowserRefStale,
                            "the ref's node has no layout box — it left the DOM or is hidden",
                        )
                        .to_tool_result()
                    }
                };
                match quad_center(&box_model) {
                    Some(pt) => pt,
                    None => {
                        return BrowserRefusal::new(
                            BrowserRefusalCode::BrowserRefStale,
                            "the ref's node returned an unusable layout box",
                        )
                        .to_tool_result()
                    }
                }
            }
            (None, Some(pt)) => pt,
            (None, None) => unreachable!("validated above"),
        };

        self.engine
            .visualize_browser_action(
                &session,
                &validated,
                cdp,
                x,
                y,
                BrowserVisualActionKind::Click,
            )
            .await;

        if let Err(error) = conn
            .call(
                Some(cdp),
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
            )
            .await
        {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!(
                    "the target tab could not enter CDP focus emulation for trusted input: {error}"
                ),
            )
            .to_tool_result();
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;

        let mut delivery_error = None;
        let mut opened_dialog = None;
        for (event_type, click_count) in [("mousePressed", 1), ("mouseReleased", 1)] {
            match conn
                .call_until_dialog(
                    Some(cdp),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": event_type,
                        "x": x,
                        "y": y,
                        "button": "left",
                        "clickCount": click_count,
                    }),
                    &validated.tab.cdp_target_id,
                )
                .await
            {
                Ok(CallOrDialog::Reply(_)) => {}
                Ok(CallOrDialog::Dialog(dialog)) => {
                    opened_dialog = Some(dialog);
                    break;
                }
                Err(error) => {
                    delivery_error = Some(error);
                    break;
                }
            }
        }
        if let Some(dialog) = opened_dialog {
            // The page answers nothing while the dialog is open, so restoring
            // focus emulation can't be awaited here. CDP keeps per-target
            // order: it runs once the dialog closes, before later commands.
            let restore_conn = validated.conn.clone();
            let restore_session = cdp.to_owned();
            tokio::spawn(async move {
                let _ = restore_conn
                    .call(
                        Some(&restore_session),
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": false }),
                    )
                    .await;
            });
            return ToolResult::text(format!(
                "clicked ({x:.0}, {y:.0}) in {tab_id}; {}",
                dialog_opened_note(&dialog)
            ))
            .with_structured(json!({
                "status": "ok",
                "effect": "confirmed",
                "route": "trusted",
                "delivery_mode": if foreground { "foreground" } else { "background" },
                "target_id": target_id,
                "tab_id": tab_id,
                "ref": ext_ref,
                "frame": frame_kind,
                "x": x,
                "y": y,
                "dialog": dialog_json(&dialog),
                "evidence": dialog_evidence(&dialog),
            }));
        }
        let cleanup_error = conn
            .call(
                Some(cdp),
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": false }),
            )
            .await
            .err();
        if let Some(error) = delivery_error {
            // Trusted input is the contract; we never silently fall back to
            // synthetic events. Focus emulation has already been unwound.
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!(
                    "trusted Input route failed ({error}) — re-run with \
                     input_route=\"dom_event\" to explicitly request a synthetic click"
                ),
            )
            .to_tool_result();
        }
        if let Some(error) = cleanup_error {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!(
                    "trusted click was acknowledged but CDP focus emulation could not be restored ({error}); delivery is unknown and must not be retried automatically"
                ),
            )
            .with_detail(json!({ "delivery": "unknown", "retryable": false }))
            .to_tool_result();
        }
        ToolResult::text(format!("clicked ({x:.0}, {y:.0}) in {tab_id}; {PAGE_EFFECT_UNVERIFIED}")).with_structured(json!({
            "status": "ok",
            "route": "trusted",
            "delivery_mode": if foreground { "foreground" } else { "background" },
            "target_id": target_id,
            "tab_id": tab_id,
            "ref": ext_ref,
            "frame": frame_kind,
            "x": x,
            "y": y,
        }))
    }
}

/// The tab already shows a JavaScript dialog; until it closes the page
/// answers no DOM or Input command, so a click would hang.
fn open_dialog_refusal(tab_id: &str, dialog: &CdpDialogState) -> ToolResult {
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserActionUnavailable,
        format!(
            "{} dialog (dialog-{}) is open in {tab_id}; accept or dismiss it with browser_dialog first",
            with_article(&dialog.kind),
            dialog.generation
        ),
    )
    .with_detail(json!({ "dialog": dialog_json(dialog), "next_call": "browser_dialog" }))
    .to_tool_result()
}

fn dialog_json(dialog: &CdpDialogState) -> Value {
    json!({ "dialog_id": format!("dialog-{}", dialog.generation), "kind": dialog.kind })
}

/// Why a click that opened a dialog reports `effect: "confirmed"`: the
/// browser's `Page.javascriptDialogOpening` proves the page's handler ran.
/// The action record keeps "confirmed" only with published evidence.
pub(super) fn dialog_evidence(dialog: &CdpDialogState) -> Value {
    json!([{
        "kind": "browser_readback",
        "detail": format!(
            "the page opened {} JavaScript dialog (dialog-{})",
            with_article(&dialog.kind),
            dialog.generation
        ),
    }])
}

pub(super) fn dialog_opened_note(dialog: &CdpDialogState) -> String {
    format!(
        "the click opened {} dialog (dialog-{}); the page is blocked until browser_dialog \
         accepts or dismisses it",
        with_article(&dialog.kind),
        dialog.generation
    )
}

/// "an alert", "a confirm": the indefinite article for a dialog kind.
fn with_article(word: &str) -> String {
    let article = if word
        .chars()
        .next()
        .is_some_and(|first| "aeiouAEIOU".contains(first))
    {
        "an"
    } else {
        "a"
    };
    format!("{article} {word}")
}

/// Center of the content quad from a `DOM.getBoxModel` result.
fn quad_center(box_model: &Value) -> Option<(f64, f64)> {
    let quad = box_model.get("model")?.get("content")?.as_array()?;
    if quad.len() < 8 {
        return None;
    }
    let nums: Vec<f64> = quad.iter().filter_map(Value::as_f64).collect();
    if nums.len() < 8 {
        return None;
    }
    let xs = [nums[0], nums[2], nums[4], nums[6]];
    let ys = [nums[1], nums[3], nums[5], nums[7]];
    Some((xs.iter().sum::<f64>() / 4.0, ys.iter().sum::<f64>() / 4.0))
}

/// Synthetic click for `input_route:"dom_event"`, evaluated ON the ref's node.
///
/// `HTMLElement.click()` fires only a bare `click` with no coordinates, so
/// apps that open rows or menus from `pointerdown`/`mousedown`/`pointerup`
/// (common in React tables and grids) ignore it. This dispatches the sequence
/// a real primary-button mouse click produces, at the element's center and on
/// the hit-tested descendant there: hover, move, down, focus, up, click. Like
/// a real click, `preventDefault()` on `pointerdown` suppresses the
/// compatibility mouse events, and on `mousedown` suppresses the focus move.
/// The events stay untrusted (`isTrusted === false`).
const DOM_EVENT_CLICK_SEQUENCE: &str = "function() { \
    const el = this; \
    const doc = el.ownerDocument; \
    const view = doc.defaultView; \
    const r = el.getBoundingClientRect(); \
    const x = r.left + r.width / 2, y = r.top + r.height / 2; \
    const root = el.getRootNode(); \
    const hit = ('elementFromPoint' in root) ? root.elementFromPoint(x, y) : null; \
    const target = (hit && el.contains(hit)) ? hit : el; \
    const sx = x + (view.screenX || 0), sy = y + (view.screenY || 0); \
    const base = { bubbles: true, cancelable: true, composed: true, view, \
        clientX: x, clientY: y, screenX: sx, screenY: sy, button: 0 }; \
    const P = (type, buttons, extra) => target.dispatchEvent(new view.PointerEvent(type, \
        { ...base, buttons, pointerId: 1, pointerType: 'mouse', isPrimary: true, \
          width: 1, height: 1, pressure: buttons ? 0.5 : 0, ...extra })); \
    const M = (type, buttons, extra) => target.dispatchEvent(new view.MouseEvent(type, \
        { ...base, buttons, detail: 0, ...extra })); \
    P('pointerover', 0); P('pointerenter', 0, { bubbles: false, cancelable: false }); \
    M('mouseover', 0); M('mouseenter', 0, { bubbles: false, cancelable: false }); \
    P('pointermove', 0); M('mousemove', 0); \
    const compat = P('pointerdown', 1); \
    if (compat && M('mousedown', 1, { detail: 1 })) { \
        const focusable = target.closest('a[href],button,input,select,textarea,summary,[tabindex],[contenteditable=\"\"],[contenteditable=\"true\"]'); \
        if (focusable && typeof focusable.focus === 'function') focusable.focus({ preventScroll: true }); \
    } \
    P('pointerup', 0); \
    if (compat) M('mouseup', 0, { detail: 1 }); \
    M('click', 0, { detail: 1 }); \
    return true; \
}";

// ── browser_type ─────────────────────────────────────────────────────────────

/// Editability check evaluated ON the ref's node (`this`), so focus is
/// verified against the node's own root — Document or ShadowRoot — and
/// behaves the same in the main frame, composed shadow DOM,
/// same-process iframes, and OOPIF child documents.
const EDITABLE_AND_FOCUSED_CHECK: &str = "function() { \
    const root = this.getRootNode(); \
    const active = ('activeElement' in root) ? root.activeElement : null; \
    if (active !== this) return false; \
    if (this.isContentEditable) return true; \
    if (this.tagName === 'TEXTAREA') return !this.disabled && !this.readOnly; \
    if (this.tagName !== 'INPUT') return false; \
    return !this.disabled && !this.readOnly && \
        !['button','checkbox','color','file','hidden','image','radio','range','reset','submit']\
        .includes((this.type || 'text').toLowerCase()); \
}";

const FOCUS_EMULATION_READY_CHECK: &str = "function() { \
    const root = this.getRootNode(); \
    const active = ('activeElement' in root) ? root.activeElement : null; \
    return document.hasFocus() && active === this; \
}";

// Select the element's whole content so the next insertion replaces it instead
// of appending. Returns the number of characters selected, or -1 when the node
// is not a shape we know how to select. Selection is the only clearing path
// that keeps input semantics intact: assigning `value` directly would skip the
// beforeinput/input events that frameworks bind their state to.
const SELECT_ALL_IN_ELEMENT: &str = "function() { \
    if (this.tagName === 'INPUT' || this.tagName === 'TEXTAREA') { \
        const value = this.value || ''; \
        try { this.setSelectionRange(0, value.length); } catch (e) { \
            try { this.select(); } catch (_) { return -1; } \
        } \
        if (this.selectionStart !== 0 || this.selectionEnd !== value.length) return -1; \
        return Array.from(value).length; \
    } \
    if (this.isContentEditable) { \
        const root = this.getRootNode(); \
        const owner = ('getSelection' in root) ? root : this.ownerDocument; \
        const selection = owner.getSelection(); \
        if (!selection) return -1; \
        const range = this.ownerDocument.createRange(); \
        range.selectNodeContents(this); \
        selection.removeAllRanges(); \
        selection.addRange(range); \
        return Array.from(this.textContent || '').length; \
    } \
    return -1; \
}";

/// Put the element's entire content into the selection.
///
/// `browser_type` delivers through `Input.insertText` and the trusted key path,
/// and both insert at the caret. Without an explicit selection there is no way
/// to *set* a field that already holds text — a caller who tries ends up with
/// the old and the new value concatenated. Both delivery paths replace the
/// current selection, so selecting everything first turns "insert" into "set".
async fn select_all_in_element(
    conn: &CdpConnection,
    cdp: &str,
    object_id: &str,
) -> Result<usize, String> {
    let selected = conn
        .call(
            Some(cdp),
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": SELECT_ALL_IN_ELEMENT,
                "returnByValue": true,
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
    match selected["result"]["value"].as_i64() {
        Some(n) if n >= 0 => Ok(n as usize),
        _ => Err("the ref is not a text input, textarea, or contenteditable \
                  element, so its content cannot be selected for replacement"
            .into()),
    }
}

/// Establish Chromium's trusted-input focus state for an inactive tab.
///
/// Selection alone is not durable in a fully occluded window: without focus
/// emulation Chromium can accept `Input.insertText` while discarding the
/// selection, silently turning replacement back into append.
async fn enter_focus_emulation(
    conn: &CdpConnection,
    cdp: &str,
    backend_node_id: i64,
    object_id: &str,
) -> Result<(), String> {
    conn.call(
        Some(cdp),
        "Emulation.setFocusEmulationEnabled",
        json!({ "enabled": true }),
    )
    .await
    .map_err(|error| error.to_string())?;

    let mut focus_error = None;
    for _ in 0..20 {
        if let Err(error) = conn
            .call(
                Some(cdp),
                "DOM.focus",
                json!({ "backendNodeId": backend_node_id }),
            )
            .await
        {
            focus_error = Some(error.to_string());
            break;
        }
        let ready = conn
            .call(
                Some(cdp),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": FOCUS_EMULATION_READY_CHECK,
                    "returnByValue": true,
                }),
            )
            .await;
        if matches!(
            ready,
            Ok(ref value) if value["result"]["value"].as_bool() == Some(true)
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if let Err(error) = conn
                .call(
                    Some(cdp),
                    "DOM.focus",
                    json!({ "backendNodeId": backend_node_id }),
                )
                .await
            {
                focus_error = Some(error.to_string());
                break;
            }
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let _ = conn
        .call(
            Some(cdp),
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": false }),
        )
        .await;
    Err(format!(
        "the exact editable ref did not become focus-ready under CDP emulation{}",
        focus_error
            .map(|error| format!(": {error}"))
            .unwrap_or_default()
    ))
}

pub struct BrowserTypeTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserTypeTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_type".into(),
            description: "Type text into an exactly-bound tab via the Input domain. \
                mode=\"insert_text\" (default) uses Input.insertText; \
                mode=\"keystrokes\" dispatches per-character key events. Both insert \
                at the caret, so typing into a field that already holds text appends \
                to it; pass replace=true to set the field instead, or to clear it by \
                typing an empty string. Pass a ref to an editable element from the \
                latest snapshot. A ref is required; heuristic bindings are refused."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "session": schema_session(),
                    "text": { "type": "string", "description": "Text to type." },
                    "ref": schema_ref(),
                    "mode": {
                        "type": "string",
                        "enum": ["insert_text", "keystrokes"],
                        "description": "insert_text (default): bulk Input.insertText. \
                            keystrokes: per-character Input.dispatchKeyEvent."
                    },
                    "replace": {
                        "type": "boolean",
                        "description": "false (default): insert at the caret, appending \
                            to whatever the field already holds. true: select the \
                            element's whole content first so the text replaces it — \
                            with an empty text this clears the field. Replacement goes \
                            through the selection, so beforeinput/input still fire and \
                            framework state stays consistent."
                    },
                },
                "required": ["target_id", "tab_id", "ref", "text"],
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserTypeTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if adapter_id == "browser_bound_input" {
            browser_resource_ownership(&self.engine, args)
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, String> {
        if adapter_id == "browser_bound_input" {
            browser_protected_resource_scope(&self.engine, args, "browser_type").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, text) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("text"),
        ) {
            (Ok(t), Ok(tab), Ok(x)) => (t, tab, x),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return e,
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let mode = args.opt_str("mode").unwrap_or_else(|| "insert_text".into());
        if mode != "insert_text" && mode != "keystrokes" {
            return ToolResult::error(format!(
                "mode must be \"insert_text\" or \"keystrokes\", got {mode:?}"
            ));
        }
        let replace = args.opt_bool("replace").unwrap_or(false);

        let _mutation = match self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await
        {
            Ok(guard) => guard,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let validated = match self
            .engine
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(v) => v,
            Err(refusal) => return refusal.to_tool_result(),
        };

        let ext_ref = match args.require_str("ref") {
            Ok(value) => value,
            Err(error) => return error,
        };
        let entry = match self
            .engine
            .store
            .resolve_ref(&session, &target_id, &tab_id, &ext_ref)
        {
            Ok(e) => e,
            Err(refusal) => return refusal.to_tool_result(),
        };
        if entry.semantic && !entry.actions.contains(&BrowserActionKind::Type) {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("semantic ref {ext_ref} does not declare the type action"),
            )
            .to_tool_result();
        }
        // Re-prove the ref's frame identity; typing routes to the frame's
        // own session (tab, or the contained OOPIF child session).
        let cdp_session = match self
            .engine
            .frame_session_for_mutation(&session, &target_id, &tab_id, &validated, &entry.frame)
            .await
        {
            Ok(s) => s,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let conn = &validated.conn;
        let cdp = cdp_session.as_str();

        if let Err(_e) = conn
            .call(
                Some(cdp),
                "DOM.focus",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await
        {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserRefStale,
                "the ref's node can no longer be focused — re-snapshot the tab",
            )
            .to_tool_result();
        }
        // Frame- and shadow-aware editability check: evaluated on the
        // ref's own node so it works identically for the main document,
        // shadow roots (getRootNode().activeElement), same-process
        // iframes, and OOPIF child documents.
        let object_id = match conn
            .call(
                Some(cdp),
                "DOM.resolveNode",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await
            .ok()
            .and_then(|resolved| {
                resolved
                    .get("object")
                    .and_then(|o| o.get("objectId"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }) {
            Some(o) => o,
            None => {
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRefStale,
                    "the ref's node no longer resolves in the live page",
                )
                .to_tool_result()
            }
        };
        let editable = conn
            .call(
                Some(cdp),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": EDITABLE_AND_FOCUSED_CHECK,
                    "returnByValue": true,
                }),
            )
            .await;
        if !matches!(
            editable,
            Ok(ref value) if value["result"]["value"].as_bool() == Some(true)
        ) {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                "the requested ref is not a focused editable element",
            )
            .to_tool_result();
        }

        // Give the recording a visual target before text delivery. Keep this
        // best-effort: editability/input semantics never depend on the overlay.
        let _ = conn
            .call(
                Some(cdp),
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await;
        if let Ok(box_model) = conn
            .call(
                Some(cdp),
                "DOM.getBoxModel",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await
        {
            if let Some((x, y)) = quad_center(&box_model) {
                self.engine
                    .visualize_browser_action(
                        &session,
                        &validated,
                        cdp,
                        x,
                        y,
                        BrowserVisualActionKind::Type,
                    )
                    .await;
            }
        }

        let requested_chars = text.chars().count();
        let mut replaced_chars = 0usize;
        let (typed, delivered_chars) = if mode == "insert_text" {
            if replace {
                if let Err(detail) =
                    enter_focus_emulation(conn, cdp, entry.backend_node_id, &object_id).await
                {
                    return BrowserRefusal::new(
                        BrowserRefusalCode::BrowserInputTrustUnavailable,
                        format!(
                            "the inactive tab could not prepare trusted replacement input: {detail}"
                        ),
                    )
                    .to_tool_result();
                }
                match select_all_in_element(conn, cdp, &object_id).await {
                    Ok(n) => replaced_chars = n,
                    Err(detail) => {
                        let _ = conn
                            .call(
                                Some(cdp),
                                "Emulation.setFocusEmulationEnabled",
                                json!({ "enabled": false }),
                            )
                            .await;
                        return BrowserRefusal::new(
                            BrowserRefusalCode::BrowserActionUnavailable,
                            format!("replace=true could not select the ref's content: {detail}"),
                        )
                        .to_tool_result();
                    }
                }
            }
            // An empty insertText is a no-op, so "clear the field" needs an
            // explicit deletion of the selection we just made. Delete keeps the
            // same event path as typing; it is not a value assignment.
            let mut call = if replace && text.is_empty() {
                if replaced_chars == 0 {
                    Ok(json!({}))
                } else {
                    match conn
                        .call(
                            Some(cdp),
                            "Input.dispatchKeyEvent",
                            json!({
                                "type": "keyDown",
                                "key": "Delete",
                                "code": "Delete",
                                "windowsVirtualKeyCode": 46,
                                "nativeVirtualKeyCode": 46,
                            }),
                        )
                        .await
                    {
                        Ok(_) => {
                            conn.call(
                                Some(cdp),
                                "Input.dispatchKeyEvent",
                                json!({
                                    "type": "keyUp",
                                    "key": "Delete",
                                    "code": "Delete",
                                    "windowsVirtualKeyCode": 46,
                                    "nativeVirtualKeyCode": 46,
                                }),
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    }
                }
            } else {
                conn.call(Some(cdp), "Input.insertText", json!({ "text": text }))
                    .await
            };
            if replace {
                if let Err(error) = conn
                    .call(
                        Some(cdp),
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": false }),
                    )
                    .await
                {
                    call = Err(error);
                }
            }
            match call {
                Ok(_) => (Ok(()), requested_chars),
                Err(error) => (Err(error), 0),
            }
        } else {
            if let Err(error) = conn
                .call(
                    Some(cdp),
                    "Emulation.setFocusEmulationEnabled",
                    json!({ "enabled": true }),
                )
                .await
            {
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserInputTrustUnavailable,
                    format!(
                        "the inactive tab could not enter CDP focus emulation for trusted keystrokes: {error}"
                    ),
                )
                .to_tool_result();
            }
            let mut focus_ready = false;
            let mut focus_error = None;
            for _ in 0..20 {
                if let Err(error) = conn
                    .call(
                        Some(cdp),
                        "DOM.focus",
                        json!({ "backendNodeId": entry.backend_node_id }),
                    )
                    .await
                {
                    focus_error = Some(error);
                    break;
                }
                let ready = conn
                    .call(
                        Some(cdp),
                        "Runtime.callFunctionOn",
                        json!({
                            "objectId": object_id,
                            "functionDeclaration": FOCUS_EMULATION_READY_CHECK,
                            "returnByValue": true,
                        }),
                    )
                    .await;
                if matches!(
                    ready,
                    Ok(ref value) if value["result"]["value"].as_bool() == Some(true)
                ) {
                    focus_ready = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            if !focus_ready {
                let _ = conn
                    .call(
                        Some(cdp),
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": false }),
                    )
                    .await;
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserInputTrustUnavailable,
                    format!(
                        "the exact editable ref did not become focus-ready under CDP emulation{}",
                        focus_error
                            .as_ref()
                            .map(|error| format!(": {error}"))
                            .unwrap_or_default()
                    ),
                )
                .to_tool_result();
            }
            // Chromium acknowledges focus emulation before every renderer's
            // trusted-input path is ready. Edge on Linux can otherwise drop
            // the first one or two characters while still returning success.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if let Err(error) = conn
                .call(
                    Some(cdp),
                    "DOM.focus",
                    json!({ "backendNodeId": entry.backend_node_id }),
                )
                .await
            {
                let _ = conn
                    .call(
                        Some(cdp),
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": false }),
                    )
                    .await;
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRefStale,
                    format!("the exact editable ref became stale before trusted typing: {error}"),
                )
                .to_tool_result();
            }
            // Select AFTER the last DOM.focus above: re-focusing a node drops
            // the selection again, so selecting any earlier would silently
            // degrade replace=true back to append.
            if replace {
                match select_all_in_element(conn, cdp, &object_id).await {
                    Ok(n) => replaced_chars = n,
                    Err(detail) => {
                        // Leave focus emulation the way we found it, exactly as
                        // the other early returns in this branch do.
                        let _ = conn
                            .call(
                                Some(cdp),
                                "Emulation.setFocusEmulationEnabled",
                                json!({ "enabled": false }),
                            )
                            .await;
                        return BrowserRefusal::new(
                            BrowserRefusalCode::BrowserActionUnavailable,
                            format!("replace=true could not select the ref's content: {detail}"),
                        )
                        .to_tool_result();
                    }
                }
            }
            let mut result = Ok(());
            let mut delivered = 0;
            // No characters to type means the selection has to go away by
            // itself; the loop below would leave the old content selected but
            // present, and "cleared" would be a false report.
            if replace && text.is_empty() && replaced_chars > 0 {
                for phase in ["keyDown", "keyUp"] {
                    if let Err(error) = conn
                        .call(
                            Some(cdp),
                            "Input.dispatchKeyEvent",
                            json!({
                                "type": phase,
                                "key": "Delete",
                                "code": "Delete",
                                "windowsVirtualKeyCode": 46,
                                "nativeVirtualKeyCode": 46,
                            }),
                        )
                        .await
                    {
                        result = Err(error);
                        break;
                    }
                }
            }
            for ch in text.chars() {
                let (key, key_text) = if ch == '\n' {
                    ("Enter".to_string(), "\r".to_string())
                } else {
                    (ch.to_string(), ch.to_string())
                };
                let down = conn
                    .call(
                        Some(cdp),
                        "Input.dispatchKeyEvent",
                        json!({ "type": "keyDown", "key": key }),
                    )
                    .await;
                let character = if down.is_ok() {
                    conn.call(
                        Some(cdp),
                        "Input.dispatchKeyEvent",
                        json!({
                            "type": "char",
                            "key": key,
                            "text": key_text,
                            "unmodifiedText": key_text,
                        }),
                    )
                    .await
                } else {
                    Ok(json!({}))
                };
                let up = conn
                    .call(
                        Some(cdp),
                        "Input.dispatchKeyEvent",
                        json!({ "type": "keyUp", "key": key }),
                    )
                    .await;
                if let Err(e) = down.and(character).and(up) {
                    result = Err(e);
                    break;
                }
                delivered += 1;
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            if let Err(error) = conn
                .call(
                    Some(cdp),
                    "Emulation.setFocusEmulationEnabled",
                    json!({ "enabled": false }),
                )
                .await
            {
                result = Err(error);
            }
            (result, delivered)
        };

        match typed {
            Ok(()) => ToolResult::text(if replace {
                format!(
                    "typed {requested_chars} char(s) into {tab_id}, replacing \
                     {replaced_chars} char(s); {PAGE_EFFECT_UNVERIFIED}"
                )
            } else {
                format!("typed {requested_chars} char(s) into {tab_id}; {PAGE_EFFECT_UNVERIFIED}")
            })
            .with_structured(json!({
                "status": "ok",
                "target_id": target_id,
                "tab_id": tab_id,
                "ref": ext_ref,
                "frame": entry.frame.kind.as_str(),
                "mode": mode,
                "chars": requested_chars,
                "requested_chars": requested_chars,
                "delivered_chars": delivered_chars,
                // Report what was displaced, not just what was sent: a caller
                // that asked to replace needs to distinguish "set an empty
                // field" from "overwrote something" without re-reading the page.
                "replace": replace,
                "replaced_chars": replaced_chars,
            })),
            Err(e) => BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputIncomplete,
                format!(
                    "trusted Input typing stopped after {delivered_chars} of {requested_chars} character(s): {e}"
                ),
            )
            .with_detail(json!({
                "requested_chars": requested_chars,
                "delivered_chars": delivered_chars,
                "retryable": false,
            }))
            .to_tool_result(),
        }
    }
}

// ── browser_dialog ──────────────────────────────────────────────────────────

pub struct BrowserDialogTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserDialogTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        Self {
            def: ToolDef {
                name: "browser_dialog".into(),
                description: "Inspect or resolve a page-owned JavaScript alert, confirm, prompt, or beforeunload dialog on one exactly-bound tab. Never handles browser permission UI, extension UI, native dialogs, or file pickers. inspect returns kind, the page's message, a prompt's default_prompt (empty or left out when the page set none), the origin of the frame that opened the dialog, and the dialog_id. accept and dismiss need the current dialog_id: the one inspect returns, or the one the browser_click that opened the dialog already printed (\"the click opened an alert dialog (dialog-1)\"); a stale id is refused. Linux refuses accept and dismiss in the default background delivery: pass delivery_mode \"foreground\".".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "target_id": schema_target_id(),
                        "tab_id": schema_tab_id(),
                        "session": schema_session(),
                        "action": { "type": "string", "enum": ["inspect", "accept", "dismiss"], "description": "inspect reads the open dialog; accept or dismiss resolves the dialog named by dialog_id." },
                        "dialog_id": { "type": "string", "description": "Current dialog id (dialog-N) from inspect or from the browser_click that opened the dialog." },
                        "prompt_text": { "type": "string", "description": "Text to enter in the prompt; valid only when accepting a prompt dialog." },
                        "delivery_mode": {
                            "type": "string",
                            "enum": ["background", "foreground"],
                            "default": "background",
                            "description": "Requested foreground posture for accept/dismiss. Linux Chromium requires foreground; inspect is read-only."
                        }
                    },
                    "required": ["target_id", "tab_id", "action"],
                    "additionalProperties": false
                }),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: true,
            },
            engine,
        }
    }
}

#[async_trait]
impl Tool for BrowserDialogTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if matches!(
            adapter_id,
            "private_observation" | "browser_consequential_action"
        ) {
            browser_resource_ownership(&self.engine, args)
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, String> {
        if matches!(
            adapter_id,
            "private_observation" | "browser_consequential_action"
        ) {
            browser_protected_resource_scope(&self.engine, args, "browser_dialog").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, action) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("action"),
        ) {
            (Ok(target), Ok(tab), Ok(action)) => (target, tab, action),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => return error,
        };
        if !matches!(action.as_str(), "inspect" | "accept" | "dismiss") {
            return ToolResult::error("action must be inspect, accept, or dismiss");
        }
        let delivery_mode = args
            .opt_str("delivery_mode")
            .unwrap_or_else(|| "background".into());
        if !matches!(delivery_mode.as_str(), "background" | "foreground") {
            return ToolResult::error("delivery_mode must be background or foreground");
        }
        let session = match require_explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
        };
        let _mutation = match self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await
        {
            Ok(guard) => guard,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let validated = match self
            .engine
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(validated) => validated,
            Err(refusal) => return refusal.to_tool_result(),
        };
        if cfg!(target_os = "linux") && action != "inspect" && delivery_mode == "background" {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                "Chromium's native JavaScript modal cannot be resolved on Linux without changing foreground posture; retry with delivery_mode=\"foreground\"",
            )
            .with_detail(json!({ "supported_delivery_mode": "foreground" }))
            .to_tool_result();
        }
        let conn = &validated.conn;
        let cdp_session = validated.cdp_session.as_str();
        let cdp_target_id = validated.tab.cdp_target_id.as_str();
        // Revalidation's attach normally did this already; repeat it so a
        // failure is reported here instead of only logged.
        if let Err(error) = enable_dialog_events(conn, cdp_session, cdp_target_id).await {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("the exact tab does not expose JavaScript dialog events: {error}"),
            )
            .to_tool_result();
        }

        let Some(dialog) = conn.dialog_state(cdp_target_id) else {
            return if action == "inspect" {
                ToolResult::text(format!(
                    "no page-owned JavaScript dialog is open in {tab_id}"
                ))
                .with_structured(json!({
                    "status": "ok", "target_id": target_id, "tab_id": tab_id,
                    "present": false
                }))
            } else {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserActionUnavailable,
                    "no current page-owned JavaScript dialog exists on the exact tab",
                )
                .to_tool_result()
            };
        };
        let dialog_id = format!("dialog-{}", dialog.generation);
        if action == "inspect" {
            // The message and prompt default are page-authored text, the
            // same class as a snapshot's page text. They go only in the
            // structured result, which the MCP client shows; the text line
            // stays generic because session recordings keep it as the
            // result summary. `source` and the opener's `origin` say who
            // wrote them, and escaping keeps controls and invisible
            // characters visible (survey findings BROWSE-2, CDP-7).
            let mut structured = json!({
                "status": "ok", "target_id": target_id, "tab_id": tab_id,
                "present": true, "dialog_id": dialog_id, "kind": dialog.kind,
                "source": "page", "origin": dialog.origin,
                "message": untrusted_text::block(&dialog.message),
            });
            if let Some(default_prompt) = &dialog.default_prompt {
                structured["default_prompt"] = json!(untrusted_text::inline(default_prompt));
            }
            return ToolResult::text(format!(
                "{} dialog ({dialog_id}) is open in {tab_id}",
                with_article(&dialog.kind)
            ))
            .with_structured(structured);
        }

        let supplied_id = match args.require_str("dialog_id") {
            Ok(id) => id,
            Err(error) => return error,
        };
        if supplied_id != dialog_id {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the dialog capability is stale or belongs to another dialog",
            )
            .to_tool_result();
        }
        let prompt_text = args.opt_str("prompt_text");
        if prompt_text.is_some() && (action != "accept" || dialog.kind != "prompt") {
            return ToolResult::error("prompt_text is valid only when accepting a prompt dialog");
        }
        let mut params = json!({ "accept": action == "accept" });
        if let Some(text) = prompt_text {
            params["promptText"] = Value::String(text);
        }
        match conn
            .call(
                Some(&dialog.session_id),
                "Page.handleJavaScriptDialog",
                params,
            )
            .await
        {
            Ok(_) => {
                conn.clear_dialog_state(cdp_target_id, dialog.generation);
                ToolResult::text(format!("{action}ed {} dialog in {tab_id}", dialog.kind))
                    .with_structured(json!({
                        "status": "ok", "target_id": target_id, "tab_id": tab_id,
                        "dialog_id": dialog_id, "kind": dialog.kind, "action": action
                    }))
            }
            Err(error) => BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("the exact JavaScript dialog could not be resolved: {error}"),
            )
            .to_tool_result(),
        }
    }
}

// ── browser_set_input_files ─────────────────────────────────────────────────

pub struct BrowserSetInputFilesTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserSetInputFilesTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        Self {
            def: ToolDef {
                name: "browser_set_input_files".into(),
                description: "Assign one or more absolute local files to a page's file input through CDP, without the native file picker. Pass the ref whose actions include upload: a semantic snapshot lists an <input type=file> as a button (for example button \"Attachment\": \"No file chosen\", actions [click, upload, pointer]), and other refs are refused. Rejects symlinks and non-regular files. Returns the assigned file count, never the paths.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "target_id": schema_target_id(),
                        "tab_id": schema_tab_id(),
                        "session": schema_session(),
                        "ref": schema_ref(),
                        "files": {
                            "type": "array", "minItems": 1, "maxItems": 32,
                            "description": "Absolute paths of 1 to 32 local regular files to assign to the input.",
                            "items": { "type": "string", "description": "Absolute path to one local regular file." }
                        }
                    },
                    "required": ["target_id", "tab_id", "ref", "files"],
                    "additionalProperties": false
                }),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: true,
            },
            engine,
        }
    }
}

fn validated_upload_paths(args: &Value) -> Result<Vec<String>, ToolResult> {
    let Some(files) = args.get("files").and_then(Value::as_array) else {
        return Err(ToolResult::error(
            "files must be a non-empty array of absolute paths",
        ));
    };
    if files.is_empty() || files.len() > 32 {
        return Err(ToolResult::error(
            "files must contain between 1 and 32 paths",
        ));
    }
    files
        .iter()
        .map(|value| {
            let raw = value
                .as_str()
                .ok_or_else(|| ToolResult::error("every files entry must be a string"))?;
            let path = std::path::Path::new(raw);
            if !path.is_absolute() {
                return Err(ToolResult::error("every upload path must be absolute"));
            }
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|_| ToolResult::error("an approved upload path does not exist"))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(ToolResult::error(
                    "upload paths must name regular files directly, not links or directories",
                ));
            }
            std::fs::canonicalize(path)
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(|_| ToolResult::error("an upload path could not be canonicalized"))
        })
        .collect()
}

#[async_trait]
impl Tool for BrowserSetInputFilesTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, ext_ref) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("ref"),
        ) {
            (Ok(target), Ok(tab), Ok(ext_ref)) => (target, tab, ext_ref),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => return error,
        };
        let files = match validated_upload_paths(&args) {
            Ok(files) => files,
            Err(error) => return error,
        };
        let session = match require_explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
        };
        let _mutation = match self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await
        {
            Ok(guard) => guard,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let validated = match self
            .engine
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(validated) => validated,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let entry = match self
            .engine
            .store
            .resolve_ref(&session, &target_id, &tab_id, &ext_ref)
        {
            Ok(entry) => entry,
            Err(refusal) => return refusal.to_tool_result(),
        };
        if entry.semantic && !entry.actions.contains(&BrowserActionKind::Upload) {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the semantic ref is not a file-upload control",
            )
            .to_tool_result();
        }
        let cdp_session = match self
            .engine
            .frame_session_for_mutation(&session, &target_id, &tab_id, &validated, &entry.frame)
            .await
        {
            Ok(session) => session,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let described = match validated
            .conn
            .call(
                Some(&cdp_session),
                "DOM.describeNode",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await
        {
            Ok(node) => node,
            Err(_) => {
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRefStale,
                    "the upload ref no longer resolves in the live page",
                )
                .to_tool_result()
            }
        };
        let node = &described["node"];
        let attributes = node["attributes"].as_array().cloned().unwrap_or_default();
        let is_file_input = node["nodeName"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("input"))
            && attributes.chunks_exact(2).any(|pair| {
                pair[0]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("type"))
                    && pair[1]
                        .as_str()
                        .is_some_and(|value| value.eq_ignore_ascii_case("file"))
            });
        if !is_file_input {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the live ref is not an input[type=file] element",
            )
            .to_tool_result();
        }
        match validated
            .conn
            .call(
                Some(&cdp_session),
                "DOM.setFileInputFiles",
                json!({ "backendNodeId": entry.backend_node_id, "files": files }),
            )
            .await
        {
            Ok(_) => ToolResult::text(format!("assigned {} file(s) in {tab_id}", files.len()))
                .with_structured(json!({
                    "status": "ok", "target_id": target_id, "tab_id": tab_id,
                    "ref": ext_ref, "frame": entry.frame.kind.as_str(), "file_count": files.len()
                })),
            Err(error) => BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("the browser refused the exact file input assignment: {error}"),
            )
            .to_tool_result(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::platform::{
        BrowserPlatform, PrepareAction, PrepareOutcome, PrepareRequest,
    };
    use crate::browser::types::{
        BrowserClassification, BrowserEngineFamily, BrowserProduct, NativeWindowInfo,
        OwnedEndpoint, ProcessFingerprint,
    };

    /// Minimal adapter: pid 1 is a CDP-capable browser with no endpoint
    /// (setup required); pid 2 is not a browser; pid 3 is Safari-like
    /// (browser, no CDP). Prepare requires consent.
    #[derive(Default)]
    struct MockPlatform {
        devtools: Option<std::net::TcpListener>,
        launch_delay: std::time::Duration,
    }

    impl MockPlatform {
        fn devtools_endpoint(&self, pid: i64) -> Option<OwnedEndpoint> {
            use crate::browser::types::{
                EndpointOwnershipMethod, EndpointOwnershipProof, EndpointTransport,
            };
            let port = self.devtools.as_ref()?.local_addr().unwrap().port();
            Some(OwnedEndpoint {
                ws_url: format!("ws://127.0.0.1:{port}/devtools/browser/mock"),
                http_port: Some(port),
                transport: EndpointTransport::DevToolsActivePort,
                ownership: EndpointOwnershipProof {
                    method: EndpointOwnershipMethod::DevtoolsActivePortsFile,
                    owner_pid: pid,
                    listener_pid: None,
                    detail: None,
                },
            })
        }
    }

    #[async_trait]
    impl BrowserPlatform for MockPlatform {
        async fn classify_browser(
            &self,
            pid: i64,
        ) -> Result<BrowserClassification, BrowserRefusal> {
            Ok(match pid {
                1 => BrowserClassification {
                    is_browser: true,
                    engine: BrowserEngineFamily::Chromium,
                    product_kind: BrowserProduct::GoogleChrome,
                    product: Some("MockChrome".into()),
                    channel: Some("stable".into()),
                    process_role: crate::browser::types::BrowserProcessRole::StandaloneConsumer,
                    supports_cdp: true,
                },
                3 => BrowserClassification {
                    is_browser: true,
                    engine: BrowserEngineFamily::Webkit,
                    product_kind: BrowserProduct::Safari,
                    product: Some("MockSafari".into()),
                    channel: None,
                    process_role: crate::browser::types::BrowserProcessRole::StandaloneConsumer,
                    supports_cdp: false,
                },
                4 => BrowserClassification {
                    is_browser: true,
                    engine: BrowserEngineFamily::Gecko,
                    product_kind: BrowserProduct::Firefox,
                    product: Some("MockFirefox".into()),
                    channel: None,
                    process_role: crate::browser::types::BrowserProcessRole::StandaloneConsumer,
                    supports_cdp: false,
                },
                _ => BrowserClassification {
                    is_browser: false,
                    engine: BrowserEngineFamily::Unknown,
                    product_kind: BrowserProduct::Other,
                    product: None,
                    channel: None,
                    process_role: crate::browser::types::BrowserProcessRole::Unknown,
                    supports_cdp: false,
                },
            })
        }

        async fn native_window(
            &self,
            pid: i64,
            window_id: u64,
        ) -> Result<NativeWindowInfo, BrowserRefusal> {
            assert!(
                !matches!(pid, 3 | 4),
                "unsupported browser engines must refuse before native-window probing"
            );
            use crate::browser::types::{NativeOwnershipMethod, NativeOwnershipProof, Rect};
            Ok(NativeWindowInfo {
                pid,
                window_id,
                title: "Mock - Chrome".into(),
                bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
                geometry_exact: true,
                ownership: NativeOwnershipProof {
                    method: NativeOwnershipMethod::WindowServerOwner,
                    owner_pid: pid,
                    detail: None,
                },
            })
        }

        async fn is_only_exact_native_window(
            &self,
            _pid: i64,
            _window_id: u64,
        ) -> Result<Option<bool>, BrowserRefusal> {
            Ok(Some(true))
        }

        async fn discover_owned_endpoint(
            &self,
            pid: i64,
        ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
            Ok(self.devtools_endpoint(pid))
        }

        async fn process_fingerprint(
            &self,
            pid: i64,
        ) -> Result<ProcessFingerprint, BrowserRefusal> {
            Ok(ProcessFingerprint {
                pid,
                start_time: Some(1),
                executable: None,
            })
        }

        async fn prepare_endpoint(
            &self,
            request: PrepareRequest,
        ) -> Result<PrepareOutcome, BrowserRefusal> {
            let pid = request.pid.expect("prepare_endpoint receives a pid");
            let endpoint = self.devtools_endpoint(pid).ok_or_else(|| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRequiresSetup,
                    "mock endpoint needs acting setup",
                )
            })?;
            Ok(PrepareOutcome {
                action: PrepareAction::AlreadyPrepared,
                endpoint: Some(endpoint),
                message: "mock endpoint already exists".into(),
                prepared_pid: Some(pid),
                side_effects: Default::default(),
                attachment: None,
            })
        }

        fn isolated_browser_executable(&self) -> Result<String, BrowserRefusal> {
            match self.devtools {
                Some(_) => Ok("sleep".into()),
                None => Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    "mock has no isolated browser executable",
                )),
            }
        }

        fn spawn_isolated_browser(
            &self,
            _command: std::process::Command,
            profile: &std::path::Path,
        ) -> Result<Box<dyn crate::browser::platform::IsolatedBrowserProcess>, BrowserRefusal>
        {
            std::thread::sleep(self.launch_delay);
            let port = self.devtools.as_ref().unwrap().local_addr().unwrap().port();
            std::fs::write(
                profile.join("DevToolsActivePort"),
                format!("{port}\n/devtools/browser/mock\n"),
            )
            .unwrap();
            let mut stand_in = std::process::Command::new("sleep");
            stand_in.arg("30");
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut stand_in, 0);
            Ok(Box::new(stand_in.spawn().unwrap()))
        }
    }

    fn engine() -> Arc<BrowserEngine> {
        BrowserEngine::new(Arc::new(MockPlatform::default()))
    }

    fn launching_engine() -> Arc<BrowserEngine> {
        slow_launching_engine(std::time::Duration::ZERO)
    }

    fn slow_launching_engine(launch_delay: std::time::Duration) -> Arc<BrowserEngine> {
        static PROFILE_ROOT: std::sync::Once = std::sync::Once::new();
        PROFILE_ROOT.call_once(|| {
            std::env::set_var(
                "PINCER_BROWSER_PROFILE_ROOT",
                std::env::temp_dir().join("pincer-browser-tools-profiles"),
            )
        });
        BrowserEngine::new(Arc::new(MockPlatform {
            devtools: Some(std::net::TcpListener::bind("127.0.0.1:0").unwrap()),
            launch_delay,
        }))
    }

    fn start_lifecycle_session(idle_ttl: Option<std::time::Duration>) -> (String, String) {
        use crate::session::{SessionClientKind, SessionTransport};
        let session = format!("browser-lifecycle-{}", uuid::Uuid::new_v4());
        let owner = format!("browser-lifecycle-owner-{}", uuid::Uuid::new_v4());
        match idle_ttl {
            Some(ttl) => crate::session::activate_session_with_ttl(
                &session,
                None,
                &owner,
                false,
                SessionTransport::McpStdio,
                SessionClientKind::Mcp,
                ttl,
            ),
            None => crate::session::activate_session(
                &session,
                None,
                &owner,
                false,
                SessionTransport::McpStdio,
                SessionClientKind::Mcp,
            ),
        }
        .unwrap();
        (session, owner)
    }

    async fn prepare_isolated(
        engine: &Arc<BrowserEngine>,
        session: &str,
        owner: &str,
        profile: Value,
    ) -> Value {
        let result = BrowserPrepareTool::new(engine.clone())
            .invoke(json!({
                "allow_launch": true,
                "profile": profile,
                "session": session,
                "_transport_session_id": owner
            }))
            .await;
        let structured = structured(&result).clone();
        assert_eq!(
            structured["action"], "launched_isolated_browser",
            "{structured}"
        );
        structured
    }

    fn structured(result: &ToolResult) -> &Value {
        result
            .structured_content
            .as_ref()
            .expect("structured content")
    }

    #[test]
    fn tool_annotations_and_schemas() {
        let e = engine();
        let state = GetBrowserStateTool::new(e.clone());
        assert!(
            state.def().read_only,
            "get_browser_state must be strictly read-only"
        );
        assert!(state.def().idempotent);
        assert_eq!(
            state.def().input_schema["properties"]["include_screenshot"]["default"],
            false
        );

        let prepare = BrowserPrepareTool::new(e.clone());
        assert!(prepare.def().destructive);
        assert!(!prepare.def().idempotent);
        let prepare_properties = prepare.def().input_schema["properties"]
            .as_object()
            .expect("browser_prepare properties");
        assert!(!prepare_properties.contains_key("consent"));
        assert!(!prepare_properties.contains_key("allow_restart"));
        assert!(!prepare_properties.contains_key("approval_token"));

        let dialog = BrowserDialogTool::new(e.clone());
        assert_eq!(
            dialog.def().input_schema["properties"]["delivery_mode"]["default"],
            "background"
        );

        for (def, name) in [
            (
                BrowserPrepareTool::new(e.clone()).def().clone(),
                "browser_prepare",
            ),
            (
                BrowserNavigateTool::new(e.clone()).def().clone(),
                "browser_navigate",
            ),
            (
                BrowserClickTool::new(e.clone()).def().clone(),
                "browser_click",
            ),
            (
                BrowserTypeTool::new(e.clone()).def().clone(),
                "browser_type",
            ),
            (
                BrowserDialogTool::new(e.clone()).def().clone(),
                "browser_dialog",
            ),
            (
                BrowserSetInputFilesTool::new(e.clone()).def().clone(),
                "browser_set_input_files",
            ),
            (
                BrowserDownloadTool::new(e.clone()).def().clone(),
                "browser_download",
            ),
            (
                BrowserPointerTool::new(e.clone()).def().clone(),
                "browser_pointer",
            ),
        ] {
            assert_eq!(def.name, name);
            assert!(!def.read_only, "{name} is a mutation");
            assert!(def.input_schema["properties"].is_object(), "{name} schema");
        }
        // Every browser mutation can affect web or browser state outside the
        // client, even when the immediate delivery route is local CDP.
        for def in [
            BrowserPrepareTool::new(e.clone()).def().clone(),
            BrowserNavigateTool::new(e.clone()).def().clone(),
            BrowserClickTool::new(e.clone()).def().clone(),
            BrowserTypeTool::new(e.clone()).def().clone(),
            BrowserDialogTool::new(e.clone()).def().clone(),
            BrowserSetInputFilesTool::new(e.clone()).def().clone(),
            BrowserDownloadTool::new(e.clone()).def().clone(),
            BrowserPointerTool::new(e.clone()).def().clone(),
        ] {
            assert!(def.open_world, "{} can affect open-world state", def.name);
        }
        assert!(BrowserDownloadTool::new(e.clone()).def().destructive);
    }

    #[test]
    fn registration_registers_all_browser_tools() {
        let e = engine();
        let mut registry = ToolRegistry::new();
        register_browser_tools(&e, &mut registry);
        let names: Vec<&str> = registry.tool_names().collect();
        assert_eq!(
            names,
            vec![
                "get_browser_state",
                "browser_prepare",
                "browser_navigate",
                "browser_click",
                "browser_type",
                "browser_dialog",
                "browser_set_input_files",
                "browser_download",
                "browser_pointer"
            ]
        );
        // Closed like the desktop tools, `session` and every required field advertised.
        assert_eq!(
            registry.input_conformance_violations(&[]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn no_browser_tool_requires_a_session_label() {
        // Unnamed MCP calls get an implicit session at dispatch, and the
        // server instructions call `session` optional. browser_pointer and
        // browser_download listed it as required, so a client that checks
        // the schema refused the unnamed call before it reached Pincer.
        let mut registry = ToolRegistry::new();
        register_browser_tools(&engine(), &mut registry);
        let list = registry.tools_list();
        for tool in list["tools"].as_array().expect("tools array") {
            let name = tool["name"].as_str().unwrap_or_default();
            let schema = &tool["inputSchema"];
            assert!(
                schema.pointer("/properties/session").is_some(),
                "{name} must still accept session"
            );
            let required = schema["required"].as_array().cloned().unwrap_or_default();
            assert!(
                !required.contains(&json!("session")),
                "{name} requires session: {required:?}"
            );
        }
    }

    #[tokio::test]
    async fn browser_download_accepts_the_implicit_session() {
        // Dispatch fills `_session_id` for a call without `session`; the
        // tool read only `session` and refused with a missing-field error.
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let result = BrowserDownloadTool::new(engine())
            .invoke(json!({
                "_session_id": "implicit-transport",
                "target_id": "bt-1",
                "tab_id": "tab-1",
                "ref": "p1:0",
                "destination_root": root.to_string_lossy(),
            }))
            .await;
        let structured = result.structured_content.expect("refusal");
        assert_eq!(
            structured["refusal"]["code"], "browser_consent_required",
            "{structured}"
        );
    }

    #[tokio::test]
    async fn dispatch_refuses_unknown_browser_arguments_like_desktop_tools() {
        // At bfc42c0 get_browser_state took `"snapshot-format"` and answered
        // in the default dom_refs_v1 format with status ok.
        use crate::authorization::PermissionMode;
        use crate::session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling};
        let mut registry = ToolRegistry::new();
        register_browser_tools(&engine(), &mut registry);
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(30),
        )
        .unwrap();
        let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap();
        let result = registry
            .invoke_with_context(
                "get_browser_state",
                json!({
                    "target_id": "bt-1", "tab_id": "tab-1", "session": "s",
                    "snapshot-format": "semantic_v2",
                }),
                context,
            )
            .await;
        assert_eq!(result.is_error, Some(true));
        let text = format!("{:?}", result.content);
        assert!(
            text.contains(
                "get_browser_state: unknown argument snapshot-format; accepted: continuation, \
                 include_screenshot, pid, query, scope_ref, session, snapshot_format, tab_id, \
                 target_id, window_id"
            ),
            "{text}"
        );
    }

    #[test]
    fn upload_paths_are_absolute_regular_files_and_outputs_need_no_path() {
        let path = std::env::temp_dir().join(format!("pincer-upload-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"fixture").unwrap();
        let args = json!({ "files": [path.to_string_lossy()] });
        let validated = validated_upload_paths(&args).unwrap();
        assert_eq!(validated.len(), 1);
        assert!(std::path::Path::new(&validated[0]).is_absolute());
        assert!(validated_upload_paths(&json!({ "files": ["relative.txt"] })).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn bind_requires_an_explicit_session() {
        let e = engine();
        let tool = GetBrowserStateTool::new(e);
        for args in [
            json!({ "pid": 1, "window_id": 7 }),
            json!({ "pid": 1, "window_id": 7, "_session_id": "default" }),
        ] {
            let result = tool.invoke(args).await;
            assert_eq!(result.is_error, Some(true));
        }
    }

    #[tokio::test]
    async fn snapshot_rejects_non_boolean_include_screenshot() {
        let result = GetBrowserStateTool::new(engine())
            .invoke(json!({
                "target_id": "bt-fixture",
                "tab_id": "tab-fixture",
                "session": "browser-run",
                "include_screenshot": "yes"
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(matches!(
            &result.content[0],
            Content::Text { text, .. } if text.contains("expected boolean")
        ));
    }

    #[tokio::test]
    async fn public_session_field_is_the_primary_capability_namespace() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 2, "window_id": 7, "session": "public-run" }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
        assert_ne!(
            result.is_error,
            Some(true),
            "public session must pass capability-namespace validation"
        );
    }

    #[tokio::test]
    async fn non_browser_pid_refuses_route_unavailable() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 2, "window_id": 7, "_session_id": "run-1" }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
    }

    #[tokio::test]
    async fn cdp_less_browser_refuses_route_unavailable() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 3, "window_id": 7, "_session_id": "run-1" }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
        assert_eq!(
            structured(&result)["refusal"]["detail"]["engine_family"],
            "webkit"
        );
        assert_eq!(
            structured(&result)["refusal"]["detail"]["product"],
            "safari"
        );
        assert_eq!(
            structured(&result)["refusal"]["detail"]["limitation"],
            "no_attachable_runtime_endpoint"
        );
    }

    #[tokio::test]
    async fn firefox_refusal_names_the_required_protocol_without_probing_the_window() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 4, "window_id": 7, "_session_id": "run-1" }))
            .await;
        let refusal = &structured(&result)["refusal"];
        assert_eq!(refusal["code"], "browser_route_unavailable");
        assert_eq!(refusal["detail"]["engine_family"], "gecko");
        assert_eq!(refusal["detail"]["product"], "firefox");
        assert_eq!(refusal["detail"]["required_protocol"], "webdriver_bidi");
        assert_eq!(
            refusal["detail"]["limitation"],
            "remote_agent_requires_launch_time_enablement"
        );
    }

    #[tokio::test]
    async fn standalone_consumer_refuses_existing_profile_approval_without_preparing() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 1, "window_id": 7, "_session_id": "run-1" }))
            .await;
        let s = structured(&result);
        assert_eq!(s["status"], "refused");
        assert_eq!(s["refusal"]["code"], "browser_consent_required");
        assert_eq!(
            s["refusal"]["detail"]["reason"],
            "consumer_profile_endpoint_requires_grant"
        );
        assert_eq!(s["refusal"]["detail"]["next_action"], "browser_prepare");
    }

    #[tokio::test]
    async fn isolated_prepare_uses_runtime_authorization_without_a_token() {
        let tool = BrowserPrepareTool::new(engine());
        let result = tool
            .invoke(json!({
                "pid": 1,
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "session": "run-1"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
    }

    #[tokio::test]
    async fn isolated_launch_accepts_omitted_pid() {
        let tool = BrowserPrepareTool::new(engine());
        let result = tool
            .invoke(json!({
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "session": "pid-free-isolated-run"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
    }

    #[tokio::test]
    async fn pid_remains_required_without_a_complete_isolated_launch_request() {
        let tool = BrowserPrepareTool::new(engine());
        for request in [
            json!({
                "allow_launch": true,
                "session": "pid-free-without-profile"
            }),
            json!({
                "profile": { "mode": "isolated_new" },
                "session": "pid-free-without-allow-launch"
            }),
            json!({
                "window_id": 7,
                "strategy": { "kind": "existing_profile" },
                "session": "existing-profile-without-pid"
            }),
            json!({
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "strategy": { "kind": "existing_profile" },
                "session": "conflicting-strategy-without-pid"
            }),
        ] {
            let result = tool.invoke(request).await;
            assert_eq!(result.is_error, Some(true));
            let body = serde_json::to_string(&result.content).expect("serialize tool error");
            assert!(
                body.contains("Missing required integer field: pid"),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn existing_profile_requires_runtime_authorization() {
        let tool = BrowserPrepareTool::new(engine());
        let result = tool
            .invoke(json!({
                "pid": 1,
                "window_id": 7,
                "strategy": { "kind": "existing_profile" },
                "session": "existing-profile-run"
            }))
            .await;
        let structured = structured(&result);
        assert_eq!(structured["refusal"]["code"], "browser_consent_required");
        assert_eq!(
            structured["refusal"]["detail"]["authorization_required"],
            true
        );
    }

    #[tokio::test]
    async fn existing_strategy_conflicts_fail_before_platform_setup() {
        let tool = BrowserPrepareTool::new(engine());
        let result = tool
            .invoke(json!({
                "pid": 1,
                "window_id": 7,
                "strategy": { "kind": "existing_profile" },
                "profile": { "mode": "isolated_new" },
                "session": "existing-conflict"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_consent_required"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_new_publishes_the_session_effective_idle_ttl() {
        let engine = launching_engine();
        for (idle_ttl, expected) in [
            (
                None,
                crate::session::configured_session_idle_ttl().as_secs(),
            ),
            (Some(std::time::Duration::from_secs(1234)), 1234),
        ] {
            let (session, owner) = start_lifecycle_session(idle_ttl);
            let prepared =
                prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" }))
                    .await;
            assert_eq!(
                prepared["lifecycle"],
                json!({
                    "owner": "session",
                    "idle_expires_in_seconds": expected,
                    "process_ends_with_session": true,
                    "profile_persists_after_session": false
                })
            );
            crate::session::end_session(&session);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preparation_longer_than_the_idle_ttl_still_publishes_the_ttl() {
        let engine = slow_launching_engine(std::time::Duration::from_millis(2100));
        let (session, owner) = start_lifecycle_session(Some(std::time::Duration::from_secs(1)));
        let prepared =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        assert_eq!(prepared["lifecycle"]["idle_expires_in_seconds"], 1);
        crate::session::end_session(&session);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ending_session_gets_no_lifecycle() {
        use crate::session::{SessionClientKind, SessionTransport};
        let engine = launching_engine();
        let (session, owner) = start_lifecycle_session(None);
        let live =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        assert_eq!(live["lifecycle"]["owner"], "session", "{live}");
        let guard = crate::session::begin_session_dispatch(
            &session,
            None,
            &owner,
            false,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();
        assert!(crate::session::end_session_for_owner(&session, &owner));
        let prepared =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        assert!(prepared.get("lifecycle").is_none(), "{prepared}");
        drop(guard);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_named_profile_persists_after_session() {
        let engine = launching_engine();
        let (session, owner) = start_lifecycle_session(None);
        let name = format!("lifecycle-{}", uuid::Uuid::new_v4().simple());
        let prepared = prepare_isolated(
            &engine,
            &session,
            &owner,
            json!({ "mode": "isolated_named", "name": name }),
        )
        .await;
        assert_eq!(
            prepared["lifecycle"]["profile_persists_after_session"],
            true
        );
        assert_eq!(prepared["lifecycle"]["process_ends_with_session"], true);
        crate::session::end_session(&session);
        let root = std::env::var_os("PINCER_BROWSER_PROFILE_ROOT").unwrap();
        std::fs::remove_dir_all(std::path::Path::new(&root).join(name)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lifecycle_requires_a_driver_launch_owned_by_a_visible_session() {
        let engine = launching_engine();
        let (session, owner) = start_lifecycle_session(None);
        let discovered = BrowserPrepareTool::new(engine.clone())
            .invoke(json!({
                "pid": 1,
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "session": session,
                "_transport_session_id": owner
            }))
            .await;
        let discovered = structured(&discovered);
        assert_eq!(discovered["action"], "already_prepared");
        assert!(discovered.get("lifecycle").is_none(), "{discovered}");

        let foreign_owner = format!("browser-lifecycle-foreign-{}", uuid::Uuid::new_v4());
        let foreign = prepare_isolated(
            &engine,
            &session,
            &foreign_owner,
            json!({ "mode": "isolated_new" }),
        )
        .await;
        assert!(foreign.get("lifecycle").is_none(), "{foreign}");

        let owned =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        assert_eq!(owned["lifecycle"]["owner"], "session");
        crate::session::end_session(&session);
    }

    #[tokio::test]
    async fn mutations_on_unknown_targets_refuse_binding_stale() {
        let e = engine();
        for result in [
            BrowserNavigateTool::new(e.clone())
                .invoke(json!({
                    "target_id": "bt999", "tab_id": "tab1",
                    "url": "https://example.test", "_session_id": "run-1"
                }))
                .await,
            BrowserClickTool::new(e.clone())
                .invoke(json!({
                    "target_id": "bt999", "tab_id": "tab1", "ref": "p1:0",
                    "_session_id": "run-1"
                }))
                .await,
            BrowserTypeTool::new(e)
                .invoke(json!({
                    "target_id": "bt999", "tab_id": "tab1", "text": "hi",
                    "_session_id": "run-1"
                }))
                .await,
        ] {
            assert_eq!(
                structured(&result)["refusal"]["code"],
                "browser_binding_stale",
                "unknown capability must refuse, not error"
            );
        }
    }

    #[tokio::test]
    async fn mutations_reject_bad_url_and_bad_route_before_binding() {
        let e = engine();
        let nav = BrowserNavigateTool::new(e.clone())
            .invoke(json!({
                "target_id": "bt1", "tab_id": "tab1", "url": "file:///etc/passwd",
                "_session_id": "run-1"
            }))
            .await;
        assert_eq!(nav.is_error, Some(true));

        let click = BrowserClickTool::new(e)
            .invoke(json!({
                "target_id": "bt1", "tab_id": "tab1", "ref": "p1:0",
                "input_route": "sneaky", "_session_id": "run-1"
            }))
            .await;
        assert_eq!(click.is_error, Some(true));
    }

    #[tokio::test]
    async fn heuristic_bindings_refuse_mutation() {
        use crate::browser::types::{BindingQuality, Rect};
        use std::collections::HashMap;

        let e = engine();
        // Seed a heuristic binding directly into the store.
        let mut tabs = HashMap::new();
        let tab_id = e.store.mint_tab_id();
        tabs.insert(
            tab_id.clone(),
            crate::browser::store::TabRecord {
                tab_id: tab_id.clone(),
                cdp_target_id: "CDPX".into(),
                title: "Mock".into(),
                url: "https://example.test".into(),
                active: Some(true),
                generation: 0,
                snapshots: HashMap::new(),
            },
        );
        let target_id = e.store.mint_target(
            "run-1",
            crate::browser::store::TargetRecord {
                target_id: String::new(),
                pid: 1,
                window_id: 7,
                ws_url: "ws://127.0.0.1:9222/devtools/browser/x".into(),
                endpoint_owner_pid: 1,
                endpoint_transport: crate::browser::types::EndpointTransport::LegacyJsonVersion,
                endpoint_access_class:
                    crate::browser::types::EndpointAccessClass::EmbeddedApplication,
                generation: 0,
                transport_session: None,
                fingerprint: ProcessFingerprint {
                    pid: 1,
                    start_time: Some(1),
                    executable: None,
                },
                native_title: "Mock - Chrome".into(),
                native_bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
                cdp_target_id: "CDPX".into(),
                cdp_window_id: Some(5),
                quality: BindingQuality::Heuristic,
                tabs,
            },
        );

        let result = BrowserTypeTool::new(e)
            .invoke(json!({
                "target_id": target_id, "tab_id": tab_id, "text": "hi",
                "_session_id": "run-1"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_wrong_target_refused",
            "heuristic bindings are read-only"
        );
    }

    #[tokio::test]
    async fn stale_fingerprint_refuses_before_any_cdp_traffic() {
        use crate::browser::types::{BindingQuality, Rect};
        use std::collections::HashMap;

        let e = engine();
        let mut tabs = HashMap::new();
        let tab_id = e.store.mint_tab_id();
        tabs.insert(
            tab_id.clone(),
            crate::browser::store::TabRecord {
                tab_id: tab_id.clone(),
                cdp_target_id: "CDPX".into(),
                title: "Mock".into(),
                url: "https://example.test".into(),
                active: Some(true),
                generation: 0,
                snapshots: HashMap::new(),
            },
        );
        // Bound fingerprint has start_time 999; MockPlatform now reports 1.
        let target_id = e.store.mint_target(
            "run-1",
            crate::browser::store::TargetRecord {
                target_id: String::new(),
                pid: 1,
                window_id: 7,
                ws_url: "ws://127.0.0.1:9222/devtools/browser/x".into(),
                endpoint_owner_pid: 1,
                endpoint_transport: crate::browser::types::EndpointTransport::LegacyJsonVersion,
                endpoint_access_class:
                    crate::browser::types::EndpointAccessClass::EmbeddedApplication,
                generation: 0,
                transport_session: None,
                fingerprint: ProcessFingerprint {
                    pid: 1,
                    start_time: Some(999),
                    executable: None,
                },
                native_title: "Mock - Chrome".into(),
                native_bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
                cdp_target_id: "CDPX".into(),
                cdp_window_id: Some(5),
                quality: BindingQuality::Exact,
                tabs,
            },
        );

        let result = BrowserNavigateTool::new(e)
            .invoke(json!({
                "target_id": target_id, "tab_id": tab_id,
                "url": "https://example.test", "_session_id": "run-1"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_binding_stale"
        );
    }

    #[tokio::test]
    async fn session_end_hook_drops_the_capability_namespace() {
        use crate::browser::types::{BindingQuality, Rect};
        use std::collections::HashMap;

        let e = engine();
        let sid = "browser-store-cleanup-session-771";
        e.store.mint_target(
            sid,
            crate::browser::store::TargetRecord {
                target_id: String::new(),
                pid: 1,
                window_id: 7,
                ws_url: "ws://127.0.0.1:9222/devtools/browser/x".into(),
                endpoint_owner_pid: 1,
                endpoint_transport: crate::browser::types::EndpointTransport::LegacyJsonVersion,
                endpoint_access_class:
                    crate::browser::types::EndpointAccessClass::EmbeddedApplication,
                generation: 0,
                transport_session: None,
                fingerprint: ProcessFingerprint {
                    pid: 1,
                    start_time: Some(1),
                    executable: None,
                },
                native_title: "T".into(),
                native_bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
                cdp_target_id: "C".into(),
                cdp_window_id: Some(1),
                quality: BindingQuality::Exact,
                tabs: HashMap::new(),
            },
        );
        assert_eq!(e.store.target_count(sid), 1);
        crate::session::fire_session_end(sid);
        assert_eq!(
            e.store.target_count(sid),
            0,
            "session end must clean the store"
        );
    }
}
