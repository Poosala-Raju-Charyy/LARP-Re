@echo off
setlocal DisableDelayedExpansion
set "LAUNCH_PAUSE=pause"
setlocal EnableDelayedExpansion
if "!LARP_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal
set "LARP_NOPAUSE="
title Larp - Optional: exclude the pipeline cache from Windows Defender (Run as Administrator)
set "LARP_ROOT=%~dp0"
if "%LARP_ROOT:~-1%"=="\" set "LARP_ROOT=%LARP_ROOT:~0,-1%"
if not defined LARP_DATA_DIR set "LARP_DATA_DIR=%LARP_ROOT%\data"
set "LAUNCH_ROOT=%LARP_ROOT%"
set "LARP_ROOT="
set "LAUNCH_PIPELINES="
set "LARP_OLD_CP="
for /f "tokens=2 delims:." %%c in ('chcp') do set /a "LARP_OLD_CP=%%c"
chcp 65001 >nul
for /f "delims=" %%A in ('"%LAUNCH_ROOT%\bin\larp.exe" config --get pipelines 2^>nul') do set "LAUNCH_PIPELINES=%%A"
if defined LARP_OLD_CP chcp %LARP_OLD_CP% >nul
set "LARP_OLD_CP="
if defined LAUNCH_PIPELINES goto :pipelines_resolved
echo ERROR: Could not resolve Larp's pipeline cache directory.
echo Check that "%LAUNCH_ROOT%\bin\larp.exe" exists and that the configured paths are valid.
%LAUNCH_PAUSE%
exit /b 1
:pipelines_resolved
if /i "%LAUNCH_PIPELINES:~0,8%"=="\\?\UNC\" set "LAUNCH_PIPELINES=\\%LAUNCH_PIPELINES:~8%"
if /i "%LAUNCH_PIPELINES:~0,4%"=="\\?\" set "LAUNCH_PIPELINES=%LAUNCH_PIPELINES:~4%"
if exist "%LAUNCH_PIPELINES%" goto :pipelines_found
echo ERROR: Pipeline cache folder not found:
setlocal EnableDelayedExpansion
echo(  !LAUNCH_PIPELINES!
endlocal
echo Launch Larp once normally before adding a Defender exclusion.
%LAUNCH_PAUSE%
exit /b 1
:pipelines_found
rem larp.exe resolves the active cache path, including settings and environment overrides.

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
setlocal EnableDelayedExpansion
echo(   !LAUNCH_PIPELINES!
endlocal
echo  The path is resolved by larp.exe config --get pipelines.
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
set "PIPELINES=%LAUNCH_PIPELINES%"
powershell -NoProfile -Command "$ErrorActionPreference = 'Stop'; $p = $env:PIPELINES; if ([string]::IsNullOrWhiteSpace([string]$p)) { $p = $env:LAUNCH_PIPELINES; $env:PIPELINES = $p }; if ($null -eq $p) { Write-Host 'Refused, unresolved pipeline path'; exit 3 } else { $p = $p.Trim().Trim([char]34); if ([string]::IsNullOrWhiteSpace($p)) { Write-Host 'Refused, blank path'; exit 3 } }; if ($p -notmatch '^(?:[A-Za-z]:\\|\\\\[^\\]+\\[^\\]+)') { Write-Host ('Refused, not a full path: ' + $p); exit 3 }; try { $full = [IO.Path]::GetFullPath($p); $root = [IO.Path]::GetPathRoot($full); if ($full.TrimEnd('\') -ieq $root.TrimEnd('\')) { Write-Host ('Refused, a drive or share root: ' + $p); exit 3 }; $env:PIPELINES = $full.TrimEnd('\') } catch { Write-Host ('Refused, not a valid path: ' + $p); exit 3 }; Write-Host ('Path: ' + $env:PIPELINES); try { Add-MpPreference -ExclusionPath $env:PIPELINES -ErrorAction Stop; $paths = (Get-MpPreference -ErrorAction Stop).ExclusionPath; $found = $false; foreach ($entry in $paths) { if ([string]::IsNullOrWhiteSpace([string]$entry)) { continue }; if ([string]$entry -match '[*?]') { continue }; $candidate = $null; try { $candidate = [IO.Path]::GetFullPath([string]$entry) } catch { continue }; $candidate = $candidate.TrimEnd('\'); if ($candidate -ieq $env:PIPELINES) { $found = $true; break } }; if (-not $found) { throw 'Defender did not retain the requested exclusion' } } catch { Write-Host ('Defender change/read-back failed: ' + $_); exit 1 }"
set "RC=%ERRORLEVEL%"
goto :defender_done
:remove
set "LAUNCH_DEFENDER_OP=Remove"
set "PIPELINES=%LAUNCH_PIPELINES%"
powershell -NoProfile -Command "$ErrorActionPreference = 'Stop'; $p = $env:PIPELINES; if ([string]::IsNullOrWhiteSpace([string]$p)) { $p = $env:LAUNCH_PIPELINES; $env:PIPELINES = $p }; if ($null -eq $p) { Write-Host 'Refused, unresolved pipeline path'; exit 3 } else { $p = $p.Trim().Trim([char]34); if ([string]::IsNullOrWhiteSpace($p)) { Write-Host 'Refused, blank path'; exit 3 } }; if ($p -notmatch '^(?:[A-Za-z]:\\|\\\\[^\\]+\\[^\\]+)') { Write-Host ('Refused, not a full path: ' + $p); exit 3 }; try { $full = [IO.Path]::GetFullPath($p); $root = [IO.Path]::GetPathRoot($full); if ($full.TrimEnd('\') -ieq $root.TrimEnd('\')) { Write-Host ('Refused, a drive or share root: ' + $p); exit 3 }; $env:PIPELINES = $full.TrimEnd('\') } catch { Write-Host ('Refused, not a valid path: ' + $p); exit 3 }; Write-Host ('Path: ' + $env:PIPELINES); try { Remove-MpPreference -ExclusionPath $env:PIPELINES -ErrorAction Stop; $paths = (Get-MpPreference -ErrorAction Stop).ExclusionPath; $found = $false; foreach ($entry in $paths) { if ([string]::IsNullOrWhiteSpace([string]$entry)) { continue }; if ([string]$entry -match '[*?]') { continue }; $candidate = $null; try { $candidate = [IO.Path]::GetFullPath([string]$entry) } catch { continue }; $candidate = $candidate.TrimEnd('\'); if ($candidate -ieq $env:PIPELINES) { $found = $true; break } }; if ($found) { throw 'Defender still reports the removed exclusion' } } catch { Write-Host ('Defender change/read-back failed: ' + $_); exit 1 }"
set "RC=%ERRORLEVEL%"
:defender_done
set "PIPELINES="
if "%RC%"=="3" (
    echo.
    echo ERROR: Nothing was changed. The folder to exclude must be a full path such as
    echo Check that the resolved pipeline folder is a full path, not a drive or share root.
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