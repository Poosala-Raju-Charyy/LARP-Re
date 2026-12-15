@echo off
setlocal DisableDelayedExpansion
set "LAUNCH_PAUSE=pause"
setlocal EnableDelayedExpansion
if "!LAUNCH_NOPAUSE!"=="1" (endlocal & set "LAUNCH_PAUSE=rem") else endlocal
set "LAUNCH_NOPAUSE="
set "LARP_NOPAUSE="
title Larp - Step 2: Fix NVIDIA Shader Heap (Run as Administrator)
set "LAUNCH_ROOT=%~dp0"
if "%LAUNCH_ROOT:~-1%"=="\" set "LAUNCH_ROOT=%LAUNCH_ROOT:~0,-1%"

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
echo  STEP 2: Set NVIDIA Driver Shader Heap for larp.exe (prevents 0x887A0005)
echo ====================================================================
echo.
echo  Choose your GPU VRAM size:
echo    [1] 2048 MiB - 12 GB+ VRAM (RTX 3060 12GB, 4070/4080/4090, 5070/5080/5090)
echo    [2] 1024 MiB -  8-10 GB VRAM (RTX 3070, 3080 10GB, 4060/4060 Ti 8GB)
echo.
choice /c 12 /n /m "Press 1 or 2: "
set "LAUNCH_CHOICE=%ERRORLEVEL%"
if "%LAUNCH_CHOICE%"=="1" goto :choose_2048
if "%LAUNCH_CHOICE%"=="2" goto :choose_1024
echo ERROR: No NVIDIA profile was changed because the choice result was invalid (code %LAUNCH_CHOICE%).
%LAUNCH_PAUSE%
exit /b 1
:choose_2048
set "HEAP_MB=2048"
goto :choice_done
:choose_1024
set "HEAP_MB=1024"
:choice_done

echo.
setlocal EnableDelayedExpansion
echo Applying NVIDIA profile (!HEAP_MB! MiB) to "!LAUNCH_ROOT!\bin\larp.exe"...
endlocal
if not exist "%LAUNCH_ROOT%\bin\larp.exe" (
    echo ERROR: bin\larp.exe not found. Copy ALL the .bat files into the root of the Larp folder.
    %LAUNCH_PAUSE%
    exit /b 12
)
"%LAUNCH_ROOT%\bin\larp.exe" nv-profile --mb %HEAP_MB%
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" (
    echo.
    echo ERROR: nv-profile failed with code %RC%. The shader heap was NOT changed.
    %LAUNCH_PAUSE%
    exit /b %RC%
)
echo.
echo Verifying current status:
set "VERIFY_FILE=%TEMP%\larp-nv-profile-%RANDOM%-%RANDOM%.txt"
"%LAUNCH_ROOT%\bin\larp.exe" nv-profile > "%VERIFY_FILE%" 2>&1
set "VERIFY_RC=%ERRORLEVEL%"
if not "%VERIFY_RC%"=="0" goto :verify_command_failed
findstr /i /l /c:"Larp (shader heap)" "%VERIFY_FILE%" | findstr /i /l /c:"shader heap %HEAP_MB% MiB" >nul
if errorlevel 1 goto :verify_mismatch
type "%VERIFY_FILE%"
del /q "%VERIFY_FILE%" >nul 2>&1
echo.
echo Done! The profile and %HEAP_MB% MiB shader heap were read back successfully.
echo Now launch one of the Play .bat files normally (NOT as administrator).
echo.
%LAUNCH_PAUSE%
exit /b 0

:verify_command_failed
type "%VERIFY_FILE%"
del /q "%VERIFY_FILE%" >nul 2>&1
echo ERROR: nv-profile read-back failed with code %VERIFY_RC%.
%LAUNCH_PAUSE%
exit /b %VERIFY_RC%

:verify_mismatch
type "%VERIFY_FILE%"
del /q "%VERIFY_FILE%" >nul 2>&1
echo ERROR: read-back did not confirm profile "Larp (shader heap)" with %HEAP_MB% MiB.
%LAUNCH_PAUSE%
exit /b 1
