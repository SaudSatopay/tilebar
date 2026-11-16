<#
.SYNOPSIS
  Idle budget check for Tilebar (spec 7): CPU < 0.5% averaged, memory < 200 MB (app + WebView2).

.DESCRIPTION
  Finds every tilebar.exe (the app and its watchdog) plus all descendant msedgewebview2.exe
  processes (Win32_Process ParentProcessId tree), samples every 5 s for -Minutes, and prints
  avg CPU % (normalized by logical cores), max total private working set (MB) and a
  per-process breakdown. Exits 1 if CPU >= 0.5 or memory >= 200, 2 if the app is not running.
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
  $snap = @{}
  foreach ($id in $ids) {
    $p = Get-Process -Id $id -ErrorAction SilentlyContinue
    if ($p) {
      # PrivateMemorySize64 is private bytes; the working-set private part comes from the perf counter below.
      $snap[$id] = [pscustomobject]@{ Name = $p.ProcessName; Cpu = $p.TotalProcessorTime.TotalSeconds; Start = $p.StartTime }
    }
  }
  return $snap
}

function Get-PrivateWsMb([uint32[]]$ids) {
  # Win32_PerfRawData's WorkingSetPrivate is the private working set (what Task Manager shows as Memory).
  $res = @{}
  foreach ($row in Get-CimInstance Win32_PerfFormattedData_PerfProc_Process | Where-Object { $ids -contains [uint32]$_.IDProcess }) {
    $res[[uint32]$row.IDProcess] = [double]$row.WorkingSetPrivate / 1MB
  }
  return $res
}

$ids = Get-AppPids
if ($ids.Count -eq 0) { Write-Error 'tilebar.exe is not running'; exit 2 }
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
  $now = Get-Snapshot $ids
  $t = Get-Date
  $dt = ($t - $prevT).TotalSeconds
  $sum = 0.0
  foreach ($id in $now.Keys) {
    $names[$id] = $now[$id].Name
    if ($prev.ContainsKey($id) -and $prev[$id].Start -eq $now[$id].Start) {
      $pct = ($now[$id].Cpu - $prev[$id].Cpu) / $dt / $cores * 100
    } else { $pct = 0.0 }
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
