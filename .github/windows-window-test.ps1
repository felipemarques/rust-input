# Starts the RustInput window on a Windows runner and checks where it appears.
# Run by .github/workflows/windows-window.yml, in the interactive session of
# the runner, after building with GTK.
#
# Expected: each time the main window is shown, its rectangle
# (GetWindowRect of the top-level window) is centered on the work area (the
# monitor without the taskbar) of the monitor with the mouse cursor, or, if
# the window is larger than the work area, its top-left corner is that of the
# work area. GTK4 on Windows would otherwise leave the new window where
# Windows cascades it (CW_USEDEFAULT, near the top-left corner) and put it
# back there each time it is shown again.
#   1. first show: start the GUI, find its window, check where it is
#   2. show again: move the window away and the cursor elsewhere, close the
#      window (with the tray icon that only hides it; the process stays),
#      start rustinput.exe once more, which asks the running GUI to show its
#      window and exits, and check again
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    # how far from the exact center a corner may be, per axis: GTK may draw
    # an invisible shadow around its window, not the same on each side
    [int]$Tolerance = 20
)
$ErrorActionPreference = 'Stop'
$script:Failed = $false
function Fail([string]$Text) {
    Write-Host "::error::$Text"
    $script:Failed = $true
}
function Write-Stage([string]$Text) {
    Write-Host ''
    Write-Host "===== $Text" -ForegroundColor Cyan
}

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class WinProbe
{
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    public struct POINT { public int X, Y; }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct DEVMODE
    {
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmDeviceName;
        public short dmSpecVersion, dmDriverVersion, dmSize, dmDriverExtra;
        public int dmFields;
        public int dmPositionX, dmPositionY, dmDisplayOrientation, dmDisplayFixedOutput;
        public short dmColor, dmDuplex, dmYResolution, dmTTOption, dmCollate;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmFormName;
        public short dmLogPixels;
        public int dmBitsPerPel, dmPelsWidth, dmPelsHeight, dmDisplayFlags, dmDisplayFrequency;
        public int dmICMMethod, dmICMIntent, dmMediaType, dmDitherType, dmReserved1, dmReserved2;
        public int dmPanningWidth, dmPanningHeight;
    }
    [StructLayout(LayoutKind.Sequential)]
    public struct MONITORINFO
    {
        public int cbSize;
        public RECT rcMonitor;
        public RECT rcWork;
        public int dwFlags;
    }
    delegate bool EnumProc(IntPtr hwnd, IntPtr lparam);

    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc proc, IntPtr lparam);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int max);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] static extern bool GetCursorPos(out POINT point);
    [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] static extern IntPtr MonitorFromPoint(POINT point, uint flags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern bool GetMonitorInfoW(IntPtr monitor, ref MONITORINFO info);
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr hwnd, IntPtr after, int x, int y, int cx, int cy, uint flags);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern bool IsWindow(IntPtr hwnd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern bool EnumDisplaySettingsW(string device, int mode, ref DEVMODE dm);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int ChangeDisplaySettingsW(ref DEVMODE dm, int flags);

    // the sizes the screen can take, as "WxH"
    public static string[] Modes()
    {
        List<string> found = new List<string>();
        DEVMODE dm = new DEVMODE();
        dm.dmSize = (short)Marshal.SizeOf(typeof(DEVMODE));
        for (int i = 0; EnumDisplaySettingsW(null, i, ref dm); i++)
        {
            string mode = dm.dmPelsWidth + "x" + dm.dmPelsHeight;
            if (!found.Contains(mode)) found.Add(mode);
        }
        return found.ToArray();
    }

    // DISP_CHANGE_SUCCESSFUL (0) when the screen takes that size
    public static int SetResolution(int width, int height)
    {
        DEVMODE dm = new DEVMODE();
        dm.dmSize = (short)Marshal.SizeOf(typeof(DEVMODE));
        if (!EnumDisplaySettingsW(null, -1, ref dm)) return -100; // ENUM_CURRENT_SETTINGS
        dm.dmPelsWidth = width;
        dm.dmPelsHeight = height;
        dm.dmFields = 0x80000 | 0x100000; // DM_PELSWIDTH | DM_PELSHEIGHT
        return ChangeDisplaySettingsW(ref dm, 0);
    }

    // The windows of RustInput are in physical pixels: this process must be
    // too, or Windows would scale what it is told.
    public static void DpiAware() { SetProcessDPIAware(); }

    // the visible top-level windows of the processes `pids` titled `title`,
    // or `title` and more after a space (the main window adds its version)
    public static IntPtr[] Find(uint[] pids, string title)
    {
        List<IntPtr> found = new List<IntPtr>();
        EnumWindows(delegate (IntPtr hwnd, IntPtr lparam)
        {
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            if (Array.IndexOf(pids, pid) < 0 || !IsWindowVisible(hwnd)) return true;
            StringBuilder text = new StringBuilder(256);
            GetWindowText(hwnd, text, 256);
            string t = text.ToString();
            if (t == title || t.StartsWith(title + " ")) found.Add(hwnd);
            return true;
        }, IntPtr.Zero);
        return found.ToArray();
    }

    // every visible top-level window of the processes, to say what is there
    public static string[] ListVisible(uint[] pids)
    {
        List<string> found = new List<string>();
        EnumWindows(delegate (IntPtr hwnd, IntPtr lparam)
        {
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            if (Array.IndexOf(pids, pid) < 0 || !IsWindowVisible(hwnd)) return true;
            StringBuilder text = new StringBuilder(256);
            GetWindowText(hwnd, text, 256);
            RECT r;
            GetWindowRect(hwnd, out r);
            found.Add(string.Format("pid {0} '{1}' {2},{3} {4}x{5}", pid, text, r.Left, r.Top, r.Right - r.Left, r.Bottom - r.Top));
            return true;
        }, IntPtr.Zero);
        return found.ToArray();
    }

    public static bool IsShown(IntPtr hwnd) { return IsWindow(hwnd) && IsWindowVisible(hwnd); }

    // {left, top, width, height} of the window
    public static int[] Rect(IntPtr hwnd)
    {
        RECT r;
        GetWindowRect(hwnd, out r);
        return new int[] { r.Left, r.Top, r.Right - r.Left, r.Bottom - r.Top };
    }

    // {left, top, width, height} of the work area of the monitor with the cursor
    public static int[] WorkAreaAtCursor()
    {
        POINT p;
        GetCursorPos(out p);
        IntPtr monitor = MonitorFromPoint(p, 2); // MONITOR_DEFAULTTONEAREST
        MONITORINFO info = new MONITORINFO();
        info.cbSize = Marshal.SizeOf(typeof(MONITORINFO));
        GetMonitorInfoW(monitor, ref info);
        RECT w = info.rcWork;
        return new int[] { w.Left, w.Top, w.Right - w.Left, w.Bottom - w.Top };
    }

    public static int[] Cursor()
    {
        POINT p;
        GetCursorPos(out p);
        return new int[] { p.X, p.Y };
    }

    public static void MoveCursor(int x, int y) { SetCursorPos(x, y); }

    // move without resizing, activating or changing the order
    public static void MoveWindow(IntPtr hwnd, int x, int y)
    {
        SetWindowPos(hwnd, IntPtr.Zero, x, y, 0, 0, 0x0001 | 0x0004 | 0x0010);
    }

    public static void Close(IntPtr hwnd) { PostMessage(hwnd, 0x0010, IntPtr.Zero, IntPtr.Zero); }
}
'@
[WinProbe]::DpiAware()

$exePath = (Resolve-Path -LiteralPath $Exe).Path
$log = Join-Path $env:LOCALAPPDATA 'rustinput\logs'
$tempDir = $env:RUNNER_TEMP
if (-not $tempDir) { $tempDir = $env:TEMP }
$stderrFile = Join-Path $tempDir 'rustinput-gui-stderr.log'
$config = Join-Path $env:LOCALAPPDATA 'rustinput\config.toml'

# Every process of RustInput the test started: the GUI, and the daemon it
# starts when no Windows service does.
function Get-Ours {
    return @(Get-Process -Name rustinput -ErrorAction SilentlyContinue)
}
function Stop-Ours {
    foreach ($p in (Get-Ours)) {
        Write-Host "stopping rustinput.exe pid $($p.Id)"
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
    }
    for ($i = 0; $i -lt 50 -and (Get-Ours).Count -gt 0; $i++) { Start-Sleep -Milliseconds 200 }
}

# the main window, titled "RustInput <version>"
function Wait-Window([string]$What, [int]$Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        $pids = [uint32[]]@(Get-Ours | ForEach-Object { $_.Id })
        if ($pids.Count -gt 0) {
            $found = [WinProbe]::Find($pids, 'RustInput')
            if ($found.Count -gt 0) { return $found[0] }
        }
        Start-Sleep -Milliseconds 250
    }
    Fail "${What}: no visible window titled RustInput after $Seconds s"
    $pids = [uint32[]]@(Get-Ours | ForEach-Object { $_.Id })
    Write-Host "rustinput.exe processes: $(@(Get-Ours | ForEach-Object { $_.Id }) -join ', ')"
    if ($pids.Count -gt 0) {
        foreach ($line in [WinProbe]::ListVisible($pids)) { Write-Host "  visible: $line" }
    }
    return [IntPtr]::Zero
}

# Where the window is, against where it should be.
function Test-Centered([string]$What, [IntPtr]$Hwnd) {
    $r = [WinProbe]::Rect($Hwnd)
    $w = [WinProbe]::WorkAreaAtCursor()
    $c = [WinProbe]::Cursor()
    if ($r[2] -gt $w[2]) { $wantX = $w[0] } else { $wantX = $w[0] + [int](($w[2] - $r[2]) / 2) }
    if ($r[3] -gt $w[3]) { $wantY = $w[1] } else { $wantY = $w[1] + [int](($w[3] - $r[3]) / 2) }
    if ($r[2] -ge $w[2] -or $r[3] -ge $w[3]) {
        # then the window would be at the corner either way
        Fail "${What}: the window ($($r[2])x$($r[3])) does not fit the work area ($($w[2])x$($w[3])), so its place says nothing"
    }
    $dx = $r[0] - $wantX
    $dy = $r[1] - $wantY
    Write-Host ("{0}: window x={1},y={2} {3}x{4}, work area x={5},y={6} {7}x{8} (cursor {9},{10}), center off by dx={11},dy={12}" -f `
        $What, $r[0], $r[1], $r[2], $r[3], $w[0], $w[1], $w[2], $w[3], $c[0], $c[1], $dx, $dy)
    if ([Math]::Abs($dx) -gt $Tolerance -or [Math]::Abs($dy) -gt $Tolerance) {
        Fail "${What}: the window is not centered on the work area (off by $dx,$dy, more than $Tolerance px)"
    } else {
        Write-Host "${What}: centered, within $Tolerance px"
    }
}

try {
    Write-Stage 'prepare'
    whoami
    Write-Host "exe: $exePath"
    Stop-Ours
    # a clean configuration: nothing that could take the window's place
    # (the question about looking for new versions, what is new)
    New-Item -ItemType Directory -Force -Path (Split-Path $config) | Out-Null
    Remove-Item -LiteralPath $log -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $stderrFile -Force -ErrorAction SilentlyContinue
    Set-Content -LiteralPath $config -Encoding ASCII -Value @(
        'check_updates = false',
        'update_notified = "999.0.0"',
        'whats_new_seen = "999.0.0"'
    )
    Get-Content -LiteralPath $config | ForEach-Object { Write-Host "config: $_" }
    # what placement.rs does, in the log
    $env:RUSTINPUT_LOG_LEVEL = 'info,rustinput_gtk::placement=debug'
    Remove-Item Env:RUSTINPUT_HIDDEN -ErrorAction SilentlyContinue
    # The screen of the runner is 1024x768, smaller than the window, which
    # then sits at the corner centered or not: make it larger first.
    Write-Host "screen sizes: $([WinProbe]::Modes() -join ' ')"
    $sized = $false
    foreach ($size in @(@(1920, 1080), @(1680, 1050), @(1600, 1200), @(1600, 900), @(1440, 900))) {
        $result = [WinProbe]::SetResolution($size[0], $size[1])
        Write-Host "screen at $($size[0])x$($size[1]): $result"
        if ($result -eq 0) { $sized = $true; break }
    }
    if (-not $sized) { Fail 'the screen could not be made larger than 1024x768' }
    Start-Sleep -Milliseconds 1000
    $work = [WinProbe]::WorkAreaAtCursor()
    Write-Host "work area at the cursor: x=$($work[0]),y=$($work[1]) $($work[2])x$($work[3])"
    # not in the middle: the cursor position must not be what centers it
    [WinProbe]::MoveCursor($work[0] + 100, $work[1] + 100)

    Write-Stage 'first show'
    $gui = Start-Process -FilePath $exePath -PassThru -RedirectStandardError $stderrFile
    Write-Host "started rustinput.exe pid $($gui.Id)"
    $hwnd = Wait-Window 'first show' 90
    if ($hwnd -ne [IntPtr]::Zero) {
        # let it settle: the window may be moved after it first shows
        Start-Sleep -Milliseconds 1500
        Test-Centered 'first show' $hwnd

        Write-Stage 'show again'
        [WinProbe]::MoveWindow($hwnd, 0, 0)
        $work = [WinProbe]::WorkAreaAtCursor()
        [WinProbe]::MoveCursor($work[0] + 50, $work[1] + 60)
        Start-Sleep -Milliseconds 500
        $moved = [WinProbe]::Rect($hwnd)
        Write-Host "moved the window to x=$($moved[0]),y=$($moved[1]) and the cursor to $($work[0] + 50),$($work[1] + 60)"
        [WinProbe]::Close($hwnd)
        $hidden = $false
        for ($i = 0; $i -lt 40; $i++) {
            if (-not [WinProbe]::IsShown($hwnd)) { $hidden = $true; break }
            Start-Sleep -Milliseconds 250
        }
        if (-not $hidden) {
            Fail 'show again: the window is still visible 10 s after WM_CLOSE'
        } elseif ($gui.HasExited) {
            Fail "show again: closing the window ended the process (exit code $($gui.ExitCode)), the tray icon should only hide it"
        } else {
            Write-Host 'the window is hidden, the process runs on'
            # a second rustinput.exe asks the daemon of the running one to
            # show the window and exits: no Windows service needed, the
            # daemon is a child of the first process
            Start-Sleep -Milliseconds 1000
            $second = Start-Process -FilePath $exePath -PassThru
            if (-not $second.WaitForExit(30000)) {
                Fail 'show again: the second rustinput.exe did not exit in 30 s'
            } else {
                Write-Host "the second rustinput.exe ended with $($second.ExitCode)"
            }
            $hwnd = Wait-Window 'show again' 30
            if ($hwnd -ne [IntPtr]::Zero) {
                Start-Sleep -Milliseconds 1500
                Test-Centered 'show again' $hwnd
            }
        }
    }
}
catch {
    Fail "the test failed: $_"
    Write-Host $_.ScriptStackTrace
}
finally {
    Write-Stage 'stop'
    Stop-Ours
    Write-Stage 'logs'
    if (Test-Path -LiteralPath $stderrFile) {
        Write-Host "== $stderrFile"
        Get-Content -LiteralPath $stderrFile -Tail 150 | Out-Host
    }
    foreach ($file in @(Get-ChildItem -Path $log -Filter *.log -ErrorAction SilentlyContinue)) {
        Write-Host "== $($file.FullName)"
        Get-Content -LiteralPath $file.FullName -Tail 150 | Out-Host
    }
    if ((Get-Ours).Count -gt 0) { Fail 'a rustinput.exe is still running' }
}

if ($script:Failed) { exit 1 }
Write-Host 'the window is where it should be'
exit 0
