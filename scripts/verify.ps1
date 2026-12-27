# Everything that is checked before a release. What doesn't depend on each other runs at the same time, at low priority:
# the lints and then the tests (they share a build folder), and the exe and Setup as they ship (build.ps1, with the exe's
# self-check) and then, unless -NoSoak, random changes to folders on this PC, which the index has to follow through
# restarts and kills (examples\soak.rs; that takes the longest).
#
#   .\scripts\verify.ps1                       what is built has the version in VERSION
#   .\scripts\verify.ps1 -Version 0.2.0.0      that version (VERSION says so then, but not if something failed)
#   .\scripts\verify.ps1 -Jobs 4               compile with that many threads in all (else half of the PC's)
#
# Ends with a table of what took how long; all that a part which failed has said comes before it. Then the exit code is 1.
param(
    [ValidatePattern('^\d+\.\d+\.\d+\.\d+$')]
    [string]$Version,
    [switch]$NoSoak,
    [int]$Jobs = [math]::Max(2, [Environment]::ProcessorCount / 2)
)

$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot
$half = [math]::Max(1, [math]::Floor($Jobs / 2))
$out = Join-Path ([IO.Path]::GetTempPath()) "searchform-verify-$PID"
New-Item -ItemType Directory -Force $out | Out-Null

# Before anything is built: all of it has the same version.
$versionPath = Join-Path $root "VERSION"
$before = [IO.File]::ReadAllText($versionPath)
if ($Version) { [IO.File]::WriteAllText($versionPath, "$Version`n") }

$soak = Join-Path $out "soak"
$seeds = (1..3 | ForEach-Object { Get-Random -Maximum 100000 }) -join ','
$parts = [ordered]@{
    "lints"       = @{ Run = "cargo clippy --locked -j $half -- -D warnings" }
    "tests"       = @{ Run = "cargo test --locked -j $half"; After = "lints" }
    "exe, Setup"  = @{ Run = "`$env:CARGO_BUILD_JOBS = $half; & '$root\build.ps1' -NoIncrement" }
}
if (!$NoSoak) {
    $parts["soak: build"] = @{ Run = "cargo build --release --locked -j $half --example soak"; After = "exe, Setup" }
    Push-Location $root
    try { $exe = Join-Path (cargo metadata --format-version 1 --no-deps --locked | ConvertFrom-Json).target_directory "release\examples\soak.exe" }
    finally { Pop-Location }
    $parts["soak: folder"] = @{ Run = "& '$exe' '$soak-folder' 4 folder $seeds"; After = "soak: build"; Needs = $true }
    $parts["soak: drive"] = @{ Run = "& '$exe' '$soak-drive' 4 drive $seeds"; After = "soak: build"; Needs = $true }
}

$all = [Diagnostics.Stopwatch]::StartNew()
try {
    while ($parts.Values | Where-Object { !$_.Result }) {
        foreach ($name in $parts.Keys) {
            $p = $parts[$name]
            if ($p.Result) { continue }
            if (!$p.Process) {
                $first = $p.After ? $parts[$p.After] : $null
                if ($first -and !$first.Result) { continue }
                if ($first -and $p.Needs -and $first.Result -ne "ok") { $p.Result = "not run"; continue }
                $p.Log = Join-Path $out ($name -replace '\W+', '-')
                $command = "`$ErrorActionPreference = 'Stop'; $($p.Run); exit `$LASTEXITCODE"
                $p.Watch = [Diagnostics.Stopwatch]::StartNew()
                $p.Process = Start-Process pwsh -WorkingDirectory $root -NoNewWindow -PassThru -RedirectStandardOutput "$($p.Log).out" -RedirectStandardError "$($p.Log).err" -ArgumentList @(
                    "-NoProfile", "-OutputFormat", "Text", "-EncodedCommand", [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command)))
                # (What it starts inherits this. The handle is asked for now: without it there is no exit code later.)
                $null = $p.Process.Handle
                try { $p.Process.PriorityClass = "BelowNormal" } catch {}
            }
            elseif ($p.Process.HasExited) {
                $p.Watch.Stop()
                $p.Result = $p.Process.ExitCode -eq 0 ? "ok" : "FAILED"
                Write-Host "$name`: $($p.Result) ($([math]::Round($p.Watch.Elapsed.TotalSeconds)) s)" -ForegroundColor ($p.Result -eq "ok" ? "Green" : "Red")
            }
        }
        Start-Sleep -Milliseconds 100
    }
}
finally {
    # Stopped by the user: nothing goes on without this.
    foreach ($p in $parts.Values | Where-Object { $_.Process -and !$_.Process.HasExited }) { $p.Process.Kill($true) }
    $failed = @($parts.Keys | Where-Object { $parts[$_].Result -ne "ok" })
    if ($failed) { [IO.File]::WriteAllText($versionPath, $before) }
}
foreach ($name in $failed | Where-Object { $parts[$_].Log }) {
    Write-Host "`n--- $name" -ForegroundColor Red
    Get-Content "$($parts[$name].Log).out", "$($parts[$name].Log).err" | Write-Host
}
$parts.Keys | ForEach-Object { [pscustomobject]@{ Part = $_; Result = $parts[$_].Result; Seconds = $parts[$_].Watch ? [math]::Round($parts[$_].Watch.Elapsed.TotalSeconds) : $null } } | Format-Table | Out-Host
Write-Host "$([math]::Round($all.Elapsed.TotalSeconds)) s in all$($NoSoak ? '' : ", seeds $seeds")"
Remove-Item $out -Recurse -Force -ErrorAction SilentlyContinue
exit [int]($failed.Count -gt 0)
