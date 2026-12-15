@echo off
setlocal DisableDelayedExpansion
set "LAUNCH_PAUSE=pause"
setlocal EnableDelayedExpansion
if "!LAUNCH_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal
set "LAUNCH_NOPAUSE="
set "LARP_NOPAUSE="
title Larp - Step 1: Select Game Folder
set "LAUNCH_ROOT=%~dp0"
if "%LAUNCH_ROOT:~-1%"=="\" set "LAUNCH_ROOT=%LAUNCH_ROOT:~0,-1%"

echo ====================================================================
echo  STEP 1: Select the folder containing game_scarlett_master.exe
echo ====================================================================
echo.
powershell.exe -NoProfile -ExecutionPolicy Bypass -STA -Command "Add-Type -AssemblyName System.Windows.Forms; $dlg = New-Object System.Windows.Forms.FolderBrowserDialog; $dlg.Description = 'Select the game folder containing game_scarlett_master.exe'; $dlg.ShowNewFolderButton = $false; if ($dlg.ShowDialog() -eq 'OK') { $sel = $dlg.SelectedPath.TrimEnd('\'); if (Test-Path -LiteralPath (Join-Path $sel 'game_scarlett_master.exe')) { [IO.File]::WriteAllText((Join-Path $env:LAUNCH_ROOT 'game-dir.txt'), $sel + \"`r`n\", [Text.UTF8Encoding]::new($false)); Write-Host ('OK! Saved game folder: ' + $sel) -ForegroundColor Green } else { Write-Host ('ERROR: game_scarlett_master.exe not found in: ' + $sel) -ForegroundColor Red; exit 1 } } else { Write-Host 'Cancelled.' -ForegroundColor Yellow; exit 2 }"
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" (
    echo.
    echo You can also create game-dir.txt manually in this folder with the full path to the game folder.
)
echo.
%LAUNCH_PAUSE%
rem Exit codes: 0 saved, 1 exe not found in the chosen folder, 2 cancelled.
exit /b %RC%
