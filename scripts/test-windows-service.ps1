param(
    [Parameter(Mandatory = $true)]
    [string]$Target
)

$ErrorActionPreference = "Stop"

$root = Split-Path $PSScriptRoot
$binaries = Join-Path $root "src-tauri\binaries"
$installer = Join-Path $root "src-tauri\installer\windows\install-daemon.ps1"
$programData = Join-Path ([Environment]::GetFolderPath("CommonApplicationData")) "Octelium Desktop"
$logPath = Join-Path $programData "daemon-state\liboctelium\daemon.log"
$pipe = "\\.\pipe\octelium-daemon"

if ($null -ne (Get-Service OcteliumDaemon -ErrorAction SilentlyContinue)) {
    throw "The Octelium Desktop daemon service is already installed"
}

$directory = Join-Path ([System.IO.Path]::GetTempPath()) "octelium-desktop-$([guid]::NewGuid())"
New-Item -ItemType Directory -Path $directory | Out-Null
$executable = Join-Path $directory "octelium-desktop-daemon.exe"
Copy-Item -LiteralPath (Join-Path $binaries "octelium-desktop-daemon-$Target.exe") -Destination $executable
foreach ($library in @("octelium.dll", "wintun.dll")) {
    Copy-Item -LiteralPath (Join-Path $binaries $library) -Destination $directory
}

function Invoke-Installer {
    param([string[]]$ArgumentList)

    & "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $installer @ArgumentList
    if ($LASTEXITCODE -ne 0) {
        $errorPath = Join-Path $programData "installer-error.log"
        if (Test-Path -LiteralPath $errorPath) {
            Get-Content -LiteralPath $errorPath | Write-Host
        }
        throw "install-daemon.ps1 exited with code $LASTEXITCODE"
    }
}

function Test-Pipe {
    return [System.IO.Directory]::GetFiles("\\.\pipe\") -contains $pipe
}

function Assert-Log {
    param([string]$Message)

    if (-not (Select-String -LiteralPath $logPath -Pattern $Message -SimpleMatch -Quiet)) {
        throw "The log of the daemon does not contain: $Message"
    }
}

try {
    Invoke-Installer -ArgumentList @("-Action", "Install", "-ExecutablePath", $executable)
    for ($attempt = 0; $attempt -lt 30 -and -not (Test-Pipe); $attempt++) {
        Start-Sleep -Seconds 1
    }
    if (-not (Test-Pipe)) {
        throw "The daemon does not listen at $pipe"
    }
    if ((Get-Service OcteliumDaemon).Status -ne "Running") {
        throw "The daemon service is not running"
    }
    Assert-Log -Message "Using liboctelium"

    Invoke-Installer -ArgumentList @("-Action", "Stop")
    if ((Get-Service OcteliumDaemon).Status -ne "Stopped") {
        throw "The daemon service is not stopped"
    }
    if ((Get-CimInstance Win32_Service -Filter "Name='OcteliumDaemon'").ExitCode -ne 0) {
        throw "The daemon service has failed"
    }
    if (Test-Pipe) {
        throw "The daemon still listens at $pipe"
    }
    Assert-Log -Message "Shutting down the daemon"
} finally {
    if (Test-Path -LiteralPath $logPath) {
        Get-Content -LiteralPath $logPath | Write-Host
    }
    Invoke-Installer -ArgumentList @("-Action", "Uninstall")
    Remove-Item -LiteralPath $directory -Recurse -Force
}
