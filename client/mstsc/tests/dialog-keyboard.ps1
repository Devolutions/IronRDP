param([Parameter(Mandatory)][string]$Executable)
$ErrorActionPreference = 'Stop'
Add-Type @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class DialogKeyboard {
    public delegate bool EnumProc(IntPtr h, IntPtr parameter);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc callback, IntPtr parameter);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint process);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder name, int size);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder text, int size);
    [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetDlgItem(IntPtr dialog, int id);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint message, IntPtr wparam, IntPtr lparam);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr h, uint message, IntPtr wparam, StringBuilder lparam);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr h, uint message, IntPtr wparam, string lparam);
    [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint message, IntPtr wparam, IntPtr lparam);
    [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] static extern bool GetGUIThreadInfo(uint tid, ref GUITHREADINFO info);
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    public struct GUITHREADINFO {
        public uint cbSize, flags;
        public IntPtr hwndActive, hwndFocus, hwndCapture, hwndMenuOwner, hwndMoveSize, hwndCaret;
        public RECT rcCaret;
    }
    public static IntPtr Focused(uint tid) {
        var info = new GUITHREADINFO { cbSize = (uint)Marshal.SizeOf<GUITHREADINFO>() };
        return GetGUIThreadInfo(tid, ref info) ? info.hwndFocus : IntPtr.Zero;
    }
    public static string ClassOf(IntPtr h) {
        var name = new StringBuilder(128);
        GetClassName(h, name, 128);
        return name.ToString();
    }
    public static string TextOf(IntPtr h) {
        var text = new StringBuilder(256);
        SendMessage(h, 0x000D, (IntPtr)text.Capacity, text);
        return text.ToString();
    }
    public static IntPtr Dialog(int process) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, p) => {
            GetWindowThreadProcessId(h, out uint owner);
            if (owner == process && ClassOf(h) == "#32770") found = h;
            return true;
        }, IntPtr.Zero);
        return found;
    }
    public static string DialogMessage(IntPtr dialog) {
        var parts = new System.Collections.Generic.List<string>();
        EnumChildWindows(dialog, (h, p) => {
            if (ClassOf(h) == "Static") {
                var text = TextOf(h);
                if (!string.IsNullOrWhiteSpace(text)) parts.Add(text);
            }
            return true;
        }, IntPtr.Zero);
        return string.Join(" ", parts);
    }
    public static IntPtr FindButtonByName(IntPtr dialog, string label) {
        IntPtr found = IntPtr.Zero;
        EnumChildWindows(dialog, (h, p) => {
            if (ClassOf(h) == "Button" && TextOf(h) == label) { found = h; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr parent, EnumProc callback, IntPtr parameter);
}
'@

$tabNames = @('General', 'Display', 'Local Resources', 'Experience', 'Advanced')

function Assert-Focus([string]$Expected) {
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $focused = [DialogKeyboard]::Focused($threadId)
        $actual = '<none>'
        if ($focused -ne [IntPtr]::Zero) {
            $class = [DialogKeyboard]::ClassOf($focused)
            $actual = if ($class -eq 'Edit') {
                if ([DialogKeyboard]::GetDlgCtrlID($focused) -eq 1001) { 'Computer' } else { 'User name' }
            } elseif ($class -eq 'SysTabControl32') {
                $idx = [DialogKeyboard]::SendMessage($focused, 0x130B, [IntPtr]0, [IntPtr]0).ToInt32()
                if ($idx -ge 0 -and $idx -lt $tabNames.Count) { $tabNames[$idx] } else { "<tab $idx>" }
            } else {
                [DialogKeyboard]::TextOf($focused)
            }
        }
        if ($actual -ceq $Expected) {
            Write-Output "FOCUS=$actual"
            return
        }
        Start-Sleep -Milliseconds 50
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "Expected focus '$Expected', got '$actual'"
}

function Send-Key([int]$Key) {
    foreach ($modifier in @(16, 17, 18, 91, 92)) {
        if ([DialogKeyboard]::GetAsyncKeyState($modifier) -lt 0) {
            throw 'A physical modifier key is held; keyboard checks cannot continue'
        }
    }
    [uint32]$owner = 0
    [void][DialogKeyboard]::GetWindowThreadProcessId($window, [ref]$owner)
    if ($client.HasExited -or $owner -ne $client.Id) { throw 'The owned test window no longer exists' }
    if (-not [DialogKeyboard]::PostMessage($window, 0x100, [IntPtr]$Key, [IntPtr]1) -or
        -not [DialogKeyboard]::PostMessage($window, 0x101, [IntPtr]$Key, [IntPtr]0xC0000001L)) {
        throw 'Posting a key to the owned dialog failed'
    }
    Start-Sleep -Milliseconds 150
}

function Assert-Connect {
    $computer = [DialogKeyboard]::Focused($threadId)
    if ($computer -eq [IntPtr]::Zero -or [DialogKeyboard]::ClassOf($computer) -ne 'Edit') {
        throw 'The Computer field is not focused'
    }
    # Public mode still opens Documents\Default.rdp, which may name a computer; public mode never writes it back.
    if ([DialogKeyboard]::TextOf($computer) -ne '') {
        [void][DialogKeyboard]::SendMessage($computer, 0x000C, [IntPtr]0, '')
    }
    if ([DialogKeyboard]::TextOf($computer) -ne '') {
        throw 'The test Computer field could not be cleared; refusing to connect'
    }
    if ([DialogKeyboard]::Dialog($client.Id) -ne [IntPtr]::Zero) { throw 'An unexpected dialog is already open' }
    Send-Key 13
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $dialog = [DialogKeyboard]::Dialog($client.Id)
        if ($dialog -ne [IntPtr]::Zero) { break }
        if ([DateTime]::UtcNow -gt $deadline) { throw 'Enter did not invoke Connect validation' }
        Start-Sleep -Milliseconds 50
    } while ($true)
    $ok = [DialogKeyboard]::FindButtonByName($dialog, 'OK')
    if ($ok -eq [IntPtr]::Zero) { throw 'The validation dialog has no OK button' }
    if (-not [DialogKeyboard]::PostMessage($ok, 0xF5, [IntPtr]0, [IntPtr]0)) {
        throw 'Could not click the validation OK button'
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while ([DialogKeyboard]::Dialog($client.Id) -ne [IntPtr]::Zero) {
        if ([DateTime]::UtcNow -gt $deadline) { throw 'The validation dialog did not close' }
        Start-Sleep -Milliseconds 50
    }
    Start-Sleep -Milliseconds 150
    Write-Output 'ENTER=Connect'
}

$state = Join-Path ([IO.Path]::GetTempPath()) ('ironrdp-dialog-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($state)
$start = [Diagnostics.ProcessStartInfo]::new((Resolve-Path -LiteralPath $Executable).Path)
$start.UseShellExecute = $false
$start.ArgumentList.Add('/public')
$start.Environment['APPDATA'] = $state
$start.Environment['LOCALAPPDATA'] = $state
[void]$start.Environment.Remove('RDP_USERNAME')
[void]$start.Environment.Remove('RDP_PASSWORD')
$client = [Diagnostics.Process]::Start($start)
try {
    if (-not $client.WaitForInputIdle(15000)) { throw 'The test window did not become ready' }
    Start-Sleep -Milliseconds 750
    # Dismiss only the expected startup notice caused by unsupported keys in the host's Documents\Default.rdp.
    $startupDialog = [DialogKeyboard]::Dialog($client.Id)
    if ($startupDialog -ne [IntPtr]::Zero) {
        $startupMessage = [DialogKeyboard]::DialogMessage($startupDialog)
        if ($startupMessage -notlike '*This client does not support these settings from the file:*') {
            throw "Unexpected startup dialog: $startupMessage"
        }
        $ok = [DialogKeyboard]::FindButtonByName($startupDialog, 'OK')
        if ($ok -eq [IntPtr]::Zero) { throw 'The startup notice dialog has no OK button' }
        [void][DialogKeyboard]::PostMessage($ok, 0xF5, [IntPtr]0, [IntPtr]0)
        Start-Sleep -Milliseconds 300
    }
    $client.Refresh()
    $window = $client.MainWindowHandle
    if ($window -eq [IntPtr]::Zero) { throw 'The test window did not open' }
    [uint32]$ownerPid = 0
    $threadId = [DialogKeyboard]::GetWindowThreadProcessId($window, [ref]$ownerPid)
    # oracle: reference mstsc.exe 10.0.26100.8875 compact and expanded General dialog.
    # Saving credentials is disabled here, so its native tab stop is intentionally absent.
    Assert-Focus 'Computer'
    Assert-Connect
    foreach ($expected in @('Show Options', 'Connect', 'Help', 'Computer')) {
        Send-Key 9
        Assert-Focus $expected
    }
    Send-Key 9
    Assert-Focus 'Show Options'
    Send-Key 32
    Assert-Focus 'Computer'
    Assert-Connect
    foreach ($expected in @('User name', 'Save', 'Save As...', 'Open...', 'Hide Options', 'Connect', 'Help', 'General')) {
        Send-Key 9
        Assert-Focus $expected
    }
    Send-Key 39
    Assert-Focus 'Display'
    Send-Key 37
    Assert-Focus 'General'
    Send-Key 9
    Assert-Focus 'Computer'
    foreach ($expected in @('User name', 'Save', 'Save As...', 'Open...', 'Hide Options')) {
        Send-Key 9
        Assert-Focus $expected
    }
    Send-Key 32
    Assert-Focus 'Computer'
    Write-Output 'KEYBOARD_DIALOG=passed'
} finally {
    if (-not $client.HasExited) {
        $modal = [DialogKeyboard]::Dialog($client.Id)
        if ($modal -ne [IntPtr]::Zero) { [void][DialogKeyboard]::PostMessage($modal, 0x10, [IntPtr]0, [IntPtr]0) }
        [void]$client.CloseMainWindow()
        if (-not $client.WaitForExit(5000)) { $client.Kill(); $client.WaitForExit() }
    }
    $client.Dispose()
    [IO.Directory]::Delete($state, $true)
}
