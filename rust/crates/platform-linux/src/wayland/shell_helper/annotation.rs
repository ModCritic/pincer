//! Drawings on GNOME windows (helper API 12): `ShowAnnotation`,
//! `ClearAnnotation` and `HasAnnotation`.
//!
//! The helper removes a caller's drawings once that caller leaves the bus. So
//! these calls have a connection of their own, which lasts as long as the
//! process: the shared one is replaced after a call that timed out.

use std::sync::{mpsc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, Context as _, Result};
use serde::{de::DeserializeOwned, Serialize};
use zbus::zvariant::DynamicType;

use super::{shell_owner_with_min_version, transport, IFACE, PATH};

/// The helper version that draws.
pub(crate) const ANNOTATION_API_VERSION: u32 = 12;

const TIMEOUT: Duration = Duration::from_secs(3);

/// The connection with the verified helper's unique bus name.
static HELPER: Mutex<Option<(zbus::Connection, String)>> = Mutex::new(None);

/// Whether a helper that draws runs in this session.
pub(crate) fn available() -> bool {
    shell_owner_with_min_version(Some(ANNOTATION_API_VERSION)).is_some()
}

/// Run `task` on the helper runtime and wait for its answer. The caller may
/// be on a runtime of its own.
fn answer_of<T: Send + 'static>(
    task: impl std::future::Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    transport::runtime().spawn(async move {
        let answer = tokio::time::timeout(TIMEOUT, task).await;
        let _ = tx.send(answer.unwrap_or_else(|_| Err(anyhow!("no answer"))));
    });
    rx.recv().context("the call was dropped")?
}

fn helper() -> Result<(zbus::Connection, String)> {
    let mut helper = HELPER.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = helper.as_ref() {
        return Ok(known.clone());
    }
    let owner = shell_owner_with_min_version(Some(ANNOTATION_API_VERSION))
        .ok_or_else(|| anyhow!("the GNOME Shell helper that draws is not running"))?;
    let connection = answer_of(async { Ok(zbus::Connection::session().await?) })?;
    Ok(helper.insert((connection, owner)).clone())
}

fn call<B, R>(method: &'static str, body: B) -> Result<R>
where
    B: Serialize + DynamicType + Send + Sync + 'static,
    R: DeserializeOwned + zbus::zvariant::Type + Send + 'static,
{
    let (connection, owner) = helper()?;
    answer_of(async move {
        let reply = connection
            .call_method(Some(owner.as_str()), PATH, Some(IFACE), method, &body)
            .await?;
        Ok(reply.body().deserialize()?)
    })
    .with_context(|| format!("GNOME Shell helper, {method}"))
}

/// Show the picture `png` over the window at `[x, y, width, height]`, in
/// logical pixels of its frame. Blocking.
pub(crate) fn show(session: &str, id: u32, pid: u32, png: Vec<u8>, at: [f64; 4]) -> Result<()> {
    let [x, y, width, height] = at;
    call(
        "ShowAnnotation",
        (session.to_owned(), id, pid, png, x, y, width, height),
    )
}

/// Remove `session`'s drawing; whether there was one. Blocking.
pub(crate) fn clear(session: &str) -> Result<bool> {
    call("ClearAnnotation", (session.to_owned(),))
}

/// Whether `session`'s drawing still exists. Blocking.
pub(crate) fn exists(session: &str) -> Result<bool> {
    call("HasAnnotation", (session.to_owned(),))
}
