//! Best-effort Sway/i3-compatible compositor metadata.
//!
//! The wlroots foreign-toplevel protocol exposes titles and app ids, but not
//! process ids or geometry. Sway's IPC tree supplies those missing fields and
//! a compositor-stable container id. Other compositors simply return no data.

use std::process::{Command, Stdio};

use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Node {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    app_id: String,
    pid: Option<u32>,
    #[serde(default)]
    rect: Rect,
    #[serde(default)]
    window_rect: Rect,
    #[serde(default)]
    deco_rect: Rect,
    #[serde(default)]
    focused: bool,
    #[serde(default = "default_visible")]
    visible: bool,
    #[serde(default)]
    fullscreen_mode: i32,
    #[serde(default)]
    nodes: Vec<Node>,
    #[serde(default)]
    floating_nodes: Vec<Node>,
}

fn default_visible() -> bool {
    true
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Window {
    pub id: u64,
    pub pid: u32,
    pub title: String,
    pub app_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub content_x: i32,
    pub content_y: i32,
    pub focused: bool,
    pub visible: bool,
    pub fullscreen: bool,
}

fn collect(node: &Node, windows: &mut Vec<Window>) {
    if let Some(pid) = node.pid {
        if !node.name.is_empty() || !node.app_id.is_empty() {
            // Sway normally reports the client surface origin in
            // `window_rect`. Some server-decorated Wayland clients instead
            // leave that origin at zero and expose the title-bar inset only
            // through `deco_rect`; use it as the content origin in that shape.
            let inferred_top_inset = if node.window_rect.height > 0 {
                node.rect
                    .height
                    .saturating_sub(node.window_rect.height)
                    .max(0)
            } else {
                0
            };
            let content_y = if node.window_rect.y != 0 {
                node.window_rect.y
            } else {
                node.deco_rect
                    .y
                    .saturating_add(node.deco_rect.height.max(0))
                    .max(inferred_top_inset)
            };
            windows.push(Window {
                id: node.id,
                pid,
                title: node.name.clone(),
                app_id: node.app_id.clone(),
                x: node.rect.x,
                y: node.rect.y,
                width: node.rect.width.max(0) as u32,
                height: node.rect.height.max(0) as u32,
                content_x: node.window_rect.x,
                content_y,
                focused: node.focused,
                visible: node.visible,
                fullscreen: node.fullscreen_mode != 0,
            });
        }
    }
    for child in node.nodes.iter().chain(&node.floating_nodes) {
        collect(child, windows);
    }
}

fn parse_tree(bytes: &[u8]) -> Option<Vec<Window>> {
    let root: Node = serde_json::from_slice(bytes).ok()?;
    let mut windows = Vec::new();
    collect(&root, &mut windows);
    Some(windows)
}

/// `swaymsg`, or `None` outside a Sway session (no `SWAYSOCK`). A unit test
/// can put a fake in its place on its own thread ([`fake::install`]).
fn swaymsg() -> Option<Command> {
    #[cfg(test)]
    if let Some(command) = fake::command() {
        return Some(command);
    }
    std::env::var_os("SWAYSOCK")?;
    Some(Command::new("swaymsg"))
}

pub fn list_windows() -> Option<Vec<Window>> {
    let output = swaymsg()?
        .args(["-r", "-t", "get_tree"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_tree(&output.stdout)
}

pub fn window_for_id(id: u64) -> Option<Window> {
    list_windows()?.into_iter().find(|window| window.id == id)
}

pub fn window_for_pid(pid: u32) -> Option<Window> {
    list_windows()?
        .into_iter()
        .filter(|window| window.pid == pid && window.width > 0 && window.height > 0)
        .max_by_key(|window| {
            (
                window.focused,
                window.visible,
                u64::from(window.width) * u64::from(window.height),
            )
        })
}

pub fn window_for_title(title: &str) -> Option<Window> {
    list_windows()?
        .into_iter()
        .filter(|window| {
            window.width > 0
                && window.height > 0
                && (window.title == title
                    || (!window.title.is_empty() && title.starts_with(&window.title))
                    || (!title.is_empty() && window.title.starts_with(title)))
        })
        .max_by_key(|window| (window.focused, window.visible))
}

pub fn window_for_app_id(app_id: &str) -> Option<Window> {
    if app_id.is_empty() {
        return None;
    }
    list_windows()?
        .into_iter()
        .filter(|window| window.width > 0 && window.height > 0 && window.app_id == app_id)
        .max_by_key(|window| (window.focused, window.visible))
}

fn focus_container(id: u64) -> bool {
    let Some(mut command) = swaymsg() else {
        return false;
    };
    let selector = format!("[con_id={id}]");
    command
        .args([selector.as_str(), "focus"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn wait_for_container_focus(id: u64, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if window_for_id(id).is_some_and(|window| window.focused) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Focus one compositor-attested container and wait until Sway reports it
/// focused. Returns the container that had focus before, or `None` when the
/// target already had it or nothing was focused. The caller must already have
/// verified the target container's PID and id through [`window_for_id`].
pub fn focus_exact_container(id: u64) -> anyhow::Result<Option<u64>> {
    let prior = list_windows()
        .ok_or_else(|| anyhow::anyhow!("Sway IPC tree is unavailable"))?
        .into_iter()
        .find(|window| window.focused)
        .map(|window| window.id);
    if !focus_container(id) {
        anyhow::bail!("Sway refused to focus exact container {id}");
    }
    if !wait_for_container_focus(id, std::time::Duration::from_millis(500)) {
        anyhow::bail!("Sway did not confirm focus on exact container {id}");
    }
    Ok(prior.filter(|prior| *prior != id))
}

/// Focus `prior` again, as it was before [`focus_exact_container`].
pub fn restore_prior_container(prior: u64) -> anyhow::Result<()> {
    if !focus_container(prior) {
        anyhow::bail!("Sway could not restore prior container {prior}");
    }
    if !wait_for_container_focus(prior, std::time::Duration::from_millis(500)) {
        anyhow::bail!("Sway did not confirm restored container {prior}");
    }
    Ok(())
}

/// After a held button's release, focus `prior` again, but only while
/// `target` (the container the press focused) still has focus and `prior`
/// still exists: a focus change made during the hold, by the user or by the
/// target closing, is left alone. Returns whether focus was restored.
pub fn restore_prior_after_hold(target: u64, prior: u64) -> anyhow::Result<bool> {
    let windows =
        list_windows().ok_or_else(|| anyhow::anyhow!("Sway IPC tree is unavailable"))?;
    if !restore_wanted_after_hold(&windows, target, prior) {
        return Ok(false);
    }
    restore_prior_container(prior)?;
    Ok(true)
}

fn restore_wanted_after_hold(windows: &[Window], target: u64, prior: u64) -> bool {
    windows.iter().any(|w| w.id == target && w.focused) && windows.iter().any(|w| w.id == prior)
}

/// Briefly focus one compositor-attested container, run `body`, then restore
/// the previously focused container. The caller must already have verified the
/// target container's PID and id through [`window_for_id`].
pub fn with_focused_container<T>(
    id: u64,
    body: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let prior = focus_exact_container(id)?;
    let result = body();
    let restore = prior.map(restore_prior_container).transpose();
    match (result, restore) {
        (Ok(value), Ok(_)) => Ok(value),
        (Err(error), Ok(_)) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(restore)) => Err(error.context(format!(
            "the prior Sway focus also could not be restored: {restore}"
        ))),
    }
}

pub fn window_origin_for_pid(pid: u32) -> Option<(i32, i32)> {
    window_for_pid(pid).map(|window| (window.x, window.y))
}

pub fn window_origin_for_title(title: &str) -> Option<(i32, i32)> {
    let window = window_for_title(title)?;
    Some((window.x, window.y))
}

/// A stand-in for `swaymsg` on one test thread, so the focus and restore
/// code runs against a scripted tree with no Sway and no process-wide
/// environment change. Each call runs the fake's argv with the real
/// arguments appended.
#[cfg(test)]
pub(crate) mod fake {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::process::Command;

    thread_local! {
        static ARGV: RefCell<Option<Vec<OsString>>> = const { RefCell::new(None) };
    }

    /// Removes the fake from its thread when dropped.
    pub(crate) struct Installed(());

    impl Drop for Installed {
        fn drop(&mut self) {
            ARGV.with(|argv| argv.borrow_mut().take());
        }
    }

    pub(crate) fn install(argv: Vec<OsString>) -> Installed {
        assert!(!argv.is_empty(), "a fake swaymsg needs a program");
        ARGV.with(|slot| *slot.borrow_mut() = Some(argv));
        Installed(())
    }

    pub(super) fn command() -> Option<Command> {
        ARGV.with(|argv| {
            let argv = argv.borrow();
            let (program, args) = argv.as_ref()?.split_first()?;
            let mut command = Command::new(program);
            command.args(args);
            Some(command)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, focused: bool) -> Window {
        Window {
            id,
            pid: 1,
            title: format!("w{id}"),
            app_id: String::new(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            content_x: 0,
            content_y: 0,
            focused,
            visible: true,
            fullscreen: false,
        }
    }

    #[test]
    fn a_hold_gives_focus_back_only_while_its_target_still_has_it() {
        // The press focused 5; 6 had focus before.
        assert!(restore_wanted_after_hold(
            &[window(5, true), window(6, false)],
            5,
            6
        ));
        // Focus moved during the hold (the user clicked 7): leave it there.
        assert!(!restore_wanted_after_hold(
            &[window(5, false), window(6, false), window(7, true)],
            5,
            6
        ));
        // The window that had focus before is gone.
        assert!(!restore_wanted_after_hold(&[window(5, true)], 5, 6));
        // The target closed and Sway moved focus on its own.
        assert!(!restore_wanted_after_hold(&[window(6, true)], 5, 6));
    }

    #[test]
    fn parses_nested_and_floating_windows() {
        let tree = br#"{
          "id": 1,
          "nodes": [{
            "id": 2,
            "nodes": [{
              "id": 10,
              "name": "Editor",
              "app_id": "org.example.Editor",
              "pid": 123,
              "rect": {"x": 20, "y": 30, "width": 800, "height": 600},
              "window_rect": {"x": 0, "y": 47, "width": 800, "height": 553},
              "focused": true,
              "visible": true,
              "fullscreen_mode": 1
            }],
            "floating_nodes": [{
              "id": 11,
              "name": "Dialog",
              "pid": 124,
              "rect": {"x": 100, "y": 120, "width": 300, "height": 200}
            }]
          }]
        }"#;
        let windows = parse_tree(tree).expect("parse Sway tree");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].pid, 123);
        assert_eq!((windows[0].x, windows[0].y), (20, 30));
        assert_eq!((windows[0].content_x, windows[0].content_y), (0, 47));
        assert!(windows[0].focused);
        assert!(windows[0].fullscreen);
        assert_eq!(windows[1].title, "Dialog");
    }

    #[test]
    fn decoration_height_fills_zero_window_content_origin() {
        let tree = br#"{
          "id": 1,
          "nodes": [{
            "id": 10,
            "name": "Tauri",
            "app_id": "pincer-test-harness",
            "pid": 123,
            "rect": {"x": 0, "y": 0, "width": 940, "height": 780},
            "window_rect": {"x": 0, "y": 0, "width": 940, "height": 733},
            "deco_rect": {"x": 0, "y": 0, "width": 940, "height": 47}
          }]
        }"#;
        let windows = parse_tree(tree).expect("parse decorated Sway tree");
        assert_eq!((windows[0].content_x, windows[0].content_y), (0, 47));
    }

    #[test]
    fn outer_client_height_delta_fills_missing_decoration_metadata() {
        let tree = br#"{
          "id": 1,
          "nodes": [{
            "id": 10,
            "name": "Tauri",
            "app_id": "pincer-test-harness",
            "pid": 123,
            "rect": {"x": 0, "y": 0, "width": 940, "height": 780},
            "window_rect": {"x": 0, "y": 0, "width": 940, "height": 733},
            "deco_rect": {"x": 0, "y": 0, "width": 0, "height": 0}
          }]
        }"#;
        let windows = parse_tree(tree).expect("parse Sway tree with implicit decoration");
        assert_eq!((windows[0].content_x, windows[0].content_y), (0, 47));
    }
}
