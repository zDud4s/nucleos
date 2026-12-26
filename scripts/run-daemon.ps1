# Run the daemon from a COPY of its binaries, so no cargo target dir is ever held open.
#
# Why: `cargo run -p nucleos-daemon` keeps <target>/debug/nucleos-core.exe (and the
# nucleos-<name>.exe beside it) open for as long as the daemon lives, and on Windows every other
# cargo build or test that relinks that path then fails with "os error 5". That pushed sessions
# onto private target dirs, which is what saturated CPU and disk on 2026-10-01. Running a copy
# leaves the target dir rebuildable while the daemon runs.
#
# What is copied, and why all of it: only the sidecars are resolved relative to current_exe()
# (core/src/sidecar.rs, binary_in: $NUCLEOS_SIDECAR_DIR/nucleos-<name>.exe, else beside the
# exe). So every nucleos-<name>.exe goes next to the daemon, and NUCLEOS_SIDECAR_DIR is cleared for
# the child so they resolve beside the copy and not in the target dir.
#
# Why the runtime path is STABLE (no versioned copy dirs): a primary daemon re-registers the
# "NucleOS Daemon" logon task to current_exe() (autostart), and MCP configs record current_exe()
# too. Started from the copy, both point at the copy, which is the point -- but only if the path
# does not change from one run to the next.
#
# Why the child starts with cwd = repo root: `cargo run` runs the daemon with the cwd it was typed
# in, and the daemon reads it (health.rs worktree free-space probe).
#
# heavy-broker: skip -- the heavy-command hook must not run this under scripts/heavy.py: the
# daemon it starts would hold a broker token and a target slot for as long as it lives, and
# inherit that slot's CARGO_TARGET_DIR into every build it runs.
#
# This script never kills anything. If the daemon (nucleos-core.exe, not the shell or a sidecar,
# which get their own exit-3 message) is running from the copy, it refuses (exit 3) and says so (a
# running shell or sidecar is named the same way); stopping it is the owner's decision. When only
# `--mcp-tools` servers hold the copy (stdio MCP servers other Claude sessions spawned; the daemon
# is then already stopped), it does not refuse and does not touch them: Windows lets a running image
# be RENAMED though not overwritten or deleted, so each held file is moved aside to
# <name>.old-<stamp>-<pid> in the same dir and fresh files are staged. The servers keep running from
# the renamed image, new sessions get the new exe, and a later run sweeps the *.old-* files nothing
# holds any more. If a rename fails, it falls back to the exit-3 refusal.
#
# -Stage: for a daemon that is already running. Builds, then copies the fresh nucleos-core.exe to
# <RunDir>\nucleos-core.next.exe and stops; the running daemon, its sidecars and its remote shell
# are left alone, and nothing refuses because they are held. The next restart that settles
# (`nucleos-core --restart`, or the restart button) swaps that file in before it relaunches
# (core/src/relaunch.rs). Only the daemon exe is staged: sidecars and dist-remote need a full run.
#
# Exit codes: 2 bad arguments, 3 the daemon is already running (or the port is taken),
# 4 build output missing; a build failure exits with the build's own code; otherwise the
# daemon's exit code (0 under -NoStart).
#
# Start: when the "NucleOS Daemon" scheduled task exists and runs the staged copy, the daemon is
# started with Start-ScheduledTask (exit 0 right away; it is the task's child, not this session's).
# Otherwise -- no task, the task names another exe, or -Foreground -- it runs in the foreground as
# before. Exit 5: the task exists but could not be started.
#
# Usage: powershell -File scripts/run-daemon.ps1 [-RunDir D] [-TargetDir T] [-BuildProfile debug|release]
#        [-Port N] [-NoBuild] [-NoStart] [-Stage] [-Foreground] [daemon args...]
param(
    [string]$RunDir,
    [string]$TargetDir,
    [ValidateSet('debug', 'release')][string]$BuildProfile = 'debug',
    [int]$Port = 0,
    [switch]$NoBuild,
    [switch]$NoStart,
    [switch]$Stage,
    [switch]$Foreground,
    [Parameter(ValueFromRemainingArguments = $true)][string[]]$DaemonArgs
)

$ErrorActionPreference = 'Stop'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

function Fail([int]$Code, [string]$Message) {
    [Console]::Error.WriteLine("run-daemon: $Message")
    exit $Code
}

# --- 2a. the runtime dir ---------------------------------------------------------------------
if ([string]::IsNullOrEmpty($RunDir)) {
    # The dev home, never the parent of the checkout: that holds one folder per project.
    $DevHome = if ($env:NUCLEOS_DEV_HOME) { $env:NUCLEOS_DEV_HOME } else { Join-Path "$env:SystemDrive\" 'nucleos-dev' }
    $RunDir = Join-Path $DevHome 'run'
}
elseif (-not [IO.Path]::IsPathRooted($RunDir)) {
    Fail 2 "-RunDir must be an absolute path (got '$RunDir')"
}

# --- 2b. the target dir, and the RunDir must be outside it -------------------------------------
if ([string]::IsNullOrEmpty($TargetDir)) {
    if (-not [string]::IsNullOrEmpty($env:CARGO_TARGET_DIR)) {
        $TargetDir = $env:CARGO_TARGET_DIR
    }
    else {
        Push-Location $RepoRoot
        try {
            $TargetDir = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).target_directory
            if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrEmpty($TargetDir)) {
                Fail 2 "could not resolve the cargo target dir (cargo metadata failed); pass -TargetDir or set CARGO_TARGET_DIR"
            }
        }
        finally { Pop-Location }
    }
}
$TargetDir = [IO.Path]::GetFullPath($TargetDir).TrimEnd('\', '/')
$RunDir = [IO.Path]::GetFullPath($RunDir).TrimEnd('\', '/')
$sep = [string][IO.Path]::DirectorySeparatorChar
if ($RunDir -ieq $TargetDir -or $RunDir.StartsWith($TargetDir + $sep, [StringComparison]::OrdinalIgnoreCase)) {
    Fail 2 "-RunDir ($RunDir) must be outside the cargo target dir ($TargetDir)"
}

# --- 2c. the port ----------------------------------------------------------------------------
if ($Port -eq 0) {
    $parsed = 0
    if ([int]::TryParse([string]$env:NUCLEOS_PORT, [ref]$parsed) -and $parsed -gt 0) { $Port = $parsed }
    else { $Port = 8791 }   # daemon_client::DEFAULT_PORT
}

# --- 2d. is the copy running? A running image cannot be opened with FileShare.None -------------
$held = @()
$moveAside = @()   # held files that only --mcp-tools servers hold: renamed at stage time
$toolPids = @()
if ((Test-Path -LiteralPath $RunDir) -and -not $Stage) {
    # Images moved aside by an earlier run: delete the ones nothing holds any more, quietly.
    foreach ($old in @(Get-ChildItem -LiteralPath $RunDir -File -Filter '*.exe.old-*' -ErrorAction SilentlyContinue)) {
        try { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction Stop } catch { }
    }
    # nucleos-shell.exe is staged by scripts/update-shell.ps1, never overwritten here: a running
    # shell holds only its own image, so it does not block a daemon restart.
    # A *.old.exe is a backup copy nothing stages over, so whoever holds it never blocks a restart.
    $candidates = @(Get-ChildItem -LiteralPath $RunDir -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -ine 'nucleos-shell.exe' -and $_.Name -notlike '*.old.exe' -and
            ($_.Name -ieq 'nucleos-core.exe' -or $_.Name -like 'nucleos-*.exe' -or $_.Name -like '*-sidecar.exe') })
    foreach ($f in $candidates) {
        try {
            $h = [IO.File]::Open($f.FullName, 'Open', 'ReadWrite', 'None')
            $h.Close()
        }
        catch [IO.IOException] { $held += $f.FullName }
    }
}
$refusal = $null
if ($held.Count -gt 0) {
    # The same exe also runs as `--mcp-tools`, the stdio MCP server a Claude session spawns. It
    # holds the image just as the daemon does, but it is not the daemon: its image is moved aside
    # (see the header) instead of refusing.
    $daemons = @()
    $tools = @()
    $others = @()
    foreach ($p in @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue)) {
        $path = $p.ExecutablePath
        if (-not $path -or -not ($held | Where-Object { $_ -ieq $path })) { continue }
        if ([string]$p.CommandLine -match '(^|\s)--mcp-tools(\s|$)') { $tools += $p }
        elseif ((Split-Path -Leaf $path) -ieq 'nucleos-core.exe') { $daemons += $p }
        else { $others += $p }   # the Tauri shell or a sidecar: holds the dir, but is not the daemon
    }
    if ($daemons.Count -eq 0 -and $others.Count -gt 0) {
        $names = @($others | ForEach-Object { "$(Split-Path -Leaf $_.ExecutablePath) is running from $RunDir (pid $($_.ProcessId)); " +
            "close it first -- Stop-Process -Id $($_.ProcessId)" }) -join '; '
        Fail 3 "$names. Nothing was built or copied."
    }
    # Every held file needs a --mcp-tools owner; one held by something unidentified is refused.
    $unowned = @($held | Where-Object { $h1 = $_; -not ($tools | Where-Object { $_.ExecutablePath -ieq $h1 }) })
    if ($daemons.Count -eq 0 -and $tools.Count -gt 0 -and $unowned.Count -eq 0) {
        $moveAside = $held
        $toolPids = @($tools | ForEach-Object { $_.ProcessId })
    }
    else {
        $who = if ($daemons.Count -gt 0) { " (pid " + (@($daemons | ForEach-Object { $_.ProcessId }) -join ', ') + ")" } else { "" }
        # The hint names the daemon's pid. (The task's own process is now the supervisor, so
        # `schtasks /End` would also work, but only the supervisor would be killed first; its job
        # object then takes the daemon down. Stop-Process on the daemon alone makes the supervisor
        # restart it, so stop the supervisor's task for a real stop.)
        $stopHint = if ($daemons.Count -gt 0) {
            "Stop-Process -Id " + (@($daemons | ForEach-Object { $_.ProcessId }) -join ',')
        } else { "Stop-Process -Id <pid>" }
        Fail 3 ("the daemon is running from $RunDir$who; stop it first -- Ctrl+C its terminal, " +
            "or $stopHint. Nothing was built or copied.")
    }
}
# --- 2e. is something already answering on the port? -----------------------------------------
if (-not $NoStart -and -not $Stage) {
    $answers = $false
    $client = New-Object Net.Sockets.TcpClient
    try {
        if ($client.ConnectAsync('127.0.0.1', $Port).Wait(500) -and $client.Connected) { $answers = $true }
    }
    catch { $answers = $false }
    finally { $client.Dispose() }
    if ($answers) {
        Fail 3 ("something already answers on 127.0.0.1:$Port -- a daemon started another way " +
            "(cargo run?) must be stopped first. Nothing was built or copied.")
    }
}

$out = Join-Path $TargetDir $BuildProfile

# --- 3. build ----------------------------------------------------------------------------------
if (-not $NoBuild) {
    Push-Location $RepoRoot
    try {
        $cargoArgs = @('build', '-p', 'nucleos-daemon', '--target-dir', $TargetDir)
        if ($BuildProfile -eq 'release') { $cargoArgs += '--release' }
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

        $had = $env:NUCLEOS_SIDECAR_DIR
        $env:NUCLEOS_SIDECAR_DIR = $out
        try {
            # Git's bash by absolute path: `bash` on PATH here is WSL, a different OS.
            & 'C:/Program Files/Git/bin/bash.exe' scripts/build-sidecars.sh $BuildProfile
            $code = $LASTEXITCODE
        }
        finally {
            if ($null -eq $had) { Remove-Item Env:NUCLEOS_SIDECAR_DIR -ErrorAction SilentlyContinue }
            else { $env:NUCLEOS_SIDECAR_DIR = $had }
        }
        if ($code -ne 0) { exit $code }
    }
    finally { Pop-Location }
}

# --- 4. stage ----------------------------------------------------------------------------------
$core = Join-Path $out 'nucleos-core.exe'
if (-not (Test-Path -LiteralPath $core)) {
    Fail 4 "build output missing: $core (build first, or drop -NoBuild)"
}
if ($Stage) {
    # Beside the running exe, under the name the relauncher looks for; the daemon stays up.
    if (-not (Test-Path -LiteralPath $RunDir)) {
        Fail 2 "-Stage needs the run dir of a running daemon, and $RunDir does not exist (run without -Stage first)"
    }
    # Copy to a temp name, then move onto the real one: a restart that swaps at that moment sees
    # either no staged file or a whole one, never a half-copied exe.
    $tmpNext = Join-Path $RunDir 'nucleos-core.next.exe.tmp'
    Copy-Item -LiteralPath $core -Destination $tmpNext -Force
    Move-Item -LiteralPath $tmpNext -Destination (Join-Path $RunDir 'nucleos-core.next.exe') -Force
    Write-Output "staged nucleos-core.next.exe into $RunDir; the daemon swaps it in at its next restart"
    exit 0
}
if ($moveAside.Count -gt 0) {
    $suffix = ".old-" + (Get-Date -Format 'yyyyMMdd-HHmmss') + "-$PID"
    $moved = @()
    try {
        foreach ($m in $moveAside) {
            Rename-Item -LiteralPath $m -NewName ((Split-Path -Leaf $m) + $suffix) -ErrorAction Stop
            $moved += ((Split-Path -Leaf $m) + $suffix)
        }
    }
    catch {
        # Put back what was moved, so the refusal leaves the run dir as it found it.
        foreach ($n in $moved) {
            try { Rename-Item -LiteralPath (Join-Path $RunDir $n) -NewName $n.Substring(0, $n.Length - $suffix.Length) -ErrorAction Stop } catch { }
        }
        Fail 3 ("the daemon is not running, but $($toolPids.Count) MCP tool server(s) (--mcp-tools, pid " +
            ($toolPids -join ', ') + ") hold the copy in $RunDir and it could not be moved aside ($($_.Exception.Message)). " +
            "Stop them -- Stop-Process -Id " + ($toolPids -join ',') + " -- then reconnect those sessions with /mcp. Nothing was copied.")
    }
    [Console]::Error.WriteLine("run-daemon: $($toolPids.Count) MCP tool server(s) hold the copy; moved the held image(s) aside to " +
        ($moved -join ', ') + " and staging fresh")
}
New-Item -ItemType Directory -Force -Path $RunDir | Out-Null
$sidecars = @(Get-ChildItem -LiteralPath $out -Filter 'nucleos-*.exe' -File |
    Where-Object { $_.Name -notlike 'nucleos-core.*' -and $_.Name -ine 'nucleos-shell.exe' })
Copy-Item -LiteralPath $core -Destination $RunDir -Force
foreach ($s in $sidecars) { Copy-Item -LiteralPath $s.FullName -Destination $RunDir -Force }
# Sidecars used to be <name>-sidecar.exe; drop copies an older run left behind (best effort).
foreach ($old in @(Get-ChildItem -LiteralPath $RunDir -File -Filter '*-sidecar.exe' -ErrorAction SilentlyContinue)) {
    try { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction Stop } catch { }
}

$srcDir = Join-Path $RepoRoot 'sidecars'
if (Test-Path -LiteralPath $srcDir) {
    foreach ($d in @(Get-ChildItem -LiteralPath $srcDir -Directory)) {
        if (Test-Path -LiteralPath (Join-Path $d.FullName 'go.mod')) {
            if (-not (Test-Path -LiteralPath (Join-Path $out ('nucleos-' + $d.Name + '.exe')))) {
                [Console]::Error.WriteLine("run-daemon: WARNING: no nucleos-$($d.Name).exe in $out; the supervisor will report it")
            }
        }
    }
}

# The remote shell build: the gateway serves <dir of daemon exe>\dist-remote unless remote.yaml
# names a dist_dir (core/src/main.rs). Mirrored, not merged, so a stale hashed asset never lingers.
# Built separately (`npm --prefix shell run build:remote`) so a daemon restart costs no vite build.
$distSrc = Join-Path $RepoRoot 'shell\dist-remote'
$distDst = Join-Path $RunDir 'dist-remote'
$staged = 0
if (Test-Path -LiteralPath (Join-Path $distSrc 'index.html')) {
    if (Test-Path -LiteralPath $distDst) { Remove-Item -LiteralPath $distDst -Recurse -Force }
    Copy-Item -LiteralPath $distSrc -Destination $distDst -Recurse -Force
    $staged = 1
}
else {
    $remoteYaml = Join-Path $env:USERPROFILE '.nucleos\remote.yaml'
    if ((Test-Path -LiteralPath $remoteYaml) -and (Select-String -LiteralPath $remoteYaml -Pattern '^\s*enabled:\s*true\b' -Quiet)) {
        [Console]::Error.WriteLine("run-daemon: WARNING: remote.yaml enables remote access but $distSrc has no index.html; " +
            "run 'npm --prefix shell run build:remote' or the gateway answers 404 at /")
    }
}

$head = ''
try {
    $prev = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $head = [string](& git -C $RepoRoot rev-parse HEAD 2>$null)
    if ($LASTEXITCODE -ne 0) { $head = '' }
    $ErrorActionPreference = $prev
}
catch { $head = '' }
$stamp = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')
$note = @("repo: $RepoRoot", "commit: $head", "source: $out", "built: $stamp")
Set-Content -LiteralPath (Join-Path $RunDir 'built-from.txt') -Value $note -Encoding ASCII
$count = 1 + $sidecars.Count + 1 + $staged
Write-Output "staged $count files into $RunDir"
if ($NoStart) { exit 0 }

# --- 5. start (foreground, like `cargo run`) ---------------------------------------------------

# The daemon must not be a child of the agent session that ran this script: when that session
# ends, a child daemon dies with it. The "NucleOS Daemon" logon task (nucleos-core.exe
# --supervise, run directly: the supervisor is the root of the process tree) is the daemon's real parent, so when it exists and runs the staged
# copy, start it through the task. The decision is a pure function, kept apart for testing.
function Get-DaemonStartMode([bool]$TaskExists, [string]$TaskArguments, [string]$StagedExe, [bool]$Foreground) {
    if ($Foreground) { return 'direct-forced' }
    if (-not $TaskExists) { return 'direct-no-task' }
    # The task runs whatever exe it names; starting it must start the copy staged above, not an
    # older build elsewhere. A mismatch falls back to a direct start, and that daemon re-registers
    # the task to its own path, so the next start goes through the task.
    if ([string]::IsNullOrEmpty($TaskArguments) -or
        $TaskArguments.IndexOf($StagedExe, [StringComparison]::OrdinalIgnoreCase) -lt 0) { return 'direct-task-elsewhere' }
    return 'task'
}

# Count only non-null args: Windows PowerShell 5.1 leaves an unbound remaining-arguments parameter
# $null, and @($null).Count is 1, which would force every plain run off the task.
$forceDirect = [bool]($Foreground -or @($DaemonArgs | Where-Object { $_ }).Count -gt 0)   # the task cannot carry extra args
$taskInfo = $null
if (-not $forceDirect) {
    try {
        $taskInfo = Get-ScheduledTask -TaskName 'NucleOS Daemon' -ErrorAction Stop
    }
    catch { $taskInfo = $null }
}
$taskArgs = if ($taskInfo) { [string](@($taskInfo.Actions | ForEach-Object { ($_.Execute + ' ' + $_.Arguments) }) -join ' ') } else { '' }
$mode = Get-DaemonStartMode ($null -ne $taskInfo) $taskArgs (Join-Path $RunDir 'nucleos-core.exe') $forceDirect
if ($mode -eq 'task') {
    try {
        Start-ScheduledTask -TaskName 'NucleOS Daemon' -ErrorAction Stop
    }
    catch {
        Fail 5 ("could not start the 'NucleOS Daemon' task: $($_.Exception.Message). " +
            "Run it from Task Scheduler, or re-run with -Foreground to start the daemon directly.")
    }
    Write-Output "started the daemon through the 'NucleOS Daemon' scheduled task (not a child of this session)"
    exit 0
}
if ($mode -eq 'direct-task-elsewhere') {
    [Console]::Error.WriteLine("run-daemon: WARNING: the 'NucleOS Daemon' task does not run $RunDir\nucleos-core.exe; " +
        "starting directly (the daemon will re-point the task at this copy)")
}
elseif ($mode -eq 'direct-no-task') {
    [Console]::Error.WriteLine("run-daemon: no 'NucleOS Daemon' task registered; starting directly")
}

Remove-Item Env:NUCLEOS_SIDECAR_DIR -ErrorAction SilentlyContinue
# Started from a Claude Code session, the daemon would inherit its id and hand it to every gate it
# runs, and heavy.py would file the daemon's gates under that session.
Remove-Item Env:CLAUDE_CODE_SESSION_ID -ErrorAction SilentlyContinue
# A slot count exported in the launching shell would outlive every restart and stay in the env of
# every gate the daemon spawns (2026-11: pools 3-4 sat idle while exit-75 waits ran an hour).
# heavy.py's default applies; set it per command instead.
Remove-Item Env:NUCLEOS_HEAVY_TARGET_SLOTS -ErrorAction SilentlyContinue
# Verification build output goes to the dev home, not ~/.nucleos: a profile path with a space in it
# breaks the windows-gnu linker (warm::HOME_ENV). An explicit value is kept.
if ([string]::IsNullOrEmpty($env:NUCLEOS_WARM_HOME)) {
    $env:NUCLEOS_WARM_HOME = if ($env:NUCLEOS_DEV_HOME) { $env:NUCLEOS_DEV_HOME } else { Join-Path "$env:SystemDrive\" 'nucleos-dev' }
}
# The staged copy runs from $RunDir, which has no scripts/; the ops heavy probe finds heavy.py
# through this (an explicit value is kept).
if ([string]::IsNullOrEmpty($env:NUCLEOS_HEAVY_SCRIPT)) {
    $heavyScript = Join-Path $RepoRoot 'scripts\heavy.py'
    if (Test-Path -LiteralPath $heavyScript) { $env:NUCLEOS_HEAVY_SCRIPT = $heavyScript }
}
Push-Location $RepoRoot
& (Join-Path $RunDir 'nucleos-core.exe') @DaemonArgs
$code = $LASTEXITCODE
Pop-Location
exit $code
