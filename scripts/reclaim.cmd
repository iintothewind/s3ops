@echo off
rem reclaim.cmd - cmd.exe wrapper for scripts/reclaim.ps1 (docs/design.md 10b).
rem Long flags map onto the PowerShell switches; see reclaim.ps1 for the behaviour.
setlocal EnableExtensions EnableDelayedExpansion
rem %~dp0 is captured before any shift/goto: after a parenthesized shift the modifiers fall back to the current directory.
set "SCRIPTDIR=%~dp0"
set "PSARGS="

:next
if "%~1"=="" goto launch
if /i "%~1"=="--full"        ( set "PSARGS=!PSARGS! -Full"        & shift & goto next )
if /i "%~1"=="--kiri"        ( set "PSARGS=!PSARGS! -Kiri"        & shift & goto next )
if /i "%~1"=="--docker"      ( set "PSARGS=!PSARGS! -Kiri"        & shift & goto next )
if /i "%~1"=="--kiri-keep"   ( set "PSARGS=!PSARGS! -KiriKeep"    & shift & goto next )
if /i "%~1"=="--kiri-prune"  ( set "PSARGS=!PSARGS! -KiriPruneOnly" & shift & goto next )
if /i "%~1"=="--dry-run"     ( set "PSARGS=!PSARGS! -DryRun"      & shift & goto next )
if /i "%~1"=="--force"       ( set "PSARGS=!PSARGS! -Force"       & shift & goto next )
if /i "%~1"=="-h"            goto usage
if /i "%~1"=="--help"        goto usage
echo usage: reclaim.cmd [--full] [--kiri ^| --docker] [--kiri-keep] [--kiri-prune] [--dry-run] [--force] 1>&2
exit /b 2

:usage
echo usage: reclaim.cmd [--full] [--kiri ^| --docker] [--kiri-keep] [--kiri-prune] [--dry-run] [--force]
echo   --full         cargo clean: every artifact under target/ (debug + all target triples)
echo   --kiri         Kiri/Docker: delete all containers, images, volumes and build cache,
echo                  then recreate the vhdx so the space really returns to C: (kills the engine)
echo   --kiri-keep    same vhdx recreation, distro content preserved via export/import
echo   --kiri-prune   prune inside the guest only; vhdx is not shrunk
echo   --dry-run      report sizes and the plan, change nothing
echo   --force        no interactive confirmation
exit /b 0

:launch
powershell -NoProfile -ExecutionPolicy Bypass -File "%SCRIPTDIR%reclaim.ps1" %PSARGS%
exit /b %ERRORLEVEL%
