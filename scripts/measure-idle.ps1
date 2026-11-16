<#
.SYNOPSIS
  Idle budget check for Tilebar (spec 7): CPU < 0.5% averaged, memory < 200 MB (app + WebView2).

.DESCRIPTION
  Finds every tilebar.exe (the app and its watchdog) plus all descendant msedgewebview2.exe
  processes (Win32_Process ParentProcessId tree), samples every 5 s for -Minutes, and prints
  avg CPU % (normalized by logical cores), max total private working set (MB) and a
  per-process breakdown. Exits 0 within budget, 1 if CPU >= 0.5 or memory >= 200, 2 if the app
  is not running (at the start, or at any sample: a run whose app died is no measurement).
  Do not touch the PC while it runs, and keep media paused.
#>
param([double]$Minutes = 5, [int]$IntervalSec = 5)

$ErrorActionPreference = 'Stop'
$cores = [Environment]::ProcessorCount

function Get-AppPids {
  $all = Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, Name
  $roots = @($all | Where-Object { $_.Name -ieq 'tilebar.exe' } | ForEach-Object { $_.ProcessId })
  if ($roots.Count -eq 0) { return @() }
  $set = [System.Collections.Generic.HashSet[uint32]]::new()
  foreach ($r in $roots) { [void]$set.Add([uint32]$r) }
  $grew = $true
  while ($grew) {
    $grew = $false
    foreach ($p in $all) {
      if ($set.Contains([uint32]$p.ParentProcessId) -and -not $set.Contains([uint32]$p.ProcessId) -and $p.Name -ieq 'msedgewebview2.exe') {
        [void]$set.Add([uint32]$p.ProcessId); $grew = $true
      }
    }
  }
  return @($set)
}

function Get-Snapshot([uint32[]]$ids) {
  # Total CPU time and start time per process. A WebView2 helper can exit between Get-Process
  # and these reads (or deny access); it is then left out of this sample.
  $snap = @{}
  foreach ($id in $ids) {
    $p = Get-Process -Id $id -ErrorAction SilentlyContinue
    if (-not $p) { continue }
    try {
      $snap[$id] = [pscustomobject]@{ Name = $p.ProcessName; Cpu = $p.TotalProcessorTime.TotalSeconds; Start = $p.StartTime }
    } catch { continue }
  }
  return $snap
}

function Get-PrivateWsMb([uint32[]]$ids) {
  # Win32_PerfFormattedData_PerfProc_Process's WorkingSetPrivate is the private working set
  # (what Task Manager shows as Memory).
  $res = @{}
  foreach ($row in Get-CimInstance Win32_PerfFormattedData_PerfProc_Process | Where-Object { $ids -contains [uint32]$_.IDProcess }) {
    $res[[uint32]$row.IDProcess] = [double]$row.WorkingSetPrivate / 1MB
  }
  return $res
}

function Exit-NotRunning([string]$why) {
  # Not Write-Error: under $ErrorActionPreference = 'Stop' it is terminating and exits 1, the
  # over-budget code.
  [Console]::Error.WriteLine($why)
  exit 2
}

$ids = Get-AppPids
if ($ids.Count -eq 0) { Exit-NotRunning 'tilebar.exe is not running' }
Write-Host ("Tracking {0} processes on {1} logical cores for {2} min (every {3}s)" -f $ids.Count, $cores, $Minutes, $IntervalSec)

$samples = [int][math]::Ceiling($Minutes * 60 / $IntervalSec)
$prev = Get-Snapshot $ids
$prevT = Get-Date
$cpuPct = @{}      # id -> list of percentages
$maxMem = 0.0
$maxMemPer = @{}   # id -> max MB
$names = @{}
$totalCpuPct = New-Object System.Collections.Generic.List[double]

for ($i = 0; $i -lt $samples; $i++) {
  Start-Sleep -Seconds $IntervalSec
  $ids = Get-AppPids   # WebView2 children can come and go
  $now = if ($ids.Count -gt 0) { Get-Snapshot $ids } else { @{} }
  if ($now.Count -eq 0) {
    # Later samples would count 0% / 0 MB and pull the average down: a dead app could pass.
    Exit-NotRunning ("WARNING: tilebar.exe is no longer running (sample {0}/{1}); no result" -f ($i + 1), $samples)
  }
  $t = Get-Date
  $dt = ($t - $prevT).TotalSeconds
  $sum = 0.0
  foreach ($id in $now.Keys) {
    $names[$id] = $now[$id].Name
    if ($prev.ContainsKey($id) -and $prev[$id].Start -eq $now[$id].Start) {
      $pct = ($now[$id].Cpu - $prev[$id].Cpu) / $dt / $cores * 100
    } else {
      # New since the last sample (or its last read failed): all of its CPU time if it started
      # within this interval, else its lifetime average.
      $life = ($t - $now[$id].Start).TotalSeconds
      $pct = $now[$id].Cpu / [math]::Max($dt, $life) / $cores * 100
    }
    if (-not $cpuPct.ContainsKey($id)) { $cpuPct[$id] = New-Object System.Collections.Generic.List[double] }
    $cpuPct[$id].Add($pct); $sum += $pct
  }
  $totalCpuPct.Add($sum)
  $mem = Get-PrivateWsMb ([uint32[]]$ids)
  $memSum = 0.0
  foreach ($id in $mem.Keys) {
    $memSum += $mem[$id]
    if (-not $maxMemPer.ContainsKey($id) -or $mem[$id] -gt $maxMemPer[$id]) { $maxMemPer[$id] = $mem[$id] }
  }
  if ($memSum -gt $maxMem) { $maxMem = $memSum }
  Write-Host ("[{0,3}/{1}] cpu {2,6:N3}%  mem {3,7:N1} MB  procs {4}" -f ($i + 1), $samples, $sum, $memSum, $now.Count)
  $prev = $now; $prevT = $t
}

$avg = ($totalCpuPct | Measure-Object -Average).Average
Write-Host ''
Write-Host 'Per-process breakdown (avg CPU % of total machine, max private WS MB):'
foreach ($id in ($cpuPct.Keys | Sort-Object)) {
  $a = ($cpuPct[$id] | Measure-Object -Average).Average
  $m = if ($maxMemPer.ContainsKey($id)) { $maxMemPer[$id] } else { 0 }
  Write-Host ("  pid {0,6}  {1,-18} cpu {2,7:N3}%  mem {3,7:N1} MB" -f $id, $names[$id], $a, $m)
}
Write-Host ''
Write-Host ("AVG CPU: {0:N3}%  (budget < 0.5)" -f $avg)
Write-Host ("MAX MEM: {0:N1} MB (budget < 200)" -f $maxMem)
if ($avg -ge 0.5 -or $maxMem -ge 200) { Write-Host 'OVER BUDGET'; exit 1 }
Write-Host 'WITHIN BUDGET'
exit 0
