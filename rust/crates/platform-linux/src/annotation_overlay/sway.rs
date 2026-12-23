//! Drawings on Sway, in layer surfaces of Pincer's own.
//!
//! A layer surface is above every window, takes no input here, and has a fixed
//! place on one output. So the thread moves a drawing's surface with the marked
//! window and cuts away what other windows cover. A window across two outputs
//! has a surface on each, with that output's part.
//!
//! Sway reports no event when a floating window is moved, so the thread asks
//! for the window tree while something is drawn: 20 times a second, and more
//! often while a drawing moves. It ends with the last drawing.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use cursor_overlay::annotation::{FocusRule, Mark};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy as _, QueueHandle};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use super::owner::{self, Command, Serve, FOCUS_SETTLE};
use super::{covers, drawing_area, uncovered, visibility, Focused, Run, Shown, Target, Visibility};
use crate::wayland::sway_ipc::{Ipc, Output, Window};

/// Name of the surfaces, which `swaymsg -t get_outputs` lists.
const NAMESPACE: &str = "pincer-screen-annotation";

/// How often the window tree is read, and while a drawing moves.
const TICK: Duration = Duration::from_millis(50);
const MOVING_TICK: Duration = Duration::from_millis(12);
/// How long after its last step a drawing counts as moving.
const MOVING: Duration = Duration::from_millis(500);

/// Whether this is a Sway session.
pub(super) fn available() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && Ipc::connect().is_ok_and(|mut sway| sway.outputs().is_ok())
}

/// Connect to Sway, as a Wayland client and to its IPC socket.
pub(super) fn open(_wake: &UnixStream) -> Result<Serve> {
    let mut board = Board::open()?;
    // Sway removes the surfaces with the connection.
    Ok(Box::new(move |commands, woken| {
        board.serve(commands, woken)
    }))
}

/// One session's drawing.
struct Drawing {
    marked: u64,
    /// Size of the marked window when the drawing was made.
    size: (u32, u32),
    marks: Vec<Mark>,
    /// The drawing's place in the marked window, `[x, y, width, height]`.
    area: [i32; 4],
    /// Its painted pixels at scale 1, for [`Visibility`].
    ink: Vec<Run>,
    focus: FocusRule,
    /// Since when a third window has had the focus.
    left_at: Option<Instant>,
    /// Its surfaces, by output name.
    surfaces: BTreeMap<String, Surface>,
}

/// What a surface shows.
#[derive(Clone, PartialEq)]
struct Look {
    scale: f64,
    /// Cut away, in the surface's own pixels.
    cuts: Vec<[i32; 4]>,
}

/// A drawing's surface on one output.
struct Surface {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: WpViewport,
    /// Its place on the output, in logical pixels.
    at: (i32, i32),
    look: Option<Look>,
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.viewport.destroy();
        self.layer.destroy();
        self.surface.destroy();
    }
}

/// The Wayland objects the thread uses.
#[derive(Default)]
struct Globals {
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    layers: Option<ZwlrLayerShellV1>,
    viewporter: Option<WpViewporter>,
    /// By registry name, with the name Sway knows them by.
    outputs: BTreeMap<u32, (WlOutput, String)>,
    /// Surfaces that Sway has given their size, so they can take a picture.
    configured: Vec<ZwlrLayerSurfaceV1>,
    /// Surfaces that Sway has closed, as when their output goes.
    closed: Vec<ZwlrLayerSurfaceV1>,
}

/// The owner thread's connections and drawings.
struct Board {
    conn: Connection,
    queue: EventQueue<Globals>,
    globals: Globals,
    sway: Ipc,
    drawings: BTreeMap<String, Drawing>,
    holds: usize,
    moved_at: Option<Instant>,
}

impl Board {
    fn open() -> Result<Self> {
        let conn = Connection::connect_to_env().context("cannot connect to Sway")?;
        let mut queue = conn.new_event_queue::<Globals>();
        conn.display().get_registry(&queue.handle(), ());
        let mut globals = Globals::default();
        queue.roundtrip(&mut globals)?;
        queue.roundtrip(&mut globals)?; // outputs report their names
        Ok(Self {
            conn,
            queue,
            globals,
            sway: Ipc::connect()?,
            drawings: BTreeMap::new(),
            holds: 0,
            moved_at: None,
        })
    }

    fn serve(&mut self, commands: &mpsc::Receiver<Command>, woken: &mut UnixStream) -> Result<()> {
        loop {
            let mut drained = [0u8; 64];
            while matches!(woken.read(&mut drained), Ok(read) if read > 0) {}
            loop {
                match commands.try_recv() {
                    Ok(command) => self.handle(command)?,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            self.refresh()?;
            if self.drawings.is_empty() && self.holds == 0 {
                return Ok(());
            }
            self.wait(woken)?;
        }
    }

    /// Sleep until the next look at the window tree, a command, or an event.
    fn wait(&mut self, woken: &UnixStream) -> Result<()> {
        self.conn.flush()?;
        let moving = self.moved_at.is_some_and(|at| at.elapsed() < MOVING);
        let tick = if moving { MOVING_TICK } else { TICK };
        let Some(reading) = self.queue.prepare_read() else {
            self.queue.dispatch_pending(&mut self.globals)?;
            return Ok(());
        };
        let poll = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [
            poll(reading.connection_fd().as_raw_fd()),
            poll(woken.as_raw_fd()),
        ];
        // SAFETY: `fds` holds two valid entries for descriptors that outlive the call.
        let ready = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                tick.as_millis() as i32,
            )
        };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
        if ready > 0 && fds[0].revents != 0 {
            reading.read()?;
        } else {
            drop(reading);
        }
        self.queue.dispatch_pending(&mut self.globals)?;
        Ok(())
    }

    fn handle(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Show {
                session,
                target,
                marks,
                add,
                reply,
            } => {
                let shown = self.show(session, target, marks, add);
                if shown.is_err() {
                    // With Sway gone this ends the thread unanswered, and the
                    // caller asks a new one.
                    self.queue.roundtrip(&mut self.globals)?;
                }
                // Before the answer: a capture may be the caller's next step.
                owner::count(self.drawings.len());
                let _ = reply.send(shown);
            }
            Command::Clear { session, reply } => {
                let removed = self.drawings.remove(&session).is_some();
                owner::count(self.drawings.len());
                self.queue.roundtrip(&mut self.globals)?;
                if let Some(reply) = reply {
                    let _ = reply.send(removed);
                }
            }
            Command::Hold { reply } => {
                self.holds += 1;
                for drawing in self.drawings.values_mut() {
                    drawing.surfaces.clear();
                }
                // Sway takes a capture with its next frame, which no longer
                // has the surfaces once it has answered.
                self.queue.roundtrip(&mut self.globals)?;
                let _ = reply.send(());
            }
            Command::Release => self.holds = self.holds.saturating_sub(1),
        }
        Ok(())
    }

    fn show(
        &mut self,
        session: String,
        target: Target,
        mut marks: Vec<Mark>,
        add: bool,
    ) -> Result<Shown> {
        let Target {
            window_id: marked,
            size,
            ..
        } = target;
        let earlier = self
            .drawings
            .get(&session)
            .filter(|earlier| add && earlier.marked == marked && earlier.size == size);
        let added = earlier.is_some();
        if let Some(earlier) = earlier {
            marks.splice(0..0, earlier.marks.iter().cloned());
        }
        let area = drawing_area(&marks, size)
            .ok_or_else(|| anyhow!("no part of the drawing is inside window {marked}"))?;
        let picture = super::picture(&marks, area, 1.0)?;
        let (runs, _) = crate::overlay::visible_shape_and_pixels(&picture, true);
        let windows = self.sway.windows()?;
        let outputs = self.sway.outputs()?;
        let focused = windows.iter().find(|window| window.focused);
        let mut drawing = Drawing {
            marked,
            size,
            marks: marks.clone(),
            area,
            ink: runs.iter().map(Run::from).collect(),
            focus: FocusRule {
                marked,
                at_draw: focused.map(|window| window.id),
            },
            left_at: None,
            surfaces: BTreeMap::new(),
        };
        // Its size counts the title bar while it is hidden, so the marks cannot
        // be placed and the drawing would end once the window shows.
        if windows.iter().any(|it| it.id == marked && !it.visible) {
            bail!(
                "window {marked} is on another workspace, in the scratchpad or behind another \
                 tab; show it with bring_to_front first"
            );
        }
        let Some(visibility) = self.place(&mut drawing, &windows, &outputs)? else {
            bail!("window {marked} closed or changed size while it was drawn on");
        };
        // The earlier drawing goes with its surfaces once the new one is up,
        // so redrawing does not flash.
        self.queue.roundtrip(&mut self.globals)?;
        self.drawings.insert(session, drawing);
        self.queue.roundtrip(&mut self.globals)?;
        Ok(Shown {
            marks,
            area,
            visibility,
            focused: focused.map(|window| Focused {
                window_id: Some(window.id),
                title: Some(window.title.clone()),
            }),
            added,
        })
    }

    /// Bring every drawing in line with the screen and end the ones that are over.
    fn refresh(&mut self) -> Result<()> {
        if self.drawings.is_empty() {
            return Ok(());
        }
        let windows = self.sway.windows()?;
        let outputs = self.sway.outputs()?;
        let focused = windows.iter().find(|window| window.focused);
        let focused = focused.map(|window| window.id);
        let now = Instant::now();
        let mut drawings = std::mem::take(&mut self.drawings);
        let mut failed = None;
        drawings.retain(|_, drawing| {
            drawing.left_at = drawing
                .focus
                .ends(focused)
                .then(|| drawing.left_at.unwrap_or(now));
            let left = drawing
                .left_at
                .is_some_and(|since| now >= since + FOCUS_SETTLE);
            !left
                && match self.place(drawing, &windows, &outputs) {
                    Ok(place) => place.is_some(),
                    Err(error) => {
                        failed = Some(error);
                        false
                    }
                }
        });
        self.drawings = drawings;
        self.globals.closed.clear();
        owner::count(self.drawings.len());
        self.conn.flush()?;
        failed.map_or(Ok(()), Err)
    }

    /// Put the drawing where its window is and show the parts that are not
    /// covered. `None` when the marked window is gone or changed size.
    fn place(
        &mut self,
        drawing: &mut Drawing,
        windows: &[Window],
        outputs: &[Output],
    ) -> Result<Option<Visibility>> {
        let Some(marked) = windows.iter().find(|window| window.id == drawing.marked) else {
            return Ok(None);
        };
        // Sway counts the title bar into a hidden window's size.
        if marked.visible && (marked.width, marked.height) != drawing.size {
            return Ok(None);
        }
        drawing
            .surfaces
            .retain(|_, surface| !self.globals.closed.contains(&surface.layer));
        let above = windows_above(marked, windows);
        let place = [
            marked.x + drawing.area[0],
            marked.y + drawing.area[1],
            drawing.area[2],
            drawing.area[3],
        ];
        let mut seen = Vec::new();
        for output in outputs {
            let Some(look) = look(place, output, &above).filter(|_| marked.visible) else {
                drawing.surfaces.remove(&output.name);
                continue;
            };
            let one = Look {
                scale: 1.0,
                cuts: cuts(place, output.place(), 1.0, &above),
            };
            seen.extend(uncovered(&drawing.ink, &one.cuts));
            if self.holds > 0 {
                continue;
            }
            let [left, top, ..] = output.place();
            let at = (place[0] - left, place[1] - top);
            self.put(drawing, output, at, look)?;
        }
        drawing
            .surfaces
            .retain(|name, _| outputs.iter().any(|output| output.name == *name));
        Ok(Some(visibility(&drawing.ink, &seen)))
    }

    /// Show `drawing` at `at` on `output`, with `look`.
    fn put(
        &mut self,
        drawing: &mut Drawing,
        output: &Output,
        at: (i32, i32),
        look: Look,
    ) -> Result<()> {
        if !drawing.surfaces.contains_key(&output.name) {
            let Some(surface) = self.create(&output.name, at, drawing.area)? else {
                return Ok(()); // The output has only just come or gone.
            };
            drawing.surfaces.insert(output.name.clone(), surface);
        }
        let Some(surface) = drawing.surfaces.get_mut(&output.name) else {
            return Ok(());
        };
        let moved = surface.at != at;
        if moved {
            surface.layer.set_margin(at.1, 0, 0, at.0);
            surface.at = at;
            self.moved_at = Some(Instant::now());
        }
        let changed = surface.look.as_ref() != Some(&look);
        if changed {
            let mut picture = super::picture(&drawing.marks, drawing.area, look.scale)?;
            cut(&mut picture, &look.cuts);
            let buffer = self.globals.buffer(&picture, &self.queue.handle())?;
            surface.surface.attach(Some(&buffer), 0, 0);
            surface.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            surface.look = Some(look);
        }
        if moved || changed {
            surface.surface.commit();
        }
        Ok(())
    }

    /// A surface of `area`'s size on the output called `output`, ready for its
    /// first picture. `None` when Sway offers no such output now.
    fn create(&mut self, output: &str, at: (i32, i32), area: [i32; 4]) -> Result<Option<Surface>> {
        let handle = self.queue.handle();
        let globals = &self.globals;
        let (Some(compositor), Some(layers), Some(viewporter)) =
            (&globals.compositor, &globals.layers, &globals.viewporter)
        else {
            bail!("Sway offers no layer surfaces");
        };
        let Some((on, _)) = globals.outputs.values().find(|(_, name)| name == output) else {
            return Ok(None);
        };
        let surface = compositor.create_surface(&handle, ());
        let layer = layers.get_layer_surface(
            &surface,
            Some(on),
            Layer::Overlay,
            NAMESPACE.to_owned(),
            &handle,
            (),
        );
        layer.set_anchor(Anchor::Top | Anchor::Left);
        layer.set_size(area[2] as u32, area[3] as u32);
        layer.set_margin(at.1, 0, 0, at.0);
        // Placed on the whole output, bars included, and moving nothing.
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        let nowhere = compositor.create_region(&handle, ());
        surface.set_input_region(Some(&nowhere));
        nowhere.destroy();
        let viewport = viewporter.get_viewport(&surface, &handle, ());
        viewport.set_destination(area[2], area[3]);
        surface.commit();
        self.globals.configured.clear();
        let surface = Surface {
            surface,
            layer,
            viewport,
            at,
            look: None,
        };
        for _ in 0..10 {
            self.queue.roundtrip(&mut self.globals)?;
            if self.globals.configured.contains(&surface.layer) {
                return Ok(Some(surface));
            }
            if self.globals.closed.contains(&surface.layer) {
                return Ok(None);
            }
        }
        bail!("Sway did not place the drawing's surface")
    }
}

/// The boxes, in logical desktop pixels, of the windows that can cover `marked`.
fn windows_above(marked: &Window, windows: &[Window]) -> Vec<[i32; 4]> {
    windows
        .iter()
        .filter(|window| window.visible && window.id != marked.id)
        // Only its own dialogs are still visible with a fullscreen window.
        .filter(|window| marked.fullscreen || window.stacking > marked.stacking)
        .map(|window| window.frame)
        .collect()
}

/// What of a drawing at `place` on the desktop is seen on `output`, or `None`
/// when it is not on that output.
fn look(place: [i32; 4], output: &Output, above: &[[i32; 4]]) -> Option<Look> {
    let on = output.place();
    let apart = place[0] >= on[0] + on[2]
        || place[1] >= on[1] + on[3]
        || place[0] + place[2] <= on[0]
        || place[1] + place[3] <= on[1];
    (!apart).then(|| Look {
        scale: output.scale,
        cuts: cuts(place, on, output.scale, above),
    })
}

/// The parts of a drawing at `place` that the windows `above` cover, or that
/// are outside the output at `on`, in its pixels at `scale`.
fn cuts(place: [i32; 4], on: [i32; 4], scale: f64, above: &[[i32; 4]]) -> Vec<[i32; 4]> {
    let [x, y, w, h] = place;
    let (right, bottom) = (on[0] + on[2], on[1] + on[3]);
    let outside = [
        [x, y, on[0] - x, h],
        [x, y, w, on[1] - y],
        [right, y, x + w - right, h],
        [x, bottom, w, y + h - bottom],
    ];
    let boxes = above
        .iter()
        .copied()
        .chain(outside)
        .filter(|[bx, by, bw, bh]| {
            *bw > 0 && *bh > 0 && *bx < x + w && *by < y + h && bx + bw > x && by + bh > y
        })
        .map(|value| value.map(f64::from));
    covers(boxes, (f64::from(x), f64::from(y)), scale, [0; 4])
}

/// Make the `cuts` of `picture` transparent.
fn cut(picture: &mut tiny_skia::Pixmap, cuts: &[[i32; 4]]) {
    let (width, height) = (picture.width() as i32, picture.height() as i32);
    for [x, y, w, h] in cuts {
        let (from, to) = ((*x).clamp(0, width), (x + w).clamp(0, width));
        for row in (*y).clamp(0, height)..(y + h).clamp(0, height) {
            let start = (row * width) as usize;
            picture.data_mut()[(start + from as usize) * 4..(start + to as usize) * 4].fill(0);
        }
    }
}

impl Globals {
    /// `picture` as a buffer that Sway can read.
    fn buffer(&self, picture: &tiny_skia::Pixmap, handle: &QueueHandle<Self>) -> Result<WlBuffer> {
        let shm = self
            .shm
            .as_ref()
            .ok_or_else(|| anyhow!("Sway offers no shared memory"))?;
        let pixels: Vec<u8> = picture
            .data()
            .chunks_exact(4)
            .flat_map(|pixel| [pixel[2], pixel[1], pixel[0], pixel[3]])
            .collect();
        let memory = crate::wayland::shared_memory(&pixels)?;
        let (width, height) = (picture.width() as i32, picture.height() as i32);
        let pool = shm.create_pool(memory.as_fd(), pixels.len() as i32, handle, ());
        let format = wl_shm::Format::Argb8888;
        let buffer = pool.create_buffer(0, width, height, width * 4, format, handle, ());
        pool.destroy();
        Ok(buffer)
    }
}

impl Dispatch<WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == WlCompositor::interface().name {
                    state.compositor = Some(registry.bind(name, version.min(4), handle, ()));
                } else if interface == WlShm::interface().name {
                    state.shm = Some(registry.bind(name, 1, handle, ()));
                } else if interface == ZwlrLayerShellV1::interface().name {
                    state.layers = Some(registry.bind(name, version.min(4), handle, ()));
                } else if interface == WpViewporter::interface().name {
                    state.viewporter = Some(registry.bind(name, 1, handle, ()));
                } else if interface == WlOutput::interface().name && version >= 4 {
                    let output = registry.bind(name, 4, handle, name);
                    state.outputs.insert(name, (output, String::new()));
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some((output, _)) = state.outputs.remove(&name) {
                    output.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for Globals {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            if let Some(output) = state.outputs.get_mut(global) {
                output.1 = name;
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Globals {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                if !state.configured.contains(layer) {
                    state.configured.push(layer.clone());
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed.push(layer.clone()),
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, ()> for Globals {
    fn event(
        _: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
        }
    }
}

wayland_client::delegate_noop!(Globals: ignore WlCompositor);
wayland_client::delegate_noop!(Globals: ignore WlSurface);
wayland_client::delegate_noop!(Globals: ignore WlRegion);
wayland_client::delegate_noop!(Globals: ignore WlShm);
wayland_client::delegate_noop!(Globals: ignore WlShmPool);
wayland_client::delegate_noop!(Globals: ignore ZwlrLayerShellV1);
wayland_client::delegate_noop!(Globals: ignore WpViewporter);
wayland_client::delegate_noop!(Globals: ignore WpViewport);

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, stacking: u32, frame: [i32; 4]) -> Window {
        Window {
            id,
            pid: 1,
            title: String::new(),
            app_id: String::new(),
            x: frame[0],
            y: frame[1],
            width: frame[2] as u32,
            height: frame[3] as u32,
            content_x: 0,
            content_y: 0,
            content_width: frame[2] as u32,
            content_height: frame[3] as u32,
            frame,
            stacking,
            native: true,
            focused: false,
            visible: true,
            fullscreen: false,
        }
    }

    #[test]
    fn only_what_is_above_the_window_covers_it() {
        let (tiled, low, high) = ([0, 0, 800, 600], [10, 10, 50, 50], [40, 40, 50, 50]);
        let mut windows = [window(1, 0, tiled), window(2, 1, low), window(3, 2, high)];
        let above = |id: usize, windows: &[Window]| windows_above(&windows[id - 1], windows);
        assert_eq!(above(1, &windows), [low, high]);
        assert_eq!(above(2, &windows), [high]);
        assert!(above(3, &windows).is_empty());
        windows[2].visible = false;
        assert!(above(2, &windows).is_empty(), "on another workspace");
        // Of the windows below a floating one that went fullscreen, only its
        // own dialogs stay visible, and those are above it.
        windows[0].visible = false;
        windows[2].visible = true;
        windows[2].fullscreen = true;
        assert_eq!(above(3, &windows), [low]);
    }

    #[test]
    fn a_drawing_is_cut_at_covers_and_at_the_edge_of_its_output() {
        // 100x50 at (750, 20), over the right edge of an 800 wide output.
        let (place, on) = ([750, 20, 100, 50], [0, 0, 800, 600]);
        assert_eq!(cuts(place, on, 1.0, &[]), [[50, 0, 50, 50]]);
        assert_eq!(
            cuts(place, on, 1.5, &[[700, 60, 60, 300], [0, 0, 10, 10]]),
            [[-75, 60, 90, 450], [75, 0, 75, 75]]
        );
        let mut picture = tiny_skia::Pixmap::new(4, 2).unwrap();
        picture.data_mut().fill(255);
        cut(&mut picture, &[[-3, 1, 5, 9], [3, -1, 9, 2]]);
        let alpha: Vec<u8> = picture.pixels().iter().map(|pixel| pixel.alpha()).collect();
        assert_eq!(alpha, [255, 255, 255, 0, 0, 0, 255, 255]);
    }
}
