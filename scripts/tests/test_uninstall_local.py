from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess


REPO_ROOT = Path(__file__).resolve().parents[2]
UNINSTALL_LOCAL = REPO_ROOT / "scripts/uninstall-local.sh"
SCRIPTS = REPO_ROOT / "scripts"


def _executable(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"#!/bin/sh\n{body}", encoding="utf-8")
    path.chmod(0o755)


def _isolated_env(home: Path) -> dict[str, str]:
    """The caller's environment with every state location the script reads moved into home."""
    env = os.environ.copy()
    env.pop("PINCER_HOME", None)
    env.update({"HOME": str(home), "XDG_STATE_HOME": str(home / ".local/state")})
    return env


def test_unix_local_uninstall_removes_owned_links_and_preserves_release(tmp_path: Path) -> None:
    home = tmp_path / "home"
    fake_bin = tmp_path / "fake-bin"
    local_home = home / ".pincer-local"
    release_home = home / ".pincer"
    local_bin = home / ".local/bin"
    local_cache = home / ".cache/pincer-local"
    release_cache = home / ".cache/pincer"
    for path in (fake_bin, local_home, release_home, local_bin, local_cache, release_cache):
        path.mkdir(parents=True, exist_ok=True)

    local_marker = local_home / "packages/current/pincer-local"
    local_marker.parent.mkdir(parents=True)
    local_marker.write_text("local\n", encoding="utf-8")
    for runtime_file in (
        ".telemetry_identity.lock",
        ".telemetry_lifecycle.lock",
        ".telemetry_retry_after",
    ):
        (local_home / runtime_file).write_text("local runtime state\n", encoding="utf-8")

    _executable(fake_bin / "uname", "printf 'Linux\\n'")
    _executable(fake_bin / "pkill", "exit 0")
    _executable(fake_bin / "systemctl", "exit 0")

    local_cli = local_bin / "pincer-local"
    local_cli.symlink_to(local_home / "packages/current/pincer-local")
    release_cli = local_bin / "pincer"
    release_cli.symlink_to(release_home / "packages/current/pincer")

    local_skill = home / ".agents/skills/pincer"
    local_skill.parent.mkdir(parents=True)
    local_skill.symlink_to(local_home / "skills/pincer")

    local_unit = home / ".config/systemd/user/pincer-local.service"
    release_unit = home / ".config/systemd/user/pincer.service"
    local_unit.parent.mkdir(parents=True)
    local_unit.write_text("local\n", encoding="utf-8")
    release_unit.write_text("release\n", encoding="utf-8")

    claude_json = home / ".claude.json"
    claude_json.write_text(
        json.dumps(
            {
                "mcpServers": {
                    "local": {"command": str(local_cli), "args": ["mcp"]},
                    "release": {"command": str(release_cli), "args": ["mcp"]},
                }
            }
        ),
        encoding="utf-8",
    )

    env = _isolated_env(home)
    env.update(
        {
            "PATH": f"{fake_bin}:/usr/bin:/bin",
            "PINCER_LOCAL_HOME": str(local_home),
            "PINCER_LOCAL_INSTALL_DIR": str(local_bin),
        }
    )
    result = subprocess.run(
        ["/bin/bash", str(UNINSTALL_LOCAL), "--force", "--keep-tcc"],
        cwd=REPO_ROOT,
        env=env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr

    assert not local_cli.exists() and not local_cli.is_symlink()
    assert not local_skill.exists() and not local_skill.is_symlink()
    assert not local_home.exists()
    assert not local_cache.exists()
    assert not local_unit.exists()

    assert release_cli.is_symlink()
    assert release_home.exists()
    assert release_cache.exists()
    assert release_unit.exists()
    remaining = json.loads(claude_json.read_text(encoding="utf-8"))["mcpServers"]
    assert set(remaining) == {"release"}


def test_unix_local_uninstall_keeps_shared_skill_link_owned_by_release(tmp_path: Path) -> None:
    home = tmp_path / "home"
    fake_bin = tmp_path / "fake-bin"
    release_skill_target = home / ".pincer/skills/pincer"
    release_skill_target.mkdir(parents=True)
    skill_link = home / ".agents/skills/pincer"
    skill_link.parent.mkdir(parents=True)
    skill_link.symlink_to(release_skill_target)
    _executable(fake_bin / "uname", "printf 'Linux\\n'")
    _executable(fake_bin / "pkill", "exit 0")

    env = _isolated_env(home)
    env["PATH"] = f"{fake_bin}:/usr/bin:/bin"
    result = subprocess.run(
        ["/bin/bash", str(UNINSTALL_LOCAL), "--force", "--keep-tcc"],
        cwd=REPO_ROOT,
        env=env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert skill_link.is_symlink()
    assert skill_link.resolve() == release_skill_target


def test_local_uninstall_contract_is_explicit_on_both_platforms() -> None:
    unix = (SCRIPTS / "uninstall-local.sh").read_text()
    windows = (SCRIPTS / "uninstall-local.ps1").read_text(encoding="utf-8-sig")

    for token in (
        "/Applications/PincerLocal.app",
        "io.github.modcritic.pincer.local",
        ".pincer-local",
        "pincer-local.service",
        "io.github.modcritic.pincer-local.plist",
    ):
        assert token in unix
    for token in (
        "pincer-local-serve",
        "pincer-uia-local",
        ".pincer-local",
        "Programs\\Pincer\\pincer-local\\bin",
    ):
        assert token in windows
    assert "Test-LocalLinkTarget" in windows
    assert "is_local_target" in unix
    assert "LOCAL_HOME_MARKER" in unix
    assert "$LocalHomeMarker" in windows
    assert "Remove-Item -LiteralPath $HomeDir -Force -Recurse" not in windows
    assert 'rm -rf "$HOME_DIR"' not in unix
    assert "--validate-only" in unix
    assert "$ValidateOnly" in windows
    assert "history purge-offline --yes" in unix
    assert "history purge-offline --yes" in windows
    for token in (
        ".telemetry_identity.lock",
        ".telemetry_lifecycle.lock",
        ".telemetry_retry_after",
    ):
        assert token in unix
        assert token in windows


def test_unix_local_uninstall_rejects_release_home_override(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    env = os.environ.copy()
    env.update(
        {
            "HOME": str(home),
            "PINCER_LOCAL_HOME": str(home / ".pincer"),
        }
    )
    result = subprocess.run(
        ["/bin/bash", str(UNINSTALL_LOCAL), "--validate-only"],
        cwd=REPO_ROOT,
        env=env,
        text=True,
        capture_output=True,
        check=False,
    )
    assert result.returncode == 2
    assert "release-owned local home" in result.stderr



HISTORY_HELPER = """\
echo "$*" >> "$FAKE_CALLS"
if [ "$*" = "history purge-offline --yes" ]; then
    if [ -L "$FAKE_CLI_LINK" ]; then echo cli-present >> "$FAKE_CALLS"; fi
    if [ "${FAKE_PURGE_EXIT:-0}" != 0 ]; then
        echo "history_purge_incomplete: KeyLocked" >&2
        exit "$FAKE_PURGE_EXIT"
    fi
    rm -f "$FAKE_HISTORY_ROOT"/chunks/*.cborseq "$FAKE_HISTORY_ROOT"/state.json \\
        "$FAKE_HISTORY_ROOT"/admission.json
    exit 0
fi
exit 1
"""


def _history_install(tmp_path: Path, *, helper: bool = True, history: bool = True):
    """A local install with an installed helper and a Computer History root."""
    home = tmp_path / "home"
    fake_bin = tmp_path / "fake-bin"
    local_home = home / ".pincer-local"
    local_bin = home / ".local/bin"
    history_root = home / ".local/state/pincer-local/computer-history"
    for path in (fake_bin, local_bin):
        path.mkdir(parents=True, exist_ok=True)
    package = local_home / "packages/current/pincer-local"
    if helper:
        _executable(package, HISTORY_HELPER)
    else:
        package.parent.mkdir(parents=True)
    local_cli = local_bin / "pincer-local"
    local_cli.symlink_to(package)
    if history:
        (history_root / "chunks").mkdir(parents=True)
        (history_root / ".pincer-history-root-v1").write_text("pincer-history-root-v1\n")
        (history_root / "writer.lock").write_text("")
        (history_root / "state.json").write_text('{"enabled":true,"paused":false}')
        (history_root / "chunks/0123.cborseq").write_bytes(b"ciphertext")
    _executable(fake_bin / "uname", "printf 'Linux\\n'")
    _executable(fake_bin / "pkill", "exit 0")

    calls = tmp_path / "helper-calls.txt"
    env = _isolated_env(home)
    env.update(
        {
            "PATH": f"{fake_bin}:/usr/bin:/bin",
            "PINCER_LOCAL_HOME": str(local_home),
            "PINCER_LOCAL_INSTALL_DIR": str(local_bin),
            "FAKE_CALLS": str(calls),
            "FAKE_CLI_LINK": str(local_cli),
            "FAKE_HISTORY_ROOT": str(history_root),
        }
    )
    return env, calls, local_cli, local_home, history_root


def _uninstall(env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["/bin/bash", str(UNINSTALL_LOCAL), "--force", "--keep-tcc"],
        cwd=REPO_ROOT,
        env=env,
        text=True,
        capture_output=True,
        check=False,
    )


def test_unix_local_uninstall_purges_history_before_removing_the_product(tmp_path: Path) -> None:
    env, calls, local_cli, local_home, history_root = _history_install(tmp_path)

    result = _uninstall(env)

    assert result.returncode == 0, result.stdout + result.stderr
    # The daemon is asked to stop, then the helper purges while the product
    # (here its CLI link) is still installed.
    assert calls.read_text().splitlines() == [
        "stop",
        "history purge-offline --yes",
        "cli-present",
    ]
    assert "purged Computer History and its key" in result.stdout
    assert not history_root.exists()
    assert not local_cli.is_symlink()
    assert not local_home.exists()


def test_unix_local_uninstall_stops_when_the_history_purge_fails(tmp_path: Path) -> None:
    env, calls, local_cli, local_home, history_root = _history_install(tmp_path)
    env["FAKE_PURGE_EXIT"] = "1"

    result = _uninstall(env)

    assert result.returncode == 1, result.stdout + result.stderr
    assert "could not purge Computer History" in result.stderr
    assert "history_purge_incomplete" in result.stderr
    # Everything a retry needs is still there.
    assert (history_root / "chunks/0123.cborseq").exists()
    assert local_cli.is_symlink()
    assert (local_home / "packages/current/pincer-local").exists()


def test_unix_local_uninstall_refuses_history_it_cannot_purge(tmp_path: Path) -> None:
    env, calls, local_cli, local_home, history_root = _history_install(tmp_path, helper=False)

    result = _uninstall(env)

    assert result.returncode == 1, result.stdout + result.stderr
    assert "reinstall pincer-local first" in result.stderr
    assert (history_root / "chunks/0123.cborseq").exists()
    assert not calls.exists()


def test_unix_local_uninstall_continues_when_no_history_files_exist(tmp_path: Path) -> None:
    # An unverifiable helper (for example an ad-hoc signed macOS build) refuses
    # to purge, but with no history files there is nothing to keep.
    env, calls, local_cli, local_home, history_root = _history_install(tmp_path, history=False)
    env["FAKE_PURGE_EXIT"] = "1"

    result = _uninstall(env)

    assert result.returncode == 0, result.stdout + result.stderr
    assert "no Computer History files to purge" in result.stdout
    assert "io.github.modcritic.pincer.pincer-local.computer-history.v1" in result.stdout
    assert not local_cli.is_symlink()
    assert not local_home.exists()
