//! UI Automation (UIA) tree walking for Windows.
//!
//! Produces the same Markdown format as the macOS AX tree:
//!   `INDENT- [N] ControlType "Name" [value="..." id=... actions=[...]]`
//!   `INDENT- ControlType = "Value"` (non-indexed read-only elements)
//!
//! Uses IUIAutomation COM interface (available Windows 7+).
//! Uses IUIAutomationCacheRequest to batch-fetch all properties in one RPC
//! (avoids per-property cross-process calls that make Chrome's 5000-node tree
//!  take >4s when reading each property individually).

use pincer_core::walk_budget::WalkBudget;
use windows::core::{Interface, BSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, ToggleState_Off, ToggleState_On,
    TreeScope, TreeScope_Children, TreeScope_Element, TreeScope_Subtree,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    UIA_ExpandCollapsePatternId, UIA_HelpTextPropertyId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId, UIA_NamePropertyId,
    UIA_ProcessIdPropertyId, UIA_RangeValuePatternId, UIA_ScrollPatternId,
    UIA_SelectionItemIsSelectedPropertyId, UIA_SelectionItemPatternId, UIA_TextPatternId,
    UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId, UIA_ValuePatternId,
    UIA_ValueValuePropertyId,
};

pub mod fg_bypass;
pub mod scroll;
pub mod snapshot;
pub mod windows_enum;
pub use snapshot::Snapshots;
pub use windows_enum::enumerate_top_level_windows;

/// Default cap; callers can override via [`walk_tree_bounded`].
pub const DEFAULT_MAX_DEPTH: usize = 25;
/// Default cap; callers can override via [`walk_tree_bounded`].
pub const DEFAULT_MAX_TOTAL_ELEMENTS: usize = 5000;

// Historical aliases — referenced by the thin `walk_cached` shim that
// keeps the pre-#22865 call signature compiling. `walk_tree_bounded`
// reads from the caller-supplied caps instead.
#[allow(dead_code)]
const MAX_DEPTH: usize = DEFAULT_MAX_DEPTH;
#[allow(dead_code)]
const MAX_TOTAL_ELEMENTS: usize = DEFAULT_MAX_TOTAL_ELEMENTS;

/// A single node in the accessibility tree.
///
/// Same shape for the UIA primary path AND the MSAA fallback (used for
/// SAL/VCL window classes — see `msaa.rs`). MSAA-only fields use the
/// `_ptr is IAccessible` / `msaa_role = Some(...)` discriminator.
#[derive(Clone)]
pub struct UiaNode {
    pub element_index: Option<usize>,
    pub control_type: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub automation_id: Option<String>,
    pub help_text: Option<String>,
    pub actions: Vec<String>,
    /// Enabled state reported by UIA. `None` is reserved for fallback
    /// backends that cannot establish it.
    pub enabled: Option<bool>,
    /// Toggle/selection state when the element exposes one of those patterns.
    pub selected: Option<bool>,
    /// Raw COM pointer (IUIAutomationElement for UIA path, IAccessible for
    /// MSAA path) as usize. Retained — `Snapshots` Drop releases it via
    /// the `kind`-appropriate vtable.
    pub element_ptr: usize,
    /// Screen-coordinate center, captured at walk time to avoid later COM calls.
    pub center_x: i32,
    pub center_y: i32,
    /// Full screen-coord rect (left, top, right, bottom). Available for
    /// elements that report a meaningful bounding box. Used by the click
    /// tool when `action:"expand"` needs the right-edge offset.
    pub rect: Option<(i32, i32, i32, i32)>,
    /// MSAA role code (e.g. 0x38 = `ROLE_SYSTEM_BUTTONDROPDOWN`). `Some`
    /// iff this node came from the MSAA walker — the click tool checks
    /// this to route `action:"expand"` to a right-edge SendInput click
    /// instead of an unsupported UIA pattern lookup.
    pub msaa_role: Option<i32>,
    /// Depth in the rendered markdown tree (matches the `lines` indent
    /// level). Defaults to 0 when the node came from a builder that
    /// doesn't track depth.
    pub depth: usize,
    /// `element_index` of the nearest actionable ancestor, if any.
    /// Mirrors the markdown's parent-of-this-row.
    pub parent_element_index: Option<usize>,
    /// Position in the same walk's `nodes` of the nearest ancestor that was
    /// emitted too, indexed or not; `None` at a walk's root. invoke_menu reads
    /// it to find the unindexed popup `Menu` a classic Win32 menu entry sits in.
    pub parent_node: Option<usize>,
    /// True when this node is below a UIA Document control. Browser-owned
    /// consent chrome must never match renderer-controlled descendants.
    pub in_web_content: bool,
}

pub struct UiaTreeResult {
    pub tree_markdown: String,
    pub nodes: Vec<UiaNode>,
}

/// The ancestors a walker hands down to a node's children: the nearest
/// indexed one ([`UiaNode::parent_element_index`]) and the nearest emitted
/// one ([`UiaNode::parent_node`]).
#[derive(Clone, Copy, Default)]
pub(crate) struct WalkParents {
    pub element_index: Option<usize>,
    pub node: Option<usize>,
}

/// Walk the UIA tree for the window with the given HWND.
pub fn walk_tree(hwnd: u64, query: Option<&str>) -> UiaTreeResult {
    walk_tree_bounded(hwnd, query, DEFAULT_MAX_TOTAL_ELEMENTS, DEFAULT_MAX_DEPTH)
}

fn is_menu_control(control_type: &str) -> bool {
    matches!(control_type, "Menu" | "MenuBar" | "MenuItem")
}

/// Whether UI Automation calls the window `hwnd` itself a menu or a menu bar.
pub(crate) fn is_menu_window(hwnd: u64) -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: windows::core::Result<IUIAutomation> =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER);
        automation
            .and_then(|it| it.ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _)))
            .and_then(|element| element.CurrentControlType())
            .is_ok_and(|kind| is_menu_control(&control_type_name(kind.0)))
    }
}

/// A Windows menu label as a path segment compares with it: the text before
/// any tab, as [`pincer_core::menu_label::menu_label_key`] reads it. UIA's
/// Win32 proxy names a classic menu entry with its shortcut after a tab
/// (`"Undo\tCtrl+Z"` in Notepad's Edit menu, Windows 10 21H2 VM, 2026-12-11),
/// which a caller does not type.
fn menu_key(label: &str) -> String {
    pincer_core::menu_label::menu_label_key(label.split('\t').next().unwrap_or_default())
}

/// Whether `node_index` can be an open classic Win32 popup menu: a `Menu`
/// with no menu above it.
///
/// A classic Win32 menu (Notepad's, a WinForms `MainMenu`'s) opens each
/// level in a `#32768` popup window of its own. UI Automation's Win32 proxy
/// lists that popup as an unindexed `Menu` under the owner window, next to
/// the menu bar rather than under the entry that opened it, and names it
/// after that entry; a cascade opens one such `Menu` per level, all children
/// of the window (`Window > Menu "Options"`, `Window > Menu "Tools"`, `Window
/// > MenuBar "Application" > MenuItem "Tools"`; Notepad and a WinForms
/// `MainMenu` in the Windows 10 21H2 VM, 2026-12-11).
fn is_popup_menu(nodes: &[UiaNode], node_index: usize) -> bool {
    nodes[node_index].control_type == "Menu" && outermost_menu_ancestor(nodes, node_index).is_none()
}

/// The outermost menu control above `node_index`, by [`UiaNode::parent_node`].
fn outermost_menu_ancestor(nodes: &[UiaNode], node_index: usize) -> Option<usize> {
    let mut outermost = None;
    let mut current = node_index;
    // A walk only points a node at an earlier one; the bound keeps a
    // hand-built list from looping.
    while let Some(parent) = nodes[current]
        .parent_node
        .filter(|&parent| parent < current)
    {
        if is_menu_control(&nodes[parent].control_type) {
            outermost = Some(parent);
        }
        current = parent;
    }
    outermost
}

/// The possible popup menus ([`is_popup_menu`]) whose label is `segment`.
fn popup_menus_labelled(nodes: &[UiaNode], segment: &str) -> Vec<usize> {
    let key = menu_key(segment);
    (0..nodes.len())
        .filter(|&node_index| {
            is_popup_menu(nodes, node_index)
                && nodes[node_index].name.as_deref().map(menu_key).as_ref() == Some(&key)
        })
        .collect()
}

/// The labels of the menu nodes from `node_index` up to the root, root
/// first, as [`menu_key`] reads them, with unlabelled menus skipped and
/// repeats next to each other collapsed.
///
/// `popup` is the popup menu that the entry at the end of `opened` (label
/// keys) opened, when it opened one: an entry inside it takes `opened` as the
/// start of its lineage, since the popup sits outside the entry in the tree.
fn menu_lineage(
    nodes: &[UiaNode],
    by_element_index: &std::collections::HashMap<usize, usize>,
    node_index: usize,
    opened: &[String],
    popup: Option<usize>,
) -> Vec<String> {
    let mut lineage = Vec::new();
    let mut cursor = Some(node_index);
    while let Some(current) = cursor {
        let ancestor = &nodes[current];
        if is_menu_control(&ancestor.control_type) {
            if let Some(name) = ancestor.name.as_deref().map(menu_key) {
                if !name.is_empty() {
                    lineage.push(name);
                }
            }
        }
        cursor = ancestor
            .parent_element_index
            .and_then(|index| by_element_index.get(&index).copied());
    }
    if popup.is_some() && outermost_menu_ancestor(nodes, node_index) == popup {
        lineage.extend(opened.iter().rev().cloned());
    }
    lineage.reverse();
    lineage.dedup();
    lineage
}

fn nodes_by_element_index(nodes: &[UiaNode]) -> std::collections::HashMap<usize, usize> {
    nodes
        .iter()
        .enumerate()
        .filter_map(|(node_index, node)| node.element_index.map(|index| (index, node_index)))
        .collect()
}

fn menu_keys(segments: &[String]) -> Vec<String> {
    segments.iter().map(|segment| menu_key(segment)).collect()
}

/// The `MenuItem` nodes whose lineage is `path` and whose enabled state is
/// `enabled` (unknown counts as enabled); `popup` as in [`menu_lineage`],
/// opened by all of `path` but its last segment. Only a `MenuItem` is a path
/// segment: an open popup `Menu` carries the label of the entry that opened
/// it, and would match beside that entry. Labels compare as [`menu_key`]
/// reads them, so "Save As..." finds "Save As…" here as on every platform.
fn exact_menu_path_matches(
    nodes: &[UiaNode],
    path: &[String],
    popup: Option<usize>,
    enabled: bool,
) -> Vec<usize> {
    let path = menu_keys(path);
    let Some((_, opened)) = path.split_last() else {
        return Vec::new();
    };
    let by_element_index = nodes_by_element_index(nodes);
    nodes
        .iter()
        .enumerate()
        .filter_map(|(node_index, node)| {
            if node.control_type != "MenuItem"
                || (node.enabled != Some(false)) != enabled
                || node.name.as_deref().map(menu_key).as_ref() != path.last()
            {
                return None;
            }
            (menu_lineage(nodes, &by_element_index, node_index, opened, popup) == path)
                .then_some(node_index)
        })
        .collect()
}

/// The labels of the menu entries at path level `prefix.len()` (the ones a
/// segment there is compared with, without a shortcut after a tab), in walk
/// order, for the refusal of a segment that is not found; `popup` as in
/// [`menu_lineage`], opened by `prefix`. The previous hop expanded that menu, so its entries are in the
/// same fresh walk the match looked in.
fn menu_level_labels(nodes: &[UiaNode], prefix: &[String], popup: Option<usize>) -> Vec<String> {
    let prefix = menu_keys(prefix);
    let by_element_index = nodes_by_element_index(nodes);
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.control_type == "MenuItem")
        .filter_map(|(node_index, node)| {
            let label = node.name.as_deref()?.split('\t').next()?.trim();
            let lineage = menu_lineage(nodes, &by_element_index, node_index, &prefix, popup);
            (!label.is_empty()
                && lineage.len() == prefix.len() + 1
                && lineage[..prefix.len()] == prefix[..])
                .then(|| label.to_owned())
        })
        .collect()
}

unsafe fn release_walk_nodes(nodes: Vec<UiaNode>) {
    use windows::Win32::UI::Accessibility::IAccessible;
    for node in nodes {
        if node.element_ptr == 0 {
            continue;
        }
        if node.msaa_role.is_some() {
            drop(IAccessible::from_raw(node.element_ptr as *mut _));
        } else {
            drop(IUIAutomationElement::from_raw(node.element_ptr as *mut _));
        }
    }
}

/// Why a menu path could not be run, for invoke_menu's refusal code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuPathError {
    /// A segment is missing, ambiguous or disabled, or offers no pattern
    /// Pincer may use (`menu_path_unavailable`).
    Path(String),
    /// A segment was found, but its UI Automation pattern call failed
    /// (`menu_action_failed`). A menu may have opened before that segment.
    Action(String),
}

impl MenuPathError {
    /// The structured refusal code.
    pub fn code(&self) -> &'static str {
        match self {
            MenuPathError::Path(_) => "menu_path_unavailable",
            MenuPathError::Action(_) => "menu_action_failed",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            MenuPathError::Path(message) | MenuPathError::Action(message) => message,
        }
    }
}

/// Run the default action of an MSAA menu entry: it opens a submenu, or runs
/// the command. LibreOffice Writer did both with 26.8.4 on GitHub's Windows
/// Server 2025 and Windows 11 ARM64 machines (2026-12-25).
unsafe fn invoke_msaa_menu_element(element_ptr: usize) -> Result<(), MenuPathError> {
    use windows::Win32::UI::Accessibility::IAccessible;
    const CHILDID_SELF: i32 = 0;
    let entry = std::mem::ManuallyDrop::new(IAccessible::from_raw(element_ptr as *mut _));
    entry
        .accDoDefaultAction(&windows::core::VARIANT::from(CHILDID_SELF))
        .map_err(|error| MenuPathError::Action(format!("accDoDefaultAction failed: {error}")))
}

unsafe fn invoke_menu_element(
    element_ptr: usize,
    final_segment: bool,
) -> Result<(), MenuPathError> {
    let element =
        std::mem::ManuallyDrop::new(IUIAutomationElement::from_raw(element_ptr as *mut _));
    if !final_segment {
        if let Ok(pattern) = element.GetCurrentPattern(UIA_ExpandCollapsePatternId) {
            if let Ok(expand) = pattern.cast::<IUIAutomationExpandCollapsePattern>() {
                return expand.Expand().map_err(|error| {
                    MenuPathError::Action(format!("ExpandCollapse.Expand failed: {error}"))
                });
            }
        }
    }
    if let Ok(pattern) = element.GetCurrentPattern(UIA_InvokePatternId) {
        if let Ok(invoke) = pattern.cast::<IUIAutomationInvokePattern>() {
            return invoke.Invoke().map_err(|error| {
                MenuPathError::Action(format!("InvokePattern.Invoke failed: {error}"))
            });
        }
    }
    if final_segment {
        if let Ok(pattern) = element.GetCurrentPattern(UIA_SelectionItemPatternId) {
            if let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() {
                return selection.Select().map_err(|error| {
                    MenuPathError::Action(format!("SelectionItem.Select failed: {error}"))
                });
            }
        }
    }
    Err(MenuPathError::Path(
        "element exposes no usable native menu pattern".into(),
    ))
}

/// How long a hop waits, after the previous one expanded its segment, for the
/// level that opened to list any entry. A classic Win32 menu shows its popup
/// after `ExpandCollapse.Expand` returns: a WinForms `MainMenu` popup was not
/// up yet right after the call and was in a walk that ended about 100 ms
/// later (Windows 10 21H2 VM, 2026-12-11).
const MENU_LEVEL_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);
const MENU_LEVEL_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Whether a menu level that lists no entry yet may still be opening, after
/// `looks` looks at it. One look can take longer than [`MENU_LEVEL_WAIT`]: the
/// first one at LibreOffice's Edit menu used up that time on GitHub's Windows
/// 11 ARM64 machine (2026-12-25).
fn may_still_open(looks: u32, elapsed: std::time::Duration) -> bool {
    looks < 3 || elapsed < MENU_LEVEL_WAIT
}

/// What [`invoke_menu_path`] did on the way.
#[derive(Clone, Copy, Debug, Default)]
pub struct MenuWalk {
    /// How many menu levels it opened.
    pub open_levels: usize,
    /// Whether the menu is reached through MSAA (LibreOffice's), not UIA.
    pub msaa: bool,
}

/// Resolve and invoke an exact application menu path from fresh UIA state at
/// every hop. No cached element index survives a menu mutation. `walk` is kept
/// up to date for a refused path too, so a caller can close the menu it leaves
/// open.
pub fn invoke_menu_path(
    hwnd: u64,
    path: &[String],
    walk: &mut MenuWalk,
) -> Result<(), MenuPathError> {
    for depth in 0..path.len() {
        let started = std::time::Instant::now();
        let mut looks = 0;
        let (result, popup, matches) = loop {
            looks += 1;
            let result = walk_tree(hwnd, None);
            // The popup menu, if any, that the previous hop's segment opened.
            let popups = match path[..depth].last() {
                Some(expanded) => popup_menus_labelled(&result.nodes, expanded),
                None => Vec::new(),
            };
            if popups.len() > 1 {
                unsafe { release_walk_nodes(result.nodes) };
                return Err(MenuPathError::Path(format!(
                    "menu path segment {depth} is ambiguous: {} open popup menus carry the label of segment {}",
                    popups.len(),
                    depth - 1
                )));
            }
            let popup = popups.first().copied();
            let matches = exact_menu_path_matches(&result.nodes, &path[..=depth], popup, true);
            // Wait while the level the previous hop opened lists no entry at
            // all, not for a label that a listed level lacks.
            let opening = depth > 0
                && matches.is_empty()
                && may_still_open(looks, started.elapsed())
                && menu_level_labels(&result.nodes, &path[..depth], popup).is_empty();
            if !opening {
                break (result, popup, matches);
            }
            unsafe { release_walk_nodes(result.nodes) };
            std::thread::sleep(MENU_LEVEL_POLL);
        };
        let target_index = match matches.as_slice() {
            [index] => *index,
            [] => {
                let disabled =
                    !exact_menu_path_matches(&result.nodes, &path[..=depth], popup, false)
                        .is_empty();
                let labels = menu_level_labels(&result.nodes, &path[..depth], popup);
                unsafe { release_walk_nodes(result.nodes) };
                return Err(MenuPathError::Path(if disabled {
                    format!(
                        "menu path segment {depth} \"{}\" is disabled",
                        pincer_core::untrusted_text::inline(&path[depth])
                    )
                } else {
                    pincer_core::menu_label::missing_segment_message(depth, path, &labels)
                }));
            }
            _ => {
                unsafe { release_walk_nodes(result.nodes) };
                return Err(MenuPathError::Path(format!(
                    "menu path segment {depth} is ambiguous"
                )));
            }
        };
        let target = &result.nodes[target_index];
        walk.msaa = target.msaa_role.is_some();
        let error = if walk.msaa {
            unsafe { invoke_msaa_menu_element(target.element_ptr) }.err()
        } else {
            unsafe { invoke_menu_element(target.element_ptr, depth + 1 == path.len()) }.err()
        };
        unsafe { release_walk_nodes(result.nodes) };
        if let Some(error) = error {
            return Err(match error {
                MenuPathError::Path(message) => {
                    MenuPathError::Path(format!("menu path segment {depth}: {message}"))
                }
                MenuPathError::Action(message) => {
                    MenuPathError::Action(format!("menu path segment {depth}: {message}"))
                }
            });
        }
        if depth + 1 != path.len() {
            walk.open_levels += 1;
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    }
    Ok(())
}

/// Walk the UIA tree with caller-supplied caps. `max_elements`/`max_depth`
/// truncate the walk and the rendered markdown identically. Issue #22865:
/// caps protect against Electron / large web apps that produce 10k+
/// element trees and blow context windows.
pub fn walk_tree_bounded(
    hwnd: u64,
    query: Option<&str>,
    max_elements: usize,
    max_depth: usize,
) -> UiaTreeResult {
    let mut budget = WalkBudget::nodes_only(max_elements);
    walk_tree_budgeted(hwnd, query, max_depth, &mut budget)
}

/// [`walk_tree_bounded`] under a caller's [`WalkBudget`], checked per node of
/// the cached (and MSAA) walk. The bulk `BuildUpdatedCache` fetch before it is
/// setup the budget does not cover; the caller's backstop bounds it. Read the
/// outcome from `budget` afterwards.
pub fn walk_tree_budgeted(
    hwnd: u64,
    query: Option<&str>,
    max_depth: usize,
    budget: &mut WalkBudget,
) -> UiaTreeResult {
    unsafe { walk_tree_unsafe(hwnd, query, max_depth, budget) }
}

unsafe fn walk_tree_unsafe(
    hwnd: u64,
    query: Option<&str>,
    max_depth: usize,
    budget: &mut WalkBudget,
) -> UiaTreeResult {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

    let automation: IUIAutomation =
        match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
            Ok(a) => a,
            Err(e) => {
                return UiaTreeResult {
                    tree_markdown: format!("UIA init failed: {e}"),
                    nodes: Vec::new(),
                }
            }
        };

    // Build a cache request that fetches everything we need in ONE bulk RPC.
    let cache_req = match node_cache_request(&automation) {
        Ok(r) => r,
        Err(e) => {
            return UiaTreeResult {
                tree_markdown: format!("CreateCacheRequest failed: {e}"),
                nodes: Vec::new(),
            }
        }
    };

    // Fetch entire subtree in one call.
    let _ = cache_req.SetTreeScope(TreeScope_Subtree);

    // Apply control-view filter (same as ControlViewWalker).
    if let Ok(ctrl_cond) = automation.ControlViewCondition() {
        let _ = cache_req.SetTreeFilter(&ctrl_cond);
    }

    let hwnd_win = windows::Win32::Foundation::HWND(hwnd as *mut _);

    // SAL (LibreOffice / OpenOffice) fallback: ALL SAL-class windows go
    // through the MSAA walker.
    //
    // Two reasons:
    //   1. **Hang avoidance** for SALSUBFRAME / SALMENU / SALTMPSUBFRAME —
    //      VCL's UIA provider hangs on `BuildUpdatedCache(TreeScope.Subtree)`
    //      under the daemon's MTA pool, wasting the timeout_ms walk budget.
    //   2. **Role fidelity** for SALFRAME (main document window, Recovery
    //      dialog) — UIA technically walks fine, but the built-in
    //      MSAA→UIA proxy collapses `ROLE_SYSTEM_BUTTONDROPDOWN` (0x38) to
    //      a featureless `SplitButton` with no separable dropdown
    //      affordance. MSAA via oleacc.dll preserves the role, letting
    //      the click tool route `action:"expand"` to a right-edge
    //      SendInput click that opens the dropdown half (e.g. LO Writer
    //      "Font Color" → SALTMPSUBFRAME color picker).
    //
    // The UIA pattern dispatches we lose for SALFRAME (Toggle / Select /
    // ExpandCollapse) only matter for WinUI3 controls, which VCL doesn't
    // host. Net win.
    let sal_class: bool = {
        use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd_win, &mut buf);
        n > 0 && String::from_utf16_lossy(&buf[..n as usize]).starts_with("SAL")
    };
    if sal_class {
        return crate::msaa::walk_msaa_tree_budgeted(hwnd, budget);
    }

    // Two-call sequence (ElementFromHandle + BuildUpdatedCache) instead of
    // the atomic ElementFromHandleBuildCache. Empirically, the single-call
    // batched variant hangs against SAL even in CLI in-process tests;
    // the two-call path works in-process. Kept for non-SAL targets where
    // the difference matters for performance-sensitive providers.
    let uncached = match automation.ElementFromHandle(hwnd_win) {
        Ok(e) => e,
        Err(e) => {
            return UiaTreeResult {
                tree_markdown: format!("ElementFromHandle failed: {e}"),
                nodes: Vec::new(),
            }
        }
    };
    // A single transient provider error (commonly E_FAIL / 0x80004005 from a
    // control rebuilding its automation subtree mid-walk) must not take down
    // the whole snapshot — the same call usually succeeds a beat later. Retry
    // the bulk cache build a few times with a short backoff before giving up,
    // so one misbehaving provider doesn't force the agent down to pixel mode.
    // See #1881. (A per-node partial-tree fallback — returning elements=N for
    // the subtrees that did resolve — remains a larger follow-up.)
    let root_elem = {
        const MAX_ATTEMPTS: u32 = 3;
        let mut attempt = 0u32;
        loop {
            match uncached.BuildUpdatedCache(&cache_req) {
                Ok(e) => break e,
                Err(e) => {
                    attempt += 1;
                    if attempt >= MAX_ATTEMPTS {
                        return UiaTreeResult {
                            tree_markdown: format!(
                                "BuildUpdatedCache failed after {attempt} attempts: {e}"
                            ),
                            nodes: Vec::new(),
                        };
                    }
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
            }
        }
    };

    let mut nodes: Vec<UiaNode> = Vec::new();
    let mut lines: Vec<(usize, String)> = Vec::new();
    let mut counter = 0usize;

    walk_cached_bounded(
        &root_elem,
        0,
        WalkParents::default(),
        false,
        &mut nodes,
        &mut lines,
        &mut counter,
        budget,
        max_depth,
    );

    // Fallback for CoreWindow-class apps (Calculator, Settings, older UWPs).
    // `ElementFromHandle(hwnd)` on a `Windows.UI.Core.CoreWindow` HWND returns
    // an empty wrapper — the actual XAML tree is registered at the desktop
    // root as a separate UIA element with the same ProcessId, not as a child
    // of the hwnd's UIA element. inspect.exe walks from root for these apps;
    // we mirror that here when the primary path yields nothing actionable.
    //
    // Trigger: walk produced zero actionable nodes (the primary path may have
    // still pushed a wrapper-only node — that's why we filter on
    // `element_index.is_some()`).
    //
    // Stage the fallback walk into fresh accumulators and only swap them in
    // if the fallback actually finds actionable elements. Otherwise the
    // wrapper-only node from the primary walk stays the result — better than
    // erasing it AND leaving the consumed `MAX_TOTAL_ELEMENTS` budget intact
    // for the fallback (which would then truncate large trees prematurely).
    if nodes.iter().filter(|n| n.element_index.is_some()).count() == 0 && !budget.expired() {
        // Skip the desktop-root walk-by-pid fallback for VCL / SAL
        // targets (LibreOffice, OpenOffice). The fallback does its own
        // `BuildUpdatedCache(TreeScope.Subtree)` per matched top-level
        // window — which is exactly the bulk-cache RPC shape that SAL
        // hangs on. The primary two-call path (ElementFromHandle +
        // BuildUpdatedCache on the dialog's own HWND) ALREADY dodged the
        // hang on that one specific call, but the fallback re-introduces
        // it. Returning the empty tree here lets the outer
        // get_window_state timeout fire its structured diagnostic
        // promptly instead of stalling 4 s on the fallback's hang.
        //
        // The diagnostic tells callers exactly how to drive the SAL
        // dialog without the tree: pixel click off the screenshot
        // get_window_state always returns, or press_key with
        // delivery_mode:"foreground" for accelerator-style dismissal. That's enough for the
        // common modal-dismissal case (Yes/No/Esc on a Confirmation),
        // which is what SAL dialogs almost always need.
        let is_sal = {
            use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
            let mut buf = [0u16; 64];
            let n = GetClassNameW(hwnd_win, &mut buf);
            n > 0 && {
                let class = String::from_utf16_lossy(&buf[..n as usize]);
                class.starts_with("SAL")
            }
        };
        if !is_sal {
            if let Some(target_pid) = pid_from_hwnd(hwnd_win) {
                let mut fallback_nodes: Vec<UiaNode> = Vec::new();
                let mut fallback_lines: Vec<(usize, String)> = Vec::new();
                let mut fallback_counter = 0usize;

                tracing::debug!(
                    target: "uia",
                    "ElementFromHandle returned empty tree for hwnd 0x{hwnd:x}; \
                     falling back to GetRootElement + filter ProcessId={target_pid}"
                );
                walk_root_by_pid(
                    &automation,
                    &cache_req,
                    target_pid,
                    &mut fallback_nodes,
                    &mut fallback_lines,
                    &mut fallback_counter,
                    budget,
                    max_depth,
                );

                if fallback_nodes.iter().any(|n| n.element_index.is_some()) {
                    nodes = fallback_nodes;
                    lines = fallback_lines;
                    // counter isn't read after this point — it's only used
                    // by walk_cached's &mut params for element indexing
                    // inside that call. The budget spans both walks.
                }
            }
        } else {
            tracing::debug!(
                target: "uia",
                "SAL target hwnd 0x{hwnd:x} returned empty primary tree; \
                 skipping walk_root_by_pid fallback (known to re-hang on SAL Subtree fetch). \
                 Caller should use press_key/screenshot fallbacks per the get_window_state diagnostic."
            );
            // Return a tree_markdown that mirrors the get_window_state
            // timeout diagnostic so callers get the same actionable
            // fallback options even though the walk itself didn't hit
            // the timeout_ms walk budget (because we skipped the hang-prone
            // fallback). Without this the caller sees an empty tree
            // and no error, which is less actionable.
            let stub = format!(
                "- Window <SAL class — empty primary UIA tree>\n\
                 (SAL providers don't expose modal-dialog children via \
                 ElementFromHandle, and the desktop-root fallback walk that \
                 would normally find them is known to hang on SAL Subtree \
                 BuildUpdatedCache. Use one of: \
                 (a) pixel `click(x, y)` off the screenshot `get_window_state` \
                 returns alongside this tree; \
                 (b) `press_key` with `delivery_mode:\"foreground\"` (Esc / Enter / Y / N).)\n"
            );
            return UiaTreeResult {
                tree_markdown: stub,
                nodes: Vec::new(),
            };
        }
    }

    let raw_md = render_lines(&lines);
    let tree_markdown = if let Some(q) = query {
        filter_tree(&raw_md, q)
    } else {
        raw_md
    };

    UiaTreeResult {
        tree_markdown,
        nodes,
    }
}

/// Resolve the owning process id of `hwnd` via `GetWindowThreadProcessId`.
/// Returns `None` if the API fails or the HWND is invalid.
unsafe fn pid_from_hwnd(hwnd: windows::Win32::Foundation::HWND) -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let mut pid: u32 = 0;
    let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if tid == 0 || pid == 0 {
        None
    } else {
        Some(pid)
    }
}

/// Root-walk UIA fallback for apps whose top-level window is a
/// `Windows.UI.Core.CoreWindow` (Calculator, Settings, older UWPs).
///
/// `ElementFromHandle(CoreWindow_hwnd)` returns an empty wrapper for these —
/// the actual XAML tree is registered at the desktop root as a sibling
/// element with the same `ProcessId`. We enumerate the root's children
/// (filtered by `ProcessId == target_pid`) and walk descendants from there,
/// reusing the caller's `cache_req` so the same properties + patterns get
/// pre-fetched as the primary path.
#[allow(clippy::too_many_arguments)]
unsafe fn walk_root_by_pid(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    target_pid: u32,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
    budget: &mut WalkBudget,
    max_depth: usize,
) {
    let root = match automation.GetRootElement() {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(target: "uia", "GetRootElement failed: {e}");
            return;
        }
    };
    let true_cond = match automation.CreateTrueCondition() {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(target: "uia", "CreateTrueCondition failed: {e}");
            return;
        }
    };
    let kids = match root.FindAll(TreeScope_Children, &true_cond) {
        Ok(a) => a,
        Err(e) => {
            tracing::debug!(target: "uia", "root.FindAll(Children) failed: {e}");
            return;
        }
    };
    let count = kids.Length().unwrap_or(0);
    for i in 0..count {
        let elem = match kids.GetElement(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        // Read ProcessId without a cache — root.FindAll didn't use one.
        // VARIANT for VT_I4 (UIA's ProcessId type) puts the int at
        // Anonymous.Anonymous.Anonymous.lVal; mirrors the read_cached_bool
        // pattern below for VT_BOOL.
        let pid: u32 = match elem.GetCurrentPropertyValue(UIA_ProcessIdPropertyId) {
            Ok(v) => {
                let raw = v.as_raw();
                if raw.Anonymous.Anonymous.vt != 3
                /* VT_I4 */
                {
                    continue;
                }
                raw.Anonymous.Anonymous.Anonymous.lVal as u32
            }
            Err(_) => continue,
        };
        if pid != target_pid {
            continue;
        }
        // Match — pull a cached subtree from this element using the same
        // cache_req shape as the primary path so walk_cached sees the same
        // properties + patterns.
        let cached = match elem.BuildUpdatedCache(cache_req) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(target: "uia", "BuildUpdatedCache on pid={target_pid} match failed: {e}");
                continue;
            }
        };
        walk_cached_bounded(
            &cached,
            0,
            WalkParents::default(),
            false,
            nodes,
            lines,
            counter,
            budget,
            max_depth,
        );
    }
}

#[allow(dead_code)]
unsafe fn walk_cached(
    element: &IUIAutomationElement,
    depth: usize,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
) {
    walk_cached_bounded(
        element,
        depth,
        WalkParents::default(),
        false,
        nodes,
        lines,
        counter,
        &mut WalkBudget::nodes_only(MAX_TOTAL_ELEMENTS),
        MAX_DEPTH,
    );
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_cached_bounded(
    element: &IUIAutomationElement,
    depth: usize,
    parents: WalkParents,
    in_web_content: bool,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
    budget: &mut WalkBudget,
    max_depth: usize,
) {
    // Node and time budget: a refused node is counted as discovered but not
    // visited, and the walk unwinds with the partial tree it has.
    if depth > max_depth || !budget.admit() {
        return;
    }

    let (control_type, child_parents) = emit_cached_node(
        element,
        depth,
        parents,
        in_web_content,
        nodes,
        lines,
        counter,
    );

    // Recurse using cached children (no additional RPC).
    if let Ok(children) = element.GetCachedChildren() {
        let len = children.Length().unwrap_or(0);
        for i in 0..len {
            if let Ok(child) = children.GetElement(i) {
                walk_cached_bounded(
                    &child,
                    depth + 1,
                    child_parents,
                    in_web_content || control_type.eq_ignore_ascii_case("Document"),
                    nodes,
                    lines,
                    counter,
                    budget,
                    max_depth,
                );
            }
        }
    }
}

/// Cache request carrying every property and pattern the node projection
/// reads. Callers choose the tree scope and filter.
unsafe fn node_cache_request(
    automation: &IUIAutomation,
) -> windows::core::Result<IUIAutomationCacheRequest> {
    let cache_req = automation.CreateCacheRequest()?;
    for prop in &[
        UIA_ControlTypePropertyId,
        UIA_NamePropertyId,
        UIA_ValueValuePropertyId,
        UIA_AutomationIdPropertyId,
        UIA_HelpTextPropertyId,
        UIA_IsEnabledPropertyId,
        UIA_IsOffscreenPropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_ToggleToggleStatePropertyId,
        UIA_SelectionItemIsSelectedPropertyId,
    ] {
        let _ = cache_req.AddProperty(*prop);
    }
    for pat in &[
        UIA_InvokePatternId,
        UIA_TogglePatternId,
        UIA_SelectionItemPatternId,
        UIA_ExpandCollapsePatternId,
        UIA_ValuePatternId,
        UIA_RangeValuePatternId,
        UIA_TextPatternId,
        UIA_ScrollPatternId,
    ] {
        let _ = cache_req.AddPattern(*pat);
    }
    Ok(cache_req)
}

/// Walk only a window's native (non-renderer) accessibility tree.
///
/// [`walk_tree`] fetches the whole subtree in one `BuildUpdatedCache` call,
/// which includes the active tab's web document. When a Chromium renderer
/// stops answering UIA, that one call times out and the walk returns no
/// nodes at all, even though the browser's own tab strip, toolbar and
/// omnibox are still live (#4121: Edge 153 after a CDP session, about 10 s
/// per walk). This walker fetches one level per call and never descends
/// below a `Document`, so browser chrome stays observable. The `Document`
/// node itself is still reported, so callers can prove which page is
/// committed without trusting any renderer-owned descendant.
///
/// Returns `Err` when any native level cannot be read. A partial native tree
/// would misstate tab topology, so callers must treat it as unavailable.
pub fn walk_native_tree(hwnd: u64) -> Result<Vec<UiaNode>, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("UIA init failed: {e}"))?;
        let cache_req = node_cache_request(&automation)
            .map_err(|e| format!("CreateCacheRequest failed: {e}"))?;
        let _ = cache_req.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0));
        if let Ok(ctrl_cond) = automation.ControlViewCondition() {
            let _ = cache_req.SetTreeFilter(&ctrl_cond);
        }
        let root = automation
            .ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _))
            .and_then(|element| element.BuildUpdatedCache(&cache_req))
            .map_err(|e| format!("native UIA root could not be read: {e}"))?;
        let mut nodes = Vec::new();
        let mut lines = Vec::new();
        let mut counter = 0usize;
        let mut budget = WalkBudget::nodes_only(DEFAULT_MAX_TOTAL_ELEMENTS);
        let walked = walk_native_level(
            &root,
            &cache_req,
            0,
            WalkParents::default(),
            &mut nodes,
            &mut lines,
            &mut counter,
            &mut budget,
        );
        match walked {
            Ok(()) => Ok(nodes),
            Err(error) => {
                release_walk_nodes(nodes);
                Err(error)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_native_level(
    element: &IUIAutomationElement,
    cache_req: &IUIAutomationCacheRequest,
    depth: usize,
    parents: WalkParents,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
    budget: &mut WalkBudget,
) -> Result<(), String> {
    if depth > DEFAULT_MAX_DEPTH {
        return Ok(());
    }
    if !budget.admit() {
        return Err("the native UIA tree exceeded the element budget".to_owned());
    }
    let (control_type, child_parents) =
        emit_cached_node(element, depth, parents, false, nodes, lines, counter);
    if control_type.eq_ignore_ascii_case("Document") {
        return Ok(());
    }
    let Ok(children) = element.GetCachedChildren() else {
        return Ok(());
    };
    for i in 0..children.Length().unwrap_or(0) {
        let child = children
            .GetElement(i)
            .and_then(|child| child.BuildUpdatedCache(cache_req))
            .map_err(|e| format!("a native UIA level could not be read: {e}"))?;
        walk_native_level(
            &child,
            cache_req,
            depth + 1,
            child_parents,
            nodes,
            lines,
            counter,
            budget,
        )?;
    }
    Ok(())
}

/// Project one cached element into `nodes`/`lines`. Returns its control type
/// and the parents its descendants should inherit.
fn emit_cached_node(
    element: &IUIAutomationElement,
    depth: usize,
    parents: WalkParents,
    in_web_content: bool,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
) -> (String, WalkParents) {
    let control_type = read_cached_control_type(element);
    let name = read_cached_bstr_name(element);
    let value = read_cached_bstr_value(element);
    let automation_id = read_cached_bstr(element, UIA_AutomationIdPropertyId);
    let help_text = read_cached_bstr(element, UIA_HelpTextPropertyId);
    let enabled = read_cached_bool(element, UIA_IsEnabledPropertyId);
    // Missing UIA state must remain unknown on the structured observation
    // surface. Action discovery keeps its historical best-effort assumption.
    let is_enabled = enabled.unwrap_or(true);
    let selected = read_cached_selected(element);
    let actions = detect_cached_actions(element, &control_type, is_enabled);
    let is_actionable = !actions.is_empty() && is_enabled;
    let has_content = name
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
        || value
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);

    let mut child_parents = parents;
    if is_actionable || has_content {
        let retained: IUIAutomationElement = element.clone();
        let ptr = retained.as_raw() as usize;
        std::mem::forget(retained);

        let node = if is_actionable {
            let idx = *counter;
            *counter += 1;
            let (center_x, center_y, rect) = read_cached_bounding_rect_full(element);
            child_parents.element_index = Some(idx);
            UiaNode {
                element_index: Some(idx),
                control_type: control_type.clone(),
                name: name.clone(),
                value: value.clone(),
                automation_id: automation_id.clone(),
                help_text: help_text.clone(),
                actions: actions.clone(),
                enabled,
                selected,
                element_ptr: ptr,
                center_x,
                center_y,
                rect,
                msaa_role: None,
                depth,
                parent_element_index: parents.element_index,
                parent_node: parents.node,
                in_web_content,
            }
        } else {
            UiaNode {
                element_index: None,
                control_type: control_type.clone(),
                name: name.clone(),
                value: value.clone(),
                automation_id: automation_id.clone(),
                help_text: help_text.clone(),
                actions: vec![],
                enabled,
                selected,
                element_ptr: ptr,
                center_x: 0,
                center_y: 0,
                rect: None,
                msaa_role: None,
                depth,
                parent_element_index: parents.element_index,
                parent_node: parents.node,
                in_web_content,
            }
        };

        lines.push((depth, format_node_line(&node)));
        child_parents.node = Some(nodes.len());
        nodes.push(node);
    }
    (control_type, child_parents)
}

fn read_cached_control_type(element: &IUIAutomationElement) -> String {
    unsafe {
        element
            .CachedControlType()
            .ok()
            .map(|ct| control_type_name(ct.0))
            .unwrap_or_else(|| "Unknown".into())
    }
}

fn read_cached_bstr_name(element: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let bstr = element.CachedName().ok()?;
        let s = bstr.to_string();
        if s.trim().is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

fn read_cached_bstr_value(element: &IUIAutomationElement) -> Option<String> {
    read_cached_bstr(element, UIA_ValueValuePropertyId)
}

fn read_cached_bstr(
    element: &IUIAutomationElement,
    property_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<String> {
    unsafe {
        let variant = element.GetCachedPropertyValue(property_id).ok()?;
        if variant.as_raw().Anonymous.Anonymous.vt == 8 {
            let bstr = BSTR::from_raw(variant.as_raw().Anonymous.Anonymous.Anonymous.bstrVal);
            let s = bstr.to_string();
            std::mem::forget(bstr);
            if s.trim().is_empty() {
                None
            } else {
                Some(s)
            }
        } else {
            None
        }
    }
}

fn read_cached_bool(
    element: &IUIAutomationElement,
    property_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<bool> {
    unsafe {
        let variant = element.GetCachedPropertyValue(property_id).ok()?;
        if variant.as_raw().Anonymous.Anonymous.vt == 11 {
            Some(variant.as_raw().Anonymous.Anonymous.Anonymous.boolVal != 0)
        } else {
            None
        }
    }
}

/// Read bounding rect as (center_x, center_y, Some((l,t,r,b))). Returns
/// rect=None when the element has no meaningful BoundingRectangle (offscreen
/// containers, structure-only elements).
fn read_cached_bounding_rect_full(
    element: &IUIAutomationElement,
) -> (i32, i32, Option<(i32, i32, i32, i32)>) {
    unsafe {
        match element.CachedBoundingRectangle() {
            Ok(r) if r.right > r.left && r.bottom > r.top => (
                (r.left + r.right) / 2,
                (r.top + r.bottom) / 2,
                Some((r.left, r.top, r.right, r.bottom)),
            ),
            _ => (0, 0, None),
        }
    }
}

fn detect_cached_actions(
    element: &IUIAutomationElement,
    control_type: &str,
    is_enabled: bool,
) -> Vec<String> {
    if !is_enabled {
        return vec![];
    }
    let mut actions = Vec::new();
    unsafe {
        if element.GetCachedPattern(UIA_InvokePatternId).is_ok() {
            actions.push("invoke".into());
        }
        if element.GetCachedPattern(UIA_TogglePatternId).is_ok() {
            actions.push("toggle".into());
        }
        if element.GetCachedPattern(UIA_SelectionItemPatternId).is_ok() {
            actions.push("select".into());
        }
        if element
            .GetCachedPattern(UIA_ExpandCollapsePatternId)
            .is_ok()
        {
            actions.push("expand".into());
        }
        if element.GetCachedPattern(UIA_ValuePatternId).is_ok() {
            actions.push("set_value".into());
        }
        // RangeValuePattern is exposed by Sliders, ProgressBars, and other
        // numeric-range controls. Without this entry the slider parent
        // gets actions=[] → marked non-actionable → no `[N]` index in the
        // flat tree, making the slider unaddressable by AutomationId.
        if element.GetCachedPattern(UIA_RangeValuePatternId).is_ok() {
            actions.push("set_value".into());
        }
        if element.GetCachedPattern(UIA_TextPatternId).is_ok() {
            actions.push("text".into());
        }
        if element.GetCachedPattern(UIA_ScrollPatternId).is_ok() {
            actions.push("scroll".into());
        }
    }
    if actions.is_empty() && control_type == "MenuItem" {
        // Some WPF MenuItem peers show up in ControlView with a usable name
        // and bounding rectangle, but without cached Invoke/ExpandCollapse
        // patterns. Index them anyway so click can retry live patterns and then
        // fall back to the coordinate injector if UIA still reports no pattern.
        actions.push("invoke".into());
    }
    actions
}

fn read_cached_selected(element: &IUIAutomationElement) -> Option<bool> {
    unsafe {
        if let Ok(pattern) = element.GetCachedPattern(UIA_TogglePatternId) {
            if let Ok(toggle) = pattern.cast::<IUIAutomationTogglePattern>() {
                return match toggle.CachedToggleState() {
                    Ok(state) if state == ToggleState_On => Some(true),
                    Ok(state) if state == ToggleState_Off => Some(false),
                    _ => None,
                };
            }
        }
        if let Ok(pattern) = element.GetCachedPattern(UIA_SelectionItemPatternId) {
            if let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() {
                return selection
                    .CachedIsSelected()
                    .ok()
                    .map(|selected| selected.as_bool());
            }
        }
    }
    None
}

fn control_type_name(id: i32) -> String {
    match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Unknown",
    }
    .into()
}

pub(crate) fn format_node_line(node: &UiaNode) -> String {
    let mut s = String::new();
    if let Some(idx) = node.element_index {
        s.push_str(&format!("- [{}] {}", idx, node.control_type));
        if let Some(n) = &node.name {
            s.push_str(&format!(" \"{}\"", n));
        }
        let mut attrs = Vec::new();
        if let Some(v) = &node.value {
            attrs.push(format!("value=\"{}\"", v));
        }
        if let Some(id) = &node.automation_id {
            attrs.push(format!("id={}", id));
        }
        if let Some(h) = &node.help_text {
            attrs.push(format!("help=\"{}\"", h));
        }
        if !node.actions.is_empty() {
            attrs.push(format!("actions=[{}]", node.actions.join(",")));
        }
        if !attrs.is_empty() {
            s.push_str(&format!(" [{}]", attrs.join(" ")));
        }
    } else {
        s.push_str(&format!("- {}", node.control_type));
        if let Some(n) = &node.name {
            s.push_str(&format!(" \"{}\"", n));
        }
        if let Some(v) = &node.value {
            s.push_str(&format!(" = \"{}\"", v));
        }
    }
    s
}

fn render_lines(lines: &[(usize, String)]) -> String {
    let mut out = String::new();
    for (depth, line) in lines {
        for _ in 0..*depth {
            out.push_str("  ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn filter_tree(markdown: &str, query: &str) -> String {
    let needle = query.to_lowercase();
    let lines: Vec<&str> = markdown.lines().collect();
    let mut ancestors: Vec<&str> = Vec::new();
    let mut last_emitted: Vec<Option<&str>> = Vec::new();
    let mut output: Vec<&str> = Vec::new();

    for line in &lines {
        let depth = line.chars().take_while(|c| *c == ' ').count() / 2;
        while ancestors.len() <= depth {
            ancestors.push("");
            last_emitted.push(None);
        }
        for d in (depth + 1)..ancestors.len() {
            last_emitted[d] = None;
        }
        ancestors[depth] = line;

        if line.to_lowercase().contains(&needle) {
            for d in 0..depth {
                if ancestors[d].is_empty() {
                    continue;
                }
                if last_emitted[d] == Some(ancestors[d]) {
                    continue;
                }
                last_emitted[d] = Some(ancestors[d]);
                output.push(ancestors[d]);
            }
            last_emitted[depth] = Some(line);
            output.push(line);
        }
    }

    if output.is_empty() {
        return String::new();
    }
    let mut r = output.join("\n");
    r.push('\n');
    r
}

#[cfg(test)]
mod menu_path_error_tests {
    use super::MenuPathError;

    /// Only a path problem is menu_path_unavailable; a pattern call that
    /// failed on a segment that was found is menu_action_failed.
    #[test]
    fn a_failed_pattern_call_is_not_a_path_problem() {
        let path = MenuPathError::Path("menu path segment 1 is disabled".into());
        assert_eq!(path.code(), "menu_path_unavailable");
        assert_eq!(path.message(), "menu path segment 1 is disabled");
        let action = MenuPathError::Action("InvokePattern.Invoke failed".into());
        assert_eq!(action.code(), "menu_action_failed");
    }
}

#[cfg(test)]
mod menu_path_tests {
    use super::{exact_menu_path_matches, menu_level_labels, popup_menus_labelled, UiaNode};

    /// The enabled entries at `path`.
    fn enabled_at(nodes: &[UiaNode], path: &[String], popup: Option<usize>) -> Vec<usize> {
        exact_menu_path_matches(nodes, path, popup, true)
    }

    /// A walk as the UIA walker emits it, from rows in walk order: (depth,
    /// control type, name, indexed, enabled). Every row is emitted, so a
    /// row's parent is the nearest earlier row with a smaller depth.
    fn walk(rows: &[(usize, &str, &str, bool, bool)]) -> Vec<UiaNode> {
        let mut nodes: Vec<UiaNode> = Vec::new();
        let mut counter = 0;
        for &(depth, control_type, name, indexed, enabled) in rows {
            let parent_node = (0..nodes.len()).rev().find(|&i| nodes[i].depth < depth);
            let mut cursor = parent_node;
            let mut parent_element_index = None;
            while let Some(i) = cursor {
                if nodes[i].element_index.is_some() {
                    parent_element_index = nodes[i].element_index;
                    break;
                }
                cursor = nodes[i].parent_node;
            }
            let element_index = indexed.then(|| {
                counter += 1;
                counter - 1
            });
            nodes.push(UiaNode {
                element_index,
                control_type: control_type.into(),
                name: (!name.is_empty()).then(|| name.into()),
                value: None,
                automation_id: None,
                help_text: None,
                actions: Vec::new(),
                enabled: Some(enabled),
                selected: None,
                element_ptr: 0,
                center_x: 0,
                center_y: 0,
                rect: None,
                msaa_role: None,
                depth,
                parent_element_index,
                parent_node,
                in_web_content: false,
            });
        }
        nodes
    }

    fn path(segments: &[&str]) -> Vec<String> {
        segments.iter().map(|segment| segment.to_string()).collect()
    }

    fn named(nodes: &[UiaNode], indexes: Vec<usize>) -> Vec<String> {
        indexes
            .into_iter()
            .map(|i| {
                format!(
                    "{}@{}",
                    nodes[i].name.clone().unwrap_or_default(),
                    nodes[i].depth
                )
            })
            .collect()
    }

    /// Notepad with Format open: the popup is a `Menu` beside the menu bar.
    fn notepad_format_open() -> Vec<UiaNode> {
        walk(&[
            (0, "Window", "Untitled - Notepad", false, true),
            (1, "Menu", "Format", false, true),
            (2, "MenuItem", "Word Wrap", true, true),
            (2, "MenuItem", "Font...", true, true),
            (1, "MenuBar", "Application", false, true),
            (2, "MenuItem", "File", true, true),
            (2, "MenuItem", "Format", true, true),
        ])
    }

    /// A WinForms MainMenu with Tools > Options open: one `Menu` per level.
    fn menuapp_options_open() -> Vec<UiaNode> {
        walk(&[
            (0, "Window", "MenuApp", false, true),
            (1, "Menu", "Options", false, true),
            (2, "MenuItem", "Deep", true, true),
            (2, "MenuItem", "Other", true, true),
            (1, "Menu", "Tools", false, true),
            (2, "MenuItem", "Options", true, true),
            (2, "MenuItem", "Disabled", false, false),
            (1, "MenuBar", "Application", false, true),
            (2, "MenuItem", "File", true, true),
            (2, "MenuItem", "Tools", true, true),
            (2, "MenuItem", "Edit", true, true),
        ])
    }

    fn popup_for(nodes: &[UiaNode], expanded: &str) -> Option<usize> {
        let popups = popup_menus_labelled(nodes, expanded);
        assert!(popups.len() <= 1, "{popups:?}");
        popups.first().copied()
    }

    #[test]
    fn an_empty_menu_level_gets_three_looks_and_at_least_the_whole_wait() {
        let slow_look = std::time::Duration::from_secs(5);
        let quick_look = std::time::Duration::from_millis(100);
        assert!(super::may_still_open(1, slow_look));
        assert!(super::may_still_open(2, slow_look));
        assert!(!super::may_still_open(3, slow_look));
        assert!(super::may_still_open(9, quick_look));
    }

    #[test]
    fn a_classic_popup_entry_takes_the_path_of_the_entry_that_opened_it() {
        let nodes = notepad_format_open();
        let popup = popup_for(&nodes, "Format");
        assert_eq!(popup, Some(1));
        let found = enabled_at(&nodes, &path(&["Format", "Word Wrap"]), popup);
        assert_eq!(named(&nodes, found), ["Word Wrap@2"]);
        let found = enabled_at(&nodes, &path(&["Format", "Font..."]), popup);
        assert_eq!(named(&nodes, found), ["Font...@2"]);
        assert_eq!(
            menu_level_labels(&nodes, &path(&["Format"]), popup),
            ["Word Wrap", "Font..."]
        );
    }

    #[test]
    fn each_cascade_level_is_found_in_the_popup_its_entry_opened() {
        let nodes = menuapp_options_open();
        let found = enabled_at(
            &nodes,
            &path(&["Tools", "Options", "Deep"]),
            popup_for(&nodes, "Options"),
        );
        assert_eq!(named(&nodes, found), ["Deep@2"]);
        let found = enabled_at(
            &nodes,
            &path(&["Tools", "Options"]),
            popup_for(&nodes, "Tools"),
        );
        assert_eq!(named(&nodes, found), ["Options@2"]);
        // A disabled entry is listed but never matched.
        assert_eq!(
            menu_level_labels(&nodes, &path(&["Tools"]), popup_for(&nodes, "Tools")),
            ["Options", "Disabled"]
        );
        let disabled = path(&["Tools", "Disabled"]);
        let tools = popup_for(&nodes, "Tools");
        assert!(enabled_at(&nodes, &disabled, tools).is_empty());
        let off = exact_menu_path_matches(&nodes, &disabled, tools, false);
        assert_eq!(named(&nodes, off), ["Disabled@2"]);
    }

    #[test]
    fn a_popup_named_for_another_entry_does_not_hold_the_next_level() {
        let nodes = notepad_format_open();
        assert_eq!(popup_for(&nodes, "File"), None);
        assert!(enabled_at(&nodes, &path(&["File", "Word Wrap"]), None).is_empty());
        assert!(menu_level_labels(&nodes, &path(&["File"]), None).is_empty());
    }

    #[test]
    fn an_open_popup_is_not_a_segment_and_a_menu_bar_is_not_an_entry() {
        // A popup left open still carries its entry's label.
        let nodes = notepad_format_open();
        let found = enabled_at(&nodes, &path(&["Format"]), None);
        assert_eq!(named(&nodes, found), ["Format@2"]);
        let closed = walk(&[
            (0, "Window", "MenuApp", false, true),
            (1, "MenuBar", "System", false, true),
            (2, "MenuItem", "System", true, true),
            (1, "MenuBar", "Application", false, true),
            (2, "MenuItem", "File", true, true),
            (2, "MenuItem", "Tools", true, true),
        ]);
        assert_eq!(
            menu_level_labels(&closed, &[], None),
            ["System", "File", "Tools"]
        );
    }

    #[test]
    fn nested_entries_still_match_by_their_own_ancestors() {
        // WPF: a submenu's entries are children of the entry that opens it.
        let nodes = walk(&[
            (0, "Window", "Harness", false, true),
            (1, "MenuItem", "Window", true, true),
            (2, "MenuItem", "Arrange", true, true),
            (3, "MenuItem", "Left", true, true),
        ]);
        assert_eq!(popup_for(&nodes, "Arrange"), None);
        let found = enabled_at(&nodes, &path(&["Window", "Arrange", "Left"]), None);
        assert_eq!(named(&nodes, found), ["Left@3"]);
        assert_eq!(
            menu_level_labels(&nodes, &path(&["Window", "Arrange"]), None),
            ["Left"]
        );
    }

    #[test]
    fn a_menu_inside_another_menu_is_not_a_popup() {
        let nodes = walk(&[
            (0, "Window", "App", false, true),
            (1, "MenuBar", "Application", false, true),
            (2, "Menu", "Format", false, true),
            (3, "MenuItem", "Word Wrap", true, true),
        ]);
        assert!(popup_menus_labelled(&nodes, "Format").is_empty());
    }

    #[test]
    fn a_shortcut_after_a_tab_is_not_part_of_the_label() {
        // Notepad's Edit menu: the proxy names entries "Undo\tCtrl+Z".
        let nodes = walk(&[
            (0, "Window", "Untitled - Notepad", false, true),
            (1, "Menu", "Edit", false, true),
            (2, "MenuItem", "Undo\tCtrl+Z", false, false),
            (2, "MenuItem", "Find...\tCtrl+F", true, true),
            (1, "MenuBar", "Application", false, true),
            (2, "MenuItem", "Edit", true, true),
        ]);
        let edit = popup_for(&nodes, "Edit");
        let hit = enabled_at(&nodes, &path(&["Edit", "Find…"]), edit);
        assert_eq!(named(&nodes, hit), ["Find...\tCtrl+F@2"]);
        assert_eq!(
            menu_level_labels(&nodes, &path(&["Edit"]), edit),
            ["Undo", "Find..."]
        );
        assert!(enabled_at(&nodes, &path(&["Edit", "Undo"]), edit).is_empty());
        let off = exact_menu_path_matches(&nodes, &path(&["Edit", "Undo"]), edit, false);
        assert_eq!(named(&nodes, off), ["Undo\tCtrl+Z@2"]);
    }
}
