param(
    [Parameter(Mandatory = $true)]
    [string]$FilePath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$resolved = (Resolve-Path -LiteralPath $FilePath).Path
$signature = Get-AuthenticodeSignature -LiteralPath $resolved
if ($signature.Status -eq "Valid") {
    Write-Host "$resolved is already signed"
    exit 0
}
if ($signature.Status -ne "NotSigned") {
    throw "$resolved has an invalid Authenticode signature: $($signature.Status)"
}

Import-Module -Name ArtifactSigning -RequiredVersion 0.1.24

$parameters = @{
    Endpoint = $env:AZURE_SIGNING_ENDPOINT
    CodeSigningAccountName = $env:AZURE_SIGNING_ACCOUNT
    CertificateProfileName = $env:AZURE_SIGNING_PROFILE
    Files = $resolved
    FileDigest = "SHA256"
    TimestampRfc3161 = "http://timestamp.acs.microsoft.com"
    TimestampDigest = "SHA256"
    Description = "Octelium Desktop"
    DescriptionUrl = "https://octelium.com"
    ExcludeEnvironmentCredential = $true
    ExcludeWorkloadIdentityCredential = $true
    ExcludeManagedIdentityCredential = $true
    ExcludeSharedTokenCacheCredential = $true
    ExcludeVisualStudioCredential = $true
    ExcludeVisualStudioCodeCredential = $true
    ExcludeAzurePowerShellCredential = $true
    ExcludeAzureDeveloperCliCredential = $true
    ExcludeInteractiveBrowserCredential = $true
}
Invoke-ArtifactSigning @parameters

$signature = Get-AuthenticodeSignature -LiteralPath $resolved
if ($signature.Status -ne "Valid" -or $null -eq $signature.TimeStamperCertificate) {
    throw "$resolved did not receive a valid timestamped signature: $($signature.Status)"
}
exit 0
