//! Win32 API wrappers for window/process enumeration.

pub mod apps;
pub mod combo;
pub mod installed_apps;
pub mod windows;

pub use apps::{is_descendant, list_descendants, list_processes, related_processes, ProcessInfo};
pub use installed_apps::{list_installed_apps, InstalledApp};
pub(crate) use windows::{
    capture_foreground_target, find_window_by_pid_and_handle,
    foreground_matches_target_or_owned_window, frame_rect, insert_above, is_above,
    is_pincer_overlay, list_windows_via_win32, list_windows_win32_first, lookup_window_for_pid,
    resolve_uwp_app_pid, window_owner_pid, window_title, ForegroundTarget, PidWindowLookup,
    CURSOR_CLASS, DRAWING_CLASS,
};
pub use windows::{list_windows, resolve_uwp_host_window, WindowInfo};
