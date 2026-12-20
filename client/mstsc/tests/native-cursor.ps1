#Requires -Version 7
param([Parameter(Mandatory)][string]$TestExecutable)
$ErrorActionPreference = 'Stop'
$executable = (Resolve-Path -LiteralPath $TestExecutable).Path
$log = [IO.Path]::GetTempFileName()
Add-Type @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
public static class NativeCursorFixture {
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    struct Startup {
        public int size;
        public string reserved, desktop, title;
        public int x, y, width, height, charsX, charsY, fill, flags;
        public short show, reservedSize;
        public IntPtr reservedPointer, stdin, stdout, stderr;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct ProcessInfo { public IntPtr process, thread; public uint pid, tid; }
    [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr mode, uint flags, uint access, IntPtr security);
    [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    static extern bool CreateProcess(string app, StringBuilder command, IntPtr p, IntPtr t,
        bool inherit, uint flags, IntPtr env, string cwd, ref Startup startup, out ProcessInfo result);
    [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr handle, uint timeout);
    [DllImport("kernel32.dll")] static extern bool GetExitCodeProcess(IntPtr handle, out uint code);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    public static uint Run(string command) {
        var name = "ironrdp-cursor-" + Guid.NewGuid().ToString("N");
        var desktop = CreateDesktop(name, IntPtr.Zero, IntPtr.Zero, 0, 0x1ff, IntPtr.Zero);
        if (desktop == IntPtr.Zero) throw new Win32Exception();
        var startup = new Startup { size = Marshal.SizeOf<Startup>(), desktop = "winsta0\\" + name };
        ProcessInfo child = default;
        try {
            if (!CreateProcess(null, new StringBuilder(command), IntPtr.Zero, IntPtr.Zero,
                false, 0x08000000, IntPtr.Zero, null, ref startup, out child)) throw new Win32Exception();
            if (WaitForSingleObject(child.process, 60000) != 0) {
                using var process = Process.GetProcessById((int)child.pid);
                process.Kill(true);
                process.WaitForExit();
                throw new TimeoutException("The owned cursor fixture did not finish");
            }
            if (!GetExitCodeProcess(child.process, out uint code)) throw new Win32Exception();
            return code;
        } finally {
            if (child.thread != IntPtr.Zero) CloseHandle(child.thread);
            if (child.process != IntPtr.Zero) CloseHandle(child.process);
            CloseDesktop(desktop);
        }
    }
}
'@
$quotedExe = $executable.Replace("'", "''")
$quotedLog = $log.Replace("'", "''")
$body = "Remove-Item Env:\RDP_USERNAME,Env:\RDP_PASSWORD -ErrorAction SilentlyContinue; & '$quotedExe' --ignored native_pointer_ --test-threads=1 *> '$quotedLog'; exit `$LASTEXITCODE"
$command = '"' + (Get-Command pwsh).Source + '" -NoProfile -NonInteractive -Command "' + $body + '"'
try {
    $code = [NativeCursorFixture]::Run($command)
    [IO.File]::ReadAllLines($log)
    if ($code -ne 0) { throw "Native cursor fixture failed with exit code $code" }
} finally {
    [IO.File]::Delete($log)
}
