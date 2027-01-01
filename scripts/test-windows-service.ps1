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
$logLineCount = 0
if (Test-Path -LiteralPath $logPath) {
    $logLineCount = @(Get-Content -LiteralPath $logPath).Count
}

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

function Get-DaemonLog {
    return @(Get-Content -LiteralPath $logPath | Select-Object -Skip $logLineCount)
}

function Assert-Log {
    param([string]$Message)

    if (-not (Get-DaemonLog | Select-String -Pattern $Message -SimpleMatch -Quiet)) {
        throw "The log of the daemon does not contain: $Message"
    }
}

function Get-DaemonProcessId {
    return (Get-CimInstance Win32_Service -Filter "Name='OcteliumDaemon'").ProcessId
}

function Wait-Daemon {
    param([int]$PreviousProcessId = 0)

    for ($attempt = 0; $attempt -lt 60; $attempt++) {
        $processId = Get-DaemonProcessId
        if ($processId -ne 0 -and $processId -ne $PreviousProcessId -and
            (Get-Service OcteliumDaemon).Status -eq "Running") {
            if (-not (Test-Pipe)) {
                throw "The daemon service is running before it listens at $pipe"
            }
            return $processId
        }
        Start-Sleep -Seconds 1
    }
    throw "The daemon service is not running"
}

try {
    Invoke-Installer -ArgumentList @("-Action", "Install", "-ExecutablePath", $executable)
    $processId = Wait-Daemon
    Assert-Log -Message "Using liboctelium"

    $acl = Get-Acl -LiteralPath (Join-Path $programData "daemon-state")
    $identities = @($acl.Access | ForEach-Object {
        $_.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value
    } | Sort-Object)
    if (-not $acl.AreAccessRulesProtected -or ($identities -join ",") -ne "S-1-5-18,S-1-5-32-544") {
        throw "The state directory of the daemon is not private: $($acl.Sddl)"
    }

    Stop-Process -Id $processId -Force
    Wait-Daemon -PreviousProcessId $processId | Out-Null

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
        Get-DaemonLog | Write-Host
    }
    Invoke-Installer -ArgumentList @("-Action", "Uninstall")
    Remove-Item -LiteralPath $directory -Recurse -Force
}
