@echo off
setlocal EnableExtensions EnableDelayedExpansion
:: Sonara Windows CLI wrapper for hosts without Git Bash (e.g. Antigravity CLI).
set "HERE=%~dp0"
if "%HERE:~-1%"=="\" set "HERE=%HERE:~0,-1%"
for %%I in ("%HERE%\..") do set "PARENT=%%~fI"
if not defined PLUGIN_ROOT if not defined CLAUDE_PLUGIN_ROOT set "PLUGIN_ROOT=%PARENT%"

set "VER="
if exist "%HERE%\runtime-version" set /p VER=<"%HERE%\runtime-version"
if not defined VER (
    echo Sonara: cannot find bin\runtime-version. 1>&2
    exit /b 1
)
if not defined LOCALAPPDATA (
    echo Sonara: LOCALAPPDATA is not set. 1>&2
    exit /b 1
)

set "BASE=%LOCALAPPDATA%\Sonara"
set "ROOT=%BASE%\runtime"
call :parse_ver "%VER%" W1 W2 W3
set "BEST="
set "B1=-1"
set "B2=-1"
set "B3=-1"
if exist "%ROOT%" (
    for /d %%D in ("%ROOT%\*") do (
        if exist "%%~fD\sonara.exe" (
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

set "EXE=%ROOT%\%VER%\sonara.exe"
if defined BEST set "EXE=%ROOT%\%BEST%\sonara.exe"

if not exist "%EXE%" (
    if /i "%~1"=="uninstall" (
        echo Sonara's runtime %VER% is not installed: nothing to uninstall.
        exit /b 0
    )
    if /i "%~1"=="stop" (
        echo Sonara's runtime %VER% is not installed: nothing to stop.
        exit /b 0
    )
    echo Installing the Sonara runtime %VER%, about 15 MB, from GitHub...
    if not exist "%ROOT%" mkdir "%ROOT%" || exit /b 1
    set "LOCK=%ROOT%\.bootstrap.lock"
    mkdir "%LOCK%" 2>nul
    set "PSModulePath="
    powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%HERE%\sonara-bootstrap.ps1" -Version "%VER%" -Lock "%LOCK%" -NoStart
    if not exist "%EXE%" (
        echo Sonara: the runtime could not be installed; see %%LOCALAPPDATA%%\Sonara\logs\bootstrap.log. 1>&2
        exit /b 1
    )
)

"%EXE%" %*
exit /b %ERRORLEVEL%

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
