# Installs Nightherd from an unpacked release archive: the desktop app and
# the bots' daemon (nightherd-botd.exe) together, for the current Windows
# user. Run it from the folder it came in:
#
#   tar -xzf nightherd-<version>-windows-x86_64.tar.gz
#   powershell -ExecutionPolicy Bypass -File nightherd\install.ps1
#
# Both programs go to %LOCALAPPDATA%\Programs\Nightherd, which is added to
# the user's PATH, with a Start menu entry for the app. The app finds the
# daemon beside itself. Running it again replaces an older install; quit
# Nightherd first, then start it again and run
# `nightherd-botd core ensure --restart`.
#
# Not yet verified on a real Windows machine.
$ErrorActionPreference = "Stop"
if ($env:OS -ne "Windows_NT") { throw "This installer requires Windows." }

$here = $PSScriptRoot
$programs = @("nightherd.exe", "nightherd-botd.exe")
foreach ($program in $programs) {
    if (-not (Test-Path -LiteralPath (Join-Path $here $program))) {
        throw "$program is missing beside install.ps1; is this the Windows archive?"
    }
}

$destination = Join-Path $env:LOCALAPPDATA "Programs\Nightherd"
$stage = "$destination.install-$([guid]::NewGuid().ToString('N'))"
$backup = "$destination.old-$([guid]::NewGuid().ToString('N'))"
$installed = $false
try {
    New-Item -ItemType Directory -Path $stage -Force | Out-Null
    foreach ($file in $programs + @("nightherd.svg", "LICENSE", "THIRD-PARTY-NOTICES")) {
        Copy-Item -LiteralPath (Join-Path $here $file) -Destination $stage
    }
    # Renaming the folder leaves an already running app alive.
    if (Test-Path -LiteralPath $destination) {
        Rename-Item -LiteralPath $destination -NewName (Split-Path $backup -Leaf)
    }
    try {
        Rename-Item -LiteralPath $stage -NewName (Split-Path $destination -Leaf)
    } catch {
        $installError = $_
        if (Test-Path -LiteralPath $backup) {
            Rename-Item -LiteralPath $backup -NewName (Split-Path $destination -Leaf)
        }
        throw $installError
    }
    $installed = $true
} finally {
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
    if ($installed -and (Test-Path -LiteralPath $backup)) {
        try { Remove-Item -LiteralPath $backup -Recurse -Force }
        catch { Write-Warning "The previous build remains at $backup. Remove it after quitting Nightherd." }
    }
}

# The user's own PATH, so that shells and bots find nightherd-botd.
$path = [Environment]::GetEnvironmentVariable("Path", "User")
$parts = @($path -split ";" | Where-Object { $_ })
if ($parts -notcontains $destination) {
    [Environment]::SetEnvironmentVariable("Path", (($parts + $destination) -join ";"), "User")
}

$menu = Join-Path ([Environment]::GetFolderPath("Programs")) "Nightherd.lnk"
$shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut($menu)
$shortcut.TargetPath = Join-Path $destination "nightherd.exe"
$shortcut.WorkingDirectory = $env:USERPROFILE
$shortcut.Description = "Nightherd"
$shortcut.Save()

Write-Host "Installed Nightherd to $destination (app and daemon)."
Write-Host "Open a new terminal for the PATH, and check the setup with: nightherd-botd doctor"
