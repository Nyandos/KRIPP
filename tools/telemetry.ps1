<#
.SYNOPSIS
    Lightweight, low-overhead system, GPU (NVML/nvidia-smi), KRIPP, and Medal telemetry logger.

.DESCRIPTION
    Samples overall CPU, RAM, NVIDIA GPU (util, NVENC util, temp, power, VRAM),
    KRIPP process metrics (running, CPU%, WS MB, Private MB, threads, disk write KB/s),
    and Medal process footprint, appending flushed CSV rows with minimal overhead (<0.5% CPU).

.PARAMETER IntervalSec
    Sampling interval in seconds (default: 2).

.PARAMETER DurationSec
    Total duration to run in seconds. 0 runs indefinitely until stopped (default: 0).

.PARAMETER LogPath
    Path to the output CSV file (default: <repo>\logs\telemetry.csv).
#>
[CmdletBinding()]
param(
    [ValidateRange(0.2, 3600)]
    [double]$IntervalSec = 2,

    [ValidateRange(0, 31536000)]
    [double]$DurationSec = 0,

    [string]$LogPath = (Join-Path (Split-Path $PSScriptRoot -Parent) 'logs\telemetry.csv')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Compile lightweight native Win32 + NVML interop helper once at startup
if (-not ('KrippTelemetry.Native' -as [type])) {
    $csharpSource = @'
using System;
using System.Runtime.InteropServices;

namespace KrippTelemetry
{
    [StructLayout(LayoutKind.Sequential)]
    public struct FILETIME
    {
        public uint dwLowDateTime;
        public uint dwHighDateTime;

        public ulong ToUInt64()
        {
            return ((ulong)dwHighDateTime << 32) | dwLowDateTime;
        }
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Auto)]
    public struct MEMORYSTATUSEX
    {
        public uint dwLength;
        public uint dwMemoryLoad;
        public ulong ullTotalPhys;
        public ulong ullAvailPhys;
        public ulong ullTotalPageFile;
        public ulong ullAvailPageFile;
        public ulong ullTotalVirtual;
        public ulong ullAvailVirtual;
        public ulong ullAvailExtendedVirtual;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct IO_COUNTERS
    {
        public ulong ReadOperationCount;
        public ulong WriteOperationCount;
        public ulong OtherOperationCount;
        public ulong ReadTransferCount;
        public ulong WriteTransferCount;
        public ulong OtherTransferCount;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct NvmlUtilization
    {
        public uint gpu;
        public uint memory;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct NvmlMemory
    {
        public ulong total;
        public ulong free;
        public ulong used;
    }

    public struct GpuSample
    {
        public bool Valid;
        public double UtilPct;
        public double EncPct;
        public bool EncValid;
        public double TempC;
        public double PowerW;
        public double VramMb;
    }

    public static class Native
    {
        private const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
        private const uint NVML_TEMPERATURE_GPU = 0;

        [DllImport("kernel32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool GetSystemTimes(out FILETIME idleTime, out FILETIME kernelTime, out FILETIME userTime);

        [DllImport("kernel32.dll", CharSet = CharSet.Auto, SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool GlobalMemoryStatusEx(ref MEMORYSTATUSEX lpBuffer);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern IntPtr OpenProcess(uint dwDesiredAccess, [MarshalAs(UnmanagedType.Bool)] bool bInheritHandle, int dwProcessId);

        [DllImport("kernel32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool CloseHandle(IntPtr hObject);

        [DllImport("kernel32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool GetProcessIoCounters(IntPtr ProcessHandle, out IO_COUNTERS IoCounters);

        [DllImport("nvml.dll", CallingConvention = CallingConvention.Cdecl)]
        private static extern int nvmlInit_v2();

        [DllImport("nvml.dll", CallingConvention = CallingConvention.Cdecl)]
        private static extern int nvmlShutdown();

        [DllImport("nvml.dll", CallingConvention = CallingConvention.Cdecl)]
        private static extern int nvmlDeviceGetHandleByIndex_v2(uint index, out IntPtr device);

        [DllImport("nvml.dll", CallingConvention = CallingConvention.Cdecl)]
        private static extern int nvmlDeviceGetUtilizationRates(IntPtr device, out NvmlUtilization utilization);

        [DllImport("nvml.dll", CallingConvention = CallingConvention.Cdecl)]
        private static extern int nvmlDeviceGetEncoderUtilization(IntPtr device, out uint utilization, out uint samplingPeriodUs);

        [DllImport("nvml.dll", CallingConvention = CallingConvention.Cdecl)]
        private static extern int nvmlDeviceGetTemperature(IntPtr device, uint sensorType, out uint temp);

        [DllImport("nvml.dll", CallingConvention = CallingConvention.Cdecl)]
        private static extern int nvmlDeviceGetPowerUsage(IntPtr device, out uint powerMw);

        [DllImport("nvml.dll", CallingConvention = CallingConvention.Cdecl)]
        private static extern int nvmlDeviceGetMemoryInfo(IntPtr device, out NvmlMemory memory);

        private static bool _nvmlInitialized = false;
        private static IntPtr _nvmlDevice = IntPtr.Zero;

        public static bool TryGetSystemTimes(out ulong idle, out ulong kernel, out ulong user)
        {
            FILETIME ftIdle, ftKernel, ftUser;
            if (GetSystemTimes(out ftIdle, out ftKernel, out ftUser))
            {
                idle = ftIdle.ToUInt64();
                kernel = ftKernel.ToUInt64();
                user = ftUser.ToUInt64();
                return true;
            }
            idle = kernel = user = 0;
            return false;
        }

        public static bool TryGetMemoryGb(out double usedGb, out double totalGb)
        {
            MEMORYSTATUSEX mem = new MEMORYSTATUSEX();
            mem.dwLength = (uint)Marshal.SizeOf(typeof(MEMORYSTATUSEX));
            if (GlobalMemoryStatusEx(ref mem))
            {
                const double gb = 1024.0 * 1024.0 * 1024.0;
                totalGb = mem.ullTotalPhys / gb;
                usedGb = (mem.ullTotalPhys - mem.ullAvailPhys) / gb;
                return true;
            }
            usedGb = totalGb = 0.0;
            return false;
        }

        public static bool TryGetProcessWriteBytes(int pid, out ulong writeBytes)
        {
            writeBytes = 0;
            IntPtr hProc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid);
            if (hProc == IntPtr.Zero) return false;
            try
            {
                IO_COUNTERS counters;
                if (GetProcessIoCounters(hProc, out counters))
                {
                    writeBytes = counters.WriteTransferCount;
                    return true;
                }
                return false;
            }
            finally
            {
                CloseHandle(hProc);
            }
        }

        public static bool InitNvml()
        {
            if (_nvmlInitialized && _nvmlDevice != IntPtr.Zero) return true;
            try
            {
                if (nvmlInit_v2() == 0)
                {
                    _nvmlInitialized = true;
                    IntPtr dev;
                    if (nvmlDeviceGetHandleByIndex_v2(0, out dev) == 0 && dev != IntPtr.Zero)
                    {
                        _nvmlDevice = dev;
                        return true;
                    }
                    nvmlShutdown();
                    _nvmlInitialized = false;
                }
            }
            catch
            {
                _nvmlInitialized = false;
                _nvmlDevice = IntPtr.Zero;
            }
            return false;
        }

        public static void ShutdownNvml()
        {
            if (_nvmlInitialized)
            {
                try { nvmlShutdown(); } catch { }
                _nvmlInitialized = false;
                _nvmlDevice = IntPtr.Zero;
            }
        }

        public static GpuSample SampleNvml()
        {
            GpuSample s = new GpuSample();
            if (!_nvmlInitialized || _nvmlDevice == IntPtr.Zero) return s;

            try
            {
                NvmlUtilization util;
                if (nvmlDeviceGetUtilizationRates(_nvmlDevice, out util) == 0)
                {
                    s.UtilPct = util.gpu;
                    s.Valid = true;
                }

                uint encUtil, encPeriod;
                if (nvmlDeviceGetEncoderUtilization(_nvmlDevice, out encUtil, out encPeriod) == 0)
                {
                    s.EncPct = encUtil;
                    s.EncValid = true;
                }

                uint temp;
                if (nvmlDeviceGetTemperature(_nvmlDevice, NVML_TEMPERATURE_GPU, out temp) == 0)
                {
                    s.TempC = temp;
                }

                uint powerMw;
                if (nvmlDeviceGetPowerUsage(_nvmlDevice, out powerMw) == 0)
                {
                    s.PowerW = powerMw / 1000.0;
                }

                NvmlMemory mem;
                if (nvmlDeviceGetMemoryInfo(_nvmlDevice, out mem) == 0)
                {
                    s.VramMb = mem.used / (1024.0 * 1024.0);
                }
            }
            catch
            {
                s.Valid = false;
            }

            return s;
        }
    }
}
'@
    Add-Type -TypeDefinition $csharpSource -Language CSharp
}

$inv = [System.Globalization.CultureInfo]::InvariantCulture
$logicalCpus = [double][Environment]::ProcessorCount

function Format-Num {
    param([double]$Value, [int]$Decimals = 2)
    return $Value.ToString("F$Decimals", $inv)
}

function Parse-DoubleOrDefault {
    param([string]$Text, [double]$Default = [double]::NaN)
    if ([string]::IsNullOrWhiteSpace($Text)) { return $Default }
    $t = $Text.Trim()
    if ($t -eq 'N/A' -or $t -eq '[N/A]' -or $t -eq '[Not Supported]') { return $Default }
    $out = 0.0
    if ([double]::TryParse($t, [System.Globalization.NumberStyles]::Float, $inv, [ref]$out)) {
        return $out
    }
    return $Default
}

function Get-GpuMetricsFallback {
    $res = [PSCustomObject]@{
        Valid    = $false
        UtilPct  = [double]::NaN
        EncPct   = [double]::NaN
        TempC    = [double]::NaN
        PowerW   = [double]::NaN
        VramMb   = [double]::NaN
    }
    try {
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = 'nvidia-smi'
        $psi.Arguments = '--query-gpu=utilization.gpu,utilization.encoder,temperature.gpu,power.draw,memory.used --format=csv,noheader,nounits'
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $proc = [System.Diagnostics.Process]::Start($psi)
        try {
            $line = $proc.StandardOutput.ReadLine()
            $null = $proc.WaitForExit(1500)
            if (-not $proc.HasExited) { try { $proc.Kill() } catch {} }
            if (-not [string]::IsNullOrWhiteSpace($line)) {
                $parts = $line.Split(',')
                if ($parts.Length -ge 5) {
                    $res.UtilPct = Parse-DoubleOrDefault $parts[0]
                    $res.EncPct  = Parse-DoubleOrDefault $parts[1]
                    $res.TempC   = Parse-DoubleOrDefault $parts[2]
                    $res.PowerW  = Parse-DoubleOrDefault $parts[3]
                    $res.VramMb  = Parse-DoubleOrDefault $parts[4]
                    $res.Valid   = $true
                }
            }
        }
        finally {
            $proc.Dispose()
        }
    }
    catch {
        # Return invalid/NaN values cleanly if nvidia-smi is unavailable
    }
    return $res
}

function Format-OptionalNum {
    param([double]$Value, [int]$Decimals = 1)
    if ([double]::IsNaN($Value) -or [double]::IsInfinity($Value)) { return '' }
    return $Value.ToString("F$Decimals", $inv)
}

function Sample-Processes {
    param(
        [hashtable]$PrevKrippState,
        [double]$DtSec
    )

    $krippRunning = 0
    $krippCpuPct = 0.0
    $krippWsBytes = 0L
    $krippPrivBytes = 0L
    $krippThreads = 0
    $krippIoWriteKbS = 0.0

    $medalRunning = 0
    $medalWsBytes = 0L

    $newKrippState = @{}

    $procs = [System.Diagnostics.Process]::GetProcesses()
    try {
        foreach ($p in $procs) {
            try {
                $name = $p.ProcessName
                if ([string]::Equals($name, 'kripp', [System.StringComparison]::OrdinalIgnoreCase)) {
                    $krippRunning = 1
                    $procId = $p.Id
                    $krippWsBytes += $p.WorkingSet64
                    $krippPrivBytes += $p.PrivateMemorySize64
                    $krippThreads += $p.Threads.Count

                    $cpuSec = 0.0
                    $hasCpu = $false
                    try {
                        $cpuSec = $p.TotalProcessorTime.TotalSeconds
                        $hasCpu = $true
                    } catch {}

                    [uint64]$writeBytes = 0
                    $hasIo = [KrippTelemetry.Native]::TryGetProcessWriteBytes($procId, [ref]$writeBytes)

                    if ($DtSec -gt 0.0 -and $PrevKrippState.ContainsKey($procId)) {
                        $prev = $PrevKrippState[$procId]
                        if ($hasCpu -and $prev.HasCpu) {
                            $dCpu = $cpuSec - $prev.CpuSec
                            if ($dCpu -gt 0.0) {
                                $krippCpuPct += ($dCpu / ($DtSec * $logicalCpus)) * 100.0
                            }
                        }
                        if ($hasIo -and $prev.HasIo -and $writeBytes -ge $prev.WriteBytes) {
                            $dWrite = [double]($writeBytes - $prev.WriteBytes)
                            $krippIoWriteKbS += ($dWrite / 1024.0) / $DtSec
                        }
                    }

                    $newKrippState[$procId] = @{
                        HasCpu     = $hasCpu
                        CpuSec     = $cpuSec
                        HasIo      = $hasIo
                        WriteBytes = $writeBytes
                    }
                }
                elseif ($name.StartsWith('medal', [System.StringComparison]::OrdinalIgnoreCase)) {
                    $medalRunning = 1
                    $medalWsBytes += $p.WorkingSet64
                }
            }
            catch {
                # Process may have exited between enumeration and property read
            }
            finally {
                $p.Dispose()
            }
        }
    }
    catch {
        # Defensive cleanup
    }

    if ($krippCpuPct -gt 100.0) { $krippCpuPct = 100.0 }

    return [PSCustomObject]@{
        KrippRunning    = $krippRunning
        KrippCpuPct     = $krippCpuPct
        KrippWsMb       = $krippWsBytes / 1MB
        KrippPrivateMb  = $krippPrivBytes / 1MB
        KrippThreads    = $krippThreads
        KrippIoWriteKbS = $krippIoWriteKbS
        MedalRunning    = $medalRunning
        MedalWsMb       = $medalWsBytes / 1MB
        NextKrippState  = $newKrippState
    }
}

# Ensure output directory exists
$logDir = Split-Path -Path $LogPath -Parent
if (-not [string]::IsNullOrWhiteSpace($logDir) -and -not (Test-Path -LiteralPath $logDir)) {
    New-Item -ItemType Directory -Path $logDir -Force | Out-Null
}

$header = 'timestamp,sys_cpu_pct,sys_ram_used_gb,sys_ram_total_gb,gpu_util_pct,gpu_enc_pct,gpu_temp_c,gpu_power_w,gpu_vram_mb,kripp_running,kripp_cpu_pct,kripp_ws_mb,kripp_private_mb,kripp_threads,kripp_io_write_kb_s,medal_running,medal_ws_mb'

$useNvml = [KrippTelemetry.Native]::InitNvml()
$stream = $null
$writer = $null

try {
    $stream = New-Object System.IO.FileStream(
        $LogPath,
        [System.IO.FileMode]::Append,
        [System.IO.FileAccess]::Write,
        [System.IO.FileShare]::ReadWrite
    )
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $writer = New-Object System.IO.StreamWriter($stream, $utf8NoBom)
    $writer.AutoFlush = $true

    if ($stream.Length -eq 0) {
        $writer.WriteLine($header)
    }

    # Establish initial baselines so the very first emitted sample has accurate CPU and I/O deltas
    [uint64]$prevIdle = 0
    [uint64]$prevKernel = 0
    [uint64]$prevUser = 0
    $null = [KrippTelemetry.Native]::TryGetSystemTimes([ref]$prevIdle, [ref]$prevKernel, [ref]$prevUser)

    $warmupSw = [System.Diagnostics.Stopwatch]::StartNew()
    $baselineProc = Sample-Processes -PrevKrippState @{} -DtSec 0.0
    $prevKrippState = $baselineProc.NextKrippState

    # Short 250ms warmup window for sample 1 delta accuracy
    $warmupMs = [Math]::Min(250, [int]($IntervalSec * 500))
    Start-Sleep -Milliseconds $warmupMs

    $runSw = [System.Diagnostics.Stopwatch]::StartNew()
    $prevSampleElapsedSec = -$warmupSw.Elapsed.TotalSeconds
    $sampleIndex = 0

    while ($true) {
        $nowElapsedSec = $runSw.Elapsed.TotalSeconds
        $dtSec = $nowElapsedSec - $prevSampleElapsedSec
        $prevSampleElapsedSec = $nowElapsedSec

        $timestamp = [DateTimeOffset]::Now.ToString('yyyy-MM-ddTHH:mm:ss.fffzzz', $inv)

        # 1. System CPU %
        [uint64]$curIdle = 0
        [uint64]$curKernel = 0
        [uint64]$curUser = 0
        $sysCpuPct = 0.0
        if ([KrippTelemetry.Native]::TryGetSystemTimes([ref]$curIdle, [ref]$curKernel, [ref]$curUser)) {
            $dIdle = [double]($curIdle - $prevIdle)
            $dTotal = [double](($curKernel - $prevKernel) + ($curUser - $prevUser))
            if ($dTotal -gt 0.0) {
                $sysCpuPct = (($dTotal - $dIdle) / $dTotal) * 100.0
                if ($sysCpuPct -lt 0.0) { $sysCpuPct = 0.0 }
                elseif ($sysCpuPct -gt 100.0) { $sysCpuPct = 100.0 }
            }
            $prevIdle = $curIdle
            $prevKernel = $curKernel
            $prevUser = $curUser
        }

        # 2. System RAM (GB)
        [double]$ramUsedGb = 0.0
        [double]$ramTotalGb = 0.0
        $null = [KrippTelemetry.Native]::TryGetMemoryGb([ref]$ramUsedGb, [ref]$ramTotalGb)

        # 3. GPU metrics (zero-spawn NVML fast path, safe fallback to nvidia-smi CSV)
        $gpuUtil = [double]::NaN
        $gpuEnc = [double]::NaN
        $gpuTemp = [double]::NaN
        $gpuPower = [double]::NaN
        $gpuVram = [double]::NaN

        if ($useNvml) {
            $g = [KrippTelemetry.Native]::SampleNvml()
            if ($g.Valid) {
                $gpuUtil = $g.UtilPct
                $gpuEnc = if ($g.EncValid) { $g.EncPct } else { [double]::NaN }
                $gpuTemp = $g.TempC
                $gpuPower = $g.PowerW
                $gpuVram = $g.VramMb
            }
            else {
                $fb = Get-GpuMetricsFallback
                if ($fb.Valid) {
                    $gpuUtil = $fb.UtilPct
                    $gpuEnc = $fb.EncPct
                    $gpuTemp = $fb.TempC
                    $gpuPower = $fb.PowerW
                    $gpuVram = $fb.VramMb
                }
            }
        }
        else {
            $fb = Get-GpuMetricsFallback
            if ($fb.Valid) {
                $gpuUtil = $fb.UtilPct
                $gpuEnc = $fb.EncPct
                $gpuTemp = $fb.TempC
                $gpuPower = $fb.PowerW
                $gpuVram = $fb.VramMb
            }
        }

        # 4. KRIPP & Medal process metrics
        $procSample = Sample-Processes -PrevKrippState $prevKrippState -DtSec $dtSec
        $prevKrippState = $procSample.NextKrippState

        # 5. Format and flush CSV line
        $line = [string]::Join(',', @(
            $timestamp,
            (Format-Num $sysCpuPct 1),
            (Format-Num $ramUsedGb 2),
            (Format-Num $ramTotalGb 2),
            (Format-OptionalNum $gpuUtil 0),
            (Format-OptionalNum $gpuEnc 0),
            (Format-OptionalNum $gpuTemp 0),
            (Format-OptionalNum $gpuPower 2),
            (Format-OptionalNum $gpuVram 0),
            $procSample.KrippRunning.ToString($inv),
            (Format-Num $procSample.KrippCpuPct 2),
            (Format-Num $procSample.KrippWsMb 1),
            (Format-Num $procSample.KrippPrivateMb 1),
            $procSample.KrippThreads.ToString($inv),
            (Format-Num $procSample.KrippIoWriteKbS 1),
            $procSample.MedalRunning.ToString($inv),
            (Format-Num $procSample.MedalWsMb 1)
        ))
        $writer.WriteLine($line)
        $sampleIndex++

        # Check duration stop condition
        $nextTargetSec = $sampleIndex * $IntervalSec
        if ($DurationSec -gt 0) {
            if ($runSw.Elapsed.TotalSeconds -ge $DurationSec -or $nextTargetSec -gt $DurationSec) {
                break
            }
        }

        $sleepMs = [int][Math]::Round(($nextTargetSec - $runSw.Elapsed.TotalSeconds) * 1000.0)
        if ($sleepMs -gt 0) {
            Start-Sleep -Milliseconds $sleepMs
        }
    }
}
finally {
    if ($null -ne $writer) { $writer.Dispose() }
    if ($null -ne $stream) { $stream.Dispose() }
    if ($useNvml) { [KrippTelemetry.Native]::ShutdownNvml() }
}
