//! Drawings in X11 windows, on an X server or on KWin's XWayland.
//!
//! A drawing is shown in an override-redirect, click-through window of its
//! own, no larger than the drawing and never outside the marked window. One
//! thread owns those windows and keeps them true to the screen. KWin paints
//! override-redirect windows above every managed window, whatever their X
//! stacking order is, so stacking alone would leave a drawing on top of a
//! window that covers it. The thread cuts the covered parts away instead.
//!
//! The focus, the stacking and the virtual desktops come from the window
//! manager's X properties. On a Wayland session those leave out the native
//! Wayland windows, so there KWin itself reports them
//! ([`crate::wayland::kwin_feed`]).
//!
//! The thread waits for X events, commands and KWin's reports, does no work in
//! between, and ends with the last drawing.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use cursor_overlay::annotation::{FocusRule, Mark};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ImageFormat, MapState, PropMode,
    Rectangle, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::owner::{self, Command, Serve, FOCUS_SETTLE};
use super::{covers, drawing_area, uncovered, visibility, Focused, Run, Shown, Visibility};
use crate::wayland::kwin_feed::{WindowFeed, Windows};

/// Title of the drawing windows. Window and popup listings leave out
/// `Pincer.` windows that name no process.
const TITLE: &[u8] = b"Pincer.ScreenAnnotation";

/// How long a new drawing waits until KWin's window list and the X server's
/// are from the same moment.
const MATCH_TIMEOUT: Duration = Duration::from_millis(500);

/// Time the windows under a drawing get to repaint, where no compositing
/// manager kept their pixels, before a capture reads the screen.
const HIDE_SETTLE: Duration = Duration::from_millis(50);

/// Longest wait for a compositing manager to take a hidden drawing off the
/// screen. Reached only when it is stuck, or when what is under the drawing
/// has the drawing's color.
const GONE_TIMEOUT: Duration = Duration::from_millis(500);

/// Whether a compositing manager was running when the last drawing appeared.
static COMPOSITED: AtomicBool = AtomicBool::new(false);

/// Take the drawings off the screen for a capture an agent will read, so it
/// does not mistake its own ink for the app's content. `reads_screen` says the
/// capture reads the screen; one that reads a window's own pixels sees a
/// drawing only when no compositing manager runs. `None` when nothing had to
/// be hidden. Blocking.
pub(super) fn hide_for_capture(reads_screen: bool) -> Option<owner::HiddenForCapture> {
    if !reads_screen && COMPOSITED.load(Ordering::Acquire) {
        return None;
    }
    owner::hide_for_capture()
}

/// Connect to the X server, and to KWin on a Wayland session.
pub(super) fn open(wake: &UnixStream) -> Result<Serve> {
    let mut board = Board::open(wake)?;
    // The server destroys the windows with the connection.
    Ok(Box::new(move |commands, woken| {
        board.serve(commands, woken)
    }))
}

x11rb::atom_manager! {
    /// The window manager's state the thread follows.
    Atoms: AtomsCookie {
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST_STACKING,
        _NET_CURRENT_DESKTOP,
        _NET_WM_DESKTOP,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_UTILITY,
        WM_STATE,
    }
}

/// One session's drawing.
struct Drawing {
    window: Window,
    marked: Window,
    /// Size of the marked window when the drawing was made.
    marked_size: (u16, u16),
    marks: Vec<Mark>,
    /// The drawing window inside the marked window, `[x, y, width, height]`.
    area: [i32; 4],
    /// The painted pixels, inside the drawing window.
    ink: Vec<Run>,
    /// The marked window's id in KWin's list, on a Wayland session.
    kwin_id: Option<u64>,
    focus: FocusRule,
    /// Since when a third window has had the focus.
    left_at: Option<Instant>,
    placed_at: Option<(i32, i32)>,
    shaped: Vec<Run>,
    mapped: bool,
}

/// The owner thread's connection and drawings.
struct Board {
    conn: RustConnection,
    root: Window,
    screen_num: usize,
    atoms: Atoms,
    argb: Option<(u32, u8, u32)>,
    /// The windows as KWin reports them, on a Wayland session.
    kwin: Option<WindowFeed>,
    drawings: BTreeMap<String, Drawing>,
    holds: usize,
}

impl Board {
    /// `wake` is written to when KWin reports a change.
    fn open(wake: &UnixStream) -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None).context("cannot connect to the X display")?;
        let screen = conn.setup().roots[screen_num].clone();
        let atoms = Atoms::new(&conn)?.reply()?;
        let argb = match crate::overlay::find_argb_visual(&conn, &screen) {
            Some((visual, depth, _)) => {
                let colormap = conn.generate_id()?;
                conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual)?
                    .check()?;
                Some((visual, depth, colormap))
            }
            None => None,
        };
        // Focus, stacking and desktop changes arrive as root properties;
        // moves and closes of window frames as events of the root's children.
        conn.change_window_attributes(
            screen.root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()?;
        let kwin = std::env::var_os("WAYLAND_DISPLAY")
            .map(|_| WindowFeed::start(wake.try_clone()?))
            .transpose()?;
        Ok(Self {
            conn,
            root: screen.root,
            screen_num,
            atoms,
            argb,
            kwin,
            drawings: BTreeMap::new(),
            holds: 0,
        })
    }

    fn serve(&mut self, commands: &mpsc::Receiver<Command>, woken: &mut UnixStream) -> Result<()> {
        loop {
            // Everything queued first: events read while a request waited for
            // its reply are in the connection's own queue, not on the socket.
            let mut changed = false;
            while let Some(event) = self.conn.poll_for_event()? {
                changed |= self.concerns_a_drawing(&event);
            }
            let mut drained = [0u8; 64];
            while matches!(woken.read(&mut drained), Ok(read) if read > 0) {}
            changed |= self.kwin.as_ref().is_some_and(WindowFeed::take_changed);
            loop {
                match commands.try_recv() {
                    Ok(command) => self.handle(command)?,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            let settled = self.next_deadline().is_some_and(|at| at <= Instant::now());
            if changed || settled {
                self.refresh()?;
            }
            self.conn.flush()?;
            // The next drawing starts a new thread, so with none on the screen
            // nothing wakes up for the desktop's events.
            if self.drawings.is_empty() && self.holds == 0 {
                return Ok(());
            }
            if let Some(event) = self.conn.poll_for_event()? {
                if self.concerns_a_drawing(&event) {
                    self.refresh()?;
                    self.conn.flush()?;
                }
                continue;
            }
            self.wait(woken)?;
        }
    }

    /// Sleep until an X event, a command or the next focus deadline.
    fn wait(&self, woken: &UnixStream) -> Result<()> {
        let timeout = self.next_deadline().map_or(-1, |at| {
            let left = at.saturating_duration_since(Instant::now());
            i32::try_from(left.as_millis() + 1).unwrap_or(i32::MAX)
        });
        let poll = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [
            poll(self.conn.stream().as_raw_fd()),
            poll(woken.as_raw_fd()),
        ];
        // SAFETY: `fds` holds two valid entries for descriptors that outlive the call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.drawings
            .values()
            .filter_map(|drawing| drawing.left_at)
            .min()
            .map(|since| since + FOCUS_SETTLE)
    }

    /// Whether `event` can change where, or whether, a drawing shows. The
    /// thread's own windows and requests report events too.
    fn concerns_a_drawing(&self, event: &Event) -> bool {
        let own = |window: Window| self.drawings.values().any(|d| d.window == window);
        match event {
            Event::PropertyNotify(event) => {
                [
                    self.atoms._NET_ACTIVE_WINDOW,
                    self.atoms._NET_CLIENT_LIST_STACKING,
                    self.atoms._NET_CURRENT_DESKTOP,
                    self.atoms._NET_WM_DESKTOP,
                    self.atoms._NET_WM_STATE,
                    self.atoms.WM_STATE,
                ]
                .contains(&event.atom)
                    && !self.drawings.is_empty()
            }
            Event::ConfigureNotify(event) => !own(event.window),
            Event::MapNotify(event) => !own(event.window),
            Event::UnmapNotify(event) => !own(event.window),
            Event::DestroyNotify(event) => !own(event.window),
            Event::ReparentNotify(event) => !own(event.window),
            _ => false,
        }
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
                let shown = Window::try_from(target.window_id)
                    .context("window_id is not an X11 window id")
                    .and_then(|marked| self.show(session, marked, marks, add));
                if shown.is_err() {
                    // With the X server gone this ends the thread unanswered,
                    // and the caller asks a new one.
                    self.conn.sync()?;
                }
                // Before the answer: a capture may be the caller's next step.
                self.count();
                let _ = reply.send(shown);
            }
            Command::Clear { session, reply } => {
                let removed = self.remove(&session)?;
                self.count();
                if let Some(reply) = reply {
                    self.conn.sync()?;
                    let _ = reply.send(removed);
                }
            }
            Command::Hold { reply } => {
                let shown = self.sample_ink()?;
                self.holds += 1;
                self.refresh()?;
                self.wait_until_gone(&shown)?;
                let _ = reply.send(());
            }
            Command::Release => {
                self.holds = self.holds.saturating_sub(1);
                self.refresh()?;
            }
        }
        Ok(())
    }

    /// Tell callers how many drawings there are.
    fn count(&self) {
        owner::count(self.drawings.len());
    }

    /// A few screen pixels inside each shown drawing, with their colors.
    fn sample_ink(&self) -> Result<Vec<(i16, i16, u32)>> {
        let mut samples = Vec::new();
        for drawing in self.drawings.values().filter(|drawing| drawing.mapped) {
            let Some((x, y)) = drawing.placed_at else {
                continue;
            };
            let step = drawing.shaped.len().div_ceil(8).max(1);
            for run in drawing.shaped.iter().step_by(step) {
                let at = (
                    x + i32::from(run.x) + i32::from(run.width / 2),
                    y + i32::from(run.y),
                );
                let (Ok(x), Ok(y)) = (i16::try_from(at.0), i16::try_from(at.1)) else {
                    continue;
                };
                if let Some(color) = self.screen_pixel(x, y)? {
                    samples.push((x, y, color));
                }
            }
        }
        Ok(samples)
    }

    /// The color on the screen at `x`, `y`, or `None` off its edge.
    fn screen_pixel(&self, x: i16, y: i16) -> Result<Option<u32>> {
        let image = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, 1, 1, !0)?
            .reply();
        Ok(answered(image)?
            .and_then(|image| image.data.first_chunk().copied())
            .map(|pixel| u32::from_ne_bytes(pixel) & 0x00ff_ffff))
    }

    /// Wait until the just hidden drawings, which had `ink` on the screen, are
    /// off it. A compositing manager removes them with its next frame, however
    /// late that is.
    fn wait_until_gone(&self, ink: &[(i16, i16, u32)]) -> Result<()> {
        self.conn.sync()?;
        if ink.is_empty() {
            return Ok(());
        }
        if !COMPOSITED.load(Ordering::Acquire) {
            std::thread::sleep(HIDE_SETTLE);
            return Ok(());
        }
        let end = Instant::now() + GONE_TIMEOUT;
        loop {
            let mut left = 0;
            for (x, y, color) in ink {
                left += usize::from(self.screen_pixel(*x, *y)? == Some(*color));
            }
            // Some of what is under it may have its color.
            if left * 2 <= ink.len() || Instant::now() >= end {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn show(
        &mut self,
        session: String,
        marked: Window,
        mut marks: Vec<Mark>,
        add: bool,
    ) -> Result<Shown> {
        let size = self
            .size_of(marked)?
            .ok_or_else(|| anyhow!("window {marked} is closed"))?;
        let earlier = self
            .drawings
            .get(&session)
            .filter(|earlier| add && earlier.marked == marked && earlier.marked_size == size);
        let added = earlier.is_some();
        if let Some(earlier) = earlier {
            marks.splice(0..0, earlier.marks.iter().cloned());
        }
        let area = drawing_area(&marks, (size.0.into(), size.1.into()))
            .ok_or_else(|| anyhow!("no part of the drawing is inside window {marked}"))?;
        let composited = crate::overlay::x11_compositor_present(&self.conn, self.screen_num);
        COMPOSITED.store(composited, Ordering::Release);

        let kwin_id = match &self.kwin {
            Some(feed) => Some(self.kwin_id_of(feed, marked)?),
            None => None,
        };
        let pixmap = super::picture(&marks, area, 1.0)?;
        let (window, ink) = self.create_window(&pixmap, composited)?;
        // Told about moves, closes and state changes of the marked window.
        self.conn.change_window_attributes(
            marked,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
        )?;
        let focused = self.active_window()?;
        // The new drawing goes up before the earlier one comes down, so
        // redrawing does not flash.
        let mut drawing = Drawing {
            window,
            marked,
            marked_size: size,
            marks: marks.clone(),
            area,
            ink,
            kwin_id,
            focus: FocusRule {
                marked: kwin_id.unwrap_or(u64::from(marked)),
                at_draw: focused,
            },
            left_at: None,
            placed_at: None,
            shaped: Vec::new(),
            mapped: false,
        };
        let Some(visibility) = self.place(&mut drawing)? else {
            self.discard(&drawing)?;
            bail!("window {marked} closed or changed size while it was drawn on");
        };
        if let Some(earlier) = self.drawings.insert(session, drawing) {
            self.discard(&earlier)?;
        }
        self.conn.sync()?;
        Ok(Shown {
            marks,
            area,
            visibility,
            focused: focused.map(|focused| self.describe(focused)),
            added,
        })
    }

    /// Create the unmapped, click-through window for `pixmap` and give it the
    /// pixels as its background, which the server repaints by itself. Returns
    /// it with the runs of its painted pixels.
    fn create_window(
        &self,
        pixmap: &tiny_skia::Pixmap,
        composited: bool,
    ) -> Result<(Window, Vec<Run>)> {
        let screen = &self.conn.setup().roots[self.screen_num];
        // Without a compositing manager nothing blends alpha, so the window
        // is opaque and its shape alone decides what shows.
        let (visual, depth, colormap) = match self.argb.filter(|_| composited) {
            Some(argb) => argb,
            None => (
                screen.root_visual,
                screen.root_depth,
                screen.default_colormap,
            ),
        };
        if !matches!(depth, 24 | 32) {
            bail!("drawings need a 24-bit X screen; this one has {depth} bits");
        }
        let blended = composited && depth == 32;
        let (ink, pixels) = crate::overlay::visible_shape_and_pixels(pixmap, blended);
        let ink = ink.iter().map(Run::from).collect();
        let Some((bounds, bgra)) = pixels else {
            bail!("the drawing has no visible pixels");
        };
        let (width, height) = (
            u16::try_from(pixmap.width())?,
            u16::try_from(pixmap.height())?,
        );
        let content = self.conn.generate_id()?;
        self.conn
            .create_pixmap(depth, content, self.root, width, height)?
            .check()?;
        let gc = self.conn.generate_id()?;
        self.conn
            .create_gc(gc, content, &CreateGCAux::new().foreground(0))?;
        self.conn.poly_fill_rectangle(
            content,
            gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width,
                height,
            }],
        )?;
        // As many rows per request as the server takes.
        let stride = usize::from(bounds.width) * 4;
        let rows = ((self.conn.maximum_request_bytes() - 64) / stride).clamp(1, 1024);
        for (chunk, pixels) in bgra.chunks(stride * rows).enumerate() {
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                content,
                gc,
                bounds.width,
                u16::try_from(pixels.len() / stride)?,
                bounds.x,
                bounds.y + i16::try_from(chunk * rows)?,
                0,
                depth,
                pixels,
            )?;
        }
        let window = self.conn.generate_id()?;
        self.conn
            .create_window(
                depth,
                window,
                self.root,
                0,
                0,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &CreateWindowAux::new()
                    .background_pixmap(content)
                    .border_pixel(0)
                    .colormap(colormap)
                    .override_redirect(1)
                    .event_mask(EventMask::NO_EVENT),
            )?
            .check()?;
        self.conn.free_gc(gc)?;
        self.conn.free_pixmap(content)?;
        self.conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            TITLE,
        )?;
        // KWin fades other override-redirect windows in and out, which would
        // leave a removed drawing on the screen for another 600 ms.
        self.conn.change_property32(
            PropMode::REPLACE,
            window,
            self.atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[self.atoms._NET_WM_WINDOW_TYPE_UTILITY],
        )?;
        // Before the first map: a window that took input would sit between
        // the user and the control the drawing points at.
        crate::overlay::clear_x11_overlay_input_shape(&self.conn, window)?;
        Ok((window, ink))
    }

    /// Bring every drawing in line with the screen and end the ones that are over.
    fn refresh(&mut self) -> Result<()> {
        if self.drawings.is_empty() {
            return Ok(());
        }
        let focused = self.active_window()?;
        let now = Instant::now();
        let mut drawings = std::mem::take(&mut self.drawings);
        let mut over = Vec::new();
        for (session, drawing) in &mut drawings {
            drawing.left_at = drawing
                .focus
                .ends(focused)
                .then(|| drawing.left_at.unwrap_or(now));
            let left = drawing
                .left_at
                .is_some_and(|since| now >= since + FOCUS_SETTLE);
            if left || self.place(drawing)?.is_none() {
                over.push(session.clone());
            }
        }
        self.drawings = drawings;
        for session in over {
            self.remove(&session)?;
        }
        self.count();
        Ok(())
    }

    /// Put the drawing where its window is and show the parts that are not
    /// covered. `None` when the marked window is gone or changed size.
    fn place(&self, drawing: &mut Drawing) -> Result<Option<Visibility>> {
        if self.size_of(drawing.marked)? != Some(drawing.marked_size) {
            return Ok(None);
        }
        let Some(origin) = self.origin_of(drawing.marked)? else {
            return Ok(None);
        };
        let at = (origin.0 + drawing.area[0], origin.1 + drawing.area[1]);
        let shape = match self.covers_of(drawing, at)? {
            Some(covers) => uncovered(&drawing.ink, &covers),
            None => Vec::new(),
        };
        let visibility = visibility(&drawing.ink, &shape);

        if shape.is_empty() && drawing.mapped {
            self.conn.unmap_window(drawing.window)?;
            drawing.mapped = false;
        }
        // Held for a capture: nothing is left of the window but the window.
        // Unmapping it would let a compositing manager animate its end.
        let shape = if self.holds == 0 { shape } else { Vec::new() };
        if shape.is_empty() && !drawing.mapped {
            return Ok(Some(visibility));
        }
        if drawing.shaped != shape {
            let rects: Vec<Rectangle> = shape.iter().map(Rectangle::from).collect();
            self.conn.shape_rectangles(
                SO::SET,
                SK::BOUNDING,
                ClipOrdering::UNSORTED,
                drawing.window,
                0,
                0,
                &rects,
            )?;
            drawing.shaped = shape;
        }
        if drawing.placed_at != Some(at) {
            self.conn
                .configure_window(drawing.window, &ConfigureWindowAux::new().x(at.0).y(at.1))?;
            drawing.placed_at = Some(at);
        }
        // Only when it sits below its window: the agent cursor's window is
        // restacked over the same one several times a second, and answering
        // that would never end.
        if let Some(frame) =
            crate::overlay::resolve_x11_root_child(&self.conn, self.root, drawing.marked)
        {
            let order = self.conn.query_tree(self.root)?.reply()?.children;
            let place_of = |window| order.iter().position(|child| *child == window);
            if place_of(drawing.window) < place_of(frame) {
                self.conn.configure_window(
                    drawing.window,
                    &ConfigureWindowAux::new()
                        .sibling(frame)
                        .stack_mode(StackMode::ABOVE),
                )?;
            }
        }
        if !drawing.mapped {
            self.conn.map_window(drawing.window)?;
            drawing.mapped = true;
        }
        Ok(Some(visibility))
    }

    fn remove(&mut self, session: &str) -> Result<bool> {
        let Some(drawing) = self.drawings.remove(session) else {
            return Ok(false);
        };
        self.discard(&drawing)?;
        Ok(true)
    }

    /// Destroy a drawing's window and stop following its marked window unless
    /// another drawing is on it.
    fn discard(&self, drawing: &Drawing) -> Result<()> {
        self.conn.destroy_window(drawing.window)?;
        if !self.drawings.values().any(|d| d.marked == drawing.marked) {
            self.conn.change_window_attributes(
                drawing.marked,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            )?;
        }
        Ok(())
    }

    /// The window's size, or `None` when it is gone.
    fn size_of(&self, window: Window) -> Result<Option<(u16, u16)>> {
        Ok(answered(self.conn.get_geometry(window)?.reply())?
            .map(|geometry| (geometry.width, geometry.height)))
    }

    /// Where the window's content starts on the screen, or `None` when it is gone.
    fn origin_of(&self, window: Window) -> Result<Option<(i32, i32)>> {
        let reply = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)?
            .reply();
        Ok(answered(reply)?.map(|at| (i32::from(at.dst_x), i32::from(at.dst_y))))
    }

    /// The parts of the drawing window, placed at `at`, that other windows
    /// cover. `None` while the marked window is not showing itself.
    fn covers_of(&self, drawing: &Drawing, at: (i32, i32)) -> Result<Option<Vec<[i32; 4]>>> {
        if let (Some(feed), Some(id)) = (&self.kwin, drawing.kwin_id) {
            let windows = feed.windows();
            let Some(marked) = windows.get(id).filter(|window| window.showing) else {
                return Ok(None);
            };
            // KWin's logical pixels are larger than the X server's on a scaled
            // screen. The marked window has both sizes, which gives the factor.
            let [x, y, width, _] = marked.client;
            let scale = f64::from(drawing.marked_size.0) / width;
            if !scale.is_finite() {
                return Ok(None);
            }
            let above = windows.above(id).map(|window| window.frame);
            return Ok(Some(covers(above, (x, y), scale, drawing.area)));
        }
        if !self.is_showing(drawing.marked)? {
            return Ok(None);
        }
        let above = self.windows_above(drawing.marked)?.into_iter();
        Ok(Some(
            above
                .map(|[x, y, w, h]| [x - at.0, y - at.1, w, h])
                .collect(),
        ))
    }

    /// The X server's windows with their KWin ids, or `None` while the two
    /// lists are from different moments.
    fn kwin_ids(&self, windows: &Windows) -> Result<Option<Vec<(Window, u64)>>> {
        let stacking = self.values(
            self.root,
            self.atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
        )?;
        let mut clients = Vec::with_capacity(stacking.len());
        for window in stacking {
            let pid = self.values(window, self.atoms._NET_WM_PID, AtomEnum::CARDINAL.into())?;
            clients.push((window, pid.first().copied()));
        }
        Ok(windows.ids_of(&clients))
    }

    fn kwin_id_of(&self, feed: &WindowFeed, marked: Window) -> Result<u64> {
        let end = Instant::now() + MATCH_TIMEOUT;
        loop {
            let ids = self.kwin_ids(&feed.windows())?.unwrap_or_default();
            if let Some((_, id)) = ids.iter().find(|(window, _)| *window == marked) {
                return Ok(*id);
            }
            if Instant::now() >= end {
                bail!("KWin does not list window {marked}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The focused window `id`, for the caller to name.
    fn describe(&self, id: u64) -> Focused {
        let Some(feed) = &self.kwin else {
            return Focused {
                window_id: Some(id),
                title: crate::x11::window_info(id).map(|window| window.title),
            };
        };
        let windows = feed.windows();
        let ids = self.kwin_ids(&windows).ok().flatten().unwrap_or_default();
        Focused {
            window_id: ids
                .iter()
                .find(|(_, kwin_id)| *kwin_id == id)
                .map(|(window, _)| u64::from(*window)),
            title: windows.get(id).map(|window| window.title.clone()),
        }
    }

    /// Whether the window is mapped, not minimized and on the current virtual
    /// desktop. A window manager may keep minimized windows mapped.
    fn is_showing(&self, window: Window) -> Result<bool> {
        let attributes = answered(self.conn.get_window_attributes(window)?.reply())?;
        if attributes.is_none_or(|attributes| attributes.map_state != MapState::VIEWABLE) {
            return Ok(false);
        }
        let states = self.values(window, self.atoms._NET_WM_STATE, AtomEnum::ATOM.into())?;
        if states.contains(&self.atoms._NET_WM_STATE_HIDDEN) {
            return Ok(false);
        }
        const ON_EVERY_DESKTOP: u32 = u32::MAX;
        let desktop = self.values(
            window,
            self.atoms._NET_WM_DESKTOP,
            AtomEnum::CARDINAL.into(),
        )?;
        let current = self.values(
            self.root,
            self.atoms._NET_CURRENT_DESKTOP,
            AtomEnum::CARDINAL.into(),
        )?;
        Ok(match (desktop.first(), current.first()) {
            (Some(desktop), Some(current)) => *desktop == ON_EVERY_DESKTOP || desktop == current,
            _ => true,
        })
    }

    /// Screen rects of the showing windows stacked above `marked`, their
    /// frames included.
    fn windows_above(&self, marked: Window) -> Result<Vec<[i32; 4]>> {
        let stacking = self.values(
            self.root,
            self.atoms._NET_CLIENT_LIST_STACKING,
            AtomEnum::WINDOW.into(),
        )?;
        let Some(place) = stacking.iter().position(|window| *window == marked) else {
            return Ok(Vec::new());
        };
        let mut rects = Vec::new();
        for window in &stacking[place + 1..] {
            if !self.is_showing(*window)? {
                continue;
            }
            let Some(frame) =
                crate::overlay::resolve_x11_root_child(&self.conn, self.root, *window)
            else {
                continue;
            };
            if let Some(geometry) = answered(self.conn.get_geometry(frame)?.reply())? {
                let border = 2 * i32::from(geometry.border_width);
                rects.push([
                    i32::from(geometry.x),
                    i32::from(geometry.y),
                    i32::from(geometry.width) + border,
                    i32::from(geometry.height) + border,
                ]);
            }
        }
        Ok(rects)
    }

    /// The focused window: its KWin id on a Wayland session, else its X id.
    fn active_window(&self) -> Result<Option<u64>> {
        if let Some(feed) = &self.kwin {
            return Ok(feed.windows().active);
        }
        let active = self.values(
            self.root,
            self.atoms._NET_ACTIVE_WINDOW,
            AtomEnum::WINDOW.into(),
        )?;
        Ok(active
            .first()
            .filter(|window| **window != x11rb::NONE)
            .map(|window| u64::from(*window)))
    }

    /// A 32-bit list property, empty when it is unset or the window is gone.
    fn values(&self, window: Window, property: u32, kind: u32) -> Result<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, window, property, kind, 0, 4096)?
            .reply();
        Ok(answered(reply)?
            .and_then(|reply| reply.value32().map(Iterator::collect))
            .unwrap_or_default())
    }
}

/// `None` for an X error, which here means the window closed; a lost
/// connection stays an error.
fn answered<T>(reply: Result<T, x11rb::errors::ReplyError>) -> Result<Option<T>> {
    match reply {
        Ok(reply) => Ok(Some(reply)),
        Err(x11rb::errors::ReplyError::X11Error(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Target;
    use super::*;
    use crate::throwaway_display::{point_display_at, DisplayEnv, PrivateXvfb};
    use cursor_overlay::annotation::Shape;

    const RED: u32 = 0x00ff_0000;
    const MARKED: u32 = 0x0020_6040;
    const OTHER: u32 = 0x0060_6060;

    /// An X server of this test's own with three windows, and the window
    /// manager's root properties set by hand.
    struct Desk {
        conn: RustConnection,
        root: Window,
        atoms: Atoms,
        /// The window drawn on, 300x200 at (100, 100).
        marked: Window,
        /// Where the user reads the agent's answer, at (500, 100).
        chat: Window,
        /// Anything else, at (500, 400).
        third: Window,
        session: &'static str,
        _env: DisplayEnv,
        _server: PrivateXvfb,
    }

    impl Desk {
        fn new(session: &'static str) -> Self {
            let server = PrivateXvfb::start(&["-screen", "0", "1024x768x24"]);
            let env = point_display_at(&server.display);
            let (conn, screen_num) = x11rb::connect(Some(&server.display)).unwrap();
            let root = conn.setup().roots[screen_num].root;
            let atoms = Atoms::new(&conn).unwrap().reply().unwrap();
            let window = |x, y, color| {
                let window = conn.generate_id().unwrap();
                conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    window,
                    root,
                    x,
                    y,
                    300,
                    200,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new().background_pixel(color),
                )
                .unwrap();
                conn.map_window(window).unwrap();
                window
            };
            let marked = window(100, 100, MARKED);
            let chat = window(500, 100, OTHER);
            let third = window(500, 400, OTHER);
            let desk = Self {
                conn,
                root,
                atoms,
                marked,
                chat,
                third,
                session,
                _env: env,
                _server: server,
            };
            desk.stack(&[third, chat, marked]);
            desk.focus(chat);
            desk
        }

        fn root_windows(&self, property: u32, windows: &[Window]) {
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    self.root,
                    property,
                    AtomEnum::WINDOW,
                    windows,
                )
                .unwrap();
            self.conn.sync().unwrap();
        }

        fn focus(&self, window: Window) {
            self.root_windows(self.atoms._NET_ACTIVE_WINDOW, &[window]);
        }

        /// Restack the windows, bottom to top, and say so like a window manager.
        fn stack(&self, windows: &[Window]) {
            for window in windows {
                self.conn
                    .configure_window(
                        *window,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    )
                    .unwrap();
            }
            self.root_windows(self.atoms._NET_CLIENT_LIST_STACKING, windows);
        }

        /// A horizontal red line across the middle of the marked window.
        fn draw(&self) -> Shown {
            self.draw_at(100.0, false)
        }

        fn draw_at(&self, y: f64, add: bool) -> Shown {
            let line = Mark {
                shape: Shape::Line(vec![(50.0, y), (250.0, y)]),
                color: [255, 0, 0],
                size: 10.0,
            };
            {
                let target = Target {
                    window_id: self.marked.into(),
                    pid: 0,
                    size: (300, 200),
                };
                owner::show(open, self.session, target, vec![line], add).unwrap()
            }
        }

        fn pixel(&self, x: i16, y: i16) -> u32 {
            let image = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, 1, 1, !0)
                .unwrap()
                .reply()
                .unwrap();
            u32::from_le_bytes(image.data[..4].try_into().unwrap()) & 0x00ff_ffff
        }

        /// Wait up to a second for the screen pixel to be `color`.
        fn becomes(&self, x: i16, y: i16, color: u32) -> bool {
            let end = Instant::now() + Duration::from_secs(1);
            while Instant::now() < end {
                if self.pixel(x, y) == color {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        }

        /// Whether the line is still up after a third window's focus would
        /// have ended it.
        fn stays(&self) -> bool {
            std::thread::sleep(FOCUS_SETTLE + Duration::from_millis(200));
            self.pixel(250, 200) == RED
        }

        fn drawing_windows(&self) -> Vec<Window> {
            let children = self.conn.query_tree(self.root).unwrap().reply().unwrap();
            children
                .children
                .into_iter()
                .filter(|window| {
                    self.conn
                        .get_property(false, *window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 64)
                        .unwrap()
                        .reply()
                        .is_ok_and(|name| name.value == TITLE)
                })
                .collect()
        }
    }

    impl Drop for Desk {
        /// The drawing thread serves the whole process, so the next test must
        /// not find this one's drawing.
        fn drop(&mut self) {
            owner::clear(self.session);
        }
    }

    #[test]
    #[ignore = "starts its own Xvfb; run with rust/scripts/ci-x11-tests.sh"]
    fn a_drawing_shows_lets_clicks_through_and_follows_its_window() {
        let desk = Desk::new("annotation-follow");
        let shown = desk.draw();
        assert_eq!(shown.visibility, Visibility::Whole);
        assert_eq!(
            shown.focused.and_then(|focused| focused.window_id),
            Some(u64::from(desk.chat))
        );
        assert_eq!(desk.pixel(250, 200), RED);
        assert_eq!(desk.pixel(250, 240), MARKED, "only the line is painted");

        let [window] = desk.drawing_windows()[..] else {
            panic!("one drawing window");
        };
        let input = desk
            .conn
            .shape_get_rectangles(window, SK::INPUT)
            .unwrap()
            .reply()
            .unwrap();
        assert!(input.rectangles.is_empty(), "clicks must pass through");
        let under = desk
            .conn
            .warp_pointer(x11rb::NONE, desk.root, 0, 0, 0, 0, 250, 200)
            .and_then(|_| desk.conn.query_pointer(desk.root))
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(under.child, desk.marked, "the pointer is in the app");

        desk.conn
            .configure_window(desk.marked, &ConfigureWindowAux::new().x(150).y(300))
            .unwrap();
        desk.conn.flush().unwrap();
        assert!(desk.becomes(300, 400, RED), "the drawing moves along");
        assert!(owner::clear(desk.session));
        assert!(desk.becomes(300, 400, MARKED));
        assert!(!owner::clear(desk.session), "nothing is left to remove");
        assert!(desk.drawing_windows().is_empty());
    }

    #[test]
    #[ignore = "starts its own Xvfb; run with rust/scripts/ci-x11-tests.sh"]
    fn a_drawing_ends_when_a_third_window_keeps_the_focus() {
        let desk = Desk::new("annotation-focus");
        desk.draw();
        desk.focus(desk.marked);
        assert!(desk.stays(), "switching to the marked window");
        desk.focus(desk.chat);
        assert!(desk.stays(), "going back to where the user started");
        desk.focus(x11rb::NONE);
        assert!(desk.stays(), "no focused window for a moment");
        desk.focus(desk.third);
        std::thread::sleep(FOCUS_SETTLE / 3);
        desk.focus(desk.marked);
        assert!(desk.stays(), "a focus that only passes through");
        desk.focus(desk.third);
        assert!(desk.becomes(250, 200, MARKED), "the user moved on");
        assert!(!owner::clear(desk.session));
    }

    #[test]
    #[ignore = "starts its own Xvfb; run with rust/scripts/ci-x11-tests.sh"]
    fn a_covering_window_hides_the_part_under_it() {
        let desk = Desk::new("annotation-cover");
        desk.draw();
        // The third window over the right half of the marked one. It is
        // stacked below the drawing window, as KWin paints it.
        desk.conn
            .configure_window(desk.third, &ConfigureWindowAux::new().x(250).y(50))
            .unwrap();
        desk.stack(&[desk.chat, desk.marked, desk.third]);
        for window in desk.drawing_windows() {
            desk.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )
                .unwrap();
        }
        desk.conn.flush().unwrap();
        assert!(desk.becomes(300, 200, OTHER), "covered");
        assert_eq!(desk.pixel(200, 200), RED, "not covered");
        // A drawing made now says so.
        assert_eq!(desk.draw().visibility, Visibility::Partly);
        desk.stack(&[desk.chat, desk.third, desk.marked]);
        assert!(desk.becomes(300, 200, RED), "uncovered again");
    }

    #[test]
    #[ignore = "starts its own Xvfb; run with rust/scripts/ci-x11-tests.sh"]
    fn a_drawing_hides_with_its_window_and_ends_when_that_changes_or_closes() {
        let desk = Desk::new("annotation-lifetime");
        desk.draw();
        desk.conn.unmap_window(desk.marked).unwrap();
        desk.conn.flush().unwrap();
        assert!(desk.becomes(250, 200, 0), "minimized: the root shows");
        desk.conn.map_window(desk.marked).unwrap();
        desk.conn.flush().unwrap();
        assert!(desk.becomes(250, 200, RED), "restored");

        // A window manager may keep a minimized window mapped.
        let hidden = |states: &[u32]| {
            desk.conn
                .change_property32(
                    PropMode::REPLACE,
                    desk.marked,
                    desk.atoms._NET_WM_STATE,
                    AtomEnum::ATOM,
                    states,
                )
                .unwrap();
            desk.conn.flush().unwrap();
        };
        hidden(&[desk.atoms._NET_WM_STATE_HIDDEN]);
        assert!(desk.becomes(250, 200, MARKED));
        hidden(&[]);
        assert!(desk.becomes(250, 200, RED));

        desk.conn
            .configure_window(desk.marked, &ConfigureWindowAux::new().width(320))
            .unwrap();
        desk.conn.flush().unwrap();
        assert!(desk.becomes(250, 200, MARKED), "a resize moves the content");
        assert!(!owner::clear(desk.session));

        desk.draw();
        assert_eq!(desk.pixel(250, 200), RED);
        desk.conn.destroy_window(desk.marked).unwrap();
        desk.conn.flush().unwrap();
        assert!(desk.becomes(250, 200, 0), "closed");
        assert!(!owner::clear(desk.session));
    }

    #[test]
    #[ignore = "starts its own Xvfb; run with rust/scripts/ci-x11-tests.sh"]
    fn a_new_drawing_replaces_the_earlier_one_unless_it_adds() {
        let desk = Desk::new("annotation-replace");
        desk.draw_at(50.0, false);
        let second = desk.draw_at(100.0, false);
        assert!(!second.added);
        assert_eq!(desk.pixel(250, 150), MARKED);
        assert_eq!(desk.pixel(250, 200), RED);
        let third = desk.draw_at(150.0, true);
        assert!(third.added);
        assert_eq!(third.marks.len(), 2);
        assert_eq!(desk.pixel(250, 200), RED);
        assert_eq!(desk.pixel(250, 250), RED);
        assert_eq!(desk.drawing_windows().len(), 1);
    }

    #[test]
    #[ignore = "starts its own Xvfb; run with rust/scripts/ci-x11-tests.sh"]
    fn a_capture_an_agent_reads_has_no_drawing_in_it() {
        let desk = Desk::new("annotation-capture");
        assert!(hide_for_capture(true).is_none(), "nothing to hide");
        desk.draw();
        // This server has no compositing manager, so even a read of the
        // window itself would hold the drawing.
        for reads_screen in [true, false] {
            let hidden = hide_for_capture(reads_screen);
            assert!(hidden.is_some());
            assert_eq!(desk.pixel(250, 200), MARKED);
            drop(hidden);
            assert!(desk.becomes(250, 200, RED), "back after the capture");
        }
    }
}
