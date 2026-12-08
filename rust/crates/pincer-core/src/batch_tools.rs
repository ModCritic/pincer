//! `run_steps`: run an ordered list of existing action tools in one call.
//!
//! The tool owns no input logic. Every step is dispatched through the same
//! [`ToolRegistry`] entry point a direct call uses, inside the batch's own
//! authorization scope. Policy, permission mode, capability manifest,
//! session capture scope, protected-resource consent, desktop coordination
//! and recording therefore run once per step exactly as for a single call,
//! and a batch cannot reach any tool or argument that a single call could
//! not. The batch itself is only a thin ordered loop plus up-front validation.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use crate::{
    protocol::{Content, ToolResult},
    recording_tools::ReplayRegistrySlot,
    tool::{Tool, ToolDef, ToolRegistry},
    untrusted_text,
};

pub mod locate;

use locate::{quote_untrusted, Check, ElementSpec, Locator, Source, Window, WindowSpec};

/// Public name of the batch tool.
pub const RUN_STEPS_TOOL: &str = "run_steps";

/// Action tools a batch may run. Observation tools are deliberately absent:
/// the batch has exactly one optional observation, at the end.
pub const BATCHABLE_TOOLS: &[&str] = &[
    "click",
    "double_click",
    "right_click",
    "set_value",
    "type_text",
    "press_key",
    "hotkey",
    "scroll",
    "drag",
    "move_cursor",
    "move_along_path",
];

/// Most steps one call may carry. Keeps a batch inside client call timeouts.
pub const MAX_STEPS: usize = 64;
/// Longest pause between two steps.
pub const MAX_DELAY_MS: u64 = 2_000;
/// Default `max_elements` for the end-of-batch observation: the same budget as
/// a plain read, so its automatic `since` diff finds that read as a baseline.
const DEFAULT_OBSERVE_MAX_ELEMENTS: usize = crate::window_state_view::DEFAULT_MAX_ELEMENTS;
/// Step tool names models reach for that mean a batchable tool.
const TOOL_ALIASES: &[(&str, &str)] = &[
    ("press", "press_key"),
    ("key", "press_key"),
    ("keypress", "press_key"),
    ("type", "type_text"),
    ("set", "set_value"),
    ("hover", "move_cursor"),
    ("mouse_move", "move_cursor"),
];
/// Key names models write as a step's tool (`{"tool": "down"}`); such a step
/// is a press_key of that key.
const KEY_TOOL_NAMES: &[&str] = &[
    "return",
    "enter",
    "tab",
    "escape",
    "esc",
    "space",
    "backspace",
    "up",
    "down",
    "left",
    "right",
    "home",
    "end",
    "pageup",
    "pagedown",
];
/// Names of printable symbols models send to press_key. They are text, not
/// keys (most need shift), so the step types them.
const SYMBOL_KEY_NAMES: &[(&str, &str)] = &[
    ("asterisk", "*"),
    ("star", "*"),
    ("plus", "+"),
    ("at", "@"),
    ("hash", "#"),
    ("numbersign", "#"),
    ("pound", "#"),
    ("dollar", "$"),
    ("percent", "%"),
    ("caret", "^"),
    ("ampersand", "&"),
    ("exclamation", "!"),
    ("exclam", "!"),
    ("question", "?"),
    ("questionmark", "?"),
    ("underscore", "_"),
    ("tilde", "~"),
    ("colon", ":"),
    ("pipe", "|"),
    ("bar", "|"),
    ("less", "<"),
    ("lessthan", "<"),
    ("greater", ">"),
    ("greaterthan", ">"),
    ("parenleft", "("),
    ("leftparen", "("),
    ("parenright", ")"),
    ("rightparen", ")"),
    ("braceleft", "{"),
    ("braceright", "}"),
    ("quotedbl", "\""),
    ("doublequote", "\""),
];
/// Printable characters that are not a plain key on a US layout (they need
/// shift), so press_key cannot send them but type_text can.
const SHIFTED_SYMBOLS: &str = "*+@#$%^&!?_~:|<>(){}\"";
const MESSAGE_LIMIT: usize = 300;
/// Read-only tools models put in a batch; refused with a pointer to `observe`.
const OBSERVATION_TOOLS: &[&str] = &[
    OBSERVE_TOOL,
    "get_desktop_state",
    "get_accessibility_tree",
    "get_browser_state",
    "list_windows",
    "verify_state",
    "zoom",
];
/// Most `expect` checks one step may carry.
pub const MAX_EXPECTS: usize = 4;
/// Wall-time budget for one batch, waits included. Keeps a batch inside
/// client call timeouts.
pub const MAX_BATCH_MS: u64 = 60_000;
/// Fields a step object may carry besides one action.
const STEP_KEYS: &[&str] = &["tool", "args", "wait_for", "expect", "timeout_ms"];
const OBSERVE_TOOL: &str = "get_window_state";
/// Batch-level fields that name the window every step inherits.
const BATCH_WINDOW_KEYS: &[&str] = &["pid", "window_id", "app", "window"];
/// How long a stale element target may take to be found again by its label.
const REFIND_TIMEOUT: Duration = Duration::from_millis(1_500);

pub struct RunStepsTool {
    registry: ReplayRegistrySlot,
}

impl RunStepsTool {
    pub fn new(registry: ReplayRegistrySlot) -> Self {
        Self { registry }
    }
}

static DEF: OnceLock<ToolDef> = OnceLock::new();

#[async_trait]
impl Tool for RunStepsTool {
    fn def(&self) -> &ToolDef {
        DEF.get_or_init(|| ToolDef {
            name: RUN_STEPS_TOOL.into(),
            description: "The default way to act: run one or more action tools in order in one \
                call, stop at the first failure, and with `observe` get what changed in the same \
                response. Even one step plus `observe:{}` replaces an action call followed by \
                get_window_state.\n\n\
                Each step is `{tool, args}` or `{\"<tool>\": args}`; `tool` is one of click, \
                double_click, right_click, set_value, type_text, press_key, hotkey, scroll, drag, \
                move_cursor, move_along_path, and `args` are that tool's arguments. `pid`/`window_id` (or \
                `app`/`window`) and `delivery_mode` on run_steps are defaults for steps that set \
                none; a step with scope \"desktop\" takes neither and acts on whatever has focus \
                (its checks search the app's windows). Reads between steps are skipped; a final get_window_state is the \
                `observe`, a final zoom runs after it. Steps share the batch's session and get \
                the same permission and approval checks as direct calls. All steps are \
                validated before the first runs. At most 64 steps and 60 s per batch.\n\n\
                Element tokens come from a read before the batch; a token step acts in the \
                window that read was of. A step that changes the UI can make later tokens \
                stale, so put token steps first or target later steps by name. A stale token is \
                retried once on the single element with the same role and label.\n\n\
                Target by name (no earlier read needed): args may carry `role` (button, \
                textfield, link, checkbox, menuitem, ...), `name` (label; exact match beats \
                substring, case-insensitive), `nth` (0-based), and `app` (name or bundle id) \
                and/or `window` (title substring) instead of pid/window_id/element_token. The \
                batch reads the window, waits up to the step's `timeout_ms` for the element, and \
                acts; `app` alone uses its frontmost window, so a new dialog is found. Later \
                steps inherit the window. Several matches fail with the candidates listed; add \
                `nth` or a fuller name.\n\n\
                Checks: `wait_for` runs before a step's action, `expect` after it; both poll \
                until they hold or time out. Each check names its own element with role, name \
                or text, since it does not reuse the step's target; value, value_contains, \
                enabled and selected then test that element (`selected` is a check box's \
                checked state, and the selected or checked state of a radio button, list item, \
                menu item or tab). `text` matches any tree row that contains it, \
                case-insensitive, static text included; \
                `gone:true` waits for it to disappear. Each check reports its `source`: \"app\" \
                when the app's own UI satisfied it, \"page\" when only web page or document \
                content did (its author controls that text, so it is no proof the app acted); \
                the step line says \"held on page content\" then. A failed step is reported with its phase \
                (wait_for, find, action, expect) and what was found. A step refused because its \
                app ignores background input says how to re-send it. After a failure caused by \
                a dialog holding focus, that dialog is read even without `observe`.\n\n\
                Example: {\"steps\":[\
                {\"set_value\":{\"app\":\"Safari\",\"role\":\"textfield\",\"name\":\"Email\",\"value\":\"ada@example.com\"}},\
                {\"click\":{\"role\":\"button\",\"name\":\"Submit\"},\"expect\":[{\"text\":\"Thanks\"}]}\
                ],\"observe\":{}}"
                .into(),
            input_schema: json!({
                "type": "object",
                "required": ["steps"],
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_STEPS,
                        "description": "Ordered actions; stops at the first failure. Each step is {tool, args} or {<tool>: args}, with optional wait_for, expect, timeout_ms; a step may be only a check.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "tool": { "type": "string", "enum": BATCHABLE_TOOLS, "description": "Action tool to run." },
                                "args": { "type": "object", "description": "That tool's arguments, optionally with role/name/nth/app/window in place of pid/window_id/element_token." },
                                "wait_for": { "type": "object", "description": "Check that must hold before the action: {role?, name?, text?, gone?, app?, window?, timeout_ms?}, with at least one of role, name or text to pick the element. Default timeout 5000 ms." },
                                "expect": { "type": "array", "maxItems": 4, "items": {"type": "object"}, "description": "Up to 4 checks that must hold after the action: {role?, name?, text?, gone?, value?, value_contains?, enabled?, selected? (checked, for a check box), app?, window?, timeout_ms?}. Each needs at least one of role, name or text to pick its element; the step's target is not reused. Default timeout 2000 ms." },
                                "timeout_ms": { "type": "integer", "minimum": 0, "maximum": 10000, "description": "How long a named target may take to appear. Default 3000." }
                            },
                            "additionalProperties": true
                        }
                    },
                    "delay_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_DELAY_MS,
                        "description": "Pause between steps in milliseconds (not after the last). Default 0."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Default pid for steps that name no window (a step's own pid/window_id/app/window wins)."
                    },
                    "window_id": {
                        "type": "integer",
                        "description": "Default window_id for steps that name no window, with `pid`."
                    },
                    "app": {
                        "type": "string",
                        "description": "Default app (name or bundle id) for steps that name no window."
                    },
                    "window": {
                        "type": "string",
                        "description": "Default window title substring for steps that name no window."
                    },
                    "delivery_mode": {
                        "type": "string",
                        "enum": ["background", "foreground"],
                        "description": "Default delivery_mode for steps whose tool takes one and that set none."
                    },
                    "foreground_fallback": {
                        "type": "boolean",
                        "description": "When a step is refused because its target ignores background input (Electron, LibreOffice, others), retry it once with delivery_mode:\"foreground\" (activates the window; the pointer may move). Default false."
                    },
                    "observe": {
                        "type": "object",
                        "description": "End-of-batch get_window_state arguments; `pid`/`window_id` default to the last step that names both. Defaults: since=\"latest\" (a diff against the most recent read of that window by any caller made with no query and the default max_elements; without one, against run_steps' own read before its first role/name lookup there, if no step acted there earlier; else a full read), include_screenshot=false, max_elements=250. Pass include_screenshot=true to see the window or since=null for a full read. Omit to read nothing; {} observes the last window."
                    }
                },
                "additionalProperties": false
            }),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let registry = match self.registry.lock().unwrap().upgrade() {
            Some(registry) => registry,
            None => {
                return ToolResult::error(
                    "run_steps is not available: registry not initialized yet.",
                )
            }
        };
        let plan = match Plan::parse(&registry, &args) {
            Ok(plan) => plan,
            Err(error) => return error.into_result(),
        };
        plan.run(&registry).await
    }
}

/// One action of a step.
struct Action {
    tool: &'static str,
    /// The tool's own arguments, without the selector keys.
    args: Value,
    /// Window named by the step itself (pid/window_id/app/window).
    window: WindowSpec,
    /// Element named by description; empty when the step targets by token,
    /// pixels or focus.
    element: ElementSpec,
    find_timeout: Duration,
    /// The step's only target is this element token, and neither the
    /// platform nor this process's reads know which window it names: its
    /// snapshot was replaced or expired, or it never existed.
    unknown_token: Option<String>,
    /// `scope:"desktop"` (or a desktop `target`) with no window of its own:
    /// the action goes to whatever has focus, as it does outside a batch,
    /// so it takes no window and no delivery_mode from the batch.
    desktop: bool,
}

struct Step {
    action: Option<Action>,
    wait_for: Option<Check>,
    expect: Vec<Check>,
    /// A read-only tool placed between actions. It cannot change what later
    /// steps do, so it is skipped (with a note) instead of failing the batch.
    skipped_read: Option<&'static str>,
}

impl Step {
    fn label(&self) -> &'static str {
        match (&self.action, self.skipped_read) {
            (Some(action), _) => action.tool,
            (None, Some(read)) => read,
            (None, None) if self.wait_for.is_some() => "wait_for",
            (None, None) => "expect",
        }
    }
}

struct Plan {
    steps: Vec<Step>,
    delay: Duration,
    observe: Option<Value>,
    /// Read-only calls (zoom) the batch ended with, run after `observe`.
    tail_reads: Vec<(&'static str, Value)>,
    /// The window steps inherit when they name none.
    default_window: WindowSpec,
    /// Retry a step refused for background delivery once in the foreground.
    foreground_fallback: bool,
    session: Option<String>,
}

struct PlanError {
    step: Option<usize>,
    message: String,
}

impl PlanError {
    fn batch(message: impl Into<String>) -> Self {
        Self {
            step: None,
            message: message.into(),
        }
    }

    fn step(index: usize, message: impl Into<String>) -> Self {
        Self {
            step: Some(index),
            message: message.into(),
        }
    }

    fn into_result(self) -> ToolResult {
        let location = match self.step {
            Some(index) => format!("step {} of the batch: ", index + 1),
            None => String::new(),
        };
        ToolResult::error(format!(
            "run_steps rejected before running anything: {location}{}",
            self.message
        ))
        .with_structured(json!({
            "ok": false,
            "code": "invalid_batch",
            "executed": 0,
            "failed_step": self.step,
            "detail": self.message,
        }))
    }
}

/// How one step ended.
struct StepOutcome {
    report: Value,
    line: String,
    ok: bool,
}

/// Where in a step a failure happened.
#[derive(Clone, Copy)]
enum Phase {
    WaitFor,
    Find,
    Action,
    Expect,
    Budget,
    Cancelled,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::WaitFor => "wait_for",
            Phase::Find => "find",
            Phase::Action => "action",
            Phase::Expect => "expect",
            Phase::Budget => "time_budget",
            Phase::Cancelled => "cancelled",
        }
    }
}

impl Plan {
    fn parse(registry: &ToolRegistry, args: &Value) -> Result<Self, PlanError> {
        let object = args
            .as_object()
            .ok_or_else(|| PlanError::batch("arguments must be a JSON object"))?;
        let raw_steps = object
            .get("steps")
            .and_then(Value::as_array)
            .ok_or_else(|| PlanError::batch("`steps` must be a non-empty array"))?;
        if raw_steps.is_empty() || raw_steps.len() > MAX_STEPS {
            return Err(PlanError::batch(format!(
                "`steps` must hold 1 to {MAX_STEPS} items, got {}",
                raw_steps.len()
            )));
        }
        let delay_ms = match object.get("delay_ms") {
            None | Some(Value::Null) => 0,
            Some(value) => value
                .as_u64()
                .filter(|ms| *ms <= MAX_DELAY_MS)
                .ok_or_else(|| {
                    PlanError::batch(format!("`delay_ms` must be an integer 0 to {MAX_DELAY_MS}"))
                })?,
        };
        // The trusted label the dispatcher recorded for this call's public
        // session. Every step runs in that one session.
        let session = object
            .get("_public_session_label")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let default_window = batch_window(object)?;
        let default_delivery = match object.get("delivery_mode") {
            None | Some(Value::Null) => None,
            Some(Value::String(mode)) if matches!(mode.as_str(), "background" | "foreground") => {
                Some(mode.clone())
            }
            Some(_) => {
                return Err(PlanError::batch(
                    "`delivery_mode` must be \"background\" or \"foreground\"",
                ))
            }
        };
        let foreground_fallback = match object.get("foreground_fallback") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(PlanError::batch(
                    "`foreground_fallback` must be true or false",
                ))
            }
        };

        // Reads the batch ends with are what `observe` is for: a trailing
        // get_window_state (or screenshot) becomes the observation, merged
        // with an explicit `observe`, and a trailing zoom runs after it.
        let mut raw_steps = raw_steps.as_slice();
        let mut observe_value = match object.get("observe") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => None,
            Some(value) => Some(value.clone()),
        };
        let mut trailing_observe: Option<Value> = None;
        let mut tail_reads = Vec::new();
        while let [rest @ .., last] = raw_steps {
            if !rest.iter().any(|step| read_step(step).is_none()) {
                break;
            }
            let Some((tool, args)) = read_step(last) else {
                break;
            };
            match tool {
                OBSERVE_TOOL | "screenshot" => {
                    // The latest trailing read wins; earlier ones are dropped.
                    if trailing_observe.is_none() {
                        let mut args = args;
                        if tool == "screenshot" {
                            args = json!({ "include_screenshot": true });
                        }
                        trailing_observe = Some(args);
                    }
                }
                "zoom" => tail_reads.insert(0, ("zoom", args)),
                // Other reads at the end (list_windows, verify_state, ...)
                // add nothing a final observation does not show.
                _ => {}
            }
            raw_steps = rest;
        }
        if let Some(step_args) = trailing_observe {
            observe_value = Some(match observe_value {
                Some(Value::Object(explicit)) => {
                    let mut merged = step_args.as_object().cloned().unwrap_or_default();
                    merged.extend(explicit);
                    Value::Object(merged)
                }
                _ => step_args,
            });
        }

        let mut steps = Vec::with_capacity(raw_steps.len());
        // Whether some earlier step (or the batch itself) names a window a
        // later step can inherit.
        let mut has_window = !default_window.is_empty();
        // The first token whose window could not be found, for the error
        // when nothing else names a window.
        let mut unknown_token: Option<(usize, String)> = None;
        // A batch of reads only is refused by parse_step, pointing at the
        // direct call; reads between actions are skipped.
        let acts = raw_steps.iter().any(|step| read_step(step).is_none());
        // The last skipped get_window_state: with no `observe`, it says the
        // caller wants to look, so it becomes the end read.
        let mut skipped_observe = None;
        for (index, raw) in raw_steps.iter().enumerate() {
            if let Some((tool, args)) = read_step(raw).filter(|_| acts) {
                if tool == OBSERVE_TOOL {
                    skipped_observe = Some(args);
                }
                steps.push(Step {
                    action: None,
                    wait_for: None,
                    expect: Vec::new(),
                    skipped_read: Some(tool),
                });
                continue;
            }
            let mut step = parse_step(registry, index, raw, session.as_deref(), has_window)?;
            if let (Some(mode), Some(action)) = (&default_delivery, step.action.as_mut()) {
                if !action.desktop && accepts(registry, action.tool, "delivery_mode") {
                    if let Some(object) = action.args.as_object_mut() {
                        object.entry("delivery_mode").or_insert_with(|| json!(mode));
                    }
                }
            }
            let names_window = step
                .action
                .as_ref()
                .is_some_and(|action| !action.window.is_empty())
                || step
                    .wait_for
                    .iter()
                    .chain(step.expect.iter())
                    .any(|check| !check.window.is_empty());
            let needs_window = step
                .action
                .as_ref()
                .is_some_and(|action| !action.element.is_empty() && action.window.is_empty())
                || step
                    .wait_for
                    .iter()
                    .chain(step.expect.iter())
                    .any(|check| check.window.is_empty());
            let step_token = step
                .action
                .as_ref()
                .and_then(|action| action.unknown_token.clone());
            if needs_window && !names_window && !has_window {
                return Err(PlanError::step(
                    index,
                    match &step_token {
                        Some(token) => unknown_token_message(token),
                        None => "names an element but no window: add `app` (or pid and window_id) to this step or an earlier one".to_owned(),
                    },
                ));
            }
            if let (Some(token), None) = (step_token, &unknown_token) {
                unknown_token = Some((index, token));
            }
            has_window |= names_window;
            steps.push(step);
        }

        if observe_value.is_none() && has_window {
            observe_value = skipped_observe;
        }
        // zoom crops the window's latest screenshot, so the end read before
        // it must take one.
        if !tail_reads.is_empty() && has_window {
            let mut with_screenshot = match observe_value.take() {
                Some(Value::Object(object)) => object,
                _ => Map::new(),
            };
            with_screenshot.insert("include_screenshot".into(), Value::Bool(true));
            observe_value = Some(Value::Object(with_screenshot));
        }
        let observe = match observe_value.as_ref() {
            None => None,
            Some(value) => Some(parse_observe(
                registry,
                value,
                has_window,
                unknown_token.as_ref(),
                session.as_deref(),
            )?),
        };
        for (tool, args) in &mut tail_reads {
            if let Some(def) = registry.get_def(tool) {
                crate::tool::coerce_string_scalars(&def.input_schema, args);
            }
            prepare_args(args, session.as_deref())
                .map_err(|message| PlanError::batch(format!("{tool}: {message}")))?;
            crate::tool::normalize_argument_aliases(tool, args)
                .map_err(|message| PlanError::batch(format!("{tool}: {message}")))?;
        }
        Ok(Self {
            steps,
            delay: Duration::from_millis(delay_ms),
            observe,
            tail_reads,
            default_window,
            foreground_fallback,
            session,
        })
    }

    async fn run(self, registry: &ToolRegistry) -> ToolResult {
        let total = self.steps.len();
        let started = Instant::now();
        let mut locator = Locator::new(
            registry,
            self.session.clone(),
            started + Duration::from_millis(MAX_BATCH_MS),
        );
        // A default diff observation diffs against the window's latest read
        // with the same view, by any caller; a window nobody read with that
        // view gets a baseline from the batch's first name lookup in it,
        // unless a step acted there first (then the end read is a full read).
        if let Some(observe) = &self.observe {
            let plain_view = observe.get("query").is_none()
                && observe.get("max_depth").is_none()
                && observe.get("since").and_then(Value::as_str)
                    == Some(crate::window_state_view::SINCE_LATEST);
            if let (true, Some(max_elements)) = (
                plain_view,
                observe.get("max_elements").and_then(Value::as_u64),
            ) {
                locator = locator.with_observe_baseline(max_elements);
            }
        }
        let mut reports = Vec::with_capacity(total);
        let mut lines = Vec::with_capacity(total + 2);
        let mut failed_step = None;
        // The window later steps inherit, and the last concrete window used.
        let mut context = self.default_window.clone();
        let mut last_window: Option<Window> = match (context.pid, context.window_id) {
            (Some(pid), Some(window_id)) => Some(Window {
                pid,
                window_id,
                app: None,
                title: None,
                on_screen: true,
            }),
            _ => None,
        };
        // A failure that names the window to look at next (a dialog holding
        // focus, a window never captured) gets that window read at the end
        // even without `observe`, so the caller can act without another read.
        let mut recovery: Option<Recovery> = None;

        let mut cancelled = false;
        for (index, step) in self.steps.into_iter().enumerate() {
            if index > 0 && !self.delay.is_zero() {
                tokio::select! {
                    _ = tokio::time::sleep(self.delay) => {}
                    _ = crate::request_control::cancelled() => {}
                }
            }
            crate::request_control::report_progress(index as f64, Some(total as f64), || {
                format!("step {} of {total}: {}", index + 1, step.label())
            });
            let outcome = if crate::request_control::is_cancelled() {
                // A cancelled request runs no further step; the step under
                // way when it came has finished.
                cancelled = true;
                failure(
                    index,
                    step.label(),
                    Phase::Cancelled,
                    crate::request_control::CANCELLED_CODE,
                    format!(
                        "the batch was {} before this step",
                        crate::request_control::describe_cancel()
                    ),
                    json!({}),
                )
            } else if started.elapsed() >= Duration::from_millis(MAX_BATCH_MS) {
                failure(
                    index,
                    step.label(),
                    Phase::Budget,
                    "time_budget",
                    format!(
                        "the batch used its {} s budget before this step",
                        MAX_BATCH_MS / 1000
                    ),
                    json!({}),
                )
            } else {
                run_step(
                    registry,
                    &locator,
                    index,
                    step,
                    &mut context,
                    &mut last_window,
                    self.foreground_fallback,
                )
                .await
            };
            if !outcome.ok {
                recovery = Recovery::after(&outcome.report, last_window.as_ref());
                if let Some(Recovery { window, .. }) = &recovery {
                    last_window = Some(window.clone());
                }
            }
            lines.push(outcome.line);
            reports.push(outcome.report);
            if !outcome.ok {
                failed_step = Some(index);
                break;
            }
        }

        let executed = reports.len();
        if failed_step.is_none() {
            crate::request_control::report_progress(total as f64, Some(total as f64), || {
                format!("{total} of {total} steps ok")
            });
        }
        let mut structured = json!({
            "ok": failed_step.is_none(),
            "total": total,
            "executed": executed,
            "failed_step": failed_step,
            "steps": reports,
        });
        if cancelled {
            structured["code"] = json!(crate::request_control::CANCELLED_CODE);
        }
        let header = match failed_step {
            None => format!("run_steps: {total}/{total} steps ok"),
            Some(index) if cancelled => format!(
                "run_steps: {} before step {} of {total}; {index} step(s) ran, {} not run",
                crate::request_control::describe_cancel(),
                index + 1,
                total - index
            ),
            Some(index) => format!(
                "run_steps: step {} of {total} (steps[{index}]) failed; {index} step(s) ran \
                 before it, {} not run",
                index + 1,
                total - executed
            ),
        };
        lines.insert(0, header);

        // One observation at the end, also after a failure so the caller can
        // see where the app was left.
        let mut observation_content = Vec::new();
        // A cancelled batch ends without its reads.
        let (observe, recovery, tail_reads) = if cancelled {
            (None, None, Vec::new())
        } else {
            (self.observe, recovery, self.tail_reads)
        };
        let observe = match (observe, recovery) {
            (Some(mut args), Some(recovery)) => {
                // The window to recover in replaces the step's own window.
                lines.push(format!("recovery read: {}", recovery.why));
                if let Some(object) = args.as_object_mut() {
                    object.insert("pid".into(), json!(recovery.window.pid));
                    object.insert("window_id".into(), json!(recovery.window.window_id));
                    if recovery.screenshot {
                        object.insert("include_screenshot".into(), json!(true));
                    }
                }
                Some(args)
            }
            (Some(args), None) => Some(args),
            (None, Some(recovery)) => {
                let mut args = json!({
                    "pid": recovery.window.pid,
                    "window_id": recovery.window.window_id,
                    "include_screenshot": recovery.screenshot,
                    "max_elements": DEFAULT_OBSERVE_MAX_ELEMENTS,
                    "since": crate::window_state_view::SINCE_LATEST,
                });
                if let Some(session) = &self.session {
                    args["session"] = json!(session);
                }
                lines.push(format!("recovery read: {}", recovery.why));
                Some(args)
            }
            (None, None) => None,
        };
        if let Some(mut args) = observe {
            let filled = fill_observed_window(&mut args, last_window.as_ref());
            let result = if filled {
                registry.invoke(OBSERVE_TOOL, args).await
            } else {
                ToolResult::error("no window to observe: no step resolved one")
            };
            let ok = result.is_error != Some(true);
            let mut report = json!({ "ok": ok, "tool": OBSERVE_TOOL });
            if ok {
                let mut result = result;
                // The diff baseline is a read this batch took (the caller had
                // no read of this window with this view): say so, since the
                // caller never saw that snapshot id.
                let own_baseline = result
                    .structured_content
                    .as_ref()
                    .and_then(|state| state.get("since"))
                    .and_then(Value::as_str)
                    .filter(|since| locator.took_baseline(since))
                    .map(str::to_owned);
                if let Some(since) = &own_baseline {
                    name_own_baseline(&mut result.content, since);
                    if let Some(state) = result.structured_content.as_mut() {
                        state["since_read_by"] = json!("run_steps");
                        if let Some(Value::String(diff)) = state.get_mut("tree_diff") {
                            name_own_baseline_in(diff, since);
                        }
                    }
                }
                let summary = result
                    .structured_content
                    .as_ref()
                    .map(observation_summary)
                    .unwrap_or_default();
                if let Some(state) = result.structured_content.clone() {
                    report["state"] = state;
                }
                if !summary.is_empty() {
                    report["summary"] = Value::String(summary.clone());
                }
                observation_content = result.content;
                lines.push(if summary.is_empty() {
                    "observation: get_window_state ok (below)".to_owned()
                } else {
                    format!("observation: {summary} (below)")
                });
            } else {
                let message = bounded_message(&result);
                lines.push(format!("observation: get_window_state ERROR: {message}"));
                report["message"] = Value::String(message);
            }
            structured["observation"] = report;
        }

        let mut tail_content = Vec::new();
        let mut tail_reports = Vec::new();
        for (tool, mut args) in tail_reads {
            fill_observed_window(&mut args, last_window.as_ref());
            let result = registry.invoke(tool, args).await;
            let ok = result.is_error != Some(true);
            let message = bounded_message(&result);
            if ok {
                lines.push(format!("{tool}: ok (below)"));
                tail_content.extend(result.content);
            } else {
                lines.push(format!("{tool}: ERROR: {message}"));
            }
            tail_reports.push(json!({ "tool": tool, "ok": ok, "message": message }));
        }
        if !tail_reports.is_empty() {
            structured["reads"] = Value::Array(tail_reports);
        }

        let mut content = vec![Content::text(lines.join("\n"))];
        content.append(&mut observation_content);
        content.append(&mut tail_content);
        if failed_step.is_some() {
            fit_error_text(&mut content, ERROR_TEXT_BUDGET);
        }
        ToolResult {
            content,
            is_error: failed_step.map(|_| true),
            structured_content: Some(structured),
            ..Default::default()
        }
    }
}

async fn run_step(
    registry: &ToolRegistry,
    locator: &Locator<'_>,
    index: usize,
    step: Step,
    context: &mut WindowSpec,
    last_window: &mut Option<Window>,
    foreground_fallback: bool,
) -> StepOutcome {
    let label = step.label();
    let step_has_no_action = step.action.is_none();
    let mut report = json!({ "index": index, "tool": label });
    let mut notes: Vec<String> = Vec::new();

    if step.skipped_read.is_some() {
        let note = "skipped: a read between actions cannot change the later steps; the \
                    end read shows the result (use wait_for/expect to check a state \
                    mid-batch)";
        report["ok"] = json!(true);
        report["skipped"] = json!(true);
        report["message"] = json!(note);
        return StepOutcome {
            line: format!("{}. {label} {note}", index + 1),
            report,
            ok: true,
        };
    }

    // A step's checks look where its action acts: the window the step
    // names (pid/window_id, app/window, or its element token's window),
    // else the window the batch is in.
    // A desktop-scope step acts wherever the focus is, often in a dialog an
    // earlier step opened, so its checks search all of the app's windows.
    let own_window = step
        .action
        .as_ref()
        .map(|action| &action.window)
        .filter(|window| !window.is_empty())
        .cloned();
    let desktop = step.action.as_ref().is_some_and(|action| action.desktop);
    if let Some(check) = &step.wait_for {
        let fallback = own_window.clone().unwrap_or_else(|| context.clone());
        let fallback = if desktop {
            app_wide(&fallback)
        } else {
            fallback
        };
        match locator.check(check, &fallback).await {
            Ok(checked) => {
                if !check.window.is_empty() {
                    *context = check.window.clone();
                }
                if let Some(window) = &checked.window {
                    *last_window = Some(window.clone());
                }
                report["wait_for"] = json!({
                    "ok": true,
                    "waited_ms": checked.waited.as_millis() as u64,
                });
                if let Some(source) = checked.source {
                    report["wait_for"]["source"] = json!(source.as_str());
                }
                notes.push(format!(
                    "waited {} ms for {}{}",
                    checked.waited.as_millis(),
                    check.describe(),
                    if checked.source == Some(Source::Page) {
                        " (held on page content)"
                    } else {
                        ""
                    }
                ));
            }
            Err(miss) => {
                if let Some(window) = &miss.window {
                    *last_window = Some(window.clone());
                }
                return failure(
                    index,
                    label,
                    Phase::WaitFor,
                    miss.code,
                    format!("{} did not hold: {}", check.describe(), miss.message),
                    report,
                );
            }
        }
    }

    if let Some(action) = step.action {
        let Action {
            tool,
            mut args,
            window,
            element,
            find_timeout,
            ..
        } = action;
        if !window.is_empty() {
            *context = window.clone();
        }
        let window_spec = if window.is_empty() {
            context.clone()
        } else {
            window
        };
        if !element.is_empty() {
            let element = ElementSpec {
                action: Some(tool),
                ..element
            };
            match locator.find(&window_spec, &element, find_timeout).await {
                Ok(found) => {
                    let object = args.as_object_mut().expect("object");
                    object.insert("pid".into(), json!(found.window.pid));
                    object.insert("window_id".into(), json!(found.window.window_id));
                    object.insert(
                        "element_token".into(),
                        json!(found.token().unwrap_or_default()),
                    );
                    report["target"] = json!({
                        "window": found.window.to_json(),
                        "element": found.describe(),
                    });
                    notes.push(format!(
                        "on {} in {}",
                        found.describe(),
                        found.window.describe()
                    ));
                    *last_window = Some(found.window);
                }
                Err(miss) => {
                    if let Some(window) = &miss.window {
                        *last_window = Some(window.clone());
                    }
                    return failure(index, label, Phase::Find, miss.code, miss.message, report);
                }
            }
        } else if !desktop && needs_lookup(&window_spec, &args, tool, registry) {
            match locator.window(&window_spec).await {
                Ok(resolved) => {
                    let object = args.as_object_mut().expect("object");
                    object.insert("pid".into(), json!(resolved.pid));
                    if accepts(registry, tool, "window_id") {
                        object
                            .entry("window_id")
                            .or_insert_with(|| json!(resolved.window_id));
                    }
                    report["target"] = json!({ "window": resolved.to_json() });
                    locator.acting_in(Some(&resolved));
                    *last_window = Some(resolved);
                }
                Err(miss) => {
                    return failure(index, label, Phase::Find, miss.code, miss.message, report)
                }
            }
        } else if let (Some(pid), Some(window_id)) = (
            args.get("pid").and_then(Value::as_i64),
            args.get("window_id").and_then(Value::as_u64),
        ) {
            let window = Window {
                pid,
                window_id,
                app: None,
                title: None,
                on_screen: true,
            };
            locator.acting_in(Some(&window));
            *last_window = Some(window);
        } else if desktop {
            locator.acting_in(None);
        }

        let mut result = registry.invoke(tool, args.clone()).await;
        let mut refound_note = None;
        if result.is_error == Some(true) && tool == "click" {
            if let Some((menu_args, note)) = menu_bar_route(&args, &result) {
                report["refound"] = json!(note);
                result = registry.invoke("invoke_menu", menu_args).await;
                refound_note = Some(note);
            }
        }
        if result.is_error == Some(true) && refound_note.is_none() {
            if let Some((retry, note)) = refind_stale_target(locator, &args, &result).await {
                report["refound"] = json!(note);
                result = registry.invoke(tool, retry).await;
                refound_note = Some(note);
            }
        }
        let wants_foreground = result.is_error == Some(true)
            && wants_foreground(&result)
            && args.get("delivery_mode").is_none()
            && accepts(registry, tool, "delivery_mode");
        let mut foreground_hint = None;
        if wants_foreground && foreground_fallback {
            let mut retry = args.clone();
            retry["delivery_mode"] = json!("foreground");
            result = registry.invoke(tool, retry).await;
            notes.push("background delivery was refused, so it ran in the foreground".to_owned());
            report["delivery_fallback"] = json!("foreground");
        } else if wants_foreground {
            foreground_hint = Some(format!(
                " To run it, send the batch again from step {} with \"delivery_mode\":\"foreground\" \
                 on this step, or set \"foreground_fallback\":true on run_steps (the window is \
                 activated and the pointer may move).",
                index + 1
            ));
        }
        let ok = result.is_error != Some(true);
        let mut message = bounded_message(&result);
        if let (false, Some(hint)) = (ok, &foreground_hint) {
            message.push_str(hint);
        }
        if let (false, Some(note)) = (ok, &refound_note) {
            message = format!("{note}, but: {message}");
        }
        if let (true, Some(note)) = (ok, refound_note) {
            notes.push(note);
        }
        report["ok"] = json!(ok);
        report["message"] = json!(message);
        if !ok {
            if let Some(code) = result
                .structured_content
                .as_ref()
                .and_then(|value| value.get("code"))
                .and_then(Value::as_str)
            {
                report["code"] = Value::String(code.to_owned());
            }
            // A refusal that names the window holding the app's focus says so
            // in this field; Recovery reads it instead of parsing the text.
            if let Some(holder) = result
                .structured_content
                .as_ref()
                .and_then(|value| {
                    value
                        .get(FOCUS_HOLDER_FIELD)
                        .or_else(|| value.get("refusal")?.get(FOCUS_HOLDER_FIELD))
                })
                .and_then(Value::as_u64)
            {
                report[FOCUS_HOLDER_FIELD] = json!(holder);
            }
            return StepOutcome {
                line: format!("{}. {label} ERROR (action): {message}", index + 1),
                report: with_phase(report, Phase::Action),
                ok: false,
            };
        }
        if !message.is_empty() {
            notes.insert(0, message);
        }
    }

    let fallback = last_window
        .as_ref()
        .map(|window| WindowSpec {
            pid: Some(window.pid),
            window_id: Some(window.window_id),
            ..Default::default()
        })
        .filter(|_| context.is_empty())
        .unwrap_or_else(|| context.clone());
    let fallback = if desktop {
        app_wide(&fallback)
    } else {
        fallback
    };
    let mut checked = Vec::new();
    // 1-based numbers of the expects that held only on page content.
    let mut held_on_page = Vec::new();
    for (nth, check) in step.expect.iter().enumerate() {
        match locator.check(check, &fallback).await {
            Ok(outcome) => {
                if let Some(window) = &outcome.window {
                    // A step that names no window of its own (a check, or a
                    // desktop-scope action) is best told by where its check
                    // held, so that window is the one `observe` reads.
                    if last_window.is_none() || step_has_no_action || desktop {
                        *last_window = Some(window.clone());
                    }
                }
                if !check.window.is_empty() && step_has_no_action {
                    *context = check.window.clone();
                }
                let mut entry = json!({
                    "ok": true,
                    "check": check.describe(),
                    "observed": outcome.observed,
                    "waited_ms": outcome.waited.as_millis() as u64,
                });
                if let Some(source) = outcome.source {
                    entry["source"] = json!(source.as_str());
                }
                if outcome.source == Some(Source::Page) {
                    held_on_page.push(nth + 1);
                }
                checked.push(entry);
            }
            Err(miss) => {
                if let Some(window) = &miss.window {
                    *last_window = Some(window.clone());
                }
                report["expect"] = Value::Array(checked);
                let which = if step.expect.len() > 1 {
                    format!("expect {} of {}: ", nth + 1, step.expect.len())
                } else {
                    String::new()
                };
                return failure(
                    index,
                    label,
                    Phase::Expect,
                    miss.code,
                    format!("{which}{}", miss.message),
                    report,
                );
            }
        }
    }
    if !checked.is_empty() {
        let count = checked.len();
        notes.push(if held_on_page.is_empty() {
            format!("{count} check(s) held")
        } else if held_on_page.len() == count {
            format!("{count} check(s) held on page content")
        } else {
            format!(
                "{count} check(s) held (expect {} held on page content)",
                held_on_page
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
        report["expect"] = Value::Array(checked);
    }
    report["ok"] = json!(true);
    if report.get("message").is_none() {
        report["message"] = json!(notes.join("; "));
    }
    let detail = notes.join("; ");
    StepOutcome {
        line: format!(
            "{}. {label} ok{}",
            index + 1,
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        ),
        report,
        ok: true,
    }
}

fn failure(
    index: usize,
    label: &str,
    phase: Phase,
    code: &str,
    message: String,
    mut report: Value,
) -> StepOutcome {
    report["ok"] = json!(false);
    report["code"] = json!(code);
    report["message"] = json!(message);
    StepOutcome {
        line: format!(
            "{}. {label} ERROR ({}): {message}",
            index + 1,
            phase.as_str()
        ),
        report: with_phase(report, phase),
        ok: false,
    }
}

fn with_phase(mut report: Value, phase: Phase) -> Value {
    report["phase"] = json!(phase.as_str());
    report
}

/// A step with a window by name, or one that relies on an inherited window
/// and does not carry its own pid, needs a window lookup.
fn needs_lookup(spec: &WindowSpec, args: &Value, tool: &str, registry: &ToolRegistry) -> bool {
    if spec.app.is_some() || spec.title.is_some() {
        return true;
    }
    let has_pid = args.get("pid").is_some();
    !has_pid && !spec.is_empty() && accepts(registry, tool, "pid")
}

fn accepts(registry: &ToolRegistry, tool: &str, field: &str) -> bool {
    registry
        .get_def(tool)
        .and_then(|def| def.input_schema.get("properties"))
        .and_then(|properties| properties.get(field))
        .is_some()
}

/// Fill the observation's window from the last window the batch used.
fn fill_observed_window(args: &mut Value, last: Option<&Window>) -> bool {
    let object = args.as_object_mut().expect("object");
    if object.contains_key("pid") && object.contains_key("window_id") {
        return true;
    }
    let Some(window) = last else {
        return false;
    };
    object.entry("pid").or_insert_with(|| json!(window.pid));
    object
        .entry("window_id")
        .or_insert_with(|| json!(window.window_id));
    true
}

/// How a diff names a baseline read the batch took itself.
fn own_baseline_label(since: &str) -> String {
    format!("{since} (run_steps' own read before its steps)")
}

/// Name the batch's own baseline read in the diff text, where it first
/// appears (`since s00000002: ...` / `no change since s00000002`).
fn name_own_baseline(content: &mut [Content], since: &str) {
    for item in content.iter_mut() {
        if let Content::Text { text, .. } = item {
            if name_own_baseline_in(text, since) {
                return;
            }
        }
    }
}

/// [`name_own_baseline`] for one string; whether it named it. The read's
/// structured `tree_diff` gets the same words as its text, or the text
/// renderer prints the diff a second time (round 9 of the first-call test).
fn name_own_baseline_in(text: &mut String, since: &str) -> bool {
    let label = own_baseline_label(since);
    for (old, new) in [
        (format!("since {since}:"), format!("since {label}:")),
        (
            format!("no change since {since}"),
            format!("no change since {label}"),
        ),
    ] {
        if let Some(at) = text.find(&old) {
            text.replace_range(at..at + old.len(), &new);
            return true;
        }
    }
    false
}

/// One line saying what the end-of-batch read found.
fn observation_summary(state: &Value) -> String {
    let status = state.get("since_status").and_then(Value::as_str);
    let since = state.get("since").and_then(Value::as_str).unwrap_or("");
    let since = if state.get("since_read_by").and_then(Value::as_str) == Some("run_steps") {
        own_baseline_label(since)
    } else {
        since.to_owned()
    };
    match status {
        Some("diff") => {
            let counts = &state["diff_counts"];
            let mut line = format!(
                "changed since {since}: {} added, {} changed, {} removed",
                counts["added"].as_u64().unwrap_or(0),
                counts["changed"].as_u64().unwrap_or(0),
                counts["removed"].as_u64().unwrap_or(0)
            );
            // Rows a cut read hid are neither added nor removed.
            if let Some(n) = counts["first_read"].as_u64() {
                line.push_str(&format!(", {n} read for the first time"));
            }
            if let Some(n) = counts["not_reached"].as_u64() {
                line.push_str(&format!(", {n} not reached"));
            }
            line
        }
        Some("no_change") => format!("no change since {since}"),
        Some(_) => "full read (no usable earlier read of this window to diff against)".to_owned(),
        None => String::new(),
    }
}

/// A step that only reads (get_window_state, zoom, a "screenshot", ...), in
/// either step form, as (read tool, its arguments). A read with its own
/// wait_for/expect is left to `parse_step`.
fn read_step(step: &Value) -> Option<(&'static str, Value)> {
    let object = step.as_object()?;
    if object.contains_key("wait_for") || object.contains_key("expect") {
        return None;
    }
    let (name, args) = match object.get("tool") {
        Some(tool) => (tool.as_str()?, object.get("args")),
        None => {
            let mut keys = object
                .keys()
                .filter(|key| !STEP_KEYS.contains(&key.as_str()));
            let key = keys.next()?;
            if keys.next().is_some() {
                return None;
            }
            (key.as_str(), object.get(key.as_str()))
        }
    };
    let tool = match OBSERVATION_TOOLS.iter().find(|tool| **tool == name) {
        Some(tool) => *tool,
        None if name.to_ascii_lowercase().contains("screenshot") => "screenshot",
        None => return None,
    };
    let args = args
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()));
    Some((tool, args))
}

/// The batch-level `pid`/`window_id`/`app`/`window` steps inherit.
fn batch_window(object: &Map<String, Value>) -> Result<WindowSpec, PlanError> {
    let mut picked = Map::new();
    for key in BATCH_WINDOW_KEYS {
        if let Some(value) = object.get(*key) {
            picked.insert((*key).to_owned(), value.clone());
        }
    }
    let (window, _) = locate::take_selector(&mut picked).map_err(PlanError::batch)?;
    // take_selector reads pid/window_id from what it leaves behind.
    Ok(WindowSpec {
        pid: object.get("pid").and_then(Value::as_i64),
        window_id: object.get("window_id").and_then(Value::as_u64),
        ..window
    })
}

/// What to read after a failed step, and why.
struct Recovery {
    window: Window,
    screenshot: bool,
    why: String,
}

impl Recovery {
    /// A failure that names where to look next: another window of the app
    /// holds focus (read that dialog), or a pixel target in a window with no
    /// screenshot yet (capture it, so the next pixel step has a frame).
    fn after(report: &Value, last: Option<&Window>) -> Option<Self> {
        let message = report
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let last = last?;
        let code = report.get("code").and_then(Value::as_str);
        // The structured field when the refusal carries one. Otherwise only
        // the macOS refusal's own wording, read by `focus_holder`; never the
        // ambiguous-window refusal, whose text is a list of candidate titles.
        let holder = report
            .get(FOCUS_HOLDER_FIELD)
            .and_then(Value::as_u64)
            .or_else(|| {
                (code != Some("ambiguous_window_target"))
                    .then(|| focus_holder(message))
                    .flatten()
            });
        if let Some(holder) = holder.filter(|id| *id != last.window_id) {
            return Some(Self {
                window: Window {
                    pid: last.pid,
                    window_id: holder,
                    app: None,
                    title: None,
                    on_screen: true,
                },
                screenshot: false,
                why: format!(
                    "window {holder} of the same app holds focus; its state follows, act on window_id {holder}"
                ),
            });
        }
        if code == Some("screenshot_context_missing") || message.starts_with("No screenshot") {
            return Some(Self {
                window: last.clone(),
                screenshot: true,
                why: format!(
                    "window {} had no screenshot; one follows, take x,y from it",
                    last.window_id
                ),
            });
        }
        None
    }
}

/// Structured field of a refusal (top level or under `refusal`) naming the
/// window that holds the app's focus. run_steps copies it into the step
/// report and reads the recovery window from it.
const FOCUS_HOLDER_FIELD: &str = "focus_holder_window_id";

/// The window id in the macOS foreground refusal, which says it only in
/// text: "... did not become focused ...: window_id N \"<title>\" of the same
/// app holds focus ...". Only what Pincer wrote before the first quote is
/// trusted: that text must say the window did not become focused and end
/// with `window_id N`. Titles are quoted and come later, so a title holding
/// "window_id 99" or the focus phrase cannot choose the window, and text
/// that quotes a title before naming a window (the ambiguous-window
/// refusal's candidate list among them) names no holder.
fn focus_holder(message: &str) -> Option<u64> {
    let quote = message.find('"')?;
    let before_title = message[..quote].strip_suffix(' ')?;
    let (lead, digits) = before_title.rsplit_once("window_id ")?;
    if !lead.contains("did not become focused")
        || digits.is_empty()
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let holder = digits.parse().ok()?;
    message[quote..]
        .contains("of the same app holds focus")
        .then_some(holder)
}

/// Whether `phrase` is in `text` before any double quote of the text's own
/// (the phrase may hold quotes). Untrusted titles, labels and names in tool
/// text are quoted, so text before the first quote is the tool's own words;
/// a phrase inside a quoted title is not.
///
/// Assumption: producers that write this phrase without structured fields
/// (macOS AX refusals, checked in platform-macos 2026-11-13) put no
/// unquoted app or page text before it.
fn said_before_any_quote(text: &str, phrase: &str) -> bool {
    text.find(phrase)
        .is_some_and(|at| !text[..at].contains('"'))
}

/// Most text characters a failed batch returns. MCP clients cut long error
/// results to their first line or so (Claude Code keeps ~100 characters of
/// an error over ~4 000), which hid why a step failed behind the read that
/// followed it. The step report goes first and whole; the read is trimmed.
const ERROR_TEXT_BUDGET: usize = 3_500;

/// Keep the text of a failed batch within `budget` characters: the first
/// part (the step report) up to the budget, then later text parts trimmed
/// to what is left, with a note. Images are kept.
fn fit_error_text(content: &mut Vec<Content>, budget: usize) {
    let mut left = budget;
    let mut trimmed = false;
    for part in content.iter_mut() {
        let Content::Text { text, .. } = part else {
            continue;
        };
        let length = text.chars().count();
        if length <= left {
            left -= length;
            continue;
        }
        let keep: String = text.chars().take(left).collect();
        *text = keep;
        left = 0;
        trimmed = true;
    }
    content.retain(|part| !matches!(part, Content::Text { text, .. } if text.is_empty()));
    if trimmed {
        content.push(Content::text(
            "[the rest of this read was cut so the step report stays readable; call \
             get_window_state for the full window]",
        ));
    }
}

/// A refusal's `code`, at the top level or under `refusal`.
fn refusal_code(result: &ToolResult) -> Option<&str> {
    result.structured_content.as_ref().and_then(|value| {
        value
            .get("code")
            .or_else(|| value.pointer("/refusal/code"))
            .and_then(Value::as_str)
    })
}

/// Whether a refusal names foreground delivery as the route that works:
/// the target ignores background input (Electron, LibreOffice VCL, ...).
/// Decided by the structured `escalation.recommended` or the refusal code;
/// text from a producer without them counts only when the retry sentence
/// comes before any quoted title or label, so a window title cannot ask
/// for the foreground retry.
fn wants_foreground(result: &ToolResult) -> bool {
    let structured = result.structured_content.as_ref();
    let recommended = structured
        .and_then(|value| {
            value
                .pointer("/escalation/recommended")
                .or_else(|| value.pointer("/refusal/escalation/recommended"))
        })
        .and_then(Value::as_str);
    if recommended == Some("foreground") || refusal_code(result) == Some("background_unavailable")
    {
        return true;
    }
    let text = result
        .content
        .iter()
        .find_map(|content| match content {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or("");
    [
        "Retry this action with delivery_mode:\"foreground\"",
        "Retry with delivery_mode:\"foreground\"",
    ]
    .iter()
    .any(|phrase| said_before_any_quote(text, phrase))
}

/// Whether an action failed because its element target died: the element
/// was re-rendered or its snapshot was replaced. Decided by the refusal
/// code; text from a producer without one counts only before any quoted
/// title or label, as in [`wants_foreground`].
fn stale_element(result: &ToolResult) -> bool {
    if matches!(
        refusal_code(result),
        Some("element_outside_target_window" | "stale_element_token")
    ) {
        return true;
    }
    let message = bounded_message(result);
    [
        "element_outside_target_window",
        "element_token is stale",
        "-25202",
    ]
    .iter()
    .any(|needle| said_before_any_quote(&message, needle))
}

/// Act again on a target whose element token went stale: find the element
/// with the same role and label (exact, and unique) in the same window, and
/// return the arguments with its fresh token plus a note saying so.
async fn refind_stale_target(
    locator: &Locator<'_>,
    args: &Value,
    result: &ToolResult,
) -> Option<(Value, String)> {
    if !stale_element(result) {
        return None;
    }
    let token = args.get("element_token").and_then(Value::as_str)?;
    let (role, label, pid, window_id) = token_role_and_label(token)?;
    let window = WindowSpec {
        pid: Some(args.get("pid").and_then(Value::as_i64).unwrap_or(pid)),
        window_id: Some(
            args.get("window_id")
                .and_then(Value::as_u64)
                .unwrap_or(window_id),
        ),
        ..Default::default()
    };
    let (retry, found) = refind_in_window(locator, args, &window, &role, &label).await?;
    Some((
        retry,
        format!(
            "element {token} went stale (the window changed); acted on the same {} {}, found \
             again as {found}",
            untrusted_text::inline(&role),
            quote_untrusted(&label, locate::LABEL_SHOWN_CHARS)
        ),
    ))
}

/// Role, label, pid and window of the element `token` named. The role and
/// label a run_steps or run_script lookup read returned come first, as that
/// read gave them; else they are read back from the token's row in the
/// caller's own read. `None` when neither is remembered or the row has no
/// label it can be sure of.
fn token_role_and_label(token: &str) -> Option<(String, String, i64, u64)> {
    if let Some(element) = locate::resolved_token_element(token) {
        let role = element.get("role").and_then(Value::as_str);
        let label = element.get("label").and_then(Value::as_str);
        let pid = element.get("pid").and_then(Value::as_i64);
        let window_id = element.get("window_id").and_then(Value::as_u64);
        if let (Some(role), Some(label), Some(pid), Some(window_id)) = (role, label, pid, window_id)
        {
            return Some((role.to_owned(), label.to_owned(), pid, window_id));
        }
    }
    let (snapshot_id, row) = token.split_once(':')?;
    let stored = crate::window_state_view::snapshot_row(snapshot_id, row.parse().ok()?)?;
    let (role, label) = row_role_and_label(&stored.line)?;
    Some((role, label, stored.pid, stored.window_id))
}

/// The single element with `role` and exactly `label` in `window`: `args`
/// with its fresh token, and how it was found.
async fn refind_in_window(
    locator: &Locator<'_>,
    args: &Value,
    window: &WindowSpec,
    role: &str,
    label: &str,
) -> Option<(Value, String)> {
    let element = ElementSpec {
        role: Some(role.to_owned()),
        name: Some(label.to_owned()),
        ..Default::default()
    };
    let found = locator.find(window, &element, REFIND_TIMEOUT).await.ok()?;
    let same_label = found
        .element
        .get("label")
        .and_then(Value::as_str)
        .is_some_and(|found| found.trim().to_lowercase() == label.trim().to_lowercase());
    if !same_label {
        return None;
    }
    let fresh = found.token()?.to_owned();
    let mut retry = args.clone();
    let object = retry.as_object_mut()?;
    object.insert("element_token".into(), json!(fresh));
    object.remove("element_index");
    Some((retry, found.describe()))
}

/// For replay_trajectory: the element a recorded turn acted on, found again
/// by the role and label its recording kept (`element` in action.json), in
/// the window its arguments name, else the window the recording names. The
/// arguments with the element's fresh token, and a note saying so. `None`
/// when no single element in that window has that role and label.
pub(crate) async fn refind_recorded_element(
    registry: &ToolRegistry,
    args: &Value,
    element: &Value,
) -> Option<(Value, String)> {
    let role = element.get("role").and_then(Value::as_str)?;
    let label = element.get("label").and_then(Value::as_str)?;
    let window = WindowSpec {
        pid: args
            .get("pid")
            .and_then(Value::as_i64)
            .or_else(|| element.get("pid").and_then(Value::as_i64)),
        window_id: args
            .get("window_id")
            .and_then(Value::as_u64)
            .or_else(|| element.get("window_id").and_then(Value::as_u64)),
        ..Default::default()
    };
    window.pid?;
    let session = args.get("session").and_then(Value::as_str).map(str::to_owned);
    let locator = Locator::new(registry, session, Instant::now() + REFIND_TIMEOUT * 2);
    let (fresh, found) = refind_in_window(&locator, args, &window, role, label).await?;
    Some((
        fresh,
        format!(
            "found the recorded {} {} again as {found}",
            untrusted_text::inline(role),
            quote_untrusted(label, locate::LABEL_SHOWN_CHARS)
        ),
    ))
}

/// A click on a menu-bar item addressed by token is refused as outside the
/// window: menu-bar menus are the app's, not the window's. Send it as
/// invoke_menu with the path read off the item's ancestors instead.
fn menu_bar_route(args: &Value, result: &ToolResult) -> Option<(Value, String)> {
    if !stale_element(result) {
        return None;
    }
    let token = args.get("element_token").and_then(Value::as_str)?;
    let (snapshot_id, row) = token.split_once(':')?;
    let row: u64 = row.parse().ok()?;
    let path = crate::window_state_view::snapshot_menu_path(snapshot_id, row)?;
    let stored = crate::window_state_view::snapshot_row(snapshot_id, row)?;
    let pid = args
        .get("pid")
        .and_then(Value::as_i64)
        .unwrap_or(stored.pid);
    let window_id = args
        .get("window_id")
        .and_then(Value::as_u64)
        .unwrap_or(stored.window_id);
    let mut menu_args = json!({ "pid": pid, "window_id": window_id, "path": path });
    if let Some(session) = args.get("session") {
        menu_args["session"] = session.clone();
    }
    // Menu labels come from the app: escaped, so one cannot end the line.
    let shown: Vec<String> = path
        .iter()
        .map(|label| untrusted_text::inline_clipped(label, locate::LABEL_SHOWN_CHARS).into_owned())
        .collect();
    let note = format!(
        "{token} is a menu-bar item, so it ran as invoke_menu {}",
        shown.join(" > ")
    );
    Some((menu_args, note))
}

/// Role and label of one tree row: `[14] AXButton "Save"`,
/// `[17] AXButton (Delete draft)`, or an AT-SPI role of several words,
/// `[9] push button "Save"`. None for a row without a label, such as a
/// value row `[12] AXStaticText = "Total"`.
///
/// A quoted label is read the way [`untrusted_text::inline`] wrote it:
/// `\"` and `\\` (and `\n`, `\r`, `\t`, `\u{hex}`) stand for the
/// characters they escape, so a quote inside a name does not end the
/// label. When a raw quote ends it early instead (a row from a producer
/// that does not escape names), the text after it is not how a row goes
/// on, and the label's real end is unknown: `None`, so a stale-token retry
/// never acts on an element named after a cut label.
pub(crate) fn row_role_and_label(line: &str) -> Option<(String, String)> {
    let rest = line.trim().strip_prefix("- ")?.trim_start();
    let rest = rest.strip_prefix('[')?;
    let (_, rest) = rest.split_once(']')?;
    let rest = rest.trim_start();
    let role_end = rest.find(['"', '('])?;
    let role = rest[..role_end].trim().to_owned();
    if role.is_empty() || role.contains('=') {
        return None;
    }
    let rest = &rest[role_end..];
    let label = if let Some(quoted) = rest.strip_prefix('"') {
        let (label, after) = unescape_quoted(quoted)?;
        // What follows a row's name: nothing, its value (` = "..."`,
        // ` value="..."`), its description (` (...)`) or its attributes
        // (` [...]`), on every platform's rows.
        let row_goes_on = after.is_empty()
            || [" =", " value=", " (", " ["]
                .iter()
                .any(|next| after.starts_with(next));
        if !row_goes_on {
            return None;
        }
        label
    } else {
        let inner = rest.strip_prefix('(')?;
        let mut depth = 1usize;
        let mut end = None;
        for (at, c) in inner.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(at);
                        break;
                    }
                }
                _ => {}
            }
        }
        inner[..end?].to_owned()
    };
    // A label the tree cut short (` ... (N chars)`, as untrusted_text::clip
    // writes it) is not the element's name: finding "the same" element by
    // it would match on a prefix.
    (!label.trim().is_empty() && !clipped(&label)).then_some((role, label))
}

/// Whether `text` ends with the ` ... (N chars)` mark of
/// [`untrusted_text::clip`].
fn clipped(text: &str) -> bool {
    text.strip_suffix(" chars)")
        .and_then(|rest| rest.rsplit_once(" ... ("))
        .is_some_and(|(_, count)| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()))
}

/// A quoted row field from just after its opening quote: the text up to the
/// closing quote with the escapes of [`untrusted_text::inline`] undone, and
/// what follows the closing quote. A backslash before any other character
/// is kept as it is. `None` without a closing quote.
fn unescape_quoted(text: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((out, &text[at + 1..])),
            '\\' => match chars.next()?.1 {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let rest = chars.as_str();
                    let decoded = rest
                        .strip_prefix('{')
                        .and_then(|hex| hex.split_once('}'))
                        .and_then(|(hex, _)| {
                            Some((hex.len(), char::from_u32(u32::from_str_radix(hex, 16).ok()?)?))
                        });
                    match decoded {
                        Some((hex_len, decoded)) => {
                            out.push(decoded);
                            // Skip `{`, the hex digits and `}`.
                            for _ in 0..hex_len + 2 {
                                chars.next();
                            }
                        }
                        None => out.push_str("\\u"),
                    }
                }
                other => {
                    out.push('\\');
                    out.push(other);
                }
            },
            _ => out.push(c),
        }
    }
    None
}

fn parse_step(
    registry: &ToolRegistry,
    index: usize,
    raw: &Value,
    session: Option<&str>,
    inherits_window: bool,
) -> Result<Step, PlanError> {
    let object = raw.as_object().ok_or_else(|| {
        PlanError::step(index, "must be an object: {tool, args} or {<tool>: args}")
    })?;
    // The action: `{tool, args}`, or the shorthand `{<tool>: args}`.
    // An extra field that is empty (`"args2": {}`, `null`) says nothing; a
    // step is only refused for fields that carry something.
    let shorthand: Vec<&String> = object
        .iter()
        .filter(|(key, _)| !STEP_KEYS.contains(&key.as_str()))
        .filter(|(_, value)| match value {
            Value::Null => false,
            Value::Object(fields) => !fields.is_empty() || object.get("tool").is_none(),
            _ => true,
        })
        .map(|(key, _)| key)
        .collect();
    let (name, raw_args) = match (object.get("tool"), shorthand.as_slice()) {
        (Some(_), [extra, ..]) => {
            return Err(PlanError::step(
                index,
                format!("unknown field `{extra}`; a step has `tool` and `args`, or one `{{<tool>: args}}` key, plus optional wait_for/expect/timeout_ms"),
            ))
        }
        (Some(tool), []) => (
            Some(
                tool.as_str()
                    .ok_or_else(|| PlanError::step(index, "`tool` must be a string"))?,
            ),
            object.get("args"),
        ),
        (None, [key]) => {
            if object.contains_key("args") {
                return Err(PlanError::step(
                    index,
                    format!("`{key}` already carries the arguments; drop `args`"),
                ));
            }
            (Some(key.as_str()), object.get(key.as_str()))
        }
        (None, []) => {
            if object.contains_key("args") {
                return Err(PlanError::step(index, "`args` without `tool`"));
            }
            (None, None)
        }
        (None, keys) => {
            return Err(PlanError::step(
                index,
                format!(
                    "one action per step, got {}",
                    keys.iter()
                        .map(|key| format!("`{key}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ))
        }
    };

    let find_timeout = match object.get("timeout_ms") {
        None | Some(Value::Null) => locate::DEFAULT_FIND_TIMEOUT_MS,
        Some(value) => value
            .as_u64()
            .filter(|ms| *ms <= locate::MAX_CHECK_TIMEOUT_MS)
            .ok_or_else(|| {
                PlanError::step(
                    index,
                    format!(
                        "`timeout_ms` must be an integer 0 to {}",
                        locate::MAX_CHECK_TIMEOUT_MS
                    ),
                )
            })?,
    };
    let wait_for = match object.get("wait_for") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            Check::parse(raw, locate::DEFAULT_WAIT_TIMEOUT_MS)
                .map_err(|message| PlanError::step(index, format!("wait_for: {message}")))?,
        ),
    };
    let expect = match object.get("expect") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) if items.is_empty() || items.len() > MAX_EXPECTS => {
            return Err(PlanError::step(
                index,
                format!("`expect` must hold 1 to {MAX_EXPECTS} checks"),
            ))
        }
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(nth, raw)| {
                Check::parse(raw, locate::DEFAULT_EXPECT_TIMEOUT_MS).map_err(|message| {
                    PlanError::step(index, format!("expect {}: {message}", nth + 1))
                })
            })
            .collect::<Result<_, _>>()?,
        Some(raw) => vec![Check::parse(raw, locate::DEFAULT_EXPECT_TIMEOUT_MS)
            .map_err(|message| PlanError::step(index, format!("expect: {message}")))?],
    };

    let action = match name {
        None => {
            if wait_for.is_none() && expect.is_empty() {
                return Err(PlanError::step(
                    index,
                    "empty step: give an action ({tool, args} or {<tool>: args}) or a wait_for/expect check",
                ));
            }
            None
        }
        Some(name) => Some(parse_action(
            registry,
            index,
            name,
            raw_args,
            find_timeout,
            session,
            inherits_window,
        )?),
    };
    Ok(Step {
        action,
        wait_for,
        expect,
        skipped_read: None,
    })
}

fn parse_action(
    registry: &ToolRegistry,
    index: usize,
    name: &str,
    raw_args: Option<&Value>,
    find_timeout: u64,
    session: Option<&str>,
    inherits_window: bool,
) -> Result<Action, PlanError> {
    let mut args = match raw_args {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => return Err(PlanError::step(index, "`args` must be an object")),
    };
    // "press" with a target and no key is an AX press of that element.
    let pressed_element = name == "press"
        && args.get("key").is_none()
        && [
            "element_token",
            "element_index",
            "role",
            "name",
            "label",
            "x",
        ]
        .iter()
        .any(|key| args.get(*key).is_some());
    let name = if pressed_element {
        "click"
    } else {
        TOOL_ALIASES
            .iter()
            .find(|(alias, _)| *alias == name)
            .map_or(name, |(_, tool)| *tool)
    };
    let name = rewrite_step(name, &mut args);
    let tool = BATCHABLE_TOOLS
        .iter()
        .copied()
        .find(|candidate| *candidate == name)
        .ok_or_else(|| {
            let message = if OBSERVATION_TOOLS.contains(&name) {
                format!(
                    "`{name}` reads state and a batch only acts. Put get_window_state arguments \
                     in `observe` (one read after the last step; a get_window_state as the \
                     last step is taken as `observe`), or use a wait_for/expect check, or split \
                     the batch where you need to look. Batchable tools: {}",
                    BATCHABLE_TOOLS.join(", ")
                )
            } else {
                format!(
                    "`{name}` cannot run in a batch; allowed tools: {}",
                    BATCHABLE_TOOLS.join(", ")
                )
            };
            PlanError::step(index, message)
        })?;
    if let Some(schema) = registry.get_def(tool).map(|def| def.input_schema.clone()) {
        crate::tool::coerce_string_scalars(&schema, &mut args);
    }
    prepare_args(&mut args, session).map_err(|message| PlanError::step(index, message))?;
    let (mut window, element) = locate::take_selector(args.as_object_mut().expect("object"))
        .map_err(|message| PlanError::step(index, format!("{tool}: {message}")))?;
    crate::tool::normalize_argument_aliases(tool, &mut args)
        .map_err(|message| PlanError::step(index, format!("{tool}: {message}")))?;
    // A step whose only target is an element token names the window that
    // token was read from, as it does for the standalone tool: its checks
    // look there, later steps inherit it, and `observe` reads it.
    let mut unknown_token = None;
    if window.is_empty() && element.is_empty() {
        if let Some(token) = args.get("element_token").and_then(Value::as_str) {
            match token_window(registry, token) {
                Some((pid, window_id)) => {
                    window.pid = Some(pid);
                    window.window_id = Some(window_id);
                }
                None => unknown_token = Some(token.to_owned()),
            }
        }
    }
    if !element.is_empty() {
        if tool == "drag" {
            return Err(PlanError::step(
                index,
                "drag takes coordinates; it cannot target an element by name",
            ));
        }
        if let Some(conflict) = ["element_token", "element_index", "x", "y"]
            .iter()
            .find(|key| args.get(**key).is_some())
        {
            return Err(PlanError::step(
                index,
                format!("{tool}: target by role/name OR by `{conflict}`, not both"),
            ));
        }
    }
    let desktop = window.is_empty()
        && element.is_empty()
        && args.get("element_token").is_none()
        && desktop_scoped(&args);
    // Check the arguments now, with stand-ins for what the lookup fills.
    let mut probe = args.clone();
    if let Some(object) = probe.as_object_mut() {
        let needs_window = !element.is_empty() || window.app.is_some() || window.title.is_some();
        // A step that names no window takes the one an earlier step (or the
        // batch) named; the run fills it in.
        let inherits =
            inherits_window && window.is_empty() && !desktop && accepts(registry, tool, "pid");
        if needs_window || inherits {
            object.entry("pid").or_insert(json!(1));
            if accepts(registry, tool, "window_id") {
                object.entry("window_id").or_insert(json!(1));
            }
        }
        if !element.is_empty() {
            object.insert("element_token".into(), json!("s00000001:1"));
        }
    }
    validate_against_schema(registry, tool, &probe)
        .map_err(|message| PlanError::step(index, format!("{tool}: {message}")))?;
    Ok(Action {
        tool,
        args,
        window,
        element,
        find_timeout: Duration::from_millis(find_timeout),
        unknown_token,
        desktop,
    })
}

/// Whether the arguments ask for the desktop (`scope:"desktop"` or a typed
/// desktop `target`) and name no pid or window_id. With a pid, desktop scope
/// means desktop-frame coordinates against that window instead.
fn desktop_scoped(args: &Value) -> bool {
    let desktop = args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.pointer("/target/kind").and_then(Value::as_str) == Some("desktop");
    desktop
        && args.get("pid").is_none_or(Value::is_null)
        && args.get("window_id").is_none_or(Value::is_null)
}

/// The app a window spec belongs to, without pinning one of its windows:
/// an exact pid and window_id becomes the pid, whose windows a lookup
/// searches frontmost first. A spec by app or title is left as it is.
fn app_wide(spec: &WindowSpec) -> WindowSpec {
    match spec {
        WindowSpec {
            pid: Some(pid),
            app: None,
            title: None,
            ..
        } => WindowSpec {
            pid: Some(*pid),
            ..Default::default()
        },
        other => other.clone(),
    }
}

/// The pid and window an element token names: the platform's current
/// snapshot first, then this process's record of the read it came from.
/// That record outlives a replaced snapshot, so a token gone stale still
/// names its window, and the step can find the element again by its label.
fn token_window(registry: &ToolRegistry, token: &str) -> Option<(i64, u64)> {
    registry.element_token_window(token).or_else(|| {
        let (snapshot_id, _) = token.split_once(':')?;
        crate::window_state_view::snapshot_window(snapshot_id)
    })
}

fn unknown_token_message(token: &str) -> String {
    format!(
        "element_token `{token}` is stale or unknown, so it names no window: read the window \
         again with get_window_state and use its tokens (or add pid and window_id)"
    )
}

fn parse_observe(
    registry: &ToolRegistry,
    value: &Value,
    has_window: bool,
    unknown_token: Option<&(usize, String)>,
    session: Option<&str>,
) -> Result<Value, PlanError> {
    let mut args = match value {
        Value::Bool(true) => Value::Object(Map::new()),
        Value::Object(object) => Value::Object(object.clone()),
        _ => {
            return Err(PlanError::batch(
                "`observe` must be true or an object of get_window_state arguments",
            ))
        }
    };
    if let Some(def) = registry.get_def(OBSERVE_TOOL) {
        crate::tool::coerce_string_scalars(&def.input_schema, &mut args);
    }
    prepare_args(&mut args, session)
        .map_err(|message| PlanError::batch(format!("observe: {message}")))?;
    let object = args.as_object_mut().expect("object");
    // The window comes from the last window the batch used, so the common
    // "act, then look at the same window" case needs no repetition.
    let explicit = object.contains_key("pid") && object.contains_key("window_id");
    if !explicit && !has_window {
        return Err(match unknown_token {
            Some((index, token)) => PlanError::step(
                *index,
                format!(
                    "{} (and `observe` has no other window to read)",
                    unknown_token_message(token)
                ),
            ),
            None => PlanError::batch(
                "observe: `pid` and `window_id` are required (no step names a window to inherit from)",
            ),
        });
    }
    object
        .entry("include_screenshot")
        .or_insert(Value::Bool(false));
    object
        .entry("max_elements")
        .or_insert_with(|| json!(DEFAULT_OBSERVE_MAX_ELEMENTS));
    // Diff against the window's latest read with the same view, by any
    // caller, unless the caller asked for a full read (`since:null` or
    // `full_output:true`).
    let full_output = object.get("full_output").and_then(Value::as_bool) == Some(true);
    match object.get("since") {
        Some(Value::Null) => {
            object.remove("since");
        }
        None if !full_output => {
            object.insert(
                "since".to_owned(),
                json!(crate::window_state_view::SINCE_LATEST),
            );
        }
        _ => {}
    }
    let mut probe = args.clone();
    if let Some(object) = probe.as_object_mut() {
        object.entry("pid").or_insert(json!(1));
        object.entry("window_id").or_insert(json!(1));
    }
    validate_against_schema(registry, OBSERVE_TOOL, &probe)
        .map_err(|message| PlanError::batch(format!("observe: {message}")))?;
    Ok(args)
}

/// Rewrite step shapes models send into the batchable tool they mean:
/// `triple_click` is a click with count 3, a key name used as the tool
/// (`{"tool": "down"}`) is a press_key of it, a one-key hotkey is a
/// press_key, and a press_key of a printable symbol ("asterisk", "*") types
/// it, since most symbols need shift and are text rather than keys.
fn rewrite_step<'a>(name: &'a str, args: &mut Value) -> &'a str {
    let Some(object) = args.as_object_mut() else {
        return name;
    };
    let lower = name.to_ascii_lowercase();
    if lower == "triple_click" {
        object.entry("count").or_insert(json!(3));
        return "click";
    }
    if let Some(key) = KEY_TOOL_NAMES.iter().find(|key| **key == lower) {
        object.entry("key").or_insert(json!(key));
        return "press_key";
    }
    let mut name = name;
    if name == "hotkey" {
        let single = match object.get("keys") {
            Some(Value::Array(keys)) if keys.len() == 1 => keys[0].as_str().map(str::to_owned),
            Some(Value::String(key)) if !key.contains('+') => Some(key.clone()),
            _ => None,
        };
        if let Some(key) = single {
            object.remove("keys");
            object.insert("key".into(), json!(key));
            name = "press_key";
        }
    }
    if name == "press_key" {
        let no_modifiers = object
            .get("modifiers")
            .and_then(Value::as_array)
            .is_none_or(|modifiers| modifiers.is_empty());
        let text = object.get("key").and_then(Value::as_str).and_then(|key| {
            let key = key.trim();
            let folded = key.to_ascii_lowercase().replace(['_', '-', ' '], "");
            SYMBOL_KEY_NAMES
                .iter()
                .find(|(symbol, _)| *symbol == folded)
                .map(|(_, text)| (*text).to_owned())
                .or_else(|| {
                    let mut chars = key.chars();
                    match (chars.next(), chars.next()) {
                        (Some(c), None) if SHIFTED_SYMBOLS.contains(c) => Some(c.to_string()),
                        _ => None,
                    }
                })
        });
        if let (true, Some(text)) = (no_modifiers, text) {
            object.remove("key");
            object.remove("modifiers");
            object.insert("text".into(), json!(text));
            return "type_text";
        }
    }
    name
}

/// Reject runtime-private fields and pin the step to the batch's session.
fn prepare_args(args: &mut Value, session: Option<&str>) -> Result<(), String> {
    let object = args.as_object_mut().expect("object");
    if let Some(key) = object.keys().find(|key| key.starts_with('_')) {
        return Err(format!("`{key}` is reserved and cannot be set"));
    }
    let own = object
        .get("session")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match (own, session) {
        (Some(own), Some(batch)) if own != batch => Err(format!(
            "session `{own}` differs from the batch's session `{batch}`; a batch runs in one session"
        )),
        (Some(own), None) if own != "default" => Err(format!(
            "session `{own}` differs from the batch's session; set `session` on run_steps itself"
        )),
        (_, Some(batch)) => {
            object.insert("session".to_owned(), Value::String(batch.to_owned()));
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_against_schema(
    registry: &ToolRegistry,
    tool: &str,
    args: &Value,
) -> Result<(), String> {
    let def = registry
        .get_def(tool)
        .ok_or_else(|| format!("tool `{tool}` is not available on this platform"))?;
    let schema = crate::tool::advertised_runtime_input_schema(&def.name, &def.input_schema);
    let validator = jsonschema::validator_for(&schema)
        .map_err(|error| format!("input schema is unusable: {error}"))?;
    validator.validate(args).map_err(|error| {
        let path = error.instance_path().to_string();
        if path.is_empty() {
            format!("invalid arguments: {error}")
        } else {
            format!("invalid arguments at {path}: {error}")
        }
    })
}

fn bounded_message(result: &ToolResult) -> String {
    let text = result
        .content
        .iter()
        .find_map(|content| match content {
            Content::Text { text, .. } => Some(text.trim()),
            _ => None,
        })
        .unwrap_or("");
    let first_line = text.lines().next().unwrap_or("");
    clip_message(first_line, MESSAGE_LIMIT)
}

/// `text` cut to `limit` characters at the last sentence end in its second
/// half, else at the last space, so a refusal never stops mid-word ("and
/// deli..." in round 3 of the first-call test).
fn clip_message(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let head: String = text.chars().take(limit).collect();
    let cut = head
        .rfind(". ")
        .map(|at| at + 1)
        .filter(|&at| at >= head.len() / 2)
        .or_else(|| head.rfind(' '))
        .unwrap_or(head.len());
    format!("{} ...", head[..cut].trim_end())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod flow_tests;

#[cfg(test)]
mod clip_message_tests {
    use super::clip_message;

    #[test]
    fn a_long_message_is_cut_at_a_sentence_or_word_never_mid_word() {
        let sentence = format!("{}. And delivery goes on here", "a".repeat(30));
        assert_eq!(clip_message(&sentence, 40), format!("{}. ...", "a".repeat(30)));
        let words = "one two three four five six seven";
        assert_eq!(clip_message(words, 12), "one two ...");
        assert_eq!(clip_message("short", 40), "short");
    }
}
