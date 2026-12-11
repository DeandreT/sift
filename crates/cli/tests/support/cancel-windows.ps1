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

[void][SiftTestConsole]::FreeConsole()
if (-not [SiftTestConsole]::AttachConsole($target)) {
    throw 'Could not attach to the CLI fixture console.'
}
try {
    $processes = [uint32[]]::new(3)
    $count = [SiftTestConsole]::GetConsoleProcessList($processes, $processes.Length)
    if ($count -ne 2 -or ($target -notin $processes) -or ([uint32]$PID -notin $processes)) {
        throw 'The CLI fixture console is not isolated.'
    }
    # Ignore Ctrl+C in this helper only, then send it to the private console.
    if (-not [SiftTestConsole]::SetConsoleCtrlHandler([IntPtr]::Zero, $true) -or
        -not [SiftTestConsole]::GenerateConsoleCtrlEvent(0, 0)) {
        throw 'Could not send Ctrl+C to the CLI fixture.'
    }
} finally {
    [void][SiftTestConsole]::FreeConsole()
}
