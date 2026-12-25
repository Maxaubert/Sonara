@echo off
setlocal EnableExtensions EnableDelayedExpansion
:: Sonara Windows hook launcher for cmd.exe hosts such as Antigravity CLI (agy).
:: Runs the newest installed runtime >= bin\runtime-version with zero bash/WSL
:: overhead. Always exits 0; prints {} for --host agy when no runtime ran yet.
set "HERE=%~dp0"
if "%HERE:~-1%"=="\" set "HERE=%HERE:~0,-1%"
set "VER="
if exist "%HERE%\runtime-version" set /p VER=<"%HERE%\runtime-version"

set "IS_AGY="
set "AGY_REPLY={}"
if /i "%~1"=="--host" if /i "%~2"=="agy" (
    set "IS_AGY=1"
    if /i "%~3"=="PreToolUse" set "AGY_REPLY={"decision":"allow"}"
)
if /i "%~1"=="--host=agy" (
    set "IS_AGY=1"
    if /i "%~2"=="PreToolUse" set "AGY_REPLY={"decision":"allow"}"
)

if not defined VER goto :finish
if not defined LOCALAPPDATA goto :finish

set "BASE=%LOCALAPPDATA%\Sonara"
set "ROOT=%BASE%\runtime"
call :parse_ver "%VER%" W1 W2 W3
if not defined W1 goto :finish

set "BEST="
set "B1=-1"
set "B2=-1"
set "B3=-1"
if exist "%ROOT%" (
    for /d %%D in ("%ROOT%\*") do (
        if exist "%%~fD\sonara-hook.exe" if exist "%%~fD\sonarad.exe" (
            call :parse_ver "%%~nxD" C1 C2 C3
            if defined C1 (
                call :ge !C1! !C2! !C3! !W1! !W2! !W3! OK_W
                if defined OK_W (
                    call :ge !C1! !C2! !C3! !B1! !B2! !B3! OK_B
                    if defined OK_B (
                        set "BEST=%%~nxD"
                        set "B1=!C1!"
                        set "B2=!C2!"
                        set "B3=!C3!"
                    )
                )
            )
        )
    )
)

if defined BEST (
    if defined SONARA_RUNTIME_ARGS (
        set "SONARA_RUNTIME_ARGS=--standalone %SONARA_RUNTIME_ARGS%"
    ) else (
        set "SONARA_RUNTIME_ARGS=--standalone"
    )
    "%ROOT%\%BEST%\sonara-hook.exe" %*
    exit /b 0
)

:: Runtime not installed yet: start the background bootstrap once, unless
:: stopped. bin\sonara-bootstrap-once.ps1 holds the lock and back-off rules and
:: starts it without this hook's handles, so the host never waits for it.
set "HOME_DIR=%SONARA_HOME%"
if not defined HOME_DIR set "HOME_DIR=%BASE%"
if exist "%HOME_DIR%\stopped" goto :finish
set "PSModulePath="
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%HERE%\sonara-bootstrap-once.ps1" -Version "%VER%" <nul >nul 2>&1

:finish
if defined IS_AGY echo !AGY_REPLY!
exit /b 0

:parse_ver
set "%~2="
set "%~3="
set "%~4="
for /f "tokens=1,2,3,4 delims=." %%a in ("%~1") do (
    if "%%d"=="" if not "%%c"=="" (
        call :is_num "%%a" && call :is_num "%%b" && call :is_num "%%c" && (
            set "%~2=%%a"
            set "%~3=%%b"
            set "%~4=%%c"
        )
    )
)
exit /b 0

:is_num
set "NUM_VAL=%~1"
if not defined NUM_VAL exit /b 1
for /f "delims=0123456789" %%x in ("%NUM_VAL%") do exit /b 1
exit /b 0

:ge
set "%~7="
if %~1 gtr %~4 (set "%~7=1"& exit /b 0)
if %~1 lss %~4 exit /b 0
if %~2 gtr %~5 (set "%~7=1"& exit /b 0)
if %~2 lss %~5 exit /b 0
if %~3 geq %~6 set "%~7=1"
exit /b 0
