//! The thread that owns this process's drawing windows, and how callers reach
//! it. It starts with the first drawing and ends with the last one.

use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use cursor_overlay::annotation::Mark;

use super::{Shown, Target};

/// How long a caller waits for the thread.
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a third window must keep the focus before a drawing ends. Window
/// managers pass the focus through other windows while one closes, and
/// Pincer's own foreground input borrows it for a moment.
pub(super) const FOCUS_SETTLE: Duration = Duration::from_millis(300);

/// Drawings that exist right now, so callers skip the thread when there are none.
static DRAWINGS: AtomicUsize = AtomicUsize::new(0);
static OWNER: Mutex<Option<Owner>> = Mutex::new(None);

struct Owner {
    commands: mpsc::Sender<Command>,
    wake: UnixStream,
}

pub(super) enum Command {
    Show {
        session: String,
        target: Target,
        marks: Vec<Mark>,
        add: bool,
        reply: mpsc::Sender<Result<Shown>>,
    },
    Clear {
        session: String,
        reply: Option<mpsc::Sender<bool>>,
    },
    /// Take every drawing off the screen until as many `Release`s followed.
    /// Answered once it is gone.
    Hold {
        reply: mpsc::Sender<()>,
    },
    Release,
}

/// What the thread runs until nothing is drawn: it takes the commands, each of
/// which also makes the stream readable.
pub(super) type Serve = Box<dyn FnOnce(&mpsc::Receiver<Command>, &mut UnixStream) -> Result<()>>;

/// Connects to the desktop, on the new thread. Bytes written to the stream
/// wake it.
pub(super) type Open = fn(&UnixStream) -> Result<Serve>;

/// Show `marks` over `target` for `session`, in place of its earlier drawing.
/// With `add`, an earlier drawing on the same window keeps its marks. Blocking.
pub(super) fn show(
    open: Open,
    session: &str,
    target: Target,
    marks: Vec<Mark>,
    add: bool,
) -> Result<Shown> {
    let give_up = Instant::now() + REPLY_TIMEOUT;
    loop {
        let (reply, answer) = mpsc::channel();
        send(
            Command::Show {
                session: session.to_owned(),
                target,
                marks: marks.clone(),
                add,
                reply,
            },
            Some(open),
        )?;
        match answer.recv_timeout(REPLY_TIMEOUT) {
            Ok(shown) => return shown,
            // The thread was ending and left the command undone. Once it has
            // ended, `send` starts another.
            Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() < give_up => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                // The caller hears that nothing was drawn, so nothing may show
                // up later.
                forget(session);
                bail!("the drawing thread did not answer")
            }
        }
    }
}

/// Remove `session`'s drawing; whether there was one. Blocking.
pub(super) fn clear(session: &str) -> bool {
    if !any() {
        return false;
    }
    let (reply, answer) = mpsc::channel();
    let sent = send(
        Command::Clear {
            session: session.to_owned(),
            reply: Some(reply),
        },
        None,
    );
    sent.is_ok() && answer.recv_timeout(REPLY_TIMEOUT).unwrap_or(false)
}

/// Remove `session`'s drawing without waiting, when the session ends.
pub(super) fn forget(session: &str) {
    if any() {
        let _ = send(
            Command::Clear {
                session: session.to_owned(),
                reply: None,
            },
            None,
        );
    }
}

/// Keeps drawings off the screen until dropped.
pub(super) struct HiddenForCapture(());

impl Drop for HiddenForCapture {
    fn drop(&mut self) {
        let _ = send(Command::Release, None);
    }
}

/// Take the drawings off the screen. `None` when there are none. Blocking.
pub(super) fn hide_for_capture() -> Option<HiddenForCapture> {
    if !any() {
        return None;
    }
    let (reply, answer) = mpsc::channel();
    send(Command::Hold { reply }, None).ok()?;
    match answer.recv_timeout(REPLY_TIMEOUT) {
        // The thread was ending, and its drawings with it. A `Release` would
        // reach the next thread, where another capture may hold.
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
        Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => Some(HiddenForCapture(())),
    }
}

fn any() -> bool {
    DRAWINGS.load(Ordering::Acquire) > 0
}

/// Tell callers how many drawings there are.
pub(super) fn count(drawings: usize) {
    DRAWINGS.store(drawings, Ordering::Release);
}

/// Hand `command` to the thread, starting one with `open` when none runs.
fn send(command: Command, open: Option<Open>) -> Result<()> {
    let mut owner = OWNER.lock().unwrap_or_else(PoisonError::into_inner);
    let mut command = command;
    if let Some(running) = owner.as_ref() {
        match running.commands.send(command) {
            Ok(()) => {
                let _ = (&running.wake).write(&[1]);
                return Ok(());
            }
            // The thread has ended.
            Err(mpsc::SendError(unsent)) => command = unsent,
        }
        *owner = None;
    }
    let Some(open) = open else {
        bail!("no drawing is shown");
    };
    let (commands, receiver) = mpsc::channel();
    let (wake, mut woken) = UnixStream::pair()?;
    woken.set_nonblocking(true)?;
    wake.set_nonblocking(true)?;
    // Before the thread starts: it ends when it finds nothing to show.
    commands
        .send(command)
        .map_err(|_| anyhow!("the drawing thread takes no commands"))?;
    let (opened, ready) = mpsc::channel();
    let waker = wake.try_clone()?;
    std::thread::Builder::new()
        .name("pincer-annotation".into())
        .spawn(move || {
            let serve = match open(&waker) {
                Ok(serve) => serve,
                Err(error) => {
                    let _ = opened.send(Err(error));
                    return;
                }
            };
            let _ = opened.send(Ok(()));
            if let Err(error) = serve(&receiver, &mut woken) {
                tracing::warn!("drawing on the screen ended: {error:#}");
            }
            // The drawings went with the thread's connection.
            count(0);
        })?;
    ready
        .recv_timeout(REPLY_TIMEOUT)
        .map_err(|_| anyhow!("the drawing thread did not start"))??;
    *owner = Some(Owner { commands, wake });
    Ok(())
}
