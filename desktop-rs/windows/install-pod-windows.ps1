# Per-user install. No elevation, service, or machine-wide PATH changes.
[CmdletBinding()]
param([switch]$NoLaunch)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not [Environment]::Is64BitOperatingSystem -or $env:OS -ne 'Windows_NT') {
    throw 'Pod Desktop needs 64-bit Windows.'
}
$source = Join-Path $PSScriptRoot 'pod-desktop.exe'
$install = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs\Pod Desktop'
$exe = Join-Path $install 'pod-desktop.exe'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Pod Desktop.lnk'
if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
    throw 'Extract the entire Pod Desktop ZIP before installing.'
}
if (Get-Process -Name pod-desktop -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }) {
    throw 'Close Pod Desktop before updating it.'
}
# Check the actual loader and dependencies before replacing a working build.
# Do not elevate or install a machine-wide runtime from a per-user installer.
$probe = Start-Process -FilePath $source -ArgumentList '--version' -PassThru -Wait
if ($probe.ExitCode -ne 0) {
    throw "Pod Desktop failed its startup check ($($probe.ExitCode)). Check the Microsoft Visual C++ v14 x64 runtime (https://aka.ms/vc14/vc_redist.x64.exe)."
}
[void][IO.Directory]::CreateDirectory($install)
if ($source -ne $exe) {
    $temp = Join-Path $install ("pod-{0}.tmp" -f [Guid]::NewGuid())
    try {
        Copy-Item -LiteralPath $source -Destination $temp
        if ((Get-FileHash -LiteralPath $temp).Hash -ne (Get-FileHash -LiteralPath $source).Hash) {
            throw 'The installed file did not match the downloaded executable.'
        }
        if ([IO.File]::Exists($exe)) {
            [IO.File]::Replace($temp, $exe, "$temp.old")
            [IO.File]::Delete("$temp.old")
        } else {
            [IO.File]::Move($temp, $exe)
        }
    } finally {
        if ([IO.File]::Exists($temp)) { [IO.File]::Delete($temp) }
    }
}
$entry = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
$entry.TargetPath = $exe
$entry.WorkingDirectory = $install
$entry.Description = 'Pod Desktop'
$entry.IconLocation = "$exe,0"
$entry.Save()

function Set-PodUserValue([string]$Key, [string]$Name, [string]$Value) {
    $item = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Software\Classes\$Key")
    try { $item.SetValue($Name, $Value, [Microsoft.Win32.RegistryValueKind]::String) }
    finally { $item.Dispose() }
}
Set-PodUserValue 'AppUserModelId\MaxTeaBag.Pod.Desktop' 'DisplayName' 'Pod Desktop'
Set-PodUserValue 'pod' '' 'URL:Pod Desktop'
Set-PodUserValue 'pod' 'URL Protocol' ''
Set-PodUserValue 'pod\DefaultIcon' '' ('"{0}",0' -f $exe)
Set-PodUserValue 'pod\shell' '' 'open'
Set-PodUserValue 'pod\shell\open\command' '' ('"{0}" --pod-url "%1"' -f $exe)
Write-Output "Installed Pod Desktop at $exe"
if (-not $NoLaunch) { Start-Process -FilePath $exe -WorkingDirectory $install }
