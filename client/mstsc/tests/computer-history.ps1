param([Parameter(Mandatory)][string]$Executable)
$ErrorActionPreference = 'Stop'
if (-not $env:FIXTURE_DESKTOP -or -not $env:FIXTURE_DESKTOP.StartsWith('rdp-fixture-')) {
    throw 'Run this test on a private desktop under the HKCU and Default.rdp backup/restore guard'
}
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class HistoryWindows {
    public delegate bool Callback(IntPtr window, IntPtr state);
    [DllImport("user32.dll")] static extern bool EnumWindows(Callback callback, IntPtr state);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr window, uint message, IntPtr wparam, IntPtr lparam);
    public static List<IntPtr> Owned(int process) {
        var result = new List<IntPtr>();
        EnumWindows((window, state) => {
            GetWindowThreadProcessId(window, out uint owner);
            if (owner == process) result.Add(window);
            return true;
        }, IntPtr.Zero);
        return result;
    }
}
'@
$state = Join-Path ([IO.Path]::GetTempPath()) ('ironrdp-history-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($state)
$client = $null
try {
    $hosts = @('ironrdp-history-first.invalid:3391', 'ironrdp-history-second.invalid')
    $key = 'HKCU:\Software\Microsoft\Terminal Server Client\Default'
    [void](New-Item $key -Force)
    for ($index = 0; $index -lt $hosts.Count; $index++) {
        Set-ItemProperty $key "MRU$index" $hosts[$index]
    }
    $start = [Diagnostics.ProcessStartInfo]::new((Resolve-Path -LiteralPath $Executable).Path)
    $start.UseShellExecute = $false
    $start.ArgumentList.Add('/public')
    $start.Environment['APPDATA'] = $state
    $start.Environment['LOCALAPPDATA'] = $state
    [void]$start.Environment.Remove('RDP_USERNAME')
    [void]$start.Environment.Remove('RDP_PASSWORD')
    $client = [Diagnostics.Process]::Start($start)
    if (-not $client.WaitForInputIdle(15000)) { throw 'The connection dialog did not become ready' }
    $all = [Windows.Automation.Condition]::TrueCondition
    $descendants = [Windows.Automation.TreeScope]::Descendants
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    $root = $null
    do {
        foreach ($handle in [HistoryWindows]::Owned($client.Id)) {
            $candidate = [Windows.Automation.AutomationElement]::FromHandle($handle)
            $combos = @($candidate.FindAll($descendants, $all) | Where-Object {
                $_.Current.ControlType -eq [Windows.Automation.ControlType]::ComboBox
            })
            if ($combos.Count) {
                $root = $candidate
                $window = $handle
                break
            }
        }
        if ($root) { break }
        Start-Sleep -Milliseconds 250
    } while ([DateTime]::UtcNow -lt $deadline)
    if (-not $root) {
        foreach ($handle in [HistoryWindows]::Owned($client.Id)) {
            $candidate = [Windows.Automation.AutomationElement]::FromHandle($handle)
            Write-Output "WINDOW=$($candidate.Current.Name)"
            $candidate.FindAll($descendants, $all) | ForEach-Object {
                Write-Output "$($_.Current.ControlType.ProgrammaticName)|$($_.Current.ClassName)|$($_.Current.AutomationId)|$($_.Current.Name)"
            }
        }
        throw 'The connection dialog with a Computer box did not appear'
    }
    foreach ($mode in @('collapsed', 'expanded')) {
        $combo = @($root.FindAll($descendants, $all) | Where-Object {
            $_.Current.ControlType -eq [Windows.Automation.ControlType]::ComboBox
        })[0]
        if (-not $combo) {
            $names = @($root.FindAll($descendants, $all) | ForEach-Object { $_.Current.Name }) -join '; '
            throw "The Computer box was not found: $names"
        }
        foreach ($hostName in $hosts) {
            $combo.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
            Start-Sleep -Milliseconds 400
            $items = @(foreach ($handle in [HistoryWindows]::Owned($client.Id)) {
                [Windows.Automation.AutomationElement]::FromHandle($handle).FindAll($descendants, $all) |
                    Where-Object {
                        $_.Current.ControlType -eq [Windows.Automation.ControlType]::ListItem -and
                        $_.Current.Name -ceq $hostName -and -not $_.Current.IsOffscreen
                    } | ForEach-Object { Add-Member -InputObject $_ -NotePropertyName Window -NotePropertyValue $handle -PassThru }
            }) | Sort-Object { [string]::Join('.', $_.GetRuntimeId()) } -Unique
            if ($items.Count -ne 1) {
                $where = ($items | ForEach-Object { "$($_.Window)|$($_.Current.BoundingRectangle)|$([string]::Join('.', $_.GetRuntimeId()))" }) -join '; '
                throw "Expected one visible MRU item for $mode, got $($items.Count): $where"
            }
            $items[0].GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Select()
            $combo.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Collapse()
            Start-Sleep -Milliseconds 400
            $edit = @($combo.FindAll($descendants, $all) | Where-Object {
                $_.Current.ControlType -eq [Windows.Automation.ControlType]::Edit
            })[0]
            $actual = $edit.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value
            # oracle: reported defect; choosing an MRU item must copy its exact host name, not a control's type name.
            if ($actual -cne $hostName) { throw "MRU selection in $mode showed '$actual' instead of '$hostName'" }
            Write-Output "MRU_SELECTION=$mode|$actual"
        }
        # oracle: an editable ComboBox selects the item whose text equals the typed text, ignoring case.
        foreach ($hostName in $hosts) {
            $edit = @($combo.FindAll($descendants, $all) | Where-Object {
                $_.Current.ControlType -eq [Windows.Automation.ControlType]::Edit
            })[0]
            $edit.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).SetValue($hostName.ToUpperInvariant())
            Start-Sleep -Milliseconds 400
            $combo.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
            Start-Sleep -Milliseconds 400
            # One popup can be reached through more than one owned window, so items are counted once each.
            $selected = @(@(foreach ($handle in [HistoryWindows]::Owned($client.Id)) {
                [Windows.Automation.AutomationElement]::FromHandle($handle).FindAll($descendants, $all) |
                    Where-Object {
                        $_.Current.ControlType -eq [Windows.Automation.ControlType]::ListItem -and
                        $_.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Current.IsSelected
                    }
            }) | Sort-Object { [string]::Join('.', $_.GetRuntimeId()) } -Unique | ForEach-Object { $_.Current.Name })
            $combo.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Collapse()
            Start-Sleep -Milliseconds 300
            if ($selected.Count -ne 1 -or $selected[0] -cne $hostName) {
                throw "Typing '$($hostName.ToUpperInvariant())' in $mode selected '$($selected -join ', ')' instead of '$hostName'"
            }
            Write-Output "MRU_TYPED=$mode|$($selected[0])"
        }
        if ($mode -eq 'collapsed') {
            $options = @($root.FindAll($descendants, $all) | Where-Object {
                $_.Current.ControlType -eq [Windows.Automation.ControlType]::Button -and
                $_.Current.Name -eq 'Show Options'
            })[0]
            $options.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
            Start-Sleep -Milliseconds 500
        }
    }
    Write-Output 'COMPUTER_HISTORY=passed'
} finally {
    if ($client -and -not $client.HasExited) {
        if ($window) { [void][HistoryWindows]::PostMessage($window, 0x10, [IntPtr]0, [IntPtr]0) }
        if (-not $client.WaitForExit(10000)) {
            Stop-Process -Id $client.Id -Force
            [void]$client.WaitForExit(10000)
        }
    }
    try { Remove-Item -LiteralPath $state -Recurse -Force }
    catch { Write-Warning "Could not remove test state at ${state}: $_" }
}
