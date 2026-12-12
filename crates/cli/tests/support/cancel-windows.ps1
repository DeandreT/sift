$ErrorActionPreference = 'Stop'
$target = [uint32]::Parse($env:SIFT_TEST_CANCEL_PID)
Add-Type @'
using System;
using System.Runtime.InteropServices;

public static class SiftTestConsole {
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool FreeConsole();
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool AttachConsole(uint pid);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern uint GetConsoleProcessList([Out] uint[] ids, uint count);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GenerateConsoleCtrlEvent(uint signal, uint group);
}
'@

$child = [System.Diagnostics.Process]::GetProcessById($target)
[void][SiftTestConsole]::FreeConsole()
if (-not [SiftTestConsole]::AttachConsole($target)) {
    exit 21
}
try {
    $processes = [uint32[]]::new(3)
    $count = [SiftTestConsole]::GetConsoleProcessList($processes, $processes.Length)
    if ($count -ne 2 -or ($target -notin $processes) -or ([uint32]$PID -notin $processes)) {
        exit 22
    }
    # Ignore Ctrl+C in this helper only, then send it to the private console.
    if (-not [SiftTestConsole]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)) { exit 23 }
    # Generation queues the event. Keep the sender attached until the CLI exits;
    # bound shutdown from signal generation, not from PowerShell teardown.
    if (-not [SiftTestConsole]::GenerateConsoleCtrlEvent(0, 0)) { exit 24 }
    if (-not $child.WaitForExit(6000)) { exit 25 }
} finally {
    [void][SiftTestConsole]::FreeConsole()
    $child.Dispose()
}
