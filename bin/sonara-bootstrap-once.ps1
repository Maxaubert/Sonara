#Requires -Version 5
<#
  Starts bin/sonara-bootstrap.ps1 at most once, for the cmd.exe launchers
  (hosts without Git Bash). The rules are those of the bash launchers,
  bin/sonara-hook-launch and bin/sonara:
    - the folder runtime\.bootstrap.lock marks an install that runs; one
      older than 15 minutes (a bootstrap that was killed) is taken over,
      under a second lock folder and checked again there, so a lock another
      process has just taken is never removed,
    - a hook does not retry within 5 minutes of a failed install.
  Without -Wait (bin/sonara-hook-launch.cmd) it starts the bootstrap in the
  background, holding none of the hook's handles, and ends at once. With
  -Wait (bin/sonara.cmd) it installs in the foreground, or waits for the
  install that runs; the exit code is 0 once the runtime is there.
#>
param(
  [Parameter(Mandatory = $true)][string]$Version,
  [switch]$Wait
)
$ErrorActionPreference = "Stop"
$Root      = Join-Path $env:LOCALAPPDATA "Sonara\runtime"
$Dest      = Join-Path $Root $Version
$Lock      = Join-Path $Root ".bootstrap.lock"
$Take      = "$Lock.takeover"
$Bootstrap = Join-Path $PSScriptRoot "sonara-bootstrap.ps1"

function Test-Older([string]$Path, [double]$Minutes) {
  # Exists, and was last changed more than $Minutes ago.
  try { $item = Get-Item -LiteralPath $Path -Force } catch { return $false }
  return $item.LastWriteTimeUtc -lt [DateTime]::UtcNow.AddMinutes(-$Minutes)
}

function Remove-Lock([string]$Path) {
  Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction SilentlyContinue
}

function New-Lock([string]$Path) {
  # Whether this call created the folder $Path. PowerShell's own mkdir also
  # succeeds when two processes make the same folder; a rename does not.
  $new = Join-Path $Root (".staging-lock-" + [guid]::NewGuid().ToString("N"))
  try {
    [IO.Directory]::CreateDirectory($new) | Out-Null
    [IO.Directory]::Move($new, $Path)
    return $true
  } catch {
    Remove-Lock $new
    return $false
  }
}

function Enter-Lock {
  if (New-Lock $Lock) { return $true }
  if (-not (Test-Older $Lock 15)) { return $false }
  if (-not (New-Lock $Take)) {
    # Held for a moment only: one older than a minute was killed.
    if (Test-Older $Take 1) { Remove-Lock $Take }
    return $false
  }
  try {
    if (Test-Older $Lock 15) { Remove-Lock $Lock }
    return (New-Lock $Lock)
  } finally {
    Remove-Lock $Take
  }
}

function Test-Installed {
  return (Test-Path -LiteralPath (Join-Path $Dest "sonara.exe")) -and
    (Test-Path -LiteralPath (Join-Path $Dest "sonarad.exe"))
}

try { [IO.Directory]::CreateDirectory($Root) | Out-Null } catch {
  [Console]::Error.WriteLine("Sonara: cannot create ${Root}: $_")
  exit 1
}

if (-not $Wait) {
  $failed = Join-Path $Root ".bootstrap.failed"
  if ((Test-Path -LiteralPath $failed) -and -not (Test-Older $failed 5)) { exit 0 }
  if (-not (Enter-Lock)) { exit 0 }
  # Start-Process with -WindowStyle goes through the shell, which gives the
  # new process none of this one's handles: the hook's output ends with the
  # hook, not with the download.
  $bootArgs = '-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass ' +
    ('-File "{0}" -Version "{1}" -Lock "{2}"' -f $Bootstrap, $Version, $Lock)
  try {
    Start-Process -FilePath "powershell.exe" -WindowStyle Hidden -ArgumentList $bootArgs
  } catch {
    Remove-Lock $Lock
  }
  exit 0
}

$end = [DateTime]::UtcNow.AddMinutes(20)
$noLock = 0
while (-not (Test-Installed)) {
  if (Enter-Lock) {
    # The bootstrap removes the lock, also when the install came meanwhile.
    & $Bootstrap -Version $Version -Lock $Lock -NoStart
    exit $LASTEXITCODE
  }
  # No lock, and none can be made (a read-only folder, a full disk), or a
  # stale one that cannot be removed: waiting would not help.
  if ((Test-Path -LiteralPath $Lock) -and -not (Test-Older $Lock 15)) { $noLock = 0 } else { $noLock++ }
  if ($noLock -ge 5 -or [DateTime]::UtcNow -gt $end) {
    [Console]::Error.WriteLine("Sonara: cannot take the install lock $Lock")
    exit 1
  }
  Start-Sleep -Seconds 1
}
exit 0
