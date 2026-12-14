@echo off
setlocal DisableDelayedExpansion
set "LAUNCH_PAUSE=pause"
setlocal EnableDelayedExpansion
if "!LAUNCH_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal
set "LAUNCH_NOPAUSE="
set "LARP_NOPAUSE="
title Larp - Safe Mode (Crash Recovery)
set "LARP_ROOT=%~dp0"
if "%LARP_ROOT:~-1%"=="\" set "LARP_ROOT=%LARP_ROOT:~0,-1%"

pushd "%LARP_ROOT%"
if errorlevel 1 goto :root_error
if not exist "_larp-launch.bat" (
    popd
    echo ERROR: _larp-launch.bat is missing next to this file. Copy ALL the .bat files.
    %LAUNCH_PAUSE%
    exit /b 14
)
call _larp-launch.bat --load-game-dir
set "LAUNCH_GAME_DIR_RC=%ERRORLEVEL%"
popd
if not "%LAUNCH_GAME_DIR_RC%"=="0" goto :game_dir_error
set "LARP_GAME_EXE=%LARP_GAME_DIR%\game_scarlett_master.exe"

if not exist "%LARP_ROOT%\data" mkdir "%LARP_ROOT%\data"
if not exist "%LARP_ROOT%\logs" mkdir "%LARP_ROOT%\logs"

if not defined LARP_DATA_DIR set "LARP_DATA_DIR=%LARP_ROOT%\data"
set "LARP_DLSS_PATH=%LARP_ROOT%\bin\dlss"
set "LARP_FSR_PATH=%LARP_ROOT%\bin\fsr"
set "LARP_SHADER_REPLACE=%LARP_ROOT%\bin\shader-replace"
set "LARP_DISPLAY_MODE=borderless"
set "LARP_PRELOAD_THREADS=high"

rem Safe Mode suppresses larp's mod loader and MFG Unlocker loader, not
rem every third-party DLL Windows can load: a winmm.dll proxy beside
rem larp.exe can still be loaded by NVIDIA's API even with the mod loader
rem off. Remove that file if it is the suspect.
rem larp also writes a crash marker before it starts the title; a forced
rem termination makes the next start of the same executable try Safe Mode
rem once. An updated executable clears the stale marker.
echo Starting Larp normally first. If it exits with an error, it is started
echo once more in Safe Mode (no mods, no MFG Unlocker, no frame generation,
echo windowed, a separate pipeline cache, conservative budgets).
setlocal EnableDelayedExpansion
echo( Game:     "!LARP_GAME_DIR!"
echo( Data:     "!LARP_DATA_DIR!"
if defined LARP_CACHE_DIR goto :larp_show_cache
echo Cache:    resolved by larp.exe; see logs\play.log
goto :larp_cache_shown
:larp_show_cache
echo( Cache:    "!LARP_CACHE_DIR!"
:larp_cache_shown
echo( Logs:     "!LARP_ROOT!\logs"
endlocal
echo.

pushd "%LARP_ROOT%"
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$log = Join-Path (Join-Path $env:LARP_ROOT 'logs') ('larp-recovery-first-{0:yyyyMMdd-HHmmss}.log' -f (Get-Date)); Write-Host ('Log: ' + $log); & (Join-Path $env:LARP_ROOT 'bin\larp.exe') run $env:LARP_GAME_EXE --execute 2>&1 | ForEach-Object { $_.ToString() } | Tee-Object -FilePath $log; exit $LASTEXITCODE"
set "RC=%ERRORLEVEL%"
popd

if "%RC%"=="0" goto done

echo.
echo Larp exited with %RC%. Relaunching once in Safe Mode...
echo Use the SAFE MODE lines at the top of the log for the report.
echo.
set "LARP_SAFE_MODE=1"
pushd "%LARP_ROOT%"
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$log = Join-Path (Join-Path $env:LARP_ROOT 'logs') ('larp-recovery-safe-{0:yyyyMMdd-HHmmss}.log' -f (Get-Date)); Write-Host ('Safe Mode log: ' + $log); & (Join-Path $env:LARP_ROOT 'bin\larp.exe') run $env:LARP_GAME_EXE --execute 2>&1 | ForEach-Object { $_.ToString() } | Tee-Object -FilePath $log; exit $LASTEXITCODE"
set "RC=%ERRORLEVEL%"
popd

if not "%RC%"=="0" (
    echo.
    echo Safe Mode also exited with %RC%.
    setlocal EnableDelayedExpansion
    echo( Logs are in: "!LARP_ROOT!\logs"
    echo( Report the first SAFE MODE lines and the crash address from:
    echo(   "!LARP_DATA_DIR!\7952987A\crashes.log"
    endlocal
    echo or run: bin\larp.exe zip-logs
)

:done
if not "%RC%"=="0" %LAUNCH_PAUSE%
exit /b %RC%

:root_error
setlocal EnableDelayedExpansion
echo( ERROR: Could not enter the launcher folder "!LARP_ROOT!".
endlocal
%LAUNCH_PAUSE%
exit /b 14

:game_dir_error
echo ERROR: game-dir.txt is missing or does not point to game_scarlett_master.exe.
echo Please run 1-Select-Game-Folder.bat and choose the game folder again.
%LAUNCH_PAUSE%
exit /b 11
