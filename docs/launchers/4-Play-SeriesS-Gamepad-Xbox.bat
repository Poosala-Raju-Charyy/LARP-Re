@echo off
setlocal DisableDelayedExpansion
set "LAUNCH_PAUSE=pause"
setlocal EnableDelayedExpansion
if "!LARP_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal
rem Thin wrapper: all logic lives in _larp-launch.bat (copy it next to this file).
if not exist "%~dp0_larp-launch.bat" (
    echo ERROR: _larp-launch.bat is missing next to this file. Copy ALL the .bat files.
    %LAUNCH_PAUSE%
    exit /b 14
)
call "%~dp0_larp-launch.bat" series-s xbox
exit /b %ERRORLEVEL%
