<#
.SYNOPSIS
  Freezes or unfreezes the dock's refracting glass in a debug build (`pnpm tauri dev`), for
  screenshots (v2 spec §5.1 step 7).

.DESCRIPTION
  The dock is excluded from every capture while the glass runs. `on` stops the glass rendering and
  lets captures see the dock (WDA_NONE); take the screenshot, then run `off` to re-exclude it and
  resume. Talks to the debug build's message-only window `TILEBAR_GLASS_FREEZE`; release builds
  have none. Exits 1 if no debug Tilebar is running.
#>
param([Parameter(Mandatory = $true)][ValidateSet('on', 'off')][string]$State)

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class GlassFreeze {
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowExW(IntPtr parent, IntPtr after, string cls, string name);
  [DllImport("user32.dll")] public static extern IntPtr SendMessageW(IntPtr h, uint msg, IntPtr wp, IntPtr lp);
}
"@
$HWND_MESSAGE = [IntPtr](-3)
$WM_APP = 0x8000
$h = [GlassFreeze]::FindWindowExW($HWND_MESSAGE, [IntPtr]::Zero, 'TILEBAR_GLASS_FREEZE', $null)
if ($h -eq [IntPtr]::Zero) { Write-Error 'No debug Tilebar with a TILEBAR_GLASS_FREEZE window is running.'; exit 1 }
$msg = if ($State -eq 'on') { $WM_APP + 1 } else { $WM_APP + 2 }
[void][GlassFreeze]::SendMessageW($h, $msg, [IntPtr]::Zero, [IntPtr]::Zero)
"glass freeze $State"
