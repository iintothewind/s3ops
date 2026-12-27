# Reclaim disk space used by Rust builds (docs/design.md section 10b).
# Default: conservative (release artifacts, stale incremental/pdb, sweep).
# -Full: `cargo clean` everything under target/ (debug + every target triple);
#        claim_disk.ps1 always uses -Full, so no build/test artifact survives.
# -Kiri: run scripts/kiri_reclaim.ps1, which deletes every image, container, volume and
#        build cache in Kiri's WSL distro and recreates the vhdx so the space really returns
#        to NTFS (guest fstrim does not shrink it). -KiriKeep preserves the distro content,
#        -KiriPruneOnly prunes inside the guest without touching the vhdx.
# -DryRun: report sizes and the Kiri plan, change nothing.
#Requires -Version 5.1
[CmdletBinding()]
param(
    [switch]$Full,
    [switch]$Kiri,
    [switch]$KiriKeep,
    [switch]$KiriPruneOnly,
    [switch]$DryRun,
    [switch]$Force
)
$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue) -and (Test-Path $cargoBin)) {
    $env:PATH = "$cargoBin;$env:PATH"
}

$target = Join-Path $root 'target'
$limitBytes = 5GB

function Get-DirBytes([string]$path) {
    if (-not (Test-Path $path)) { return [int64]0 }
    $sum = (Get-ChildItem -LiteralPath $path -Recurse -File -Force -ErrorAction SilentlyContinue |
        Measure-Object -Property Length -Sum).Sum
    if ($null -eq $sum) { return [int64]0 }
    return [int64]$sum
}

function Format-Bytes([int64]$bytes) {
    if ($bytes -ge 1GB) { return '{0:N2} GiB' -f ($bytes / 1GB) }
    return '{0:N2} MiB' -f ($bytes / 1MB)
}

function Invoke-Cargo([string[]]$cargoArgs) {
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo $($cargoArgs -join ' ') failed with exit code $LASTEXITCODE" }
}

function Invoke-TargetHygiene {
    # 1. Size before.
    $before = Get-DirBytes $target
    Write-Host "target/ before: $(Format-Bytes $before)"

    if (Test-Path $target) {
        if ($Full) {
            Invoke-Cargo @('clean')
        } else {
            # 2. Release artifacts are only needed at milestone end.
            Invoke-Cargo @('clean', '--release')

            # 3. Incremental caches and stale debug symbols. A .pdb older than one hour before the newest
            #    .pdb comes from an earlier session and is no longer referenced by a current binary.
            $debug = Join-Path $target 'debug'
            $incremental = Join-Path $debug 'incremental'
            if (Test-Path $incremental) { Remove-Item -LiteralPath $incremental -Recurse -Force }
            $deps = Join-Path $debug 'deps'
            if (Test-Path $deps) {
                $pdbs = @(Get-ChildItem -LiteralPath $deps -Filter '*.pdb' -File)
                if ($pdbs.Count -gt 0) {
                    $cutoff = ($pdbs | Measure-Object -Property LastWriteTime -Maximum).Maximum.AddHours(-1)
                    $pdbs | Where-Object { $_.LastWriteTime -lt $cutoff } | Remove-Item -Force
                }
            }

            # 4. Artifacts untouched for 3 days, when cargo-sweep is installed.
            if ((& cargo --list) -match '^\s+sweep\b') {
                Invoke-Cargo @('sweep', '--time', '3')
            }

            # 5. Still too big: drop everything.
            if ((Get-DirBytes $target) -gt $limitBytes) {
                Invoke-Cargo @('clean')
            }
        }
    }

    # 6. Temp dirs left by integration tests.
    Get-ChildItem -LiteralPath ([System.IO.Path]::GetTempPath()) -Directory -Filter 's3ops-test-*' -ErrorAction SilentlyContinue |
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue

    # 7. Size after and freed amount.
    $after = Get-DirBytes $target
    Write-Host "target/ after:  $(Format-Bytes $after)"
    Write-Host "freed:          $(Format-Bytes ($before - $after))"
}

# 8. Kiri/Docker: the only step that returns container space to NTFS (section 10b).
function Invoke-KiriReclaim {
    # Hashtable splat: binds the switches by name (an array splat binds positionally).
    $kiriArgs = @{}
    if ($KiriKeep) { $kiriArgs.Keep = $true }
    if ($KiriPruneOnly) { $kiriArgs.PruneOnly = $true }
    if ($Force) { $kiriArgs.Force = $true }
    if ($DryRun) { $kiriArgs.DryRun = $true }
    & (Join-Path $PSScriptRoot 'kiri_reclaim.ps1') @kiriArgs
}

if ($DryRun) {
    Write-Host "DryRun: plan only, nothing is deleted."
    Write-Host "target/: $(Format-Bytes (Get-DirBytes $target)) -> $(if ($Full) { 'cargo clean (everything)' } else { 'cargo clean --release, stale incremental/pdb, sweep --time 3, clean if > 5 GiB' })"
    if ($KiriPruneOnly) {
        & (Join-Path $PSScriptRoot 'kiri_reclaim.ps1') -DryRun -PruneOnly
    } elseif ($Kiri) {
        & (Join-Path $PSScriptRoot 'kiri_reclaim.ps1') -DryRun
    }
    return
}

Invoke-TargetHygiene
if ($Kiri -or $KiriKeep -or $KiriPruneOnly) { Invoke-KiriReclaim }
