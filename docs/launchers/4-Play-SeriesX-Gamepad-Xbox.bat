@echo off
setlocal DisableDelayedExpansion
set "LAUNCH_PAUSE=pause"
setlocal EnableDelayedExpansion
if "!LAUNCH_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal
set "LARP_NOPAUSE="
rem Thin wrapper: all logic lives in _larp-launch.bat (copy it next to this file).
pushd "%~dp0"
if errorlevel 1 (
    echo ERROR: Could not enter the launcher folder.
    %LAUNCH_PAUSE%
    exit /b 14
)
if not exist "_larp-launch.bat" (
    popd
    echo ERROR: _larp-launch.bat is missing next to this file. Copy ALL the .bat files.
    %LAUNCH_PAUSE%
    exit /b 14
)
call _larp-launch.bat series-x xbox
set "LAUNCH_RC=%ERRORLEVEL%"
popd
exit /b %LAUNCH_RC%
