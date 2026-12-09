use std::process::{Command, Output};

fn run(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pincer"))
        .args(args)
        .env("PINCER_HOME", home)
        .env("PINCER_TELEMETRY_ENABLED", "0")
        .output()
        .expect("run pincer")
}

fn help(home: &std::path::Path, args: &[&str]) -> String {
    let output = run(home, args);
    assert!(
        output.status.success(),
        "{args:?} exited {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 help")
}

/// `<command> --help` prints that command's reference from `cli_docs_json()`
/// instead of the top-level help (#4708).
#[test]
fn command_help_prints_the_named_commands_reference() {
    let home = tempfile::tempdir().expect("temp home");
    let top = help(home.path(), &["--help"]);

    let recording = help(home.path(), &["recording", "--help"]);
    assert!(
        recording != top,
        "recording --help printed the top-level help"
    );
    assert!(
        recording.contains("Usage: pincer recording [OPTIONS] [COMMAND]"),
        "{recording}"
    );
    assert!(
        recording.contains("Without a subcommand, runs pincer recording status."),
        "{recording}"
    );
    for sub in ["start", "stop", "status", "render"] {
        assert!(
            recording.contains(&format!("  {sub} ")),
            "missing subcommand {sub}:\n{recording}"
        );
    }

    // Nested subcommand, the short flag, and a global value option before the command.
    let render = help(
        home.path(),
        &["--socket", "/nonexistent.sock", "recording", "render", "-h"],
    );
    assert!(
        render.contains("Usage: pincer recording render [OPTIONS] <input-dir> <out-mp4>"),
        "{render}"
    );
    assert!(render.contains("--scale <number>"), "{render}");
    assert!(render.contains("--no-zoom"), "{render}");

    // A word that is not a subcommand (here the <output-dir> value) stops the walk.
    let start = help(home.path(), &["recording", "start", "mydir", "--help"]);
    assert!(
        start.contains("Usage: pincer recording start <output-dir>"),
        "{start}"
    );

    // An unknown command keeps the top-level help.
    assert_eq!(help(home.path(), &["bogus", "--help"]), top);

    // A long-lived command still only prints its help and exits.
    let serve = help(home.path(), &["serve", "--help"]);
    assert!(serve.contains("Usage: pincer serve [OPTIONS]"), "{serve}");
}

/// On Linux bare `pincer mcp` owns its runtime, overlay included, so the help
/// must not send the overlay flags to `pincer serve` only, and must not call
/// the compat flag a tool-surface switch: it has no effect.
#[cfg(target_os = "linux")]
#[test]
fn help_describes_what_linux_does() {
    let home = tempfile::tempdir().expect("temp home");
    let top = help(home.path(), &["--help"]);
    assert!(!top.contains("needs the daemon UI runloop"), "{top}");
    assert!(
        top.contains("On Linux and Windows, bare `pincer mcp` owns its runtime"),
        "{top}"
    );
    assert!(top.contains("--glide-ms"), "{top}");

    let mcp = help(home.path(), &["mcp", "--help"]);
    for flag in ["--no-overlay", "--glide-ms", "--dwell-ms", "--idle-hide-ms"] {
        assert!(mcp.contains(flag), "mcp --help lacks {flag}:\n{mcp}");
    }
    let serve = help(home.path(), &["serve", "--help"]);
    assert!(!serve.contains("compatibility surface"), "{serve}");

    let output = run(home.path(), &["manifest"]);
    assert!(output.status.success());
    let manifest: serde_json::Value = serde_json::from_slice(&output.stdout).expect("manifest");
    let subcommand = |name: &str| {
        manifest["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["name"] == name)
            .unwrap_or_else(|| panic!("manifest lacks {name}"))
            .clone()
    };
    for name in ["mcp", "serve"] {
        let compat = subcommand(name)["args"]
            .as_array()
            .unwrap()
            .iter()
            .find(|arg| arg["name"] == "--claude-code-computer-use-compat")
            .unwrap()["description"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(compat.contains("no effect"), "{name}: {compat}");
    }
    let serve = subcommand("serve")["description"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(serve.contains("Linux"), "{serve}");
    let autostart = subcommand("autostart")["description"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(autostart.contains("Linux"), "{autostart}");
}

/// `history flush` appends a flush record and syncs the open chunk to disk.
/// It does not seal, close or rotate the chunk, so the help must not say so.
#[test]
fn history_flush_help_describes_a_sync_not_a_seal() {
    let home = tempfile::tempdir().expect("temp home");
    let history = help(home.path(), &["history", "--help"]);
    let flush = help(home.path(), &["history", "flush", "--help"]);
    for text in [&history, &flush] {
        assert!(!text.to_lowercase().contains("seal"), "{text}");
    }
    assert!(flush.contains("sync"), "{flush}");
    assert!(flush.contains("stays open"), "{flush}");
}
