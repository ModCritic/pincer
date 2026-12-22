//! Linux platform backend for pincer.
//!
//! Background automation on Linux via:
//! - /proc filesystem for process enumeration
//! - X11 _NET_CLIENT_LIST for window enumeration
//! - X11 XSendEvent for background mouse/keyboard injection (no focus steal)
//! - AT-SPI over D-Bus (the `atspi` crate, no subprocess) for the accessibility tree
//! - MIT-SHM or `XGetImage`, with ImageMagick `import` as a fallback, for window screenshots
//!
//! Wayland: falls back to xdg-output and virtual-keyboard protocols when
//! running under a Wayland compositor with XWayland support.

// Linux only. Every dependent (pincer, pincer-sdk, pincer-e2e) pulls this
// crate in under `cfg(target_os = "linux")`; built for any other target it is
// empty, so workspace-wide checks on macOS or Windows hosts still compile.
#![cfg(target_os = "linux")]
// Tool helpers return `Result<_, ToolResult>`: the error arm is the finished
// tool reply (see the note in pincer-core), not a propagated error.
#![allow(clippy::result_large_err)]

use pincer_core::tool::ToolRegistry;

pub mod a11y;
mod annotation_overlay;
mod at_point_policy;
pub mod atspi;
mod browser_consent_ui;
pub mod browser_platform;
mod browser_setup_ui;
pub mod capture;
mod capture_action_frame;
mod clipboard;
pub mod health_report;
pub mod history;
pub mod input;
pub mod installed_apps;
pub mod overlay;
pub mod overlay_capture;
pub mod pip;
pub mod pointer_shape;
pub mod pointer_shape_map;
pub mod proc_fs;
pub mod recording_hooks;
pub mod session_bus;
mod snapshot_queries;
pub mod terminal;
pub mod tools;
pub mod tty;
pub mod video_wayland;
pub mod wayland;
mod web_engine;
pub mod x11;
mod x11_client_pid;
pub mod xauth;

/// Install the Linux [`pincer_core::pointer_shape::PointerShapeBackend`]
/// (and the X11 real-cursor probe for `cursor_shape`). False when no display
/// is reachable, or when a backend is already installed.
pub fn install_pointer_shape_backend() -> bool {
    pointer_shape::install()
}

/// Where the live X11 tests may run, shared with pincer-testkit (which this
/// crate does not depend on); see its module documentation.
#[cfg(test)]
#[path = "../../pincer-testkit/src/throwaway_display.rs"]
pub(crate) mod throwaway_display;

/// Process-environment overrides for unit tests. Every lib test that changes
/// display variables must go through [`test_env::unreachable_x11_display`] or
/// [`throwaway_display`] so writers are serialized, on one lock, and the
/// prior values are restored even on panic.
#[cfg(test)]
pub(crate) mod test_env {
    use std::ffi::OsString;
    use std::sync::MutexGuard;

    pub(crate) struct DisplayOverride {
        display: Option<OsString>,
        wayland_display: Option<OsString>,
        enable_wayland: Option<OsString>,
        _lock: MutexGuard<'static, ()>,
    }

    /// Point `DISPLAY` at a server that cannot exist and hide
    /// `WAYLAND_DISPLAY`, so the X11 path is taken and its connect fails
    /// regardless of the host session.
    pub(crate) fn unreachable_x11_display() -> DisplayOverride {
        let lock = crate::throwaway_display::display_env_lock();
        let guard = DisplayOverride {
            display: std::env::var_os("DISPLAY"),
            wayland_display: std::env::var_os("WAYLAND_DISPLAY"),
            enable_wayland: std::env::var_os(crate::wayland::ENABLE_WAYLAND_ENV),
            _lock: lock,
        };
        std::env::set_var("DISPLAY", ":9999999");
        std::env::remove_var("WAYLAND_DISPLAY");
        guard
    }

    /// [`unreachable_x11_display`] inside a Wayland session with the native
    /// backend off: the default XWayland mode on KDE and GNOME, where
    /// `WAYLAND_DISPLAY` is set but window ids are X11 ones.
    pub(crate) fn xwayland_mode_display() -> DisplayOverride {
        let guard = unreachable_x11_display();
        std::env::set_var("WAYLAND_DISPLAY", "wayland-pincer-test-missing");
        std::env::remove_var(crate::wayland::ENABLE_WAYLAND_ENV);
        guard
    }

    /// Copy the executable `from` to `to` with `cp`, in a child process. A
    /// file this process writes itself is open for writing, for a moment,
    /// in any child another test thread forks meanwhile, until that child
    /// execs; running the copy then fails with ETXTBSY (text file busy).
    pub(crate) fn copy_executable(from: &str, to: &std::path::Path) {
        let status = std::process::Command::new("cp")
            .arg(from)
            .arg(to)
            .status()
            .expect("run cp");
        assert!(status.success(), "cp {from} {}", to.display());
    }

    /// Wait until `child` runs `program`: a spawned child shows its
    /// parent's executable and command line until its exec completes, which
    /// can be after spawn returned.
    pub(crate) fn wait_for_exec(child: &std::process::Child, program: &std::path::Path) {
        let program = std::fs::canonicalize(program).expect("the program exists");
        let link = format!("/proc/{}/exe", child.id());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read_link(&link).ok().as_deref() != Some(program.as_path()) {
            assert!(
                std::time::Instant::now() < deadline,
                "{} never ran {}",
                child.id(),
                program.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    impl Drop for DisplayOverride {
        fn drop(&mut self) {
            for (name, value) in [
                ("DISPLAY", self.display.take()),
                ("WAYLAND_DISPLAY", self.wayland_display.take()),
                (
                    crate::wayland::ENABLE_WAYLAND_ENV,
                    self.enable_wayland.take(),
                ),
            ] {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

/// Pure WSL-detection predicate, split out from [`is_wsl`] so both branches
/// are unit-testable without the process-global env / `OnceLock` cache.
/// `wsl_env_set` mirrors `$WSL_DISTRO_NAME`/`$WSL_INTEROP` being set; `osrelease`
/// is the `/proc/sys/kernel/osrelease` contents.
fn detect_wsl(wsl_env_set: bool, osrelease: Option<&str>) -> bool {
    if wsl_env_set {
        return true;
    }
    osrelease
        .map(|s| {
            let s = s.to_ascii_lowercase();
            s.contains("microsoft") || s.contains("wsl")
        })
        .unwrap_or(false)
}

/// True when this process is running under WSL (Windows Subsystem for Linux).
/// WSL leaks its identity through the kernel release string ("microsoft" /
/// "WSL") and `/proc/sys/kernel/osrelease`. Cheap, side-effect-free, cached
/// after the first probe.
pub fn is_wsl() -> bool {
    use std::sync::OnceLock;
    static IS_WSL: OnceLock<bool> = OnceLock::new();
    *IS_WSL.get_or_init(|| {
        let env_set = std::env::var_os("WSL_DISTRO_NAME").is_some()
            || std::env::var_os("WSL_INTEROP").is_some();
        let osrelease = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
        detect_wsl(env_set, osrelease.as_deref())
    })
}

/// Actionable hint appended to "no usable display" errors. Tailored for WSL,
/// where the common failure is "no real X/Wayland display, or WSLg geometry
/// isn't resolvable". Kept as a trailing fragment so callers can splice it
/// onto a more specific message. See issue #2005.
pub fn no_display_hint() -> String {
    let neither_display_set =
        std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none();
    if is_wsl() {
        " — no usable display detected (WSL). WSLg provides $DISPLAY/$WAYLAND_DISPLAY \
         under a recent Windows 11 + 'wsl --update'; on older setups install an X server \
         (e.g. VcXsrv) and export DISPLAY. pincer needs a real display to capture and \
         report screen size."
            .to_owned()
    } else if neither_display_set {
        " — no usable display detected: neither $DISPLAY (X11) nor $WAYLAND_DISPLAY is set. \
         Start an X server / Wayland compositor (or Xvfb for headless) before running pincer."
            .to_owned()
    } else {
        String::new()
    }
}

pub fn register_tools() -> ToolRegistry {
    wayland::ensure_nested_session();
    tools::build_registry(false)
}

/// `compat` is accepted for API compatibility and ignored: the `screenshot`
/// tool it used to swap for a window-scoped variant was removed, and
/// `get_window_state` is the screenshot path.
pub fn register_tools_with_cursor(cfg: cursor_overlay::CursorConfig, compat: bool) -> ToolRegistry {
    register_tools_with_cursor_and_provider(None, cfg, compat)
}

pub fn register_tools_with_cursor_and_provider(
    provider: Option<std::sync::Arc<dyn pincer_core::consent::ProtectedConsentProvider>>,
    cfg: cursor_overlay::CursorConfig,
    compat: bool,
) -> ToolRegistry {
    wayland::ensure_nested_session();
    wayland::overlay::set_config(cfg.clone());
    if cfg.enabled {
        overlay::init(cfg.clone());
        overlay::run_on_thread();
    }
    tools::build_registry_with_provider(compat, provider)
}

/// Standalone daemon startup recovery. Keep this out of registry construction:
/// read-only commands such as describe/list-tools must not mutate X11 devices.
pub fn recover_orphaned_mpx_devices() {
    input::reap_orphaned_master_pointers();
}

#[cfg(test)]
mod display_detection_tests {
    use super::detect_wsl;

    #[test]
    fn wsl_env_var_short_circuits() {
        // $WSL_DISTRO_NAME / $WSL_INTEROP present → WSL regardless of osrelease.
        assert!(detect_wsl(true, None));
        assert!(detect_wsl(true, Some("6.1.0-generic")));
    }

    #[test]
    fn wsl2_osrelease_microsoft_tag_detected() {
        // Real WSL2 kernel release string (verified live on a WSL2 box).
        assert!(detect_wsl(false, Some("6.18.33.1-microsoft-standard-WSL2")));
    }

    #[test]
    fn wsl1_osrelease_microsoft_tag_detected() {
        // WSL1 kernels also carry the Microsoft tag, mixed-case.
        assert!(detect_wsl(false, Some("4.4.0-19041-Microsoft")));
    }

    #[test]
    fn plain_linux_is_not_wsl() {
        assert!(!detect_wsl(false, Some("6.8.0-39-generic")));
        assert!(!detect_wsl(false, None));
    }
}
