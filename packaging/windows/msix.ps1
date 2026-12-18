# SPDX-License-Identifier: GPL-3.0-only

# Builds the client's MSIX package in target\msix.
#
#   .\packaging\windows\msix.ps1             unsigned, as the Microsoft Store takes it
#   .\packaging\windows\msix.ps1 -SelfSign   signed for a test, with a certificate made once in
#                                            the user's store; its public part is written beside
#                                            the package, to be trusted on the test machine
#
# -From takes the unpacked archive of a release instead of building: the package then has the
# very client of that release, and the licenses of its libraries, which a package given to others
# must have.
#
# -Name and -Publisher are the package's identity: the Store gives its own.
param(
    [string]$Name = "Ameleo.QdwClient",
    [string]$Publisher = "CN=Ameleo",
    [string]$From,
    [switch]$SelfSign
)

$ErrorActionPreference = "Stop"
if ($From) { $From = (Resolve-Path $From).Path }
$root = (Resolve-Path "$PSScriptRoot\..\..").Path
Set-Location $root

# Cargo writes its progress on stderr, which "Stop" would take for an error.
$ErrorActionPreference = "Continue"
if (-not $From) {
    cargo build --release --locked -p qdwc-session
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
}
$metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
$ErrorActionPreference = "Stop"
$version = "$($metadata.packages[0].version).0"
if ($From -and (Split-Path $From -Leaf) -notlike "qdw-client-$($metadata.packages[0].version)-*") {
    throw "$From is not the archive of version $($metadata.packages[0].version)"
}

$sdk = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\makeappx.exe" |
    Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
if (-not $sdk) { throw "makeappx.exe not found: install the Windows SDK" }

$out = Join-Path $root "target\msix"
$stage = Join-Path $out "stage"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force "$stage\assets" | Out-Null
if ($From) {
    $files = "qdwc-session.exe", "LICENSE", "THIRD-PARTY.html", "THIRD-PARTY-libwebrtc.md"
    Copy-Item ($files | ForEach-Object { Join-Path $From $_ }) $stage
} else {
    Copy-Item "target\release\qdwc-session.exe", "LICENSE" $stage
    Write-Warning "without the licenses of the libraries: for a test on this machine only (see -From)"
}
Copy-Item "packaging\windows\assets\*.png" "$stage\assets"
$manifest = [IO.File]::ReadAllText("$root\packaging\windows\AppxManifest.xml")
$manifest = $manifest.Replace("@NAME@", $Name).Replace("@VERSION@", $version)
$manifest = $manifest.Replace("@PUBLISHER@", [Security.SecurityElement]::Escape($Publisher))
[IO.File]::WriteAllText("$stage\AppxManifest.xml", $manifest)

$package = Join-Path $out "qdw-client-$version-x64.msix"
& $sdk.FullName pack /o /d $stage /p $package
if ($LASTEXITCODE) { throw "makeappx failed" }

if ($SelfSign) {
    $friendly = "qdw-client MSIX test"
    $cert = Get-ChildItem Cert:\CurrentUser\My | Where-Object {
        $_.FriendlyName -eq $friendly -and $_.Subject -eq $Publisher -and $_.NotAfter -gt (Get-Date)
    } | Select-Object -First 1
    if (-not $cert) {
        $cert = New-SelfSignedCertificate -Type Custom -Subject $Publisher -FriendlyName $friendly `
            -KeyUsage DigitalSignature -CertStoreLocation Cert:\CurrentUser\My `
            -NotAfter (Get-Date).AddYears(1) `
            -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
    }
    Export-Certificate -Cert $cert -FilePath "$out\qdw-client-test.cer" | Out-Null
    & (Join-Path $sdk.DirectoryName "signtool.exe") sign /fd SHA256 /sha1 $cert.Thumbprint $package
    if ($LASTEXITCODE) { throw "signtool failed" }
}
Write-Host $package
