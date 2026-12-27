# kiri_reclaim.ps1 - delete everything Kiri's Docker engine holds and return the space to NTFS.
#
# Kiri runs its Docker engine inside the `kiri` WSL2 distro; that distro's disk is the sparse
# file %LOCALAPPDATA%\Kiri\wsl\kiri\ext4.vhdx. Deleting images/containers/volumes inside the
# guest frees space in the guest only: guest fstrim (`wsl -d kiri -u root fstrim -v /`) and
# `wsl --manage kiri --set-sparse true` were measured to leave the host allocation of the vhdx
# unchanged, and `diskpart compact vdisk` refuses a sparse vdisk. So pruning never reclaims the
# C: drive; recreating the vhdx does, which is what this script does by default.
# https://gist.github.com/iintothewind/07034cea4a89157a821321956d4957f1
#
# Modes:
#   (default)   delete ALL containers, images, volumes, networks and build cache, then
#               `wsl --unregister kiri`; kiri-win.exe recreates the distro and a fresh small
#               vhdx. Nothing inside Kiri survives (docs/design.md section 10b).
#   -Keep       same vhdx recreation, data preserved: wsl --export -> --unregister -> --import.
#   -PruneOnly  prune inside the guest only, engine stays up. Space is NOT returned to NTFS.
#   -SkipVolumes  leave volumes (named and anonymous) alone; databases in a volume survive.
#   -DryRun / -WhatIf  print sizes, docker system df and the plan; change nothing.
#
# kiri-win.exe auto-restarts the distro, so it is stopped first; otherwise unregister fails
# with WSL_E_DISTRO_NOT_STOPPED. Only the `kiri` distro is terminated, other distros (Ubuntu)
# keep running. The Docker engine pipe \\.\pipe\kiri is unavailable while kiri-win is stopped.
#
# Usage: pwsh -NoProfile -File scripts/kiri_reclaim.ps1 [-Keep | -PruneOnly] [-SkipVolumes] [-Force] [-DryRun]
#
# After a distro rebuild `docker system df` shows an ~9 MB alpine:latest image again: Kiri pulls
# it itself while re-initializing the distro. That is not a leftover of the previous state.
#Requires -Version 5.1
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [switch]$Keep,
    [switch]$PruneOnly,
    [switch]$SkipVolumes,
    [switch]$DryRun,
    [switch]$Force,
    [ValidateRange(15, 3600)] [int]$EngineTimeoutSec = 180
)
$ErrorActionPreference = 'Stop'
if ($Keep -and $PruneOnly) { throw '-Keep and -PruneOnly are mutually exclusive.' }

$KiriDir = Join-Path $env:LOCALAPPDATA 'Kiri'
$Distro = 'kiri'
$kiriBin = Join-Path $KiriDir 'bin'
if (Test-Path -LiteralPath $kiriBin) { $env:PATH = "$kiriBin;$env:PATH" }

function Format-Bytes([int64]$bytes) {
    if ($bytes -ge 1GB) { return '{0:N2} GiB' -f ($bytes / 1GB) }
    if ($bytes -ge 1MB) { return '{0:N2} MiB' -f ($bytes / 1MB) }
    return '{0:N0} B' -f $bytes
}

function Get-VhdxPath {
    # The registered WSL location wins over the default path.
    $base = $null
    Get-ChildItem 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Lxss' -ErrorAction SilentlyContinue |
        ForEach-Object {
            $p = Get-ItemProperty -LiteralPath $_.PSPath
            if ($p.DistributionName -eq $Distro) { $base = $p.BasePath }
        }
    if (-not $base) { $base = Join-Path $KiriDir "wsl\$Distro" }
    return Join-Path $base 'ext4.vhdx'
}

function Invoke-Quiet([scriptblock]$Do) {
    # PowerShell 5.1 turns every native-command stderr line into a terminating NativeCommandError
    # while $ErrorActionPreference = 'Stop'. docker.exe and wsl.exe write diagnostics (and localized
    # status text) to stderr all the time, so every probe and every best-effort step runs in here.
    $saved = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { & $Do } finally { $ErrorActionPreference = $saved }
}

function Get-AllocatedBytes([string]$path) {
    # Real NTFS allocation. `Get-Item .Length` / Explorer "Size" is only the logical size of the
    # sparse file and never reflects reclaimed space, so measure the allocated ranges.
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    Invoke-Quiet {
        $logical = [int64](Get-Item -LiteralPath $path).Length
        $ranges = & fsutil.exe file queryallocranges "offset=0" "length=$logical" "$path"
        if ($LASTEXITCODE -ne 0 -or -not $ranges) { return $null }
        $sum = [int64]0
        foreach ($line in $ranges) {
            if ($line -match 'Length:\s*0x([0-9a-fA-F]+)') { $sum += [Convert]::ToInt64($Matches[1], 16) }
        }
        return $sum
    }
}

function Get-EngineVersion {
    Invoke-Quiet { & docker.exe version --format '{{.Server.Version}}' }
}

function Write-State([string]$label, [string]$vhdx) {
    $real = Get-AllocatedBytes $vhdx
    $free = (Get-PSDrive -Name C).Free
    $logical = if (Test-Path -LiteralPath $vhdx) { (Get-Item -LiteralPath $vhdx).Length } else { 0 }
    Write-Host ("{0}: vhdx allocated {1} (logical {2}) | C: free {3}" -f $label,
        $(if ($null -eq $real) { 'n/a' } else { Format-Bytes $real }),
        $(if ($logical) { Format-Bytes $logical } else { 'missing' }),
        (Format-Bytes $free))
    $guest = Invoke-Quiet { & wsl.exe -d $Distro -- sh -c 'df -h / | tail -1' }
    if ($guest) { Write-Host "  guest /: $guest" }
    return $(if ($null -eq $real) { [int64](-1) } else { $real })
}

function Invoke-DockerPrune {
    Invoke-Quiet {
        if (-not (Get-EngineVersion)) {
            Write-Host 'Kiri Docker engine not reachable; skipping in-guest prune.' -ForegroundColor Yellow
            return
        }
        Write-Host 'docker system df (before prune):'
        & docker.exe system df
        # Containers first: every image, volume and network becomes unreferenced behind them.
        $containers = @(& docker.exe ps -aq)
        if ($containers.Count -gt 0) {
            if ($PSCmdlet.ShouldProcess("$($containers.Count) containers", 'remove')) {
                & docker.exe rm -f $containers | Out-Null
            }
        }
        if ($PSCmdlet.ShouldProcess('all images', 'remove')) {
            $images = @(& docker.exe images -q)
            if ($images.Count -gt 0) { & docker.exe rmi -f $images | Out-Null }
        }
        if (-not $SkipVolumes -and $PSCmdlet.ShouldProcess('all volumes (named and anonymous)', 'remove')) {
            $volumes = @(& docker.exe volume ls -q)
            if ($volumes.Count -gt 0) { & docker.exe volume rm $volumes | Out-Null }
        }
        if ($PSCmdlet.ShouldProcess('buildx/build cache', 'prune')) {
            # Kiri runs no buildkitd, so builder prune answers "ERROR: driver not running"; not fatal,
            # the cache lives in the distro that gets recreated in the next step anyway.
            # Merged and dropped: the message is buildx's missing buildkitd, not a failure.
            & docker.exe builder prune -a -f 2>&1 | Out-Null
        }
        if ($PSCmdlet.ShouldProcess('networks and leftovers', 'prune')) {
            & docker.exe network prune -f | Out-Null
            $leftovers = @('-a')
            if (-not $SkipVolumes) { $leftovers += '--volumes' }
            & docker.exe system prune @leftovers -f | Out-Null
        }
        if (-not $WhatIfPreference) {
            Write-Host 'docker system df (after prune):'
            & docker.exe system df
        }
    }
}

function Stop-KiriWin {
    # kiri-win.exe auto-restarts the distro, which would make wsl --terminate/--unregister fail.
    $running = @(Get-Process -Name kiri-win -ErrorAction SilentlyContinue)
    if ($running.Count -eq 0) { return }
    $running | Stop-Process -Force
    Wait-Process -Name kiri-win -Timeout 30 -ErrorAction SilentlyContinue
    Write-Host "stopped kiri-win.exe ($($running.Count) instance(s)); \\.\pipe\kiri is down."
}

function Start-KiriWin {
    # Started the way Kiri starts on this machine: the exe, no arguments.
    $exe = Join-Path $KiriDir 'kiri-win.exe'
    if (-not (Test-Path -LiteralPath $exe)) {
        Write-Host "kiri-win.exe not found at $exe - start Kiri manually." -ForegroundColor Yellow
        return
    }
    Start-Process -FilePath $exe | Out-Null
    Write-Host "started $exe"
}

function Test-DistroRunning {
    # wsl.exe writes UTF-16LE; PowerShell 5.1 can hand it over with NUL bytes interleaved.
    $out = Invoke-Quiet { & wsl.exe --list --running } | ForEach-Object { $_ -replace "`0", '' }
    foreach ($line in $out) {
        $fields = (($line -replace '^\s*\*\s*', '').Trim()) -split '\s+'
        if ($fields.Count -ge 1 -and $fields[0] -eq $Distro) { return $true }
    }
    return $false
}

function Stop-Distro {
    Invoke-Quiet { & wsl.exe --terminate $Distro } | Out-Null
    Start-Sleep -Seconds 2
    if (Test-DistroRunning) {
        Write-Host "$Distro still Running after --terminate; --shutdown is required (stops every WSL distro)." -ForegroundColor Yellow
        Invoke-Quiet { & wsl.exe --shutdown } | Out-Null
        Start-Sleep -Seconds 5
    }
    return $true
}

function Wait-Engine {
    $deadline = (Get-Date).AddSeconds($EngineTimeoutSec)
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Seconds 3
        $v = Get-EngineVersion
        if ($v) {
            Write-Host "Kiri Docker engine back up: server $v"
            Invoke-Quiet { & docker.exe context ls }
            return $true
        }
    }
    Write-Host "Docker engine did not answer within $EngineTimeoutSec s; open Kiri and start the engine, then re-check:" -ForegroundColor Yellow
    Write-Host '  docker version ; docker context ls ; wsl -l -v'
    return $false
}

$vhdx = Get-VhdxPath
Write-Host "distro: $Distro | vhdx: $vhdx"
if ($PruneOnly) {
    # Every mutation inside Invoke-DockerPrune is guarded by ShouldProcess, so -DryRun / -WhatIf
    # preview each step and change nothing.
    if ($DryRun) { $WhatIfPreference = $true }
    Write-State 'before' $vhdx | Out-Null
    Invoke-DockerPrune
    if (-not $DryRun -and -not $WhatIfPreference) {
        Write-Host 'PruneOnly: the vhdx keeps its allocation; run without -PruneOnly to return it to NTFS.'
    }
    return
}

if ($DryRun -or $WhatIfPreference) {
    $WhatIfPreference = $false   # preview only: keep read-only probes and module loading quiet
    Write-State 'current' $vhdx | Out-Null
    if (Get-EngineVersion) { Invoke-Quiet { & docker.exe system df } }
    Write-Host ('plan: {0}' -f $(if ($Keep) { 'shrink the vhdx, distro content preserved' }
                                else { 'DELETE every container, image, volume and build cache, then recreate the distro' }))
    $volumeStep = $(if ($SkipVolumes) { '' } else { 'docker volume rm <all volumes>; ' })
    Write-Host "  docker rm -f <all containers>; docker rmi -f <all images>; $volumeStep"
    Write-Host "  docker builder prune -a; docker network prune; docker system prune -a$(if (-not $SkipVolumes) { ' --volumes' })"
    Write-Host '  stop kiri-win.exe (its auto-restart would fail the next steps with WSL_E_DISTRO_NOT_STOPPED)'
    Write-Host "  wsl --terminate $Distro"
    if ($Keep) { Write-Host "  wsl --export $Distro <KiriDir>\kiri-reclaim.tar" }
    Write-Host "  wsl --unregister $Distro"
    if ($Keep) { Write-Host "  wsl --import $Distro <vhdx dir> <tar> --version 2" }
    Write-Host '  start kiri-win.exe again, wait for the engine pipe \\.\pipe\kiri'
    Write-Host '  verify: fsutil allocated size of the vhdx, C: free space, docker version / context ls'
    return
}

if (-not $Force) {
    $what = if ($Keep) { 'export, unregister and re-import the kiri distro (data preserved)' }
            else { 'DELETE EVERY image, container, volume and build cache in kiri, then unregister the distro (irreversible)' }
    if ($SkipVolumes) { $what += ', volumes kept' }
    $answer = Read-Host "About to $what. Type yes to continue"
    if ($answer -ne 'yes') { Write-Host 'aborted.'; return }
}

if (-not $PSCmdlet.ShouldProcess("$Distro distro", $(if ($Keep) { 'export/unregister/import' } else { 'unregister' }))) { return }

$before = Write-State 'before' $vhdx
Invoke-DockerPrune

$tar = $null
if ($Keep) {
    $tar = Join-Path $KiriDir 'kiri-reclaim.tar'
    if (Test-Path -LiteralPath $tar) { Remove-Item -LiteralPath $tar -Force }
}

Stop-KiriWin
if (-not (Stop-Distro)) { return }

if ($Keep) {
    Write-Host "wsl --export kiri -> $tar"
    Invoke-Quiet { & wsl.exe --export $Distro $tar }
    if ($LASTEXITCODE -ne 0) { throw "wsl --export failed with exit code $LASTEXITCODE" }
}

$basePath = Split-Path -Parent (Get-VhdxPath)
Write-Host "wsl --unregister $Distro"
Invoke-Quiet { & wsl.exe --unregister $Distro }
if ($LASTEXITCODE -ne 0) { throw "wsl --unregister failed with exit code $LASTEXITCODE" }

if ($Keep) {
    Write-Host "wsl --import $Distro -> $basePath"
    Invoke-Quiet { & wsl.exe --import $Distro $basePath $tar --version 2 }
    if ($LASTEXITCODE -ne 0) { throw "wsl --import failed with exit code $LASTEXITCODE" }
    Write-Host 'note: --import resets the distro default user to root; the data is intact.'
}

Start-KiriWin
$engineUp = Wait-Engine

$after = Write-State 'after ' $vhdx
if ($null -ne $before -and $after -ge 0 -and $before -ge 0) {
    Write-Host ('reclaimed on C:: {0} (allocated {1} -> {2})' -f
        (Format-Bytes ($before - $after)), (Format-Bytes $before), (Format-Bytes $after))
}

# Acceptance (docs/design.md section 10b): allocated size close to the guest usage, C: free up, docker usable.
$guestDf = Invoke-Quiet { & wsl.exe -d $Distro -- sh -c 'df -h / | tail -1' }
Write-Host "guest usage to compare with the allocated size: $guestDf"
if ($Keep) {
    Write-Host "keep the backup until Kiri works, then: Remove-Item -LiteralPath `"$tar`""
}
if (-not $engineUp) { exit 1 }
