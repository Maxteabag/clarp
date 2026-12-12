# For a fresh Windows Actions runner only. Exercise the extracted package.
param([Parameter(Mandatory)][string]$Archive)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'Run this on a disposable Windows Actions runner.'
}
$folder = Join-Path $env:RUNNER_TEMP 'Pod Desktop extracted'
Expand-Archive -LiteralPath $Archive -DestinationPath $folder
$installer = Join-Path $folder 'install-pod-windows.ps1'
& $installer -NoLaunch
& $installer -NoLaunch
$exe = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs\Pod Desktop\pod-desktop.exe'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Pod Desktop.lnk'
if ((New-Object -ComObject WScript.Shell).CreateShortcut($shortcut).TargetPath -ne $exe) {
    throw 'Wrong Start menu target'
}
$key = Get-Item 'HKCU:\Software\Classes\pod'
if ($key.GetValueNames() -notcontains 'URL Protocol' -or
    $key.OpenSubKey('shell\open\command').GetValue('') -ne ('"{0}" --pod-url "%1"' -f $exe)) {
    throw 'Wrong protocol registration'
}
$env:CLARP_SETTINGS = 'off'
$env:CLARP_KEYRING = 'off'
$env:SLINT_BACKEND = 'winit-software'
$bad = Start-Process -FilePath $exe -ArgumentList '--pod-url pod://sso --version' -Wait -PassThru
if ($bad.ExitCode -ne 2) { throw "Unexpected protocol exit $($bad.ExitCode)" }
$process = Start-Process -FilePath $exe -ArgumentList '--pod-url pod://org-join?code=fixture' -PassThru
try {
    $deadline = (Get-Date).AddSeconds(60)
    do {
        Start-Sleep -Milliseconds 250
        $process.Refresh()
        if ($process.HasExited) { throw "Startup failed with $($process.ExitCode)" }
    } until ($process.MainWindowHandle -ne 0 -or (Get-Date) -gt $deadline)
    if ($process.MainWindowHandle -eq 0) { throw 'No Pod window appeared' }
    $second = Start-Process -FilePath $exe -ArgumentList '--pod-url pod://org-join?code=a%2Bb&org_id=fixture' -PassThru
    try {
        if (-not $second.WaitForExit(15000) -or $second.ExitCode -ne 0 -or $process.HasExited) {
            throw 'Invite forwarding failed'
        }
    } finally {
        if (-not $second.HasExited) { $second.Kill() }
    }
} finally {
    if (-not $process.HasExited) { $process.Kill() }
}
