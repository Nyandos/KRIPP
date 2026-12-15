<#
.SYNOPSIS
    Prints min/avg/p95/max telemetry summary statistics for System, GPU, KRIPP, and Medal.

.PARAMETER LogPath
    Path to the telemetry CSV file (default: <repo>\logs\telemetry.csv).

.PARAMETER LastMinutes
    Optional sliding window in minutes from now. 0 includes all rows (default: 0).
#>
[CmdletBinding()]
param(
    [string]$LogPath = (Join-Path (Split-Path $PSScriptRoot -Parent) 'logs\telemetry.csv'),

    [ValidateRange(0, 525600)]
    [double]$LastMinutes = 0
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$inv = [System.Globalization.CultureInfo]::InvariantCulture

if (-not (Test-Path -LiteralPath $LogPath)) {
    Write-Error "Telemetry log not found: $LogPath"
    exit 1
}

# Read using FileShare.ReadWrite so live concurrent logging never blocks summary reads
$lines = New-Object System.Collections.Generic.List[string]
$fs = $null
$sr = $null
try {
    $fs = New-Object System.IO.FileStream(
        $LogPath,
        [System.IO.FileMode]::Open,
        [System.IO.FileAccess]::Read,
        [System.IO.FileShare]::ReadWrite
    )
    $sr = New-Object System.IO.StreamReader($fs)
    while (-not $sr.EndOfStream) {
        $l = $sr.ReadLine()
        if (-not [string]::IsNullOrWhiteSpace($l)) {
            $lines.Add($l)
        }
    }
}
finally {
    if ($null -ne $sr) { $sr.Dispose() }
    if ($null -ne $fs) { $fs.Dispose() }
}

if ($lines.Count -le 1) {
    Write-Output "No telemetry samples found in $LogPath."
    exit 0
}

$rows = $lines | ConvertFrom-Csv

if ($LastMinutes -gt 0) {
    $cutoff = [DateTimeOffset]::Now.AddMinutes(-$LastMinutes)
    $rows = @($rows | Where-Object {
        $dt = [DateTimeOffset]::MinValue
        [DateTimeOffset]::TryParse($_.timestamp, $inv, [System.Globalization.DateTimeStyles]::RoundtripKind, [ref]$dt) -and $dt -ge $cutoff
    })
}
else {
    $rows = @($rows)
}

if ($rows.Count -eq 0) {
    Write-Output "No telemetry samples found in the requested window (LastMinutes=$LastMinutes)."
    exit 0
}

function Get-NumericValues {
    param(
        [object[]]$Data,
        [string]$Column
    )
    $vals = New-Object System.Collections.Generic.List[double]
    foreach ($r in $Data) {
        $raw = $r.$Column
        if (-not [string]::IsNullOrWhiteSpace($raw)) {
            $v = 0.0
            if ([double]::TryParse($raw, [System.Globalization.NumberStyles]::Float, $inv, [ref]$v)) {
                $vals.Add($v)
            }
        }
    }
    return $vals.ToArray()
}

function Compute-Stats {
    param(
        [string]$Metric,
        [string]$Unit,
        [double[]]$Values,
        [int]$Decimals = 1
    )
    if ($null -eq $Values -or $Values.Length -eq 0) {
        return [PSCustomObject]@{
            Metric = $Metric
            Unit   = $Unit
            Min    = 'N/A'
            Avg    = 'N/A'
            P95    = 'N/A'
            Max    = 'N/A'
        }
    }

    $sorted = [double[]]$Values.Clone()
    [Array]::Sort($sorted)
    $n = $sorted.Length

    $sum = 0.0
    for ($i = 0; $i -lt $n; $i++) { $sum += $sorted[$i] }
    $avg = $sum / $n

    $min = $sorted[0]
    $max = $sorted[$n - 1]

    # Linear-interpolated P95
    $pos = 0.95 * ($n - 1)
    $lo = [int][Math]::Floor($pos)
    $hi = [int][Math]::Ceiling($pos)
    $frac = $pos - $lo
    $p95 = $sorted[$lo] + ($sorted[$hi] - $sorted[$lo]) * $frac

    $fmt = "F$Decimals"
    return [PSCustomObject]@{
        Metric = $Metric
        Unit   = $Unit
        Min    = $min.ToString($fmt, $inv)
        Avg    = $avg.ToString($fmt, $inv)
        P95    = $p95.ToString($fmt, $inv)
        Max    = $max.ToString($fmt, $inv)
    }
}

function Write-SectionTable {
    param(
        [string]$Title,
        [object[]]$Items
    )
    Write-Output ""
    Write-Output "=== $Title ==="
    Write-Output ("{0,-22} {1,-6} {2,10} {3,10} {4,10} {5,10}" -f 'Metric', 'Unit', 'Min', 'Avg', 'P95', 'Max')
    Write-Output ("{0,-22} {1,-6} {2,10} {3,10} {4,10} {5,10}" -f ('-' * 22), ('-' * 6), ('-' * 10), ('-' * 10), ('-' * 10), ('-' * 10))
    foreach ($it in $Items) {
        Write-Output ("{0,-22} {1,-6} {2,10} {3,10} {4,10} {5,10}" -f $it.Metric, $it.Unit, $it.Min, $it.Avg, $it.P95, $it.Max)
    }
}

$firstTs = $rows[0].timestamp
$lastTs = $rows[$rows.Count - 1].timestamp
$totalRamVals = Get-NumericValues -Data $rows -Column 'sys_ram_total_gb'
$totalRamStr = if ($totalRamVals.Length -gt 0) { "{0} GB" -f $totalRamVals[0].ToString('F2', $inv) } else { 'N/A' }

$krippActive = @($rows | Where-Object { $_.kripp_running -eq '1' })
$medalActive = @($rows | Where-Object { $_.medal_running -eq '1' })

Write-Output "Telemetry Summary ($LogPath)"
$windowDesc = if ($LastMinutes -gt 0) { "Last $LastMinutes min" } else { "All samples" }
Write-Output "Window : $windowDesc | Samples: $($rows.Count) | Span: $firstTs -> $lastTs"
Write-Output "System : Total RAM $totalRamStr | KRIPP active: $($krippActive.Count)/$($rows.Count) | Medal active: $($medalActive.Count)/$($rows.Count)"

$sysStats = @(
    Compute-Stats 'CPU Usage' '%'  (Get-NumericValues $rows 'sys_cpu_pct') 1
    Compute-Stats 'RAM Used'  'GB' (Get-NumericValues $rows 'sys_ram_used_gb') 2
)
Write-SectionTable -Title 'System' -Items $sysStats

$gpuStats = @(
    Compute-Stats 'GPU Util'    '%'  (Get-NumericValues $rows 'gpu_util_pct') 1
    Compute-Stats 'NVENC Util'  '%'  (Get-NumericValues $rows 'gpu_enc_pct') 1
    Compute-Stats 'GPU Temp'    'C'  (Get-NumericValues $rows 'gpu_temp_c') 1
    Compute-Stats 'GPU Power'   'W'  (Get-NumericValues $rows 'gpu_power_w') 2
    Compute-Stats 'GPU VRAM'    'MB' (Get-NumericValues $rows 'gpu_vram_mb') 0
)
Write-SectionTable -Title 'GPU' -Items $gpuStats

if ($krippActive.Count -gt 0) {
    $krippStats = @(
        Compute-Stats 'KRIPP CPU'      '%'    (Get-NumericValues $krippActive 'kripp_cpu_pct') 2
        Compute-Stats 'KRIPP WS'       'MB'   (Get-NumericValues $krippActive 'kripp_ws_mb') 1
        Compute-Stats 'KRIPP Private'  'MB'   (Get-NumericValues $krippActive 'kripp_private_mb') 1
        Compute-Stats 'KRIPP Threads'  'cnt'  (Get-NumericValues $krippActive 'kripp_threads') 0
        Compute-Stats 'KRIPP Disk W'   'KB/s' (Get-NumericValues $krippActive 'kripp_io_write_kb_s') 1
    )
    Write-SectionTable -Title "KRIPP (active samples: $($krippActive.Count))" -Items $krippStats
}
else {
    Write-Output ""
    Write-Output "=== KRIPP ==="
    Write-Output "Not running during this window (0/$($rows.Count) samples)."
}

if ($medalActive.Count -gt 0) {
    $medalStats = @(
        Compute-Stats 'Medal WS' 'MB' (Get-NumericValues $medalActive 'medal_ws_mb') 1
    )
    Write-SectionTable -Title "Medal (active samples: $($medalActive.Count))" -Items $medalStats
}
else {
    Write-Output ""
    Write-Output "=== Medal ==="
    Write-Output "Not running during this window (0/$($rows.Count) samples)."
}
