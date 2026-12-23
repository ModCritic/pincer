//! Best-effort Sway/i3-compatible compositor metadata.
//!
//! The wlroots foreign-toplevel protocol exposes titles and app ids, but not
//! process ids or geometry. Sway's IPC tree supplies those missing fields and
//! a compositor-stable container id. Other compositors simply return no data.

use std::process::{Command, Stdio};

use serde::Deserialize;

#[derive(Clone, Copy, Debug, Default, Deserialize)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Node {
    id: u64,
    #[serde(default, deserialize_with = "or_empty")]
    name: String,
    #[serde(default, deserialize_with = "or_empty")]
    app_id: String,
    pid: Option<u32>,
    #[serde(default)]
    shell: Option<String>,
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

/// Sway gives `null` for the name of a container of several windows, and for
/// the app id of an Xwayland window.
fn or_empty<'de, D: serde::Deserializer<'de>>(value: D) -> Result<String, D::Error> {
    Ok(Option::deserialize(value)?.unwrap_or_default())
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
    /// The app's own area inside the window's borders, from `x`, `y`.
    pub content_x: i32,
    pub content_y: i32,
    pub content_width: u32,
    pub content_height: u32,
    /// `[x, y, width, height]` with the title bar, which Sway leaves out of
    /// the window's `y` and `height`. A window in a floating group has the
    /// whole group's box.
    pub frame: [i32; 4],
    /// 0 for a tiled window. A floating one has a higher number than every
    /// window it can cover.
    pub stacking: u32,
    /// Whether this is a native Wayland client. False for an Xwayland one, and
    /// when Sway does not say.
    pub native: bool,
    pub focused: bool,
    pub visible: bool,
    pub fullscreen: bool,
}

impl Node {
    /// This node's box with its title bar and those of the nodes inside it.
    fn outer_box(&self) -> [i32; 4] {
        let title = self.deco_rect.height.max(0);
        let own = [
            self.rect.x,
            self.rect.y - title,
            self.rect.width,
            self.rect.height + title,
        ];
        self.nodes
            .iter()
            .map(Node::outer_box)
            .filter(|[_, _, width, height]| *width > 0 && *height > 0)
            .fold(own, |[ax, ay, aw, ah], [bx, by, bw, bh]| {
                let (x, y) = (ax.min(bx), ay.min(by));
                [x, y, (ax + aw).max(bx + bw) - x, (ay + ah).max(by + bh) - y]
            })
    }
}

/// Add the windows under `node`. `group` is the floating container they are
/// in, as its stacking number and box; `floating` counts those so far. Sway
/// lists a workspace's floating containers bottom to top.
fn collect(
    node: &Node,
    group: Option<(u32, [i32; 4])>,
    floating: &mut u32,
    windows: &mut Vec<Window>,
) {
    if let Some(pid) = node.pid {
        if !node.name.is_empty() || !node.app_id.is_empty() {
            let (stacking, frame) = group.unwrap_or_else(|| (0, node.outer_box()));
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
                content_y: node.window_rect.y,
                content_width: node.window_rect.width.max(0) as u32,
                content_height: node.window_rect.height.max(0) as u32,
                frame,
                stacking,
                native: node.shell.as_deref() == Some("xdg_shell"),
                focused: node.focused,
                visible: node.visible,
                fullscreen: node.fullscreen_mode != 0,
            });
        }
    }
    for child in &node.nodes {
        collect(child, group, floating, windows);
    }
    for child in &node.floating_nodes {
        *floating += 1;
        collect(
            child,
            Some((*floating, child.outer_box())),
            floating,
            windows,
        );
    }
}

fn parse_tree(bytes: &[u8]) -> Option<Vec<Window>> {
    let root: Node = serde_json::from_slice(bytes).ok()?;
    let mut windows = Vec::new();
    collect(&root, None, &mut 0, &mut windows);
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

/// One of Sway's outputs that is on.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Output {
    pub(crate) name: String,
    #[serde(default)]
    active: bool,
    rect: Rect,
    /// Its own pixels per logical pixel.
    #[serde(default)]
    pub(crate) scale: f64,
    /// `normal`, `90`, `180`, `270`, or one of those with `flipped`.
    #[serde(default)]
    pub(crate) transform: Option<String>,
}

impl Output {
    /// Its place in the desktop's logical pixels, `[x, y, width, height]`.
    pub(crate) fn place(&self) -> [i32; 4] {
        [self.rect.x, self.rect.y, self.rect.width, self.rect.height]
    }
}

fn parse_outputs(bytes: &[u8]) -> Option<Vec<Output>> {
    let mut outputs: Vec<Output> = serde_json::from_slice(bytes).ok()?;
    outputs.retain(|output| {
        output.active && output.scale > 0.0 && output.rect.width > 0 && output.rect.height > 0
    });
    Some(outputs)
}

/// The outputs that are on, or `None` outside a Sway session.
pub(crate) fn list_outputs() -> Option<Vec<Output>> {
    parse_outputs(&query("get_outputs")?)
}

pub fn list_windows() -> Option<Vec<Window>> {
    parse_tree(&query("get_tree")?)
}

/// A connection to Sway's IPC socket, for a caller that asks many times a second.
pub(crate) struct Ipc(std::os::unix::net::UnixStream);

impl Ipc {
    pub(crate) fn connect() -> anyhow::Result<Self> {
        let path = std::env::var_os("SWAYSOCK")
            .ok_or_else(|| anyhow::anyhow!("not a Sway session: SWAYSOCK is not set"))?;
        let socket = std::os::unix::net::UnixStream::connect(path)?;
        let limit = Some(std::time::Duration::from_secs(2));
        socket.set_read_timeout(limit)?;
        socket.set_write_timeout(limit)?;
        Ok(Self(socket))
    }

    pub(crate) fn windows(&mut self) -> anyhow::Result<Vec<Window>> {
        const GET_TREE: u32 = 4;
        parse_tree(&self.ask(GET_TREE)?)
            .ok_or_else(|| anyhow::anyhow!("Sway's window tree cannot be read"))
    }

    pub(crate) fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
        const GET_OUTPUTS: u32 = 3;
        parse_outputs(&self.ask(GET_OUTPUTS)?)
            .ok_or_else(|| anyhow::anyhow!("Sway's list of outputs cannot be read"))
    }

    /// The answer to message `kind`, which has no payload (sway-ipc(7)).
    fn ask(&mut self, kind: u32) -> anyhow::Result<Vec<u8>> {
        use std::io::{Read as _, Write as _};
        const MAGIC: &[u8; 6] = b"i3-ipc";
        let mut message = MAGIC.to_vec();
        message.extend(0u32.to_ne_bytes());
        message.extend(kind.to_ne_bytes());
        self.0.write_all(&message)?;
        let mut header = [0u8; 14];
        self.0.read_exact(&mut header)?;
        let [.., a, b, c, d, _, _, _, _] = header;
        anyhow::ensure!(
            header.starts_with(MAGIC) && header.ends_with(&kind.to_ne_bytes()),
            "Sway's IPC socket gave another answer"
        );
        let size = u32::from_ne_bytes([a, b, c, d]);
        let mut answer = Vec::new();
        (&self.0).take(size.into()).read_to_end(&mut answer)?;
        Ok(answer)
    }
}

/// Sway's JSON answer to a `swaymsg` message `kind`.
fn query(kind: &str) -> Option<Vec<u8>> {
    let output = swaymsg()?
        .args(["-r", "-t", kind])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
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
    let windows = list_windows().ok_or_else(|| anyhow::anyhow!("Sway IPC tree is unavailable"))?;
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
            content_width: 10,
            content_height: 10,
            frame: [0, 0, 10, 10],
            stacking: 0,
            native: true,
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
              "window_rect": {"x": 3, "y": 3, "width": 794, "height": 594},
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
        assert_eq!((windows[0].content_x, windows[0].content_y), (3, 3));
        assert!(windows[0].focused);
        assert!(windows[0].fullscreen);
        assert_eq!(windows[1].title, "Dialog");
    }

    #[test]
    fn a_title_bar_is_outside_the_window_and_floating_windows_are_above() {
        // From Sway 1.12: a tiled window under two floating ones, the upper of
        // which is a group of two tabs. ipc-json.c has moved the title bar out
        // of `rect` since at least 1.5.
        let tree = br#"{
          "id": 1,
          "nodes": [{
            "id": 2,
            "nodes": [{
              "id": 10, "name": "Tiled", "pid": 1, "shell": "xwayland", "app_id": null,
              "rect": {"x": 0, "y": 27, "width": 1600, "height": 973},
              "window_rect": {"x": 2, "y": 0, "width": 1596, "height": 971},
              "deco_rect": {"x": 0, "y": 0, "width": 1600, "height": 27}
            }],
            "floating_nodes": [{
              "id": 11, "name": "Target", "pid": 2, "shell": "xdg_shell",
              "rect": {"x": 300, "y": 227, "width": 644, "height": 462},
              "window_rect": {"x": 2, "y": 0, "width": 640, "height": 460},
              "deco_rect": {"x": 300, "y": 200, "width": 644, "height": 27}
            }, {
              "id": 12, "name": null, "app_id": null,
              "rect": {"x": 500, "y": 400, "width": 400, "height": 300},
              "nodes": [{
                "id": 13, "name": "Tab 1", "pid": 3, "visible": false,
                "rect": {"x": 500, "y": 427, "width": 400, "height": 273},
                "deco_rect": {"x": 0, "y": 0, "width": 200, "height": 27}
              }, {
                "id": 14, "name": "Tab 2", "pid": 4,
                "rect": {"x": 500, "y": 427, "width": 400, "height": 273},
                "deco_rect": {"x": 200, "y": 0, "width": 200, "height": 27}
              }]
            }]
          }]
        }"#;
        let windows = parse_tree(tree).expect("parse a Sway 1.12 tree");
        let target = &windows[1];
        assert_eq!((target.content_x, target.content_y), (2, 0));
        assert_eq!((target.content_width, target.content_height), (640, 460));
        assert_eq!(target.frame, [300, 200, 644, 489]);
        assert_eq!(windows[0].frame, [0, 0, 1600, 1000]);
        assert_eq!(windows[2].frame, [500, 400, 400, 300]);
        assert_eq!(windows[3].frame, windows[2].frame);
        let order: Vec<u32> = windows.iter().map(|window| window.stacking).collect();
        assert_eq!(order, [0, 1, 2, 2]);
        let native: Vec<bool> = windows.iter().map(|window| window.native).collect();
        assert_eq!(native, [false, true, false, false]);
    }

    #[test]
    fn only_outputs_that_are_on_are_listed() {
        let outputs = br#"[
          {"name": "eDP-1", "active": true, "scale": 1.5, "transform": "90",
           "rect": {"x": 0, "y": 0, "width": 1200, "height": 1920}},
          {"name": "DP-1", "active": false, "scale": -1.0,
           "rect": {"x": 0, "y": 0, "width": 0, "height": 0}}
        ]"#;
        let outputs = parse_outputs(outputs).expect("parse Sway outputs");
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].place(), [0, 0, 1200, 1920]);
        assert_eq!(outputs[0].scale, 1.5);
        assert_eq!(outputs[0].transform.as_deref(), Some("90"));
    }
}
