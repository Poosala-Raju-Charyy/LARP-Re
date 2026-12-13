@echo off
setlocal DisableDelayedExpansion
set "LAUNCH_PAUSE=pause"
if /i "%LARP_NOPAUSE%"=="1" set "LAUNCH_PAUSE=rem"
set "LARP_NOPAUSE="
title Larp - Optional: exclude the pipeline cache from Windows Defender (Run as Administrator)
set "LAUNCH_ROOT=%~dp0"
if "%LAUNCH_ROOT:~-1%"=="\" set "LAUNCH_ROOT=%LAUNCH_ROOT:~0,-1%"
set "LAUNCH_PIPELINES=%LAUNCH_ROOT%\cache\pipelines"
rem PowerShell reads LARP_PIPELINE_CACHE_DIR directly; cmd never expands the override.

fltmc >nul 2>&1
if errorlevel 1 (
    echo ====================================================================
    echo  ERROR: Please right-click this file and choose:
    echo         "Run as administrator"
    echo ====================================================================
    echo.
    %LAUNCH_PAUSE%
    exit /b 1
)

echo ====================================================================
echo  OPTIONAL: Windows Defender exclusion for the compiled pipeline cache
echo ====================================================================
echo.
echo  The first start writes about 75,000 small files (2.5 GB) to:
echo    Default: "%LAUNCH_PIPELINES%"
echo  A non-empty LARP_PIPELINE_CACHE_DIR overrides this default.
echo  Defender's real-time protection scans each one. Measured on a
echo  6-core PC it used about 4.5%% of all processor time during that
echo  first compilation, so expect a few percent at most.
echo.
echo  Only this one folder is excluded. It holds compiled shader data,
echo  no programs.
echo.
echo    [1] Add the exclusion
echo    [2] Remove the exclusion
echo    [3] Cancel
echo.
choice /c 123 /n /m "Press 1, 2 or 3: "
if errorlevel 3 exit /b 0
if errorlevel 2 goto :remove
set "LAUNCH_DEFENDER_OP=Add"
goto :apply
:remove
set "LAUNCH_DEFENDER_OP=Remove"
:apply
rem The path travels through the environment, never into PowerShell source.
rem Before Defender is asked, PowerShell refuses (exit code 3) a path that is not
rem fully qualified, or that is a drive or share root once made canonical.
rem tests\test-defender-exclusion-launcher.ps1 runs this line with stand-ins.
powershell -NoProfile -Command "$ErrorActionPreference = 'Stop'; $p = $env:LARP_PIPELINE_CACHE_DIR; if ($null -eq $p) { $p = Join-Path $env:LAUNCH_ROOT 'cache\pipelines' } else { $p = $p.Trim().Trim([char]34); if ([string]::IsNullOrWhiteSpace($p)) { Write-Host 'Refused, blank path'; exit 3 } }; if ($p -notmatch '^(?:[A-Za-z]:\\|\\\\[^\\]+\\[^\\]+)') { Write-Host ('Refused, not a full path: ' + $p); exit 3 }; try { $full = [IO.Path]::GetFullPath($p); $root = [IO.Path]::GetPathRoot($full); if ($full.TrimEnd('\') -ieq $root.TrimEnd('\')) { Write-Host ('Refused, a drive or share root: ' + $p); exit 3 }; $p = $full.TrimEnd('\') } catch { Write-Host ('Refused, not a valid path: ' + $p); exit 3 }; Write-Host ('Path: ' + $p); try { & ($env:LAUNCH_DEFENDER_OP + '-MpPreference') -ExclusionPath $p -ErrorAction Stop; $paths = (Get-MpPreference -ErrorAction Stop).ExclusionPath; $found = $false; foreach ($entry in $paths) { if ([string]::IsNullOrWhiteSpace([string]$entry)) { continue }; $candidate = [IO.Path]::GetFullPath([string]$entry).TrimEnd('\'); if ($candidate -ieq $p) { $found = $true; break } }; if ($env:LAUNCH_DEFENDER_OP -eq 'Add' -and -not $found) { throw 'Defender did not retain the requested exclusion' }; if ($env:LAUNCH_DEFENDER_OP -eq 'Remove' -and $found) { throw 'Defender still reports the removed exclusion' } } catch { Write-Host ('Defender change/read-back failed: ' + $_); exit 1 }"
set "RC=%ERRORLEVEL%"
if "%RC%"=="3" (
    echo.
    echo ERROR: Nothing was changed. The folder to exclude must be a full path such as
    echo D:\Larp\cache\pipelines, not a drive or share root. Check LARP_PIPELINE_CACHE_DIR.
    %LAUNCH_PAUSE%
    exit /b 3
)
if not "%RC%"=="0" (
    echo.
    echo ERROR: Windows Defender refused the change ^(code %RC%^). Is another antivirus managing it?
    %LAUNCH_PAUSE%
    exit /b %RC%
)
echo Done: %LAUNCH_DEFENDER_OP% exclusion applied.
echo.
%LAUNCH_PAUSE%
exit /b 0