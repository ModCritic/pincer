# Remove only the source-built pincer-local product on Windows.
# Comments that mention uninstall.ps1 refer to upstream Cua's release
# uninstaller, which this fork removed.
[CmdletBinding()]
param([switch]$Force, [switch]$ValidateOnly)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$TaskName = "pincer-local-serve"
$LocalProcessNames = @("pincer-local", "pincer-uia-local")
$HomeDir = if ($env:PINCER_LOCAL_HOME) { $env:PINCER_LOCAL_HOME } else { Join-Path $env:USERPROFILE ".pincer-local" }
$VisibleBinDir = if ($env:PINCER_LOCAL_INSTALL_DIR) { $env:PINCER_LOCAL_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\Pincer\pincer-local\bin" }
$RuntimeDir = Join-Path $env:LOCALAPPDATA "pincer-local"
$ReleaseHome = Join-Path $env:USERPROFILE ".pincer"
$ReleaseBinDir = Join-Path $env:LOCALAPPDATA "Programs\Pincer\pincer\bin"
if (-not [IO.Path]::IsPathRooted($HomeDir) -or $HomeDir -eq $env:USERPROFILE -or $HomeDir -eq $ReleaseHome) {
    throw "refusing unsafe or release-owned local home: $HomeDir"
}
if (-not [IO.Path]::IsPathRooted($VisibleBinDir) -or $VisibleBinDir -eq $ReleaseBinDir) {
    throw "refusing unsafe or release-owned local bin path: $VisibleBinDir"
}

function Write-Step([string]$Message) { Write-Host "==> $Message" }
function Test-IsReparsePoint([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return $false }
    $item = Get-Item -LiteralPath $Path -Force
    return [bool]($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint)
}
function Test-LocalLinkTarget([string]$Path) {
    if (-not (Test-IsReparsePoint $Path)) { return $false }
    $item = Get-Item -LiteralPath $Path -Force
    $targetProperty = $item.PSObject.Properties['Target']
    if (-not $targetProperty) { return $false }
    $targets = @($targetProperty.Value)
    foreach ($target in $targets) {
        $prefix = $HomeDir.TrimEnd('\') + '\'
        if ($target -and ($target -eq $HomeDir -or $target.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase))) { return $true }
    }
    return $false
}

# ---------- Elevation helpers ---------------------------------------------
#
# install-local.ps1 registers autostart through `pincer-local autostart
# enable`, which self-elevates via ShellExecute 'runas' (autostart.rs) and
# registers the task at RunLevel=Highest. A non-elevated process can neither
# delete that task nor stop the High-IL daemon it spawned. Tearing the local
# install down must therefore be able to elevate the same way installing it
# did: see the pre-check below, which mirrors uninstall.ps1's.

function Test-IsElevated {
    ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Test-LocalTaskExists {
    # schtasks /Query exits non-zero and writes to stderr when the task is
    # absent. Under $ErrorActionPreference = 'Stop' that stderr becomes a
    # terminating error even with 2>$null, so lower it around the native call.
    $previousErrorAction = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & schtasks.exe /Query /TN $TaskName 2>$null | Out-Null
        return ($LASTEXITCODE -eq 0)
    } finally {
        $ErrorActionPreference = $previousErrorAction
    }
}

function Test-LocalDaemonRunning {
    return (@(Get-Process -Name $LocalProcessNames -ErrorAction SilentlyContinue).Count -gt 0)
}

function Test-NeedsElevation {
    # Either condition requires admin: deleting the RunLevel=Highest task, or
    # terminating the High-IL daemon that task spawned. Both are checked
    # before any teardown so elevation happens up front rather than after a
    # partial pass.
    return ((Test-LocalTaskExists) -or (Test-LocalDaemonRunning))
}

function Get-ElevationArgumentList([string]$ScriptPath, [bool]$ForceMode) {
    $argumentList = @('-ExecutionPolicy', 'Bypass', '-NoProfile', '-File', $ScriptPath)
    # uninstall.ps1 reads force-mode from an env var because `irm | iex`
    # cannot carry a param block. This script is always invoked from a file
    # path, so the switch is forwarded explicitly instead. Dropping it would
    # strand the elevated child on the Read-Host confirmation.
    if ($ForceMode) { $argumentList += '-Force' }
    return , $argumentList
}

if ($ValidateOnly) {
    Write-Output "cli=$(Join-Path $VisibleBinDir 'pincer-local.exe')"
    Write-Output "home=$HomeDir"
    Write-Output "runtime=$RuntimeDir"
    Write-Output "task=$TaskName"
    Write-Output "processes=pincer-local,pincer-uia-local"
    exit 0
}

# Consent is collected here, in the console the user is looking at, before any
# elevation. The elevated child is then always started with -Force: a second
# prompt would land in the child's own window while this process sits in
# Start-Process -Wait behind it.
if (-not $Force) {
    $reply = Read-Host "Remove the local pincer identity and its state? [y/N]"
    if ($reply -notmatch '^(y|yes)$') { Write-Step "cancelled"; exit 0 }
}

# ---------- Elevation pre-check -------------------------------------------
#
# Detected before any teardown begins: nothing has been removed at this point,
# so declining the UAC prompt leaves the install exactly as it was.
if (-not (Test-IsElevated) -and (Test-NeedsElevation)) {
    Write-Step "removing $TaskName needs admin (registered at RunLevel=Highest); triggering UAC prompt"

    # uninstall.ps1 has to materialize its own body to a tempfile because the
    # canonical `irm ... | iex` one-liner leaves $MyInvocation.MyCommand.Path
    # empty. This script is always invoked from a file path in the checkout,
    # so the path is populated and can be re-executed directly.
    $scriptPath = $MyInvocation.MyCommand.Path
    if (-not $scriptPath) {
        Write-Step "cannot locate this script on disk to re-exec; nothing was removed"
        Write-Step "rerun this script from an elevated PowerShell"
        exit 1
    }

    # Removal is already confirmed above, so the child never needs to prompt.
    $argumentList = Get-ElevationArgumentList -ScriptPath $scriptPath -ForceMode $true
    try {
        $elevated = Start-Process -FilePath powershell.exe -ArgumentList $argumentList -Verb RunAs -PassThru -Wait -ErrorAction Stop
    } catch {
        # A declined UAC prompt surfaces as an InvalidOperationException from
        # Start-Process ("The operation was canceled by the user"). Keep the
        # pre-existing fail-safe: refuse cleanly, having changed nothing.
        Write-Step "elevation declined or unavailable ($($_.Exception.Message)); nothing was removed"
        Write-Step "rerun this script from an elevated PowerShell"
        exit 1
    }
    # `exit $null` exits 0, which would report an unknown outcome as success
    # (the #3179 trap), so a missing exit code is a failure.
    if ($null -eq $elevated -or $null -eq $elevated.ExitCode) {
        Write-Step "the elevated uninstaller returned no exit code; check its window for errors"
        exit 1
    }
    # The elevated window closes on exit and takes its error message with it.
    if ($elevated.ExitCode -ne 0) {
        Write-Step "the elevated uninstaller failed (exit code $($elevated.ExitCode)); run this script from an elevated PowerShell to see why"
    }
    exit $elevated.ExitCode
}

# The local task may be Highest IL. If elevation was unavailable above, fail
# safely with an actionable message instead of falling through into a partial
# removal.
$taskExists = Test-LocalTaskExists
if ($taskExists) {
    $previousErrorAction = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & schtasks.exe /End /TN $TaskName 2>$null | Out-Null
        & schtasks.exe /Delete /TN $TaskName /F 2>$null | Out-Null
        $deleteExitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previousErrorAction
    }
    if ($deleteExitCode -ne 0) { throw "could not remove $TaskName; rerun from an elevated PowerShell" }
    Write-Step "removed scheduled task $TaskName"
}

Get-Process -Name $LocalProcessNames -ErrorAction SilentlyContinue |
    Stop-Process -Force -ErrorAction SilentlyContinue

# Purge Computer History before removing any of the product. The installed
# helper destroys the namespace key in Credential Manager and then deletes the
# encrypted files; it waits a few seconds for the daemon stopped above to
# release its lock. If it fails while history files remain, stop here with the
# helper still installed, so a rerun can retry the purge.
# $HistoryRoot mirrors history_root() in rust/crates/pincer/src/history_runtime.rs.
$HistoryHelper = Join-Path $HomeDir "packages\current\pincer-local.exe"
$HistoryRoot = if ($env:PINCER_HOME) { Join-Path $env:PINCER_HOME "computer-history" } else { Join-Path $RuntimeDir "computer-history" }
$HistoryKeyItem = "namespace-root-key-v1.io.github.modcritic.pincer.pincer-local.computer-history.v1"

function Test-HistoryFilesRemain {
    if (-not (Test-Path -LiteralPath $HistoryRoot)) { return $false }
    $files = @(Get-ChildItem -LiteralPath $HistoryRoot -Recurse -File -Force -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -ne '.pincer-history-root-v1' -and $_.Name -ne 'writer.lock' })
    return ($files.Count -gt 0)
}

$historyPurged = $false
$historyHelperPresent = Test-Path -LiteralPath $HistoryHelper -PathType Leaf
if ($historyHelperPresent) {
    # The helper's stderr explains a failure; it must not become a terminating
    # error under $ErrorActionPreference = 'Stop'.
    $previousErrorAction = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $HistoryHelper history purge-offline --yes
        $historyPurged = ($LASTEXITCODE -eq 0)
    } finally {
        $ErrorActionPreference = $previousErrorAction
    }
}
if ($historyPurged) {
    # The helper leaves only its ownership marker, its lock file and the empty
    # chunks folder.
    foreach ($leftover in @('.pincer-history-root-v1', 'writer.lock')) {
        $path = Join-Path $HistoryRoot $leftover
        if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force }
    }
    foreach ($directory in @((Join-Path $HistoryRoot 'chunks'), $HistoryRoot)) {
        if ((Test-Path -LiteralPath $directory) -and @(Get-ChildItem -LiteralPath $directory -Force).Count -eq 0) {
            Remove-Item -LiteralPath $directory -Force
        }
    }
    Write-Step "purged Computer History and its key"
} elseif (Test-HistoryFilesRemain) {
    if ($historyHelperPresent) {
        Write-Step "could not purge Computer History in $HistoryRoot (see the message above)"
    } else {
        Write-Step "Computer History in $HistoryRoot can only be purged by the installed helper $HistoryHelper, which is missing; reinstall pincer-local first"
    }
    throw "the scheduled task and daemon were stopped; the rest of pincer-local is still installed. Run this uninstaller again to retry."
} elseif ($historyHelperPresent) {
    Write-Step "no Computer History files to purge; a Credential Manager item named $HistoryKeyItem may remain"
}

# The visible bin path is local-only, but still require the junction shape the
# installer creates before removing it.
$LocalBinOwned = $false
if (Test-Path -LiteralPath $VisibleBinDir) {
    if (-not (Test-LocalLinkTarget $VisibleBinDir)) {
        throw "$VisibleBinDir does not point into the local package home; refusing to remove it"
    }
    $LocalBinOwned = $true
    Remove-Item -LiteralPath $VisibleBinDir -Force -Recurse
    Write-Step "removed local bin junction $VisibleBinDir"
}

# Shared skill names are removed only when the reparse target belongs to the
# local package home. Release and hand-managed links are preserved.
$SkillLinks = @(
    (Join-Path $env:USERPROFILE ".claude\skills\pincer"),
    (Join-Path $env:USERPROFILE ".agents\skills\pincer"),
    (Join-Path $env:USERPROFILE ".openclaw\skills\pincer"),
    (Join-Path $env:APPDATA "opencode\skills\pincer"),
    (Join-Path $env:USERPROFILE ".gemini\skills\pincer"),
    (Join-Path $env:USERPROFILE ".hermes\skills\pincer")
)
foreach ($link in $SkillLinks) {
    if (Test-LocalLinkTarget $link) {
        Remove-Item -LiteralPath $link -Force -Recurse
        Write-Step "removed local skill link $link"
    }
}

# Remove Claude MCP entries only when command/args point at the local command
# or package home. A same-named release registration is retained.
$ClaudeJson = Join-Path $env:USERPROFILE ".claude.json"
if (Test-Path -LiteralPath $ClaudeJson) {
    $data = Get-Content -LiteralPath $ClaudeJson -Raw | ConvertFrom-Json
    $changed = $false
    function Remove-LocalServers($servers) {
        if (-not $servers) { return }
        foreach ($property in @($servers.PSObject.Properties)) {
            $server = $property.Value
            $commandProperty = $server.PSObject.Properties['command']
            $argsProperty = $server.PSObject.Properties['args']
            $parts = @()
            if ($commandProperty) { $parts += @($commandProperty.Value) }
            if ($argsProperty) { $parts += @($argsProperty.Value) }
            $joined = ($parts | Where-Object { $_ -is [string] }) -join ' '
            if ($joined.Contains("pincer-local") -or $joined.Contains($HomeDir)) {
                $servers.PSObject.Properties.Remove($property.Name)
                $script:changed = $true
            }
        }
    }
    $mcpServersProperty = $data.PSObject.Properties['mcpServers']
    if ($mcpServersProperty) { Remove-LocalServers $mcpServersProperty.Value }
    $projectsProperty = $data.PSObject.Properties['projects']
    if ($projectsProperty) {
        foreach ($project in $projectsProperty.Value.PSObject.Properties) {
            $projectServers = $project.Value.PSObject.Properties['mcpServers']
            if ($projectServers) { Remove-LocalServers $projectServers.Value }
        }
    }
    if ($changed) {
        $backup = "$ClaudeJson.bak-pincer-local-uninstall-$(Get-Date -Format yyyyMMddHHmmss)"
        Copy-Item -LiteralPath $ClaudeJson -Destination $backup
        $data | ConvertTo-Json -Depth 100 | Set-Content -LiteralPath $ClaudeJson -Encoding UTF8
        Write-Step "removed local Claude MCP registrations (backup: $backup)"
    }
}

# PINCER_LOCAL_HOME is caller-controlled. Require the installer-created
# executable marker and remove only known runtime-owned children; never
# recursively delete the arbitrary override root or unrelated files within it.
$LocalHomeMarker = Join-Path $HomeDir "packages\current\pincer-local.exe"
if (Test-Path -LiteralPath $LocalHomeMarker) {
    foreach ($child in @("packages", "skills")) {
        $path = Join-Path $HomeDir $child
        if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force -Recurse }
    }
    foreach ($file in @(
        ".installation_recorded", ".telemetry_enabled", ".telemetry_id",
        ".telemetry_identity.lock", ".telemetry_install_channel",
        ".telemetry_lifecycle.lock", ".telemetry_retry_after",
        ".tcc-signing-identity", "config.json",
        "serve.err.log", "serve.out.log", "version_check.json"
    )) {
        $path = Join-Path $HomeDir $file
        if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force }
    }
    if (@(Get-ChildItem -LiteralPath $HomeDir -Force).Count -eq 0) {
        Remove-Item -LiteralPath $HomeDir -Force
        Write-Step "removed empty local home $HomeDir"
    } else {
        Write-Step "removed local runtime payloads from $HomeDir; preserved unrelated files"
    }
} elseif (Test-Path -LiteralPath $HomeDir) {
    Write-Step "$HomeDir has no pincer-local install marker; leaving it untouched"
}
if (Test-Path -LiteralPath $RuntimeDir) {
    Remove-Item -LiteralPath $RuntimeDir -Force -Recurse
    Write-Step "removed $RuntimeDir"
}

# Remove only the exact local PATH entry.
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if ($userPath -and $LocalBinOwned) {
    $filtered = @(($userPath -split ';') | Where-Object { $_ -and ($_.TrimEnd('\') -ne $VisibleBinDir.TrimEnd('\')) })
    [Environment]::SetEnvironmentVariable('Path', ($filtered -join ';'), 'User')
}

Write-Step "pincer-local uninstalled; release pincer was left untouched"
