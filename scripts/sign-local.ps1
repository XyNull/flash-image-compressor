# Sign target\release\flash-image-compressor.exe with a local self-signed code-signing cert.
# First run creates the cert in Cert:\CurrentUser\My, signs the exe, exports the .cer to ..\certs\.
# Optional -TrustRoot imports the .cer into Cert:\CurrentUser\Root (Windows shows a Yes/No prompt once).
# ASCII only on purpose: Windows PowerShell 5.1 misreads BOM-less UTF-8 scripts.
param(
    [string]$Exe = (Join-Path $PSScriptRoot "..\target\release\flash-image-compressor.exe"),
    [string]$Subject = "CN=XyNull Flash Image Compressor",
    [string]$CerPath = (Join-Path $PSScriptRoot "..\certs\flashcomp-codesign.cer"),
    [int]$Years = 3,
    [switch]$TrustRoot,
    [switch]$Recreate
)
$ErrorActionPreference = "Stop"

if (-not (Test-Path -LiteralPath $Exe)) {
    throw "exe not found: $Exe (build first: cargo build --release -p flash-image-compressor)"
}
$Exe = (Resolve-Path -LiteralPath $Exe).Path

# 1) reuse or create cert
$cert = $null
if (-not $Recreate) {
    $cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert |
        Where-Object { $_.Subject -eq $Subject -and $_.NotAfter -gt (Get-Date).AddDays(30) } |
        Sort-Object NotAfter -Descending | Select-Object -First 1
}
if ($null -eq $cert) {
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $Subject `
        -FriendlyName "XyNull Flash Image Compressor (local code signing)" `
        -CertStoreLocation Cert:\CurrentUser\My `
        -KeyUsage DigitalSignature -KeyAlgorithm RSA -KeyLength 3072 `
        -HashAlgorithm SHA256 -NotAfter (Get-Date).AddYears($Years)
    Write-Output ("created-cert thumbprint=" + $cert.Thumbprint)
} else {
    Write-Output ("reuse-cert thumbprint=" + $cert.Thumbprint)
}
Write-Output ("cert-notafter=" + $cert.NotAfter.ToString("yyyy-MM-dd"))

# 2) export public cert
$cerDir = Split-Path -Parent $CerPath
New-Item -ItemType Directory -Force -Path $cerDir | Out-Null
Export-Certificate -Cert $cert -FilePath $CerPath -Type CERT | Out-Null
Write-Output ("exported-cert " + $CerPath)

# 3) sign exe (no timestamp server: works offline; re-sign after every rebuild)
$sig = Set-AuthenticodeSignature -FilePath $Exe -Certificate $cert -HashAlgorithm SHA256
Write-Output ("sign-status " + $sig.Status)
Write-Output ("signer-cert thumbprint=" + $sig.SignerCertificate.Thumbprint)

# 4) optionally trust the cert for the current user (interactive confirmation dialog)
if ($TrustRoot) {
    $already = Get-ChildItem Cert:\CurrentUser\Root | Where-Object { $_.Thumbprint -eq $cert.Thumbprint }
    if ($already) {
        Write-Output "trust-root already-present"
    } else {
        Write-Output "trust-root importing (confirm the Windows prompt) ..."
        Import-Certificate -FilePath $CerPath -CertStoreLocation Cert:\CurrentUser\Root | Out-Null
        Write-Output "trust-root imported"
    }
}

$check = Get-AuthenticodeSignature -FilePath $Exe
Write-Output ("verify-status " + $check.Status)
if ($check.SignerCertificate) {
    Write-Output ("verify-subject " + $check.SignerCertificate.Subject)
}
