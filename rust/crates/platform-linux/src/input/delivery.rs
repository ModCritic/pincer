//! Shared delivery-mode logic for pincer Linux input tools.
//!
//! Mirrors macOS `tools::DeliveryMode` and Windows `input::delivery`: each
//! input tool accepts an optional `delivery_mode` field with exactly two modes
//! — the agent-selected rung of the best-effort-background ladder, passed per
//! call (never a stored setting):
//!
//! - `background` (DEFAULT) — inject without activating/raising the target.
//!   - **X11**: XTEST / XSendEvent / XInput2 MPX master-pointer no-focus-steal
//!     path (see `input::mod`). Lands on a backgrounded window without stealing
//!     focus — the direct analogue of macOS CGEvent / Windows PostMessage.
//!   - **Wayland**: libei via xdg-desktop-portal (`wayland::libei`). Wayland's
//!     security model has NO arbitrary per-window background targeting — libei
//!     injects to the compositor's input focus, so "background" cannot aim at a
//!     specific non-focused window the way X11/macOS/Windows can (this is a
//!     platform constraint, reported honestly, like macOS pixel input being
//!     driver-unverifiable). On a compositor without the wlroots virtual
//!     pointer (KDE Plasma, GNOME) in a build without `portal-input`, input
//!     has no backend and the tool fails with a "no input backend" error
//!     (`wayland::NO_VPTR_MARKER`); foreground does not help there.
//!
//! - `foreground` — activate the target first, then inject. On X11 the target
//!   stays active afterwards (see `input/foreground.rs`: restoring the prior
//!   window would close a menu the action just opened).
//!   - **X11**: EWMH `_NET_ACTIVE_WINDOW` client message (the `wmctrl -a`
//!     equivalent) raise + activate.
//!   - **Wayland**: compositor-specific activate where supported; else the
//!     libei-to-focus path with an honest note.
//!   The agent's explicit last resort: it moves focus to the target. Matches the macOS / Windows `foreground` rung.

use serde_json::Value;

/// The shared per-call delivery mode; see [`pincer_core::delivery`].
pub use pincer_core::delivery::DeliveryMode;

/// JSON-schema fragment for the `delivery_mode` field. Include this in every
/// input tool's `input_schema.properties.delivery_mode`. Two modes, matching
/// the macOS / Windows surface.
pub fn delivery_mode_schema() -> Value {
    // Source the SHAPE (`type` + `enum`) from the shared canon so it can't drift
    // from macOS / Windows, while keeping the Linux-specific Wayland/X11 prose
    // (the gate compares shape only — descriptions may vary per platform). The
    // `default` advertisement is additive on top of the canon shape.
    //
    // Ten tools carry this text, so it holds only what picking a value needs.
    // Which targets refuse background input is in LINUX.md ("Delivery") and in
    // each refusal's own detail.
    let mut v = pincer_core::tool_schema::delivery_mode_schema_with(
        "\"background\" (default) acts without activating or raising the window; on \
         Wayland it reaches only the focused window. \"foreground\" activates and raises \
         the window (the pointer may move); it stays active afterwards. Use foreground \
         only when background is refused (background_unavailable) or unverifiable.",
    );
    v["default"] = serde_json::json!("background");
    v
}

/// Reason a `background` delivery cannot be performed on Wayland.
#[derive(Copy, Clone, Debug)]
pub enum BackgroundUnavailable {
    /// X11/Chromium does not accept synthetic pointer or keyboard input
    /// addressed to an occluded, unfocused renderer without briefly moving
    /// focus, which background delivery forbids.
    ChromiumInput,
    /// The remaining backend can only inject into the globally focused widget.
    FocusedInputOnly,
    /// X11 with no virtual pointer: the only background pointer route left is
    /// synthetic `XSendEvent`, which the target's toolkit ignores. Unlike
    /// [`Self::FocusedInputOnly`] it does not depend on which window has the
    /// focus (round 2 of the first-call test: a drag refusal named "the
    /// globally focused widget" while the target already held the focus).
    SyntheticPointerDropped,
    /// X11 click with modifier keys: its only background route is a synthetic
    /// `XSendEvent` press (accessible actions and the virtual pointer carry no
    /// modifier state), which the target's toolkit ignores. A virtual pointer
    /// in the session does not change that.
    ModifiedPressDropped,
    /// WebKitGTK rejects synthetic XSendEvent input and no real target-addressed
    /// pointer backend is available in this session.
    WebKitSyntheticInput,
}

impl BackgroundUnavailable {
    fn code(self) -> &'static str {
        match self {
            Self::ChromiumInput => "background_unavailable",
            Self::FocusedInputOnly => "background_unavailable",
            Self::SyntheticPointerDropped => "background_unavailable",
            Self::ModifiedPressDropped => "background_unavailable",
            Self::WebKitSyntheticInput => "background_unavailable",
        }
    }
    fn detail(self) -> &'static str {
        match self {
            Self::ChromiumInput => {
                "Chromium/Electron does not accept pointer or keyboard input \
                 addressed to an occluded, unfocused renderer through X11 \
                 background injection"
            }
            Self::FocusedInputOnly => {
                "the requested target has no focus-free input backend; the remaining input route can only deliver to the globally focused widget"
            }
            Self::SyntheticPointerDropped => {
                "this app ignores synthetic X pointer events, the only background pointer \
                 route in this session (it has no virtual pointer)"
            }
            Self::ModifiedPressDropped => {
                "this app ignores synthetic X pointer events, and a click with modifier keys \
                 has no other background route (accessible actions and the virtual pointer \
                 carry no modifier state)"
            }
            Self::WebKitSyntheticInput => {
                "WebKitGTK rejects synthetic XSendEvent input and this session has no real target-addressed pointer backend"
            }
        }
    }
}

/// Build the structured `background_unavailable` error returned when a
/// `delivery_mode:"background"` injection has no Wayland backend. Mirrors the
/// Windows silent-drop error so callers branch on `code` identically.
pub fn background_unavailable_error(
    reason: BackgroundUnavailable,
) -> pincer_core::protocol::ToolResult {
    let detail = reason.detail();
    pincer_core::delivery::background_unavailable_result(
        format!(
            "Background delivery is not available: {detail}. Retry this action with \
             delivery_mode:\"foreground\"; Pincer will activate the target window, \
             confirm it holds the input focus, and deliver real input to it."
        ),
        reason.code(),
        "background input is unavailable on this surface; retry this \
         action with delivery_mode:\"foreground\".",
        serde_json::json!({ "detail": detail }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focused_input_refusal_does_not_claim_an_x11_backend() {
        let result = background_unavailable_error(BackgroundUnavailable::FocusedInputOnly);
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(result.is_error, Some(true));
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        assert_eq!(
            structured["suggestion"],
            pincer_core::delivery::FOREGROUND_RETRY_SUGGESTION
        );
        let detail = structured["detail"].as_str().unwrap();
        assert!(detail.contains("globally focused widget"));
        assert!(!detail.contains("XTest"));
        assert!(!detail.contains("X11"));
        let text = result
            .content
            .iter()
            .filter_map(|content| match content {
                pincer_core::protocol::Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("XTest"));
        assert!(!text.contains("X11"));
        assert!(text.contains("delivery_mode:\"foreground\""));
    }

    #[test]
    fn synthetic_pointer_refusal_names_the_app_not_the_focus() {
        let result = background_unavailable_error(BackgroundUnavailable::SyntheticPointerDropped);
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        let detail = structured["detail"].as_str().unwrap();
        assert!(
            detail.contains("ignores synthetic X pointer events"),
            "{detail}"
        );
        assert!(!detail.contains("focused"), "{detail}");
    }

    #[test]
    fn delivery_mode_schema_advertises_two_modes() {
        let s = delivery_mode_schema();
        let en: Vec<&str> = s["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(en, vec!["background", "foreground"]);
        assert_eq!(s["default"], "background");
        let description = s["description"]
            .as_str()
            .expect("delivery_mode description");
        assert!(!description.contains("bring_to_front"));
    }
}
