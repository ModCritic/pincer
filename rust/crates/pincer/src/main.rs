#![recursion_limit = "256"]

//! pincer — cross-platform background computer-use automation daemon.
//!
//! Runs a daemon-backed MCP JSON-RPC 2.0 proxy over stdio. The platform
//! backend lives in the `serve` daemon selected at compile time.
//!
//! Extra CLI flags (consumed here, not by MCP):
//!   --cursor-theme <installed-theme-id>   installed cursor theme
//!   --cursor-reduced-motion <auto|on|off> accessibility motion preference
//!   --no-overlay                          start with overlay disabled
//!   --glide-ms     <f64>                  glide duration override
//!   --dwell-ms     <f64>                  post-click dwell override
//!   --idle-hide-ms <f64>                  idle-hide timeout override
//!
//! On macOS, `serve` keeps AppKit work on the main thread while its socket loop
//! runs in the background. MCP and CLI client processes never initialize the
//! platform tool registry.

mod autostart;
mod broken_pipe;
mod bundle;
mod cli;
mod doctor;
mod envelope_service;
mod history_runtime;
mod mcp_envelope;
mod mcp_http;
mod mcp_stdio;
mod permission_gate;
mod private_worker;
mod protocol_stdout;
mod proxy;
mod responsibility;
mod sdk_adapter;
mod serve;
mod skills;
mod stop;
mod termination;

use std::sync::Arc;
use tracing_subscriber::EnvFilter;

fn init_logging() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(log_filter(&std::env::var("PINCER_LOG").unwrap_or_default()))
        .init();
}

fn log_filter(pincer_log: &str) -> EnvFilter {
    EnvFilter::builder().parse_lossy(format!("warn,{pincer_log}"))
}

#[cfg(test)]
mod log_filter_tests {
    use super::log_filter;

    #[test]
    fn pincer_log_sets_the_level_and_warn_is_the_default() {
        assert_eq!(log_filter("").to_string(), "warn");
        assert_eq!(log_filter("info").to_string(), "info");
        assert_eq!(log_filter("debug").to_string(), "debug");
        assert_eq!(log_filter("pincer=loud").to_string(), "warn");
        let scoped = log_filter("pincer=info").to_string();
        assert!(
            scoped.contains("pincer=info") && scoped.contains("warn"),
            "{scoped}"
        );
    }
}

fn configure_startup_permission_mode(
    permission_mode: Option<&str>,
    dangerously_bypass_approvals: bool,
    capability_manifest: Option<&str>,
    approve_capability_manifest: bool,
    grants: &[String],
) -> anyhow::Result<()> {
    if let Some(mode) = permission_mode {
        std::env::set_var(pincer_core::authorization::PERMISSION_MODE_ENV, mode);
    } else if dangerously_bypass_approvals
        && std::env::var_os(pincer_core::authorization::PERMISSION_MODE_ENV).is_none()
    {
        // The alarming CLI flag is both the unrestricted-mode selector and
        // the user's explicit launch-time risk acknowledgement. Embedded and
        // environment-driven launchers retain the two-part mode + acceptance
        // contract because they do not pass through this CLI normalization.
        std::env::set_var(
            pincer_core::authorization::PERMISSION_MODE_ENV,
            "unrestricted",
        );
    }
    if dangerously_bypass_approvals {
        std::env::set_var(pincer_core::authorization::DANGEROUS_BYPASS_ENV, "1");
    }
    if let Some(path) = capability_manifest {
        std::env::set_var(
            pincer_core::session_manifest::CAPABILITY_MANIFEST_FILE_ENV,
            path,
        );
    }
    if approve_capability_manifest {
        std::env::set_var(
            pincer_core::session_manifest::CAPABILITY_MANIFEST_APPROVED_ENV,
            "1",
        );
    }
    let mode =
        pincer_core::authorization::configured_permission_mode().map_err(anyhow::Error::msg)?;
    if !grants.is_empty() && mode != pincer_core::authorization::PermissionMode::Standard {
        anyhow::bail!("--grant is valid only in standard permission mode");
    }
    pincer_core::authorization::configure_launch_grants(grants).map_err(anyhow::Error::msg)?;
    pincer_core::authorization::validate_startup_authorization()?;
    if pincer_core::authorization::configured_permission_mode()
        .is_ok_and(|mode| mode == pincer_core::authorization::PermissionMode::Unrestricted)
    {
        eprintln!(
            "DANGER: Pincer is running in unrestricted mode. Runtime approval prompts are disabled; prompt injection or unintended input may act with every capability allowed by the built-in, managed, and user policy ceilings. Use only in a disposable or fully trusted environment."
        );
    }
    Ok(())
}

/// Telemetry was removed from this build at compile time. The subcommand still
/// parses so scripts that call it keep working; every form reports the removal.
fn run_telemetry_command(command: cli::TelemetryCommand) {
    const REMOVED: &str =
        "Telemetry was removed from this build; nothing is collected, stored or sent.";
    match command {
        cli::TelemetryCommand::Status { json: true } => println!(
            "{}",
            serde_json::json!({ "enabled": false, "removed": true, "detail": REMOVED })
        ),
        cli::TelemetryCommand::Inspect { event } => {
            eprintln!("pincer: no payload for '{event}'. {REMOVED}");
            std::process::exit(64);
        }
        cli::TelemetryCommand::InstallEvent
        | cli::TelemetryCommand::Enable
        | cli::TelemetryCommand::Disable
        | cli::TelemetryCommand::Status { json: false }
        | cli::TelemetryCommand::ResetId => println!("{REMOVED}"),
    }
}

fn run_cursor_theme_command(args: &[String]) -> ! {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("pincer: cannot locate cursor-theme compiler: {error}");
            std::process::exit(1);
        }
    };
    let binary_name = if cfg!(target_os = "windows") {
        "pincer-cursor-theme.exe"
    } else {
        "pincer-cursor-theme"
    };
    let sidecar = executable
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(binary_name);
    let status = match std::process::Command::new(&sidecar).args(args).status() {
        Ok(status) => status,
        Err(error) => {
            eprintln!(
                "pincer: cursor-theme compiler is unavailable at {}: {error}",
                sidecar.display()
            );
            eprintln!("Reinstall Pincer so the matching authoring sidecar is present.");
            std::process::exit(1);
        }
    };
    std::process::exit(status.code().unwrap_or(1));
}

/// Wire up the experimental picture-in-picture preview window.
///
/// Called from every long-running entry point (Serve and Mcp on all
/// platforms; the `Call` arm intentionally skips PiP since the
/// per-call binaries don't keep an AppKit/event loop alive long
/// enough to be useful).
///
/// No-op when `--experimental-pip` is not on argv. On Windows / Linux
/// startup returns "not yet implemented" — we log and continue
/// without a window so the rest of the daemon keeps working.
fn maybe_init_pip() {
    let cfg = match pip_preview::default_config_path() {
        Some(p) => pip_preview::PipConfig::from_args_and_file(&p),
        None => pip_preview::PipConfig::from_args(),
    };
    if !cfg.enabled {
        return;
    }

    #[cfg(target_os = "macos")]
    let backend = platform_macos::pip::start(&cfg);
    #[cfg(target_os = "windows")]
    let backend = platform_windows::pip::start(&cfg);
    #[cfg(target_os = "linux")]
    let backend = platform_linux::pip::start(&cfg);

    match backend {
        Ok(backend) => {
            // Bridge: when the tool dispatcher in pincer-core wants
            // to push a frame, forward to the live backend handle.
            // We move the Box into a static Mutex<Option<...>> so the
            // closure can re-borrow on every call without taking
            // ownership of the trait object.
            use std::sync::Mutex as StdMutex;
            static BACKEND: std::sync::OnceLock<
                StdMutex<Option<Box<dyn pip_preview::PipBackend>>>,
            > = std::sync::OnceLock::new();
            let _ = BACKEND.set(StdMutex::new(Some(backend)));
            pincer_core::pip_hook::set_pip_push_fn(|frame| {
                if let Some(slot) = BACKEND.get() {
                    if let Some(b) = slot.lock().unwrap().as_ref() {
                        b.push_frame(pip_preview::PipFrame {
                            png_bytes: frame.png_bytes,
                            action_label: frame.action_label,
                            timestamp_ms: frame.timestamp_ms,
                        });
                    }
                }
            });
            eprintln!(
                "⚗️  PiP preview enabled (experimental — macOS only today; \
                 see https://github.com/ModCritic/pincer/issues for follow-up)"
            );
        }
        Err(e) => {
            eprintln!("⚗️  PiP preview requested but unavailable: {e}");
        }
    }
}

// ── Public SDK runtime host ──────────────────────────────────────────────

fn register_host_tools(registry: &mut pincer_core::tool::ToolRegistry) {
    history_runtime::register_host_tools(registry);
}

/// Construct the canonical SDK-owned runtime for the CLI or daemon host.
/// The private socket and MCP layers consume this object downstream.
fn build_driver(
    cursor: cursor_overlay::CursorConfig,
    compatibility_mode: bool,
    host_owns_permission_ux: bool,
) -> Result<Arc<pincer_sdk::Pincer>, pincer_sdk::DriverError> {
    pincer_sdk::Pincer::try_create_service_for_host(pincer_sdk::DriverHostOptions {
        cursor,
        host_owns_permission_ux,
        host_bundle_id: std::env::var(pincer_core::HOST_BUNDLE_ID_ENV).ok(),
        claude_code_compatibility: compatibility_mode,
        prepare_desktop_environment: true,
        register_host_tools: Some(register_host_tools),
        authorization_host: None,
        activity_observer: None,
    })
}

#[cfg(test)]
fn build_driver_without_cursor() -> Arc<pincer_sdk::Pincer> {
    build_driver(
        cursor_overlay::CursorConfig {
            enabled: false,
            ..cursor_overlay::CursorConfig::default()
        },
        false,
        false,
    )
    .expect("test host requires an available desktop runtime")
}

/// Load the canonical SDK inventory without constructing an action runtime.
///
/// Finite metadata commands remain usable from non-interactive Windows
/// sessions, while `serve`, MCP, and direct SDK creation still fail closed
/// before accepting desktop actions.
fn inspect_tools_without_runtime() -> serde_json::Value {
    pincer_sdk::Pincer::inspect_host_tools(pincer_sdk::DriverHostOptions {
        cursor: cursor_overlay::CursorConfig {
            enabled: false,
            ..cursor_overlay::CursorConfig::default()
        },
        host_owns_permission_ux: false,
        host_bundle_id: None,
        claude_code_compatibility: false,
        prepare_desktop_environment: false,
        register_host_tools: Some(register_host_tools),
        authorization_host: None,
        activity_observer: None,
    })
}

#[cfg(test)]
fn test_runtime_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// The PID file for `pincer serve` without `--pid-file`. When there is no
/// private default directory the daemon runs without a PID file rather than
/// write one into a shared directory.
fn default_serve_pid_file() -> Option<String> {
    serve::try_default_pid_file_path()
        .map_err(|error| eprintln!("pincer: running without a PID file: {error}"))
        .ok()
}

/// Environment variable that tells a test it is running as the child copy
/// started by [`run_test_child`].
#[cfg(test)]
const TEST_CHILD_ENV: &str = "PINCER_TEST_CHILD";

/// True inside the child copy of a test started by [`run_test_child`].
#[cfg(test)]
fn is_test_child() -> bool {
    std::env::var_os(TEST_CHILD_ENV).is_some()
}

/// Run the single test `name` again in a fresh copy of this test binary, with
/// `set` added to and `remove` taken out of its environment. Tests that need
/// process-wide state (environment variables, descriptor limits) run their
/// body in the child so the parallel test threads here never see it. Panics
/// with the child's output when it fails or outlives `timeout`.
#[cfg(test)]
fn run_test_child(
    name: &str,
    set: &[(&str, &std::ffi::OsStr)],
    remove: &[&str],
    timeout: std::time::Duration,
) {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(TEST_CHILD_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in set {
        command.env(key, value);
    }
    for key in remove {
        command.env_remove(key);
    }
    let mut child = command.spawn().unwrap();
    // Drain both pipes on threads so a chatty child never blocks on a full
    // pipe while this loop waits for it to exit.
    let mut stdout_pipe = child.stdout.take().unwrap();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stdout_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout_pipe, &mut text);
        text
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stderr_pipe, &mut text);
        text
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let stdout = stdout_reader.join().unwrap();
    let stderr = stderr_reader.join().unwrap();
    let Some(status) = status else {
        panic!(
            "test child {name} did not finish within {timeout:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    };
    assert!(
        status.success() && stdout.contains("1 passed"),
        "test child {name} failed ({status})\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

fn run_mcp_direct(compatibility_mode: bool) -> anyhow::Result<()> {
    // Validate immutable process policy before platform initialization. The
    // adapter repeats this check before reading stdin as defense in depth.
    pincer_core::authorization::validate_startup_authorization()?;
    pincer_core::policy::validate_configured_policy()?;
    // The same startup recovery `pincer serve` runs: remove the XI2 master
    // pointers a crashed Pincer left behind. Masters whose owning process
    // still runs (another live Pincer) are kept.
    #[cfg(target_os = "linux")]
    platform_linux::recover_orphaned_mpx_devices();
    let cursor = cursor_overlay::CursorConfig::from_args();
    // A plain stdio MCP process does not provide the required AppKit
    // main-thread host adapter. Explicit direct mode on macOS must therefore
    // expose facility_unavailable instead of initializing an overlay that can
    // report success without a usable UI owner. Private-worker and app-service
    // hosts keep the full facility.
    #[cfg(target_os = "macos")]
    let cursor = {
        let mut cursor = cursor;
        cursor.enabled = false;
        cursor
    };
    let driver = build_driver(cursor, compatibility_mode, true)?;
    proxy::run_direct_blocking(driver)
}

/// Give the MCP stream its own descriptor before anything in `pincer mcp`
/// can print, so a library's stray print goes to stderr (see
/// [`protocol_stdout`]); exit when that fails.
fn claim_stdout_for_mcp() {
    if let Err(error) = protocol_stdout::claim_at_startup() {
        eprintln!("pincer: cannot set up stdout for MCP: {error}");
        std::process::exit(1);
    }
}

fn history_admission_requested(explicit: bool, persisted: bool) -> bool {
    explicit || persisted
}

#[cfg(test)]
mod history_admission_tests {
    use super::history_admission_requested;

    #[test]
    fn persisted_preview_admission_survives_a_relaunch_without_the_cli_flag() {
        assert!(history_admission_requested(false, true));
    }

    #[test]
    fn admission_requires_an_explicit_or_persisted_request() {
        assert!(!history_admission_requested(false, false));
        assert!(history_admission_requested(true, false));
        assert!(history_admission_requested(true, true));
    }
}

fn mcp_uses_direct_runtime(socket: Option<&str>, direct: bool) -> anyhow::Result<bool> {
    mcp_uses_direct_runtime_for(
        pincer_core::embedded_mode(),
        socket,
        cfg!(target_os = "macos"),
        direct,
        history_runtime::preview_admitted_preference(),
    )
}

fn mcp_uses_direct_runtime_for(
    embedded: bool,
    socket: Option<&str>,
    macos: bool,
    direct: bool,
    history_preview_admitted: bool,
) -> anyhow::Result<bool> {
    if direct && socket.is_some() {
        anyhow::bail!("--direct and --socket are mutually exclusive");
    }
    if direct {
        return Ok(true);
    }
    if embedded && socket.is_none() {
        anyhow::bail!("embedded hosts must provide their private service endpoint with --socket");
    }
    if macos {
        // Preserve LaunchServices/TCC attribution for normal macOS clients.
        Ok(false)
    } else {
        Ok(socket.is_none() && !history_preview_admitted)
    }
}

#[cfg(test)]
mod mcp_runtime_selection_tests {
    use super::mcp_uses_direct_runtime_for;

    #[test]
    fn embedded_host_without_private_endpoint_fails_closed() {
        let error = mcp_uses_direct_runtime_for(true, None, false, false, false).unwrap_err();
        assert!(error.to_string().contains("--socket"));
        let error = mcp_uses_direct_runtime_for(true, None, true, false, false).unwrap_err();
        assert!(error.to_string().contains("--socket"));
    }

    #[test]
    fn normal_linux_and_windows_stdio_own_the_runtime() {
        assert!(mcp_uses_direct_runtime_for(false, None, false, false, false).unwrap());
        assert!(!mcp_uses_direct_runtime_for(false, Some("service"), false, false, false).unwrap());
        assert!(!mcp_uses_direct_runtime_for(false, None, false, false, true).unwrap());
    }

    #[test]
    fn normal_macos_stdio_preserves_the_service_boundary() {
        assert!(!mcp_uses_direct_runtime_for(false, None, true, false, false).unwrap());
        assert!(!mcp_uses_direct_runtime_for(false, Some("service"), true, false, false).unwrap());
    }

    #[test]
    fn explicit_direct_owns_the_runtime_on_macos_and_in_embedded_hosts() {
        assert!(mcp_uses_direct_runtime_for(false, None, true, true, false).unwrap());
        assert!(mcp_uses_direct_runtime_for(true, None, true, true, false).unwrap());
        assert!(mcp_uses_direct_runtime_for(true, None, false, true, false).unwrap());
        let error =
            mcp_uses_direct_runtime_for(false, Some("service"), true, true, false).unwrap_err();
        assert!(error.to_string().contains("mutually exclusive"));
    }
}

// ── macOS entry-point ─────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
fn main() {
    pincer_core::build_info::init(env!("PINCER_GIT_SHA"));
    if let Some(code) = platform_macos::permissions::gate::run_permission_probe_if_requested() {
        std::process::exit(code);
    }
    // The packaged uninstaller needs a truly offline, pre-telemetry purge
    // path while this exact signed executable still exists on disk.
    if let Some(code) = history_runtime::run_offline_purge_if_requested() {
        std::process::exit(code);
    }
    init_logging();
    if let Some(code) = cli::run_permissions_host_request_if_requested() {
        std::process::exit(code);
    }
    if let Some(generation) = private_worker::requested_generation() {
        let (initialized_tx, initialized_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let code = match private_worker::run(generation, Some(initialized_tx)) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("pincer private worker: {error}");
                    1
                }
            };
            // AppKit's event loop is process-long. This directly supervised
            // child has no reusable endpoint, so protocol completion owns the
            // worker process lifetime.
            std::process::exit(code);
        });
        if initialized_rx.recv().unwrap_or(false) {
            platform_macos::cursor::overlay::run_on_main_thread();
        }
        return;
    }
    broken_pipe::install_for_finite_command_from_argv();

    // ── CLI subcommand dispatch ──────────────────────────────────────────────
    // Handled before AppKit init so `list-tools` / `describe` / `call` exit
    // cleanly without starting the overlay or NSApplication.
    let command = cli::parse_command();
    match command {
        cli::Command::Telemetry(command) => {
            run_telemetry_command(command);
        }
        cli::Command::ListTools => {
            let tools = inspect_tools_without_runtime();
            cli::run_list_tools(&tools);
        }
        cli::Command::Describe(name) => {
            let tools = inspect_tools_without_runtime();
            cli::run_describe(&tools, &name);
        }
        cli::Command::McpConfig { client } => {
            cli::run_mcp_config(client.as_deref());
        }
        cli::Command::Manifest { pretty } => {
            // Surface 8: machine-readable CLI manifest. Read-only — no
            // registry build needed, no daemon contact.
            cli::run_manifest(pretty);
        }
        cli::Command::Call {
            tool,
            json_args,
            screenshot_out_file,
            socket,
        } => {
            cli::run_call(&tool, json_args, screenshot_out_file, socket);
        }
        cli::Command::Serve {
            socket,
            pid_file,
            permission_mode,
            dangerously_bypass_approvals,
            capability_manifest,
            approve_capability_manifest,
            no_permissions_gate,
            claude_code_compat,
            grants,
            experimental_history,
        } => {
            // Take the MCP HTTP token out of the environment before any
            // runtime thread exists, so apps the daemon launches never
            // inherit it (DAEMON-4).
            mcp_http::capture_auth_token();
            if let Err(error) = configure_startup_permission_mode(
                permission_mode.as_deref(),
                dangerously_bypass_approvals,
                capability_manifest.as_deref(),
                approve_capability_manifest,
                &grants,
            ) {
                eprintln!("pincer: authorization startup error: {error}");
                std::process::exit(64);
            }
            responsibility::reexec_disclaimed_if_needed();
            if let Err(error) = history_runtime::configure_admission(history_admission_requested(
                experimental_history,
                history_runtime::preview_admitted_preference(),
            )) {
                eprintln!("pincer: Computer History admission error: {error}");
                std::process::exit(1);
            }
            history_runtime::configure_daemon_launch_state(
                permission_mode.as_deref(),
                dangerously_bypass_approvals,
                capability_manifest.as_deref(),
                approve_capability_manifest,
                no_permissions_gate,
                claude_code_compat,
                &grants,
            );
            let gate_opts =
                platform_macos::permissions::GateOpts::from_env_and_flag(no_permissions_gate);
            // Fail closed until a fresh helper-process probe completes. This
            // also covers a probe launch failure without letting the serving
            // process perform and cache its own negative TCC preflight.
            permission_gate::set_pending(!gate_opts.opt_out);
            let pip_cfg = match pip_preview::default_config_path() {
                Some(p) => pip_preview::PipConfig::from_args_and_file(&p),
                None => pip_preview::PipConfig::from_args(),
            };
            maybe_init_pip();

            // Agent-cursor overlay. The DAEMON is the process that actually
            // performs clicks / AX presses, so the overlay NSWindow + render
            // loop must run HERE. The MCP proxy never renders, so the daemon
            // owns every cursor command and window. Init the channel before spawning
            // the serve thread so `run_on_main_thread()` always finds it ready.
            let cursor_cfg = cursor_overlay::CursorConfig::from_args();

            // Honour the compat flag forwarded by the MCP proxy
            // (launch_daemon_and_wait passes `serve
            // --claude-code-computer-use-compat`). The Serve arm is the daemon
            // the proxy talks to, so without this the proxy path always served
            // the full screenshot tool regardless of the client's request.
            let driver = match build_driver(
                cursor_cfg.clone(),
                claude_code_compat,
                pincer_core::embedded_mode(),
            ) {
                Ok(driver) => driver,
                Err(error) => {
                    eprintln!("pincer: cannot create desktop runtime: {error}");
                    std::process::exit(1);
                }
            };
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            let pid_path = pid_file.or_else(default_serve_pid_file);

            // Bind the Unix socket FIRST, on a background thread, BEFORE
            // running the (blocking) permissions gate (#1761).
            //
            // The gate's `wait_for_grants` blocks while `io.github.modcritic.pincer`
            // is ungranted. Fresh helper processes poll TCC until the user
            // grants or the deadline elapses. If serve ran after the gate,
            // the daemon's socket wouldn't appear for minutes on first
            // launch, so `permissions grant` / MCP clients launched via
            // `open -n -g -a Pincer --args serve` (the correct-TCC-
            // attribution path) couldn't reach the daemon to even report
            // "pending". Binding the socket first makes the daemon
            // reachable within ~1s while the gate works toward the grant.
            //
            // A Unix socket + tokio accept loop has no main-thread
            // requirement, so serve runs on a background thread. The gate
            // stays on the MAIN thread for its NSPanel; short-lived helper
            // processes own prompt and status APIs. The serving process never performs
            // a negative TCC preflight, so its socket and accepted connections
            // remain stable while helper processes refresh permission state.
            let serve_handle = std::thread::Builder::new()
                .name("pincer-serve".into())
                .spawn(move || {
                    serve::run_serve_cmd(driver, &sp, pid_path.as_deref());
                    std::process::exit(0);
                })
                .expect("spawn serve thread");

            // Socket is binding/bound now → daemon reachable while we gate.
            //
            // First-launch permissions gate (Swift PermissionsGate parity).
            // Runs on every `serve` start; no-op when both grants are
            // already active.  Honors --no-permissions-gate and
            // PINCER_PERMISSIONS_GATE=0 for CI / headless.
            //
            let gate_result = platform_macos::permissions::run_if_needed(gate_opts);
            if gate_result.is_ok() {
                permission_gate::set_pending(false);
            }
            if let Err(e) = gate_result {
                eprintln!("[pincer] permissions gate: {e}");
                eprintln!(
                    "[pincer] desktop tool calls remain gated; grant Accessibility and \
                     Screen Recording permissions, then restart the daemon."
                );
            }

            // Keep the main thread alive for the daemon.
            //
            // The agent-cursor overlay and PiP both need the AppKit main run
            // loop. The overlay's loop is NSApplication.run() plus the cursor
            // command consumer, so it also drains the dispatch_async_f calls
            // that create the PiP window and push its frames. Run it whenever
            // the cursor is enabled; PiP's own loop alone would leave cursor
            // commands unconsumed. Without either, just join the serve thread
            // so the process stays up as long as the daemon does.
            if cursor_cfg.enabled {
                platform_macos::cursor::overlay::run_on_main_thread();
                let _ = serve_handle.join();
            } else if pip_cfg.enabled {
                platform_macos::pip::run_appkit_main_loop();
            } else {
                let _ = serve_handle.join();
            }
        }
        cli::Command::Stop {
            socket,
            expected_pid,
        } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            match expected_pid {
                Some(pid) => stop::run_pid_bound_stop_cmd(&sp, pid),
                None => serve::run_stop_cmd(&sp),
            }
        }
        cli::Command::Revoke {
            socket,
            session,
            all,
        } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            serve::run_revoke_cmd(&sp, session.as_deref(), all);
        }
        cli::Command::Status { socket, pid_file } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            let pid_path = pid_file.unwrap_or_else(serve::default_pid_file_path);
            serve::run_status_cmd(&sp, &pid_path);
        }
        cli::Command::Sessions { json, socket } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            serve::run_sessions_list_cmd(&sp, json);
        }
        cli::Command::Recording {
            subcommand,
            args,
            socket,
        } => {
            cli::run_recording_cmd(&subcommand, &args, socket.as_deref());
        }
        cli::Command::History {
            subcommand,
            args,
            socket,
            json,
            confirmed,
        } => {
            cli::run_history_cmd(&subcommand, &args, socket.as_deref(), json, confirmed);
        }
        cli::Command::DumpDocs { pretty, doc_type } => {
            let tools = inspect_tools_without_runtime();
            cli::run_dump_docs_with_type(&tools, pretty, &doc_type);
        }
        cli::Command::Doctor { json } => {
            cli::run_doctor_cmd(json);
        }
        cli::Command::Diagnose => {
            cli::run_diagnose_cmd();
        }
        cli::Command::Permissions { subcommand, json } => {
            cli::run_permissions_cmd(&subcommand, json);
        }
        cli::Command::Autostart { subcommand } => {
            autostart::run_autostart_cmd(&subcommand);
        }
        cli::Command::Skills { subcommand, flags } => {
            skills::run(&subcommand, &flags);
        }
        cli::Command::CursorTheme { args } => {
            run_cursor_theme_command(&args);
        }
        cli::Command::Config {
            subcommand,
            key,
            value,
            socket,
        } => {
            cli::run_config_cmd(
                subcommand.as_deref(),
                key.as_deref(),
                value.as_deref(),
                socket.as_deref(),
            );
        }
        cli::Command::Mcp {
            socket,
            direct,
            claude_code_compat,
            grants,
        } => {
            claim_stdout_for_mcp();
            let result = match mcp_uses_direct_runtime(socket.as_deref(), direct) {
                Ok(true) => {
                    if let Err(error) =
                        configure_startup_permission_mode(None, false, None, false, &grants)
                    {
                        Err(error)
                    } else {
                        run_mcp_direct(claude_code_compat)
                    }
                }
                Err(error) => Err(error),
                Ok(false) => {
                    cli::run_mcp_via_daemon_proxy(socket, claude_code_compat, &grants, |_, _| {})
                }
            };
            if let Err(e) = result {
                eprintln!("pincer: {e}");
                std::process::exit(1);
            }
        }
    }
}

// ── Non-macOS entry-point ─────────────────────────────────────────────────

#[cfg(not(target_os = "macos"))]
fn main() -> anyhow::Result<()> {
    pincer_core::build_info::init(env!("PINCER_GIT_SHA"));
    // An elevated Driver runs shell launches through this executable with a
    // standard-user token (#3607). Checked first so the helper does no other
    // Driver work.
    #[cfg(target_os = "windows")]
    if let Some(code) =
        platform_windows::standard_user_launch::run_shell_launch_helper_if_requested()
    {
        std::process::exit(code);
    }
    if let Some(code) = history_runtime::run_offline_purge_if_requested() {
        std::process::exit(code);
    }
    init_logging();
    if let Some(generation) = private_worker::requested_generation() {
        return private_worker::run(generation, None);
    }
    broken_pipe::install_for_finite_command_from_argv();

    // ── CLI subcommand dispatch ──────────────────────────────────────────────
    // These commands create their own tokio runtimes internally, so they must
    // run on a plain OS thread — not inside a #[tokio::main] context which
    // would cause nested block_on panics.
    let command = cli::parse_command();
    match command {
        cli::Command::Telemetry(command) => {
            run_telemetry_command(command);
            Ok(())
        }
        cli::Command::ListTools => {
            let tools = inspect_tools_without_runtime();
            cli::run_list_tools(&tools);
            Ok(())
        }
        cli::Command::Describe(name) => {
            let tools = inspect_tools_without_runtime();
            cli::run_describe(&tools, &name);
            Ok(())
        }
        cli::Command::McpConfig { client } => {
            cli::run_mcp_config(client.as_deref());
            Ok(())
        }
        cli::Command::Manifest { pretty } => {
            // Surface 8: machine-readable CLI manifest. Read-only — no
            // registry build needed.
            cli::run_manifest(pretty);
            Ok(())
        }
        cli::Command::Call {
            tool,
            json_args,
            screenshot_out_file,
            socket,
        } => {
            cli::run_call(&tool, json_args, screenshot_out_file, socket);
            Ok(())
        }
        cli::Command::Serve {
            socket,
            pid_file,
            permission_mode,
            dangerously_bypass_approvals,
            capability_manifest,
            approve_capability_manifest,
            no_permissions_gate,
            claude_code_compat,
            grants,
            experimental_history,
        } => {
            // Take the MCP HTTP token out of the environment before any
            // runtime thread exists, so apps the daemon launches never
            // inherit it (DAEMON-4).
            mcp_http::capture_auth_token();
            configure_startup_permission_mode(
                permission_mode.as_deref(),
                dangerously_bypass_approvals,
                capability_manifest.as_deref(),
                approve_capability_manifest,
                &grants,
            )?;
            responsibility::reexec_disclaimed_if_needed();
            history_runtime::configure_admission(history_admission_requested(
                experimental_history,
                history_runtime::preview_admitted_preference(),
            ))?;
            history_runtime::configure_daemon_launch_state(
                permission_mode.as_deref(),
                dangerously_bypass_approvals,
                capability_manifest.as_deref(),
                approve_capability_manifest,
                no_permissions_gate,
                claude_code_compat,
                &grants,
            );
            // The Rust permissions gate is macOS-only (TCC concept).
            // On Windows / Linux the flag is silently accepted for
            // CLI uniformity and ignored. The Claude-Code compat screenshot
            // surface is accepted on every platform for CLI uniformity.
            let _ = no_permissions_gate;
            // Serve mode needs the cursor overlay just like MCP mode.
            let cursor_cfg = cursor_overlay::CursorConfig::from_args();
            let driver =
                build_driver(cursor_cfg, claude_code_compat, pincer_core::embedded_mode())?;
            maybe_init_pip();
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            let pid_path = pid_file.or_else(default_serve_pid_file);
            // run_serve_cmd builds its own runtime; must run on a fresh thread.
            std::thread::spawn(move || {
                serve::run_serve_cmd(driver, &sp, pid_path.as_deref());
            })
            .join()
            .ok();
            Ok(())
        }
        cli::Command::Stop {
            socket,
            expected_pid,
        } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            match expected_pid {
                Some(pid) => stop::run_pid_bound_stop_cmd(&sp, pid),
                None => serve::run_stop_cmd(&sp),
            }
            Ok(())
        }
        cli::Command::Revoke {
            socket,
            session,
            all,
        } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            serve::run_revoke_cmd(&sp, session.as_deref(), all);
            Ok(())
        }
        cli::Command::Status { socket, pid_file } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            let pid_path = pid_file.unwrap_or_else(serve::default_pid_file_path);
            serve::run_status_cmd(&sp, &pid_path);
            Ok(())
        }
        cli::Command::Sessions { json, socket } => {
            let sp = socket.unwrap_or_else(serve::default_socket_path_or_exit);
            serve::run_sessions_list_cmd(&sp, json);
            Ok(())
        }
        cli::Command::Recording {
            subcommand,
            args,
            socket,
        } => {
            cli::run_recording_cmd(&subcommand, &args, socket.as_deref());
            Ok(())
        }
        cli::Command::History {
            subcommand,
            args,
            socket,
            json,
            confirmed,
        } => {
            cli::run_history_cmd(&subcommand, &args, socket.as_deref(), json, confirmed);
            Ok(())
        }
        cli::Command::DumpDocs { pretty, doc_type } => {
            let tools = inspect_tools_without_runtime();
            cli::run_dump_docs_with_type(&tools, pretty, &doc_type);
            Ok(())
        }
        cli::Command::Doctor { json } => {
            cli::run_doctor_cmd(json);
            Ok(())
        }
        cli::Command::Diagnose => {
            cli::run_diagnose_cmd();
            Ok(())
        }
        cli::Command::Permissions { subcommand, json } => {
            cli::run_permissions_cmd(&subcommand, json);
            Ok(())
        }
        cli::Command::Autostart { subcommand } => {
            autostart::run_autostart_cmd(&subcommand);
            Ok(())
        }
        cli::Command::Skills { subcommand, flags } => {
            skills::run(&subcommand, &flags);
            Ok(())
        }
        cli::Command::CursorTheme { args } => {
            run_cursor_theme_command(&args);
        }
        cli::Command::Config {
            subcommand,
            key,
            value,
            socket,
        } => {
            cli::run_config_cmd(
                subcommand.as_deref(),
                key.as_deref(),
                value.as_deref(),
                socket.as_deref(),
            );
            Ok(())
        }
        cli::Command::Mcp {
            socket,
            direct,
            claude_code_compat,
            grants,
        } => {
            claim_stdout_for_mcp();
            let result = match mcp_uses_direct_runtime(socket.as_deref(), direct) {
                Ok(true) => {
                    configure_startup_permission_mode(None, false, None, false, &grants)?;
                    run_mcp_direct(claude_code_compat)
                }
                Err(error) => Err(error),
                Ok(false) => {
                    cli::run_mcp_via_daemon_proxy(socket, claude_code_compat, &grants, |_, _| {})
                }
            };
            if let Err(e) = result {
                eprintln!("pincer: {e}");
                std::process::exit(1);
            }
            Ok(())
        }
    }
}
