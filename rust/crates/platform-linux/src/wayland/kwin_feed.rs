//! Live window facts from KWin on a Wayland session.
//!
//! An X11 client of KWin's XWayland sees neither the native Wayland windows
//! nor which of them has the focus or covers an X11 window. KWin runs scripts
//! that a program of the user's session loads over D-Bus, and those see every
//! window. [`WindowFeed`] loads one (`kwin_feed.js`) that sends the window
//! list here after each change, and unloads it when dropped.
//!
//! Updates are taken only from the bus connection that owns `org.kde.KWin`,
//! after checking that it is this user's `kwin_wayland`.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use serde::{Deserialize, Deserializer};
use tokio::sync::{oneshot, Notify};

const KWIN: &str = "org.kde.KWin";
const SCRIPTING: &str = "org.kde.kwin.Scripting";
const PATH: &str = "/org/pincer/WindowFeed";
const INTERFACE: &str = "org.pincer.WindowFeed";
const SCRIPT: &str = include_str!("kwin_feed.js");

/// How long one call to KWin, or its first window list, may take.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
/// How long [`WindowFeed::start`] waits in all.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest window list taken, in bytes.
const MAX_UPDATE: usize = 4 << 20;

/// A window KWin manages.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Window {
    #[serde(deserialize_with = "id_from_text")]
    pub(crate) id: u64,
    pid: i64,
    pub(crate) title: String,
    /// Whether it is an XWayland client.
    x11: bool,
    /// Not minimized or hidden, and on the current desktop and activity.
    pub(crate) showing: bool,
    /// `[x, y, width, height]` in KWin's logical pixels, title bar included.
    pub(crate) frame: [f64; 4],
    /// The part the app draws; for an X11 client, its X window.
    pub(crate) client: [f64; 4],
}

/// KWin's windows at one moment, bottom to top.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub(crate) struct Windows {
    #[serde(deserialize_with = "maybe_id_from_text")]
    pub(crate) active: Option<u64>,
    windows: Vec<Window>,
}

/// KWin names windows by UUID. Its two halves together stay unique among the
/// windows of a session.
fn id_from_uuid(text: &str) -> Option<u64> {
    let digits: String = text.chars().filter(char::is_ascii_hexdigit).collect();
    if digits.len() != 32 {
        return None;
    }
    let uuid = u128::from_str_radix(&digits, 16).ok()?;
    Some((uuid >> 64) as u64 ^ uuid as u64)
}

fn id_from_text<'de, D: Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
    let text = String::deserialize(input)?;
    id_from_uuid(&text).ok_or_else(|| serde::de::Error::custom("not a window id"))
}

fn maybe_id_from_text<'de, D: Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    Ok(Option::<String>::deserialize(input)?
        .as_deref()
        .and_then(id_from_uuid))
}

impl Windows {
    pub(crate) fn get(&self, id: u64) -> Option<&Window> {
        self.windows.iter().find(|window| window.id == id)
    }

    /// The showing windows stacked above `id`.
    pub(crate) fn above(&self, id: u64) -> impl Iterator<Item = &Window> {
        self.windows
            .iter()
            .skip_while(move |window| window.id != id)
            .skip(1)
            .filter(|window| window.showing)
    }

    /// The KWin ids of the X11 clients in `clients`, the X server's stacking
    /// list with each window's process id.
    ///
    /// KWin tells scripts no X11 window ids, and two windows of one app can
    /// have the same title and place. But KWin writes that stacking list from
    /// the same order as this one, so the two match up entry by entry. `None`
    /// when they do not, as in the moment between two updates.
    pub(crate) fn ids_of(&self, clients: &[(u32, Option<u32>)]) -> Option<Vec<(u32, u64)>> {
        let x11: Vec<&Window> = self.windows.iter().filter(|window| window.x11).collect();
        let same = x11.len() == clients.len()
            && x11.iter().zip(clients).all(|(window, (_, pid))| {
                window.pid <= 0 || pid.is_none_or(|pid| i64::from(pid) == window.pid)
            });
        same.then(|| {
            clients
                .iter()
                .zip(&x11)
                .map(|((client, _), window)| (*client, window.id))
                .collect()
        })
    }
}

struct Latest {
    windows: Mutex<Arc<Windows>>,
    changed: AtomicBool,
    /// Gets a byte with every update, to end the reader's poll.
    wake: UnixStream,
}

/// Keeps KWin's window list up to date until dropped.
pub(crate) struct WindowFeed {
    latest: Arc<Latest>,
    /// Dropped with the feed, which ends its thread.
    _running: oneshot::Sender<()>,
}

impl WindowFeed {
    /// Load the script and wait for the first window list. `wake` gets a byte
    /// after each update. Blocking.
    pub(crate) fn start(wake: UnixStream) -> Result<Self> {
        let latest = Arc::new(Latest {
            windows: Mutex::default(),
            changed: AtomicBool::new(false),
            wake,
        });
        let (running, stopped) = oneshot::channel();
        let (ready, started) = mpsc::channel();
        let shared = Arc::clone(&latest);
        // A thread and runtime of its own: callers are on either side of async.
        std::thread::Builder::new()
            .name("pincer-kwin-feed".into())
            .spawn(move || {
                let served = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|runtime| runtime.block_on(serve(shared, &ready, stopped)));
                if let Err(error) = served {
                    let _ = ready.send(Err(error));
                }
            })?;
        started
            .recv_timeout(START_TIMEOUT)
            .map_err(|_| anyhow!("KWin did not answer"))
            .and_then(|started| started)
            .context(
                "KWin did not tell where the windows are (needs KDE Plasma 6 with KWin scripts \
                 allowed)",
            )?;
        Ok(Self {
            latest,
            _running: running,
        })
    }

    pub(crate) fn windows(&self) -> Arc<Windows> {
        let windows = self.latest.windows.lock();
        Arc::clone(&windows.unwrap_or_else(PoisonError::into_inner))
    }

    /// Whether an update came in since the last call.
    pub(crate) fn take_changed(&self) -> bool {
        self.latest.changed.swap(false, Ordering::AcqRel)
    }
}

struct Receiver {
    latest: Arc<Latest>,
    /// KWin's unique bus name.
    kwin: String,
    first: Arc<Notify>,
}

#[zbus::interface(name = "org.pincer.WindowFeed")]
impl Receiver {
    fn update(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        windows: &str,
    ) -> zbus::fdo::Result<()> {
        if header.sender().map(|sender| sender.as_str()) != Some(self.kwin.as_str()) {
            return Err(zbus::fdo::Error::AccessDenied("only KWin".to_owned()));
        }
        if windows.len() > MAX_UPDATE {
            return Err(zbus::fdo::Error::LimitsExceeded("too long".to_owned()));
        }
        let windows: Windows = serde_json::from_str(windows)
            .map_err(|error| zbus::fdo::Error::InvalidArgs(error.to_string()))?;
        *self
            .latest
            .windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(windows);
        self.latest.changed.store(true, Ordering::Release);
        let _ = (&self.latest.wake).write(&[1]);
        self.first.notify_one();
        Ok(())
    }
}

/// `call` with a time limit.
async fn within<T, E>(
    what: &'static str,
    call: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    tokio::time::timeout(ANSWER_TIMEOUT, call)
        .await
        .with_context(|| format!("{what}: no answer"))?
        .context(what)
}

async fn serve(
    latest: Arc<Latest>,
    ready: &mpsc::Sender<Result<()>>,
    stopped: oneshot::Receiver<()>,
) -> Result<()> {
    let bus = within("session bus", zbus::Connection::session()).await?;
    let names = zbus::fdo::DBusProxy::new(&bus).await?;
    let kwin = within(
        "org.kde.KWin",
        names.get_name_owner(zbus::names::BusName::from_static_str(KWIN)?),
    )
    .await?;
    let peer = || zbus::names::BusName::from(kwin.as_ref());
    let uid = within("KWin's user", names.get_connection_unix_user(peer())).await?;
    let pid = within(
        "KWin's process",
        names.get_connection_unix_process_id(peer()),
    )
    .await?;
    ensure!(
        uid == super::kwin_helper::current_uid() && super::kwin_helper::is_kwin_process(pid),
        "org.kde.KWin is not this session's kwin_wayland"
    );

    let first = Arc::new(Notify::new());
    let receiver = Receiver {
        latest,
        kwin: kwin.to_string(),
        first: Arc::clone(&first),
    };
    bus.object_server().at(PATH, receiver).await?;

    let scripting = zbus::Proxy::new(&bus, kwin.as_str(), "/Scripting", SCRIPTING).await?;
    let me = bus
        .unique_name()
        .ok_or_else(|| anyhow!("no bus name"))?
        .to_string();
    static FEEDS: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "pincer-windows-{}-{}",
        std::process::id(),
        FEEDS.fetch_add(1, Ordering::Relaxed)
    );
    let loaded = load(&bus, &scripting, &name, &me).await;
    let shown = match loaded {
        Ok(()) => tokio::time::timeout(ANSWER_TIMEOUT, first.notified())
            .await
            .context("the KWin script sent no window list"),
        Err(error) => Err(error),
    };
    if shown.is_ok() {
        let _ = ready.send(Ok(()));
        // Ends when the feed is dropped.
        let _ = stopped.await;
    }
    let _ = within(
        "unloadScript",
        scripting.call_method("unloadScript", &(name.as_str(),)),
    )
    .await;
    shown
}

/// Have KWin load and run the script under `name`, for the bus connection `me`.
async fn load(
    bus: &zbus::Connection,
    scripting: &zbus::Proxy<'_>,
    name: &str,
    me: &str,
) -> Result<()> {
    let file = ScriptFile::write(name, &script_text(name, me))?;
    let path = file.0.to_str().context("the script's path is not UTF-8")?;
    let id: i32 = within("loadScript", scripting.call("loadScript", &(path, name))).await?;
    if id < 0 {
        bail!("KWin refused the script");
    }
    let script = zbus::Proxy::new(
        bus,
        scripting.destination().to_owned(),
        format!("/Scripting/Script{id}"),
        "org.kde.kwin.Script",
    )
    .await?;
    // Answered once KWin has read the file and run it.
    within("run", script.call_method("run", &())).await?;
    Ok(())
}

fn script_text(name: &str, me: &str) -> String {
    SCRIPT
        .replace("@BUS_NAME@", me)
        .replace("@SCRIPT_NAME@", name)
        .replace("@PATH@", PATH)
        .replace("@INTERFACE@", INTERFACE)
}

/// The script on disk, for as long as KWin needs to read it.
struct ScriptFile(PathBuf);

impl ScriptFile {
    /// KWin runs what the file holds, so it goes where only this user can
    /// write and never through a file that is already there.
    fn write(name: &str, text: &str) -> Result<Self> {
        let folder = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        let path = PathBuf::from(folder).join(format!("{name}.js"));
        // Left by a process that had this pid and was killed.
        let _ = std::fs::remove_file(&path);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("cannot write {}", path.display()))?;
        let file_there = Self(path);
        file.write_all(text.as_bytes())?;
        Ok(file_there)
    }
}

impl Drop for ScriptFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the script sends, as KWin 6.7 wrote it: two XWayland windows of
    /// one size and place, and a native one between them.
    const UPDATE: &str = r#"{
        "active": "{98954d7f-09e8-4d10-8fb7-72f946b1c53c}",
        "windows": [
            {"id": "{60940d7e-c103-471e-9cc7-fa93da363cb9}", "pid": 90, "title": "hosts",
             "x11": true, "showing": true,
             "frame": [200, 250, 700, 600], "client": [204, 272, 692, 574]},
            {"id": "{98954d7f-09e8-4d10-8fb7-72f946b1c53c}", "pid": 215, "title": "tmp",
             "x11": false, "showing": true,
             "frame": [509.3333333333333, 267.8333333333333, 768, 669],
             "client": [513.3333333333333, 289.8333333333333, 760, 643]},
            {"id": "{0b1f7a52-6d0e-4b35-a3f5-0f3c9d0a7e11}", "pid": 90, "title": "hosts",
             "x11": true, "showing": false,
             "frame": [200, 250, 700, 600], "client": [204, 272, 692, 574]}
        ]
    }"#;

    #[test]
    fn an_update_names_the_focus_and_what_is_above_a_window() {
        let windows: Windows = serde_json::from_str(UPDATE).unwrap();
        let [first, native, second] = &windows.windows[..] else {
            panic!("three windows")
        };
        assert_eq!(windows.active, Some(native.id));
        assert_ne!(first.id, second.id);
        let above = |id| windows.above(id).map(|w| w.id).collect::<Vec<_>>();
        assert_eq!(above(first.id), [native.id], "the third one is minimized");
        assert_eq!(above(native.id), [0u64; 0]);
        assert_eq!(above(1), [0u64; 0], "a window that is gone has none above");
        assert_eq!(windows.get(native.id).unwrap().title, "tmp");
        // No focused window, as on an empty desktop.
        let none: Windows = serde_json::from_str(r#"{"active": null, "windows": []}"#).unwrap();
        assert_eq!(none.active, None);
        for broken in ["", "{}", r#"{"active": null, "windows": [{"id": "7"}]}"#] {
            assert!(serde_json::from_str::<Windows>(broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn x11_windows_are_told_apart_by_their_place_in_the_stack() {
        let windows: Windows = serde_json::from_str(UPDATE).unwrap();
        let (first, second) = (windows.windows[0].id, windows.windows[2].id);
        assert_eq!(
            windows.ids_of(&[(7, Some(90)), (9, None)]),
            Some(vec![(7, first), (9, second)])
        );
        // The X server's list is from another moment.
        assert_eq!(windows.ids_of(&[(7, Some(90))]), None);
        assert_eq!(windows.ids_of(&[(7, Some(90)), (9, Some(91))]), None);
    }

    #[test]
    fn the_script_gets_every_name_it_uses() {
        let text = script_text("pincer-windows-1-0", ":1.42");
        assert!(!text.contains('@'), "a placeholder is left");
        for name in ["pincer-windows-1-0", ":1.42", PATH, INTERFACE] {
            assert!(text.contains(&format!("\"{name}\"")), "{name}");
        }
    }
}
