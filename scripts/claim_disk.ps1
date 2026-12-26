# claim_disk: reclaim disk space after every build, compile or test job on Windows.
# Combines scripts/reclaim.ps1 (target/ hygiene) with the Kiri/Docker reclaim from
# https://gist.github.com/iintothewind/07034cea4a89157a821321956d4957f1:
# prune unused Docker images/containers/build cache, then fstrim the sparse vhdx so
# freed blocks return to NTFS. Safe to run repeatedly.
#
# Usage:  pwsh -NoProfile -File scripts/claim_disk.ps1 [-Volumes] [-SkipDocker]
#   -Volumes     also delete ALL unused named volumes (`docker volume prune`).
#                Default only removes anonymous volumes (build/test artifacts);
#                named volumes may hold other projects' persistent data.
#   -SkipDocker  target/ hygiene only; no Docker prune / fstrim
#Requires -Version 5.1
param(
    [switch]$Volumes,
    [switch]$SkipDocker
)

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

# 1. Rust target/ hygiene: -Full removes every build/test artifact
#    (`cargo clean`, debug + all target triples), not just release artifacts.
& "$PSScriptRoot/reclaim.ps1" -Full

if (-not $SkipDocker) {
    # 2. Kiri Docker: docker CLI ships in %LOCALAPPDATA%\Kiri\bin.
    $kiriBin = Join-Path $env:LOCALAPPDATA 'Kiri\bin'
    if (Test-Path $kiriBin) { $env:PATH = "$kiriBin;$env:PATH" }
    if (Get-Command docker -ErrorAction SilentlyContinue) {
        try {
            $server = docker version --format '{{.Server.Version}}' 2>$null
            if ($server) {
                Write-Host "Kiri Docker server: $server"
                docker system df
                docker system prune -a --volumes -f
                docker builder prune -a -f
                if ($Volumes) {
                    Write-Host "WARNING: deleting ALL unused named volumes (other projects' data may be lost)."
                    docker volume prune -f
                }
            } else {
                Write-Host "Kiri Docker server not reachable; skipping prune." -ForegroundColor Yellow
            }
        } catch {
            Write-Host "Docker prune failed (continuing): $_" -ForegroundColor Yellow
        }
        # 3. Trim the sparse vhdx so freed blocks return to NTFS. Alpine's BusyBox
        #    fstrim has no -a; trim the root filesystem explicitly.
        try {
            wsl -d kiri -u root fstrim -v /
        } catch {
            Write-Host "fstrim failed (continuing): $_" -ForegroundColor Yellow
        }
    } else {
        Write-Host "docker CLI not found; skipping Docker prune / fstrim." -ForegroundColor Yellow
    }
    $vhdx = Join-Path $env:LOCALAPPDATA 'Kiri\wsl\kiri\ext4.vhdx'
    if (Test-Path $vhdx) {
        $mb = [math]::Round((Get-Item $vhdx).Length / 1MB)
        Write-Host "kiri ext4.vhdx logical size: $mb MiB (actual usage is smaller; see Explorer properties)"
    }
}
