@echo off
rem ====================================================================
rem  Shared launcher used by the 3-/4-/5-Play-*.bat files.
rem  Usage: _larp-launch.bat <series-s|series-x> <kbm|xbox|ps>
rem
rem  Exit codes:
rem    0   game exited normally (larp.exe's own code is passed through)
rem    2   bad arguments (the wrapper .bat is broken)
rem    10  game-dir.txt missing or empty   -> run 1-Select-Game-Folder.bat
rem    11  game_scarlett_master.exe not found in the saved folder
rem    12  bin\larp.exe not found
rem    13  could not create data/logs/mods folders
rem  (14 is used by the wrappers when this file itself is missing.)
rem
rem  Paths are echoed inside quotes so an & or ^ in them is not executed.
rem  No parenthesised blocks surround paths on purpose: a path such as
rem  "C:\Program Files (x86)\..." would close the block early.
rem ====================================================================
setlocal DisableDelayedExpansion
set "LAUNCH_PAUSE=pause"
setlocal EnableDelayedExpansion
if "!LAUNCH_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal
set "LAUNCH_NOPAUSE="
set "LARP_NOPAUSE="
set "LAUNCH_ROOT=%~dp0"
if "%LAUNCH_ROOT:~-1%"=="\" set "LAUNCH_ROOT=%LAUNCH_ROOT:~0,-1%"
if /i "%~1"=="--load-game-dir" goto :load_game_dir_only

set "LAUNCH_CONSOLE_ARG=%~1"
set "LAUNCH_MODE_ARG=%~2"

if /i "%LAUNCH_CONSOLE_ARG%"=="series-s" goto :console_s
if /i "%LAUNCH_CONSOLE_ARG%"=="series-x" goto :console_x
echo ERROR: unknown console "%LAUNCH_CONSOLE_ARG%" - expected series-s or series-x.
exit /b 2
:console_s
set "LAUNCH_CONSOLE_LABEL=Series S"
set "LAUNCH_CONSOLE_TAG=seriess"
goto :mode
:console_x
set "LAUNCH_CONSOLE_LABEL=Series X"
set "LAUNCH_CONSOLE_TAG=seriesx"

:mode
if /i "%LAUNCH_MODE_ARG%"=="kbm" goto :mode_kbm
if /i "%LAUNCH_MODE_ARG%"=="xbox" goto :mode_xbox
if /i "%LAUNCH_MODE_ARG%"=="ps" goto :mode_ps
echo ERROR: unknown mode "%LAUNCH_MODE_ARG%" - expected kbm, xbox or ps.
exit /b 2

:mode_kbm
set "LAUNCH_MODE_LABEL=Keyboard + Mouse"
set "LAUNCH_MODE_DESC=Keyboard + Mouse (PC key prompts, direct 1:1 mouse, keyboard driving)"
set "LAUNCH_MODE_TAG=kbm"
set "LARP_CONTROLS=mnk"
set "LARP_PROMPTS=keys"
set "LARP_MOUSE_CAMERA=direct"
set "LARP_KEYBOARD_DRIVING=1"
set "LARP_VEHICLE_AUTO_CENTER=0"
goto :checks
:mode_xbox
set "LAUNCH_MODE_LABEL=Xbox Gamepad"
set "LAUNCH_MODE_DESC=Xbox Gamepad (A/B/X/Y prompts, mouse cursor free)"
set "LAUNCH_MODE_TAG=xbox"
set "LARP_CONTROLS=pad"
set "LARP_PROMPTS=xbox"
set "LARP_KEYBOARD_DRIVING=0"
goto :checks
:mode_ps
set "LAUNCH_MODE_LABEL=PlayStation DualSense/DS4"
set "LAUNCH_MODE_DESC=PlayStation Gamepad (Cross/Circle/Square/Triangle + DualSense triggers)"
set "LAUNCH_MODE_TAG=ps"
set "LARP_CONTROLS=pad"
set "LARP_PROMPTS=playstation"
set "LARP_DS_TRIGGERS=1"
set "LARP_KEYBOARD_DRIVING=0"

:checks
title LarpCity - %LAUNCH_CONSOLE_LABEL% (%LAUNCH_MODE_LABEL%)

call :read_game_dir
if errorlevel 12 goto :fail11
if errorlevel 11 goto :fail10b
if errorlevel 10 goto :fail10a
set "LARP_GAME_DIR=%LAUNCH_GAME_DIR%"
if not exist "%LAUNCH_ROOT%\bin\larp.exe" goto :fail12

for %%D in (data logs mods) do call :mk "%%D"
if defined LAUNCH_MK_FAILED goto :fail13

if not defined LARP_DATA_DIR set "LARP_DATA_DIR=%LAUNCH_ROOT%\data"
set "LARP_DLSS_PATH=%LAUNCH_ROOT%\bin\dlss"
set "LARP_FSR_PATH=%LAUNCH_ROOT%\bin\fsr"
set "LARP_SHADER_REPLACE=%LAUNCH_ROOT%\bin\shader-replace"
set "LARP_CONTROLS_INI=%LAUNCH_ROOT%\controls.ini"
set "LARP_DISPLAY_MODE=borderless"
set "LARP_PRELOAD_THREADS=high"
set "LAUNCH_LOG_PREFIX=larp-%LAUNCH_CONSOLE_TAG%-%LAUNCH_MODE_TAG%"

echo Starting Larp (%LAUNCH_CONSOLE_LABEL%, %LAUNCH_MODE_LABEL%)...
echo Mode:     %LAUNCH_MODE_DESC%
setlocal EnableDelayedExpansion
echo( Game:     "!LAUNCH_GAME_DIR!"
echo( Data:     "!LARP_DATA_DIR!"
if defined LARP_CACHE_DIR goto :show_cache
echo Cache:    resolved by larp.exe; see logs\play.log
goto :cache_shown
:show_cache
echo( Cache:    "!LARP_CACHE_DIR!"
:cache_shown
echo In-game:  F10 = Settings, F9 = Overlay, F7 = 1st-Person, Alt+Enter = Fullscreen
echo.
endlocal

rem Runs logged; keeps the newest 30 logs of this console+mode.
pushd "%LAUNCH_ROOT%"
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "$dir = Join-Path $env:LAUNCH_ROOT 'logs'; Get-ChildItem -LiteralPath $dir -File -Filter ($env:LAUNCH_LOG_PREFIX + '-*.log') -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -Skip 29 | Remove-Item -Force -ErrorAction SilentlyContinue; $log = Join-Path $dir ($env:LAUNCH_LOG_PREFIX + ('-{0:yyyyMMdd-HHmmss}.log' -f (Get-Date))); Write-Host ('Log: ' + $log); & (Join-Path $env:LAUNCH_ROOT 'bin\larp.exe') run $env:LAUNCH_GAME_EXE --console $env:LAUNCH_CONSOLE_ARG --execute 2>&1 | ForEach-Object { $_.ToString() } | Tee-Object -LiteralPath $log; exit $LASTEXITCODE"
set "RC=%ERRORLEVEL%"
popd

set "LAUNCH_RC=%RC%"
if "%LAUNCH_RC%"=="0" exit /b 0
echo.
echo larp.exe exited with code %LAUNCH_RC%.
echo Bundling logs for a bug report...
"%LAUNCH_ROOT%\bin\larp.exe" zip-logs
if errorlevel 1 echo WARNING: zip-logs failed; the original exit code is preserved.
echo See docs\troubleshooting-and-crashes.md and the newest file in "%LAUNCH_ROOT%\logs".
%LAUNCH_PAUSE%
exit /b %LAUNCH_RC%

:fail10a
echo ERROR: game-dir.txt not found!
echo Please run 1-Select-Game-Folder.bat first to choose your game folder.
%LAUNCH_PAUSE%
exit /b 10
:fail10b
echo ERROR: game-dir.txt is empty.
echo Please re-run 1-Select-Game-Folder.bat.
%LAUNCH_PAUSE%
exit /b 10
:fail11
echo ERROR: game_scarlett_master.exe not found at:
setlocal EnableDelayedExpansion
echo(   "!LAUNCH_GAME_EXE!"
endlocal
echo Please re-run 1-Select-Game-Folder.bat and pick the correct folder.
%LAUNCH_PAUSE%
exit /b 11
:fail12
echo ERROR: bin\larp.exe not found next to this launcher:
setlocal EnableDelayedExpansion
echo(   "!LAUNCH_ROOT!\bin\larp.exe"
endlocal
echo Copy ALL the .bat files into the root of the Larp folder, next to bin\.
%LAUNCH_PAUSE%
exit /b 12
:fail13
setlocal EnableDelayedExpansion
echo( ERROR: could not create a working folder under "!LAUNCH_ROOT!". Is it read-only?
endlocal
%LAUNCH_PAUSE%
exit /b 13

:mk
if not exist "%LAUNCH_ROOT%\%~1\" mkdir "%LAUNCH_ROOT%\%~1" 2>nul
if not exist "%LAUNCH_ROOT%\%~1\" set "LAUNCH_MK_FAILED=1"
exit /b 0

:read_game_dir
if not exist "%LAUNCH_ROOT%\game-dir.txt" exit /b 10
set "LAUNCH_GAME_DIR="
rem game-dir.txt is UTF-8 (written by 1-Select-Game-Folder.bat): read it with code page
rem 65001 so non-ASCII folders survive, then restore the console's code page.
set "LAUNCH_OLD_CP="
for /f "tokens=2 delims=:." %%c in ('chcp') do set /a "LAUNCH_OLD_CP=%%c"
chcp 65001 >nul
set /p "LAUNCH_GAME_DIR="<"%LAUNCH_ROOT%\game-dir.txt"
if defined LAUNCH_OLD_CP chcp %LAUNCH_OLD_CP% >nul
if not defined LAUNCH_GAME_DIR exit /b 11
set "LAUNCH_GAME_DIR=%LAUNCH_GAME_DIR:"=%"
if "%LAUNCH_GAME_DIR:~-1%"=="\" set "LAUNCH_GAME_DIR=%LAUNCH_GAME_DIR:~0,-1%"
set "LAUNCH_GAME_EXE=%LAUNCH_GAME_DIR%\game_scarlett_master.exe"
if exist "%LAUNCH_GAME_EXE%" exit /b 0

rem A hand-made game-dir.txt may use the system ANSI code page instead of UTF-8.
set "LAUNCH_ANSI_CP="
for /f "tokens=3" %%a in ('reg query "HKLM\SYSTEM\CurrentControlSet\Control\Nls\CodePage" /v ACP 2^>nul') do set "LAUNCH_ANSI_CP=%%a"
set "LAUNCH_GAME_DIR="
if defined LAUNCH_ANSI_CP chcp %LAUNCH_ANSI_CP% >nul
set /p "LAUNCH_GAME_DIR="<"%LAUNCH_ROOT%\game-dir.txt"
if defined LAUNCH_OLD_CP chcp %LAUNCH_OLD_CP% >nul
if not defined LAUNCH_GAME_DIR exit /b 11
set "LAUNCH_GAME_DIR=%LAUNCH_GAME_DIR:"=%"
if "%LAUNCH_GAME_DIR:~-1%"=="\" set "LAUNCH_GAME_DIR=%LAUNCH_GAME_DIR:~0,-1%"
set "LAUNCH_GAME_EXE=%LAUNCH_GAME_DIR%\game_scarlett_master.exe"
if exist "%LAUNCH_GAME_EXE%" exit /b 0
exit /b 12
rem end game-dir reader

:load_game_dir_only
call :read_game_dir
if errorlevel 1 goto :load_game_dir_failed
endlocal & set "LARP_GAME_DIR=%LAUNCH_GAME_DIR%" & exit /b 0
:load_game_dir_failed
endlocal & exit /b 1
