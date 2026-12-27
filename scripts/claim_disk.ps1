# claim_disk: reclaim disk space after every build, compile or test job on Windows.
# Combines scripts/reclaim.ps1 -Full (target/ hygiene) with scripts/kiri_reclaim.ps1
# (docs/design.md section 10b): every container, image, build-cache entry - and with -Volumes every
# volume - in Kiri's WSL distro is deleted.
#
# The vhdx is NOT recreated by default: the after-build job keeps the Docker engine running for
# the next build, so it only prunes inside the guest. Pruning does not shrink ext4.vhdx (guest
# fstrim and `--set-sparse` do not either, measured). -Rebuild does the real reclaim: it stops
# kiri-win, recreates the distro and returns the space to NTFS.
# Safe to run repeatedly.
#
# Usage:  pwsh -NoProfile -File scripts/claim_disk.ps1 [-Volumes] [-Rebuild] [-Keep] [-SkipDocker] [-Force] [-DryRun]
#   -Volumes     also delete ALL volumes, named and anonymous. Default keeps named volumes,
#                which may hold other projects' persistent data.
#   -Rebuild     recreate the vhdx so the freed blocks really return to C: (kills the engine;
#                combine with -Volumes for the full delete-everything reclaim).
#   -Keep        with -Rebuild, preserve the distro content via export/unregister/import.
#   -SkipDocker  target/ hygiene only; no Kiri steps.
#   -Force       no interactive confirmation.
#   -DryRun      print sizes and the plan, change nothing.
#Requires -Version 5.1
param(
    [switch]$Volumes,
    [switch]$Rebuild,
    [switch]$Keep,
    [switch]$SkipDocker,
    [switch]$Force,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

# 1. Rust target/ hygiene: -Full removes every build/test artifact
#    (`cargo clean`, debug + all target triples), not just release artifacts.
# Array splatting binds positionally; hashtables bind the switches by name.
$targetArgs = @{ Full = $true }
if ($DryRun) { $targetArgs.DryRun = $true }
& "$PSScriptRoot/reclaim.ps1" @targetArgs

if ($SkipDocker) { return }

# 2. Kiri: prune the artifacts of this build. -Rebuild adds the vhdx recreation, the only step
#    that returns container space to NTFS.
$kiriArgs = @{ SkipVolumes = (-not $Volumes) }
if ($Rebuild) { if ($Keep) { $kiriArgs.Keep = $true } } else { $kiriArgs.PruneOnly = $true }
if ($Force) { $kiriArgs.Force = $true }
if ($DryRun) { $kiriArgs = @{ DryRun = $true } }
& "$PSScriptRoot/kiri_reclaim.ps1" @kiriArgs
