# Builds SearchForm into artifacts\: SearchForm.exe (portable), SearchForm-Setup.exe and the installer's signed
# update manifest. Run from PowerShell 7. (WaveForm's build.ps1, cut down to one exe.)
#
#   .\build.ps1                       next build number (x.y.z.W+1)
#   .\build.ps1 -Version 0.2.0.0      that version
#   .\build.ps1 -NoIncrement          VERSION as it is
#   .\build.ps1 -ExeOnly              SearchForm.exe only (no installer)
#   .\build.ps1 -SignOnly             sign artifacts\SearchForm-Setup.exe's update manifest, nothing else (the release
#                                     workflow's own step: the key never meets the build)
param(
    [string]$Version,
    [switch]$NoIncrement,
    [switch]$ExeOnly,
    [switch]$SignOnly
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$root = $PSScriptRoot
$versionPath = Join-Path $root "VERSION"
$artifacts = Join-Path $root "artifacts"

function Run {
    & $args[0] @($args | Select-Object -Skip 1)
    if ($LASTEXITCODE -ne 0) { throw "$($args -join ' ') failed" }
}

function Write-Sha256([string]$Path) {
    "$((Get-FileHash $Path -Algorithm SHA256).Hash.ToLowerInvariant())  $(Split-Path $Path -Leaf)" | Set-Content "$Path.sha256"
}

function Write-SignedUpdateManifest([string]$Version, [string]$SetupPath, [string]$ManifestPath, [string]$SignaturePath) {
    $setup = Get-Item $SetupPath
    # Releases are tagged v<version>; the app accepts no other tag or asset name.
    $manifest = [ordered]@{
        schemaVersion = 1
        version = $Version
        tag = "v$Version"
        assetName = "SearchForm-Setup.exe"
        downloadUrl = "https://github.com/rockenrooster/SearchForm/releases/download/v$Version/SearchForm-Setup.exe"
        sha256 = (Get-FileHash $SetupPath -Algorithm SHA256).Hash.ToLowerInvariant()
        sizeBytes = $setup.Length
        createdUtc = (Get-Date).ToUniversalTime().ToString("o")
    } | ConvertTo-Json -Compress
    [IO.File]::WriteAllText($ManifestPath, $manifest, [Text.UTF8Encoding]::new($false))

    $key = $env:SEARCHFORM_UPDATE_SIGNING_PRIVATE_KEY_PEM
    $keyFile = Join-Path $root "keys\update-signing-private.pem"
    if ([string]::IsNullOrWhiteSpace($key) -and (Test-Path $keyFile)) {
        $key = Get-Content $keyFile -Raw
    }
    if ([string]::IsNullOrWhiteSpace($key)) {
        Remove-Item $ManifestPath, $SignaturePath -Force -ErrorAction SilentlyContinue
        if ($SignOnly) { throw "SEARCHFORM_UPDATE_SIGNING_PRIVATE_KEY_PEM (or keys\update-signing-private.pem) is required to sign." }
        if ($env:GITHUB_ACTIONS -ne "true") { Write-Warning "No signing key (keys\update-signing-private.pem); skipped the signed update manifest." }
        return
    }
    $rsa = [Security.Cryptography.RSA]::Create()
    try {
        $rsa.ImportFromPem($key)
        $signature = $rsa.SignData([IO.File]::ReadAllBytes($ManifestPath), [Security.Cryptography.HashAlgorithmName]::SHA256, [Security.Cryptography.RSASignaturePadding]::Pkcs1)
        [IO.File]::WriteAllBytes($SignaturePath, $signature)
    }
    finally {
        $rsa.Dispose()
    }

    # The key the installed copies trust is the one compiled into the app: a manifest it would refuse is not published.
    $source = Get-Content (Join-Path $root "src\update\mod.rs") -Raw
    $match = [regex]::Match($source, 'PUBLIC_KEY_PEM: &str = "(-----BEGIN PUBLIC KEY-----[^"]+-----END PUBLIC KEY-----)"')
    if (!$match.Success) { throw "PUBLIC_KEY_PEM not found in src\update\mod.rs." }
    $public = [Security.Cryptography.RSA]::Create()
    try {
        $public.ImportFromPem($match.Groups[1].Value)
        $ok = $public.VerifyData([IO.File]::ReadAllBytes($ManifestPath), [IO.File]::ReadAllBytes($SignaturePath),
            [Security.Cryptography.HashAlgorithmName]::SHA256, [Security.Cryptography.RSASignaturePadding]::Pkcs1)
    }
    finally {
        $public.Dispose()
    }
    if (!$ok) {
        Remove-Item $ManifestPath, $SignaturePath -Force -ErrorAction SilentlyContinue
        throw "The signing key is not the one the app trusts (src\update\mod.rs): installed copies would refuse this update."
    }
}

# ---------------------------------------------------------------------------------- version
$current = (Get-Content $versionPath -Raw).Trim()
if ($current -notmatch '^(\d+)\.(\d+)\.(\d+)\.(\d+)$') { throw "VERSION must be x.y.z.w" }
if ($Version) {
    if ($Version -notmatch '^\d+\.\d+\.\d+\.\d+$') { throw "Version must be x.y.z.w" }
    $newVersion = $Version
}
elseif ($NoIncrement -or $ExeOnly -or $SignOnly) {
    $newVersion = $current
}
else {
    $newVersion = "$($matches[1]).$($matches[2]).$($matches[3]).$([int]$matches[4] + 1)"
}
[IO.File]::WriteAllText($versionPath, "$newVersion`n")

if ($SignOnly) {
    $setup = Join-Path $artifacts "SearchForm-Setup.exe"
    if (!(Test-Path $setup)) { throw "Build first: $setup is missing." }
    Write-SignedUpdateManifest -Version $newVersion -SetupPath $setup -ManifestPath "$setup.manifest.json" -SignaturePath "$setup.manifest.sig"
    Write-Host "Signed the update manifest for $newVersion" -ForegroundColor Green
    return
}

# ---------------------------------------------------------------------------------- the exe
# Cargo reads .cargo\config.toml (static C runtime) and rust-toolchain.toml from the current folder.
Push-Location $root
try {
    # (Where it builds can be set by CARGO_TARGET_DIR, or in a cargo configuration.)
    $builtExe = Join-Path (cargo metadata --format-version 1 --no-deps --locked | ConvertFrom-Json).target_directory "release\SearchForm.exe"
    # An earlier build's exe must not be taken for this one's.
    Remove-Item $builtExe -Force -ErrorAction SilentlyContinue
    Run cargo build --release --locked
}
finally { Pop-Location }
$says = (Get-Item $builtExe).VersionInfo.FileVersion
if ($says -ne $newVersion) { throw "$builtExe has version $says, not $newVersion." }

$exeText = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($builtExe))
if ($exeText -match '(?i)vcruntime\d+\.dll|api-ms-win-crt-') {
    throw "SearchForm.exe links the C runtime dynamically; .cargo\config.toml was not applied."
}
$check = Start-Process $builtExe -ArgumentList "--self-check" -NoNewWindow -Wait -PassThru
if ($check.ExitCode -ne 0) { throw "SearchForm.exe --self-check failed with exit code $($check.ExitCode)" }

New-Item -ItemType Directory -Force $artifacts | Out-Null
$portable = Join-Path $artifacts "SearchForm.exe"
$setup = Join-Path $artifacts "SearchForm-Setup.exe"
Remove-Item $portable, "$portable.sha256", $setup, "$setup.sha256", "$setup.manifest.json", "$setup.manifest.sig" -Force -ErrorAction SilentlyContinue
Copy-Item $builtExe $portable
Write-Sha256 $portable
if ($ExeOnly) {
    Write-Host "Built SearchForm.exe ($newVersion, $([math]::Round((Get-Item $portable).Length / 1KB)) KB)" -ForegroundColor Green
    return
}

# ---------------------------------------------------------------------------------- installer
$iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
foreach ($candidate in (Join-Path ${env:ProgramFiles(x86)} "Inno Setup 6\ISCC.exe"), (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe")) {
    if (!$iscc -and (Test-Path $candidate)) { $iscc = $candidate }
}
if (!$iscc -or !(Test-Path $iscc)) {
    if ($env:GITHUB_ACTIONS -eq "true") { throw "Inno Setup 6 is required to build SearchForm-Setup.exe." }
    Write-Warning "Inno Setup 6 not found; skipped SearchForm-Setup.exe. The portable exe is $portable"
    return
}
Run $iscc /Q "/DAppVersion=$newVersion" "/DSourceExe=$builtExe" "/DOutputDir=$artifacts" (Join-Path $root "installer\SearchForm.iss")
Write-Sha256 $setup
Write-SignedUpdateManifest -Version $newVersion -SetupPath $setup -ManifestPath "$setup.manifest.json" -SignaturePath "$setup.manifest.sig"

Write-Host "Built $setup ($newVersion, $([math]::Round((Get-Item $setup).Length / 1KB)) KB) and $portable" -ForegroundColor Green
