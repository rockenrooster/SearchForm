<#
.SYNOPSIS
    Makes SearchForm's update signing key, once. Never run it again after a release: installed copies trust only
    the key they were built with, so a new key would cut them off from every later update.

.DESCRIPTION
    Writes keys\update-signing-private.pem (RSA 3072, PKCS#8; git-ignored) and puts the public half into
    src\update\mod.rs (PUBLIC_KEY_PEM). With -Upload it also stores the private key as the secret
    SEARCHFORM_UPDATE_SIGNING_PRIVATE_KEY_PEM of the GitHub environment "release" (only v* tags can use it),
    passing it on gh's standard input, never on a command line.

    Back up keys\update-signing-private.pem off this PC.
#>
param([switch]$Upload, [string]$Repository = 'rockenrooster/SearchForm')

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$keys = Join-Path $root 'keys'
$private = Join-Path $keys 'update-signing-private.pem'
$source = Join-Path $root 'src\update\mod.rs'

if (Test-Path $private) {
    Write-Host "A signing key exists already ($private); it is never replaced." -ForegroundColor Yellow
} else {
    $text = Get-Content $source -Raw
    if ($text -notmatch 'REPLACED-BY-NEW-SIGNING-KEY') {
        throw "src\update\mod.rs already trusts a key, but keys\update-signing-private.pem is missing. Restore it from its backup; a new key would cut installed copies off from updates."
    }
    New-Item -ItemType Directory -Force $keys | Out-Null
    $rsa = [Security.Cryptography.RSA]::Create(3072)
    try {
        [IO.File]::WriteAllText($private, $rsa.ExportPkcs8PrivateKeyPem() + "`n", [Text.UTF8Encoding]::new($false))
        $public = $rsa.ExportSubjectPublicKeyInfoPem().Trim() -replace "`r`n", "`n"
    } finally { $rsa.Dispose() }
    $pattern = '(?s)-----BEGIN PUBLIC KEY-----\r?\nREPLACED-BY-NEW-SIGNING-KEY\r?\n-----END PUBLIC KEY-----'
    $text = [regex]::Replace($text, $pattern, [Text.RegularExpressions.MatchEvaluator] { param($m) $public })
    [IO.File]::WriteAllText($source, $text, [Text.UTF8Encoding]::new($false))
    Write-Host "Made $private and put its public half in src\update\mod.rs. Back the key up off this PC." -ForegroundColor Green
}

if ($Upload) {
    # The environment: only tags v* may deploy to it, so no workflow on a branch can read its secret.
    '{"deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}}' |
        gh api -X PUT "repos/$Repository/environments/release" --input - | Out-Null
    if ($LASTEXITCODE) { throw 'Could not create the "release" environment.' }
    $policies = gh api "repos/$Repository/environments/release/deployment-branch-policies" --jq '.branch_policies[] | .name + ":" + .type'
    if ($policies -notcontains 'v*:tag') {
        gh api -X POST "repos/$Repository/environments/release/deployment-branch-policies" -f name='v*' -f type=tag *> $null
        if ($LASTEXITCODE) { throw 'Could not limit the "release" environment to v* tags.' }
    }
    Get-Content $private -Raw | gh secret set SEARCHFORM_UPDATE_SIGNING_PRIVATE_KEY_PEM --env release -R $Repository
    if ($LASTEXITCODE) { throw 'Could not store the signing key secret.' }
    Write-Host "Stored the key as the 'release' environment's secret (v* tags only)." -ForegroundColor Green
}
