# Reclaim disk space used by Rust builds (docs/design.md section 10b).
# Default: conservative (release artifacts, stale incremental/pdb, sweep).
# -Full: `cargo clean` everything under target/ (debug + every target triple);
#        claim_disk.ps1 always uses -Full, so no build/test artifact survives.
#Requires -Version 5.1
param([switch]$Full)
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

# 1. Size before.
$before = Get-DirBytes $target
Write-Host "target/ before: $(Format-Bytes $before)"

if (Test-Path $target) {
    if ($Full) {
        Invoke-Cargo @('clean')
        # Temp dirs left by integration tests.
        Get-ChildItem -LiteralPath ([System.IO.Path]::GetTempPath()) -Directory -Filter 's3ops-test-*' -ErrorAction SilentlyContinue |
            Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
        $after = Get-DirBytes $target
        Write-Host "target/ after:  $(Format-Bytes $after)"
        Write-Host "freed:          $(Format-Bytes ($before - $after))"
        return
    }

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

# 6. Temp dirs left by integration tests.
Get-ChildItem -LiteralPath ([System.IO.Path]::GetTempPath()) -Directory -Filter 's3ops-test-*' -ErrorAction SilentlyContinue |
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue

# 7. Size after and freed amount.
$after = Get-DirBytes $target
Write-Host "target/ after:  $(Format-Bytes $after)"
Write-Host "freed:          $(Format-Bytes ($before - $after))"
