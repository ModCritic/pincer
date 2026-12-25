//! Terminal-emulator detection for the Windows `type_text` path.
//!
//! Terminal emulators (Windows Terminal, mintty / Git-Bash, Vim, NeoVim)
//! consume keyboard input through console / conpty
//! channels, not through the GUI's WM_CHAR queue. PostMessage(WM_CHAR)
//! against those hosts is silently dropped — the user reports
//! "type was acknowledged but nothing appeared". We detect the target
//! by window class name; in background, type_text to a terminal returns
//! `background_unavailable` (escalate to `delivery_mode:"foreground"`,
//! which delivers via SendInput Unicode) rather than fronting it. The classic
//! console window (`ConsoleWindowClass`) is the opposite case, see
//! [`TypeTextPolicy::Posted`].
//!
//! Adding a new terminal: append a class-name prefix to
//! [`TERMINAL_CLASS_PREFIXES`] and a coverage entry in the tests.

/// Window class names (or class-name prefixes) of Windows terminal
/// hosts. PostMessage(WM_CHAR) is unreliable against any class on
/// this list except `ConsoleWindowClass`; `type_text` asks for the
/// foreground, where it sends SendInput Unicode key events.
///
/// - `CASCADIA_HOSTING_WINDOW_CLASS`: Windows Terminal (wt.exe) /
///   modern conhost.
/// - `mintty`: Git Bash / Cygwin / MSYS2.
/// - `ConsoleWindowClass`: legacy console host (cmd.exe, powershell.exe).
/// - `Vim`, `nvim`: GVim and NeoVim host windows; both consume keys
///   through their own VT input pipeline, so WM_CHAR drops on the
///   floor.
///
/// Match is a `starts_with` against the HWND's class name (case-
/// sensitive — class names are registered case-significantly on
/// Windows).
pub const TERMINAL_CLASS_PREFIXES: &[&str] = &[
    "CASCADIA_HOSTING_WINDOW_CLASS",
    "ConsoleWindowClass",
    "mintty",
    "nvim",
    "Vim",
];

/// Whether `type_text` has a known honest delivery route for a window class.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum TypeTextPolicy {
    Supported,
    ForegroundRequired,
    /// The classic console window takes posted `WM_CHAR`, in front or not.
    /// SendInput Unicode works in cmd but not in PowerShell, whose line editor
    /// (PSReadLine) ignores the `VK_PACKET` key those events carry. Measured on GitHub's Windows
    /// Server 2025 (x64) and Windows 11 ARM64 machines, 2026-12-25: a
    /// 160-character line with accents arrived whole in cmd and in Windows
    /// PowerShell when posted, 3 of 3 times each, and SendInput Unicode never
    /// reached PowerShell's prompt.
    Posted,
}

/// Whether `hwnd` is a classic console window. Windows gives the shell's
/// process and thread as its owner, but conhost runs the window and reads its
/// input.
#[cfg(target_os = "windows")]
pub(crate) fn is_classic_console(hwnd: u64) -> bool {
    crate::input::delivery::read_class_name(hwnd).starts_with("ConsoleWindowClass")
}

/// Returns `true` when `class_name` (typically the result of
/// `GetClassNameW`) matches a known terminal-host class via prefix.
pub fn class_matches_terminal(class_name: &str) -> bool {
    if class_name.is_empty() {
        return false;
    }
    TERMINAL_CLASS_PREFIXES
        .iter()
        .any(|p| class_name.starts_with(p))
}

/// Decide the terminal route before invoking either PostMessage or SendInput.
pub(crate) fn type_text_policy_for_class(class_name: &str, foreground: bool) -> TypeTextPolicy {
    if class_name.starts_with("ConsoleWindowClass") {
        TypeTextPolicy::Posted
    } else if class_matches_terminal(class_name) && !foreground {
        TypeTextPolicy::ForegroundRequired
    } else {
        TypeTextPolicy::Supported
    }
}

/// Resolve [`TypeTextPolicy`] for a live HWND.
#[cfg(target_os = "windows")]
pub(crate) fn type_text_policy(hwnd: u64, foreground: bool) -> TypeTextPolicy {
    if hwnd == 0 {
        return TypeTextPolicy::Supported;
    }
    let class = crate::input::delivery::read_class_name(hwnd);
    type_text_policy_for_class(&class, foreground)
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn type_text_policy(_hwnd: u64, _foreground: bool) -> TypeTextPolicy {
    TypeTextPolicy::Supported
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_documented_terminal_classes() {
        // Real-world class names observed in the wild.
        for name in [
            "CASCADIA_HOSTING_WINDOW_CLASS",
            "CASCADIA_HOSTING_WINDOW_CLASS_0", // suffixed instance
            "mintty",
            "mintty_window",
            "ConsoleWindowClass",
            "Vim",
            "nvim",
        ] {
            assert!(
                class_matches_terminal(name),
                "expected terminal class {name:?} to match"
            );
        }
    }

    #[test]
    fn rejects_non_terminal_classes() {
        for name in [
            "Chrome_WidgetWin_0",
            "Chrome_WidgetWin_1",
            "Notepad",
            "WordPadClass",
            "HwndWrapper[default;;abc-123]", // WPF
            "gdkWindowToplevel",             // GTK
            "Edit",
            "Static",
            "",
        ] {
            assert!(
                !class_matches_terminal(name),
                "expected non-terminal class {name:?} to NOT match"
            );
        }
    }

    #[test]
    fn the_classic_console_gets_posted_text_in_both_delivery_modes() {
        for foreground in [false, true] {
            assert_eq!(
                type_text_policy_for_class("ConsoleWindowClass", foreground),
                TypeTextPolicy::Posted
            );
        }
    }

    #[test]
    fn other_terminals_still_allow_foreground_delivery() {
        assert_eq!(
            type_text_policy_for_class("CASCADIA_HOSTING_WINDOW_CLASS", false),
            TypeTextPolicy::ForegroundRequired
        );
        assert_eq!(
            type_text_policy_for_class("CASCADIA_HOSTING_WINDOW_CLASS", true),
            TypeTextPolicy::Supported
        );
        assert_eq!(
            type_text_policy_for_class("Notepad", false),
            TypeTextPolicy::Supported
        );
    }
}
