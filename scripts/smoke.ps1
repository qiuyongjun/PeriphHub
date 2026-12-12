# Read-only release smoke test for PeriphHub.
#
# Enumerates devices, picks the first writable one (or -Device N), runs the
# read-only `inspect` session, and fails if a required field is missing,
# failed, or (unless explicitly allowed) unknown.
#
# Usage:
#   pwsh scripts/smoke.ps1
#   pwsh scripts/smoke.ps1 -Diagnose dist\PeriphHubDiagnose.exe -Device 2
#   pwsh scripts/smoke.ps1 -RequiredFields dpi,polling_hz -AllowUnknown battery
#
# The script never writes to a device. Close PeriphHub first: `inspect` holds
# the device-access mutex, so a running GUI makes the session fail.

[CmdletBinding()]
param(
    [string]$Diagnose,
    [int]$Device = 0,
    [string[]]$RequiredFields = @('dpi'),
    [string[]]$AllowUnknown = @('battery'),
    [switch]$AllowNoDevice
)

$ErrorActionPreference = 'Stop'

# powershell -File passes "dpi,polling_hz" as one string; split it here so the
# documented comma form works both from a shell and from an interactive host.
$RequiredFields = @($RequiredFields |
    ForEach-Object { $_ -split ',' } |
    ForEach-Object { $_.Trim() } |
    Where-Object { $_ })
$AllowUnknown = @($AllowUnknown |
    ForEach-Object { $_ -split ',' } |
    ForEach-Object { $_.Trim() } |
    Where-Object { $_ })

function Fail([string]$Message) {
    Write-Host "FAIL: $Message" -ForegroundColor Red
    exit 1
}

function Read-JsonFile([string]$Path) {
    [System.IO.File]::ReadAllText($Path, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
}

function Resolve-Diagnose([string]$Explicit) {
    $root = Split-Path -Parent $PSScriptRoot
    # An explicit path must be the binary that gets tested: resolving it against
    # both the caller's location and the repo root avoids silently falling back
    # to a stale target\release build when `-File` starts in the scripts dir.
    if ($Explicit) {
        $paths = @($Explicit)
        if (-not [System.IO.Path]::IsPathRooted($Explicit)) {
            $paths += (Join-Path $root $Explicit)
        }
        foreach ($path in $paths) {
            if (Test-Path -LiteralPath $path -PathType Leaf) {
                return (Resolve-Path -LiteralPath $path).Path
            }
        }
        throw "PeriphHubDiagnose.exe not found at '$Explicit'."
    }
    $candidates = @(
        (Join-Path $root 'target\release\PeriphHubDiagnose.exe'),
        (Join-Path $root 'target\debug\PeriphHubDiagnose.exe'),
        (Join-Path $root 'PeriphHubDiagnose.exe')
    )
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
    }
    throw 'PeriphHubDiagnose.exe not found; pass -Diagnose <path>.'
}

try {
    $exe = Resolve-Diagnose $Diagnose
} catch {
    Fail $_.Exception.Message
}

$listFile = [System.IO.Path]::GetTempFileName()
$inspectFile = [System.IO.Path]::GetTempFileName()
try {
    $output = & $exe list --json --output $listFile 2>&1
    if ($LASTEXITCODE -ne 0) {
        Fail "list failed (exit $LASTEXITCODE): $output"
    }
    $list = Read-JsonFile $listFile
    $devices = @($list.devices)
    if ($devices.Count -eq 0) {
        if ($AllowNoDevice) {
            Write-Host 'SKIP: no HID devices found' -ForegroundColor Yellow
            exit 0
        }
        Fail 'no HID devices found; connect a supported device or pass -AllowNoDevice'
    }

    if ($Device -gt 0) {
        $chosen = $devices | Where-Object { [int]$_.session -eq $Device } | Select-Object -First 1
        if (-not $chosen) {
            Fail "device session $Device not found; run 'PeriphHubDiagnose list' to see sessions"
        }
        if (-not $chosen.writable) {
            Fail "device session $Device is read-only; smoke requires a writable profile"
        }
    } else {
        $chosen = $devices |
            Where-Object { $_.writable -eq $true -and $null -ne $_.profile } |
            Select-Object -First 1
        if (-not $chosen) {
            if ($AllowNoDevice) {
                Write-Host 'SKIP: no writable device found' -ForegroundColor Yellow
                exit 0
            }
            Fail 'no writable device found; connect a verified mouse or pass -AllowNoDevice'
        }
    }

    Write-Host ("Device {0}: {1} {2} ({3}:{4}) protocol={5} evidence={6}" -f `
        $chosen.session, $chosen.brand, $chosen.model, $chosen.vid, $chosen.pid, `
        $chosen.profile.protocol, $chosen.profile.evidence)

    $output = & $exe inspect --device $chosen.session --json --output $inspectFile 2>&1
    if ($LASTEXITCODE -ne 0) {
        Fail "inspect failed (exit $LASTEXITCODE): $output`nHint: close PeriphHub before running the smoke test."
    }
    $report = Read-JsonFile $inspectFile
    $dev = @($report.devices) |
        Where-Object { [int]$_.session -eq [int]$chosen.session } |
        Select-Object -First 1
    if (-not $dev) {
        Fail "inspect report does not contain session $($chosen.session)"
    }

    $reads = @($dev.reads)
    $failed = @($reads | Where-Object { $_.status -eq 'failed' })
    if ($failed.Count -gt 0) {
        $detail = ($failed | ForEach-Object { "$($_.field): $($_.error)" }) -join '; '
        Fail "failed reads: $detail"
    }

    for ($i = 0; $i -lt $RequiredFields.Count; $i++) {
        $field = $RequiredFields[$i]
        $read = $reads | Where-Object { $_.field -eq $field } | Select-Object -First 1
        if (-not $read) {
            Fail "required field '$field' missing from report"
        }
        if ($read.status -ne 'ok') {
            if ($AllowUnknown -contains $field -and $read.status -eq 'unknown') {
                Write-Host "WARN: $field is unknown (allowed): $($read.error)" -ForegroundColor Yellow
            } else {
                Fail "required field '$field' is $($read.status): $($read.error)"
            }
        }
    }

    $okReads = @($reads | Where-Object { $_.status -eq 'ok' })
    if ($okReads.Count -eq 0) {
        Fail 'no read succeeded'
    }

    if ($null -ne $dev.trace) {
        $frames = @($dev.trace.frames).Count
        $dropped = 0
        if ($null -ne $dev.trace.dropped) { $dropped = [int]$dev.trace.dropped }
        Write-Host "trace: $frames frames, dropped=$dropped"
        if ($dropped -gt 0) {
            Write-Host "WARN: trace dropped $dropped frames" -ForegroundColor Yellow
        }
    }

    Write-Host ("PASS: {0} {1} {2}; ok reads: {3}/{4}" -f `
        $report.app_version, $dev.brand, $dev.model, $okReads.Count, $reads.Count) -ForegroundColor Green
    exit 0
} finally {
    Remove-Item -LiteralPath $listFile -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $inspectFile -ErrorAction SilentlyContinue
}
