param(
    [Parameter(Mandatory = $true)]
    [ValidateSet("Install", "Stop", "Uninstall")]
    [string]$Action,

    [string]$ExecutablePath
)

$ErrorActionPreference = "Stop"
$InstallerLogDir = Join-Path ([Environment]::GetFolderPath("CommonApplicationData")) "Octelium Desktop"
$InstallerLogPath = Join-Path $InstallerLogDir "installer-error.log"
New-Item -ItemType Directory -Path $InstallerLogDir -Force | Out-Null
trap {
    $_ | Format-List * -Force | Out-File -LiteralPath $InstallerLogPath -Force
    exit 1
}

$ServiceName = "OcteliumDaemon"

function Initialize-Directory {
    param([string]$Path)

    New-Item -ItemType Directory -Path $Path -Force | Out-Null
    $directory = Get-Item -LiteralPath $Path -Force
    if (($directory.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "$Path is not a directory"
    }

    $administrators = New-Object System.Security.Principal.SecurityIdentifier("S-1-5-32-544")
    $currentUser = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
    $acl = $directory.GetAccessControl([System.Security.AccessControl.AccessControlSections]::Owner)
    $owner = $acl.GetOwner([System.Security.Principal.SecurityIdentifier])
    if (@("S-1-5-18", $administrators.Value, $currentUser.Value) -notcontains $owner.Value) {
        throw "$Path is owned by the untrusted user $($owner.Value). Delete it and install Octelium Desktop again"
    }
    if (@("S-1-5-18", $administrators.Value) -notcontains $owner.Value) {
        $acl.SetOwner($administrators)
        $directory.SetAccessControl($acl)
    }

    return $directory
}

function Protect-Directory {
    param([System.IO.DirectoryInfo]$Directory)

    $acl = New-Object System.Security.AccessControl.DirectorySecurity
    $acl.SetSecurityDescriptorSddlForm(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
        [System.Security.AccessControl.AccessControlSections]::Access
    )
    $Directory.SetAccessControl($acl)
}

function Wait-ServiceDeletion {
    for ($attempt = 0; $attempt -lt 60; $attempt++) {
        & sc.exe query $ServiceName 2>&1 | Out-Null
        if ($LASTEXITCODE -eq 1060) {
            return
        }
        Start-Sleep -Milliseconds 500
    }
    throw "Timed out deleting the Octelium Desktop daemon service"
}

$Service = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue

if ($null -ne $Service -and $Service.Status -ne "Stopped") {
    Stop-Service -Name $ServiceName -Force
    $Service.WaitForStatus("Stopped", [TimeSpan]::FromSeconds(60))
}

if ($Action -eq "Stop") {
    exit 0
}

if ($Action -eq "Uninstall") {
    if ($null -eq $Service) {
        exit 0
    }

    $Service.Dispose()
    $Service = $null
    & sc.exe delete $ServiceName | Out-Null
    if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne 1072) {
        throw "Could not delete the Octelium Desktop daemon service"
    }
    Wait-ServiceDeletion
    exit 0
}

$ExecutablePath = [System.IO.Path]::GetFullPath($ExecutablePath)
if (-not (Test-Path -LiteralPath $ExecutablePath -PathType Leaf)) {
    throw "The Octelium Desktop daemon executable does not exist"
}

$StatePath = Join-Path $InstallerLogDir "daemon-state"
Initialize-Directory -Path $InstallerLogDir | Out-Null
Protect-Directory -Directory (Initialize-Directory -Path $StatePath)
$BinaryPath = '"' + $ExecutablePath + '" --homedir "' + $StatePath + '" daemon'
if ($null -ne $Service) {
    $Service.Dispose()
    $Service = $null
    & sc.exe delete $ServiceName | Out-Null
    if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne 1072) {
        throw "Could not replace the Octelium Desktop daemon service (sc.exe exit code $LASTEXITCODE)"
    }
}
Wait-ServiceDeletion
New-Service -Name $ServiceName -BinaryPathName $BinaryPath -DisplayName "Octelium Desktop Daemon" -Description "Runs the privileged daemon used by Octelium Desktop" -StartupType Automatic | Out-Null

& sc.exe description $ServiceName "Runs the privileged daemon used by Octelium Desktop" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Could not set the Octelium Desktop daemon service description"
}
& sc.exe sidtype $ServiceName unrestricted | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Could not configure the Octelium Desktop daemon service SID"
}
& sc.exe failure $ServiceName "reset=" "86400" "actions=" "restart/5000/restart/15000/restart/60000" | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Could not configure the Octelium Desktop daemon recovery policy"
}
& sc.exe failureflag $ServiceName 1 | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "Could not configure the Octelium Desktop daemon recovery policy"
}

Start-Service -Name $ServiceName
