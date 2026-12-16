param([Parameter(Mandatory)][string]$Executable)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class DialogKeyboard {
    public delegate bool EnumProc(IntPtr h, IntPtr parameter);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc callback, IntPtr parameter);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint process);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder name, int size);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint message, IntPtr wparam, IntPtr lparam);
    [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int key);
    public static IntPtr Dialog(int process) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, p) => {
            GetWindowThreadProcessId(h, out uint owner);
            var name = new StringBuilder(128);
            GetClassName(h, name, 128);
            if (owner == process && name.ToString() == "#32770") found = h;
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
'@

function Assert-Focus([string]$Expected) {
    $root = [Windows.Automation.AutomationElement]::FromHandle($window)
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $focused = $root.FindFirst(
            [Windows.Automation.TreeScope]::Descendants,
            [Windows.Automation.PropertyCondition]::new(
                [Windows.Automation.AutomationElement]::HasKeyboardFocusProperty, $true
            )
        )
        $actual = '<none>'
        if ($focused) {
            $current = $focused.Current
            $actual = if ($current.ControlType -eq [Windows.Automation.ControlType]::Edit) {
                if ($current.AutomationId -eq 'PART_EditableTextBox') { 'Computer' } else { 'User name' }
            } else { $current.Name }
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
    $root = [Windows.Automation.AutomationElement]::FromHandle($window)
    $computer = $root.FindFirst(
        [Windows.Automation.TreeScope]::Descendants,
        [Windows.Automation.PropertyCondition]::new(
            [Windows.Automation.AutomationElement]::AutomationIdProperty, 'PART_EditableTextBox'
        )
    )
    if (-not $computer) { throw 'The Computer field was not found' }
    $value = $computer.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
    # Public mode still opens Documents\Default.rdp, which may name a computer; public mode never writes it back.
    if ($value.Current.Value -ne '') { $value.SetValue('') }
    if ($value.Current.Value -ne '') {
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
    $root = [Windows.Automation.AutomationElement]::FromHandle($dialog)
    $ok = $root.FindFirst(
        [Windows.Automation.TreeScope]::Descendants,
        [Windows.Automation.PropertyCondition]::new(
            [Windows.Automation.AutomationElement]::NameProperty, 'OK'
        )
    )
    if (-not $ok) { throw 'The validation dialog has no OK button' }
    if (-not [DialogKeyboard]::PostMessage(
        [IntPtr]$ok.Current.NativeWindowHandle, 0xF5, [IntPtr]0, [IntPtr]0
    )) { throw 'Could not click the validation OK button' }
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
    $client.Refresh()
    $window = $client.MainWindowHandle
    if ($window -eq [IntPtr]::Zero) { throw 'The test window did not open' }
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
