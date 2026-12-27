@echo off
rem claim_disk.cmd - cmd.exe wrapper for scripts/claim_disk.ps1 (docs/design.md 10b).
rem Run after every build, compile or test job on Windows.
setlocal EnableExtensions EnableDelayedExpansion
rem %~dp0 is captured before any shift/goto: after a parenthesized shift the modifiers fall back to the current directory.
set "SCRIPTDIR=%~dp0"
set "PSARGS="

:next
if "%~1"=="" goto launch
if /i "%~1"=="--volumes"     ( set "PSARGS=!PSARGS! -Volumes"     & shift & goto next )
if /i "%~1"=="--rebuild"     ( set "PSARGS=!PSARGS! -Rebuild"     & shift & goto next )
if /i "%~1"=="--keep"        ( set "PSARGS=!PSARGS! -Keep"        & shift & goto next )
if /i "%~1"=="--skip-docker" ( set "PSARGS=!PSARGS! -SkipDocker"  & shift & goto next )
if /i "%~1"=="--force"       ( set "PSARGS=!PSARGS! -Force"       & shift & goto next )
if /i "%~1"=="--dry-run"     ( set "PSARGS=!PSARGS! -DryRun"      & shift & goto next )
if /i "%~1"=="-h"            goto usage
if /i "%~1"=="--help"        goto usage
echo usage: claim_disk.cmd [--volumes] [--rebuild] [--keep] [--skip-docker] [--force] [--dry-run] 1>&2
exit /b 2

:usage
echo usage: claim_disk.cmd [--volumes] [--rebuild] [--keep] [--skip-docker] [--force] [--dry-run]
echo   --volumes      also delete ALL volumes, named and anonymous (data in them is lost)
echo   --rebuild      recreate the kiri vhdx: the only step that returns container space to C:
echo   --keep         with --rebuild, preserve the distro content via export/import
echo   --skip-docker  target/ hygiene only, no Kiri steps
echo   --force        no interactive confirmation
echo   --dry-run      report sizes and the plan, change nothing
exit /b 0

:launch
powershell -NoProfile -ExecutionPolicy Bypass -File "%SCRIPTDIR%claim_disk.ps1" %PSARGS%
exit /b %ERRORLEVEL%
