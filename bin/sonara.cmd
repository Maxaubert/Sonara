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
:: A runtime that lost sonarad.exe cannot run: it is installed again.
call :pick sonara.exe sonarad.exe
set "EXE=%ROOT%\%VER%\sonara.exe"
if defined BEST (
    set "EXE=%ROOT%\!BEST!\sonara.exe"
    goto :run
)
if /i "%~1"=="uninstall" goto :off
if /i "%~1"=="stop" goto :off

:install
echo Installing the Sonara runtime %VER%, about 15 MB, from GitHub...
set "PSModulePath="
powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%HERE%\sonara-bootstrap-once.ps1" -Version "%VER%" -Wait
if errorlevel 1 goto :not_installed
if not exist "%EXE%" goto :not_installed

:run
"%EXE%" %*
exit /b %ERRORLEVEL%

:not_installed
echo Sonara: the runtime could not be installed in "%ROOT%"; see the log in %%LOCALAPPDATA%%\Sonara\logs\bootstrap.log. 1>&2
exit /b 1

:: stop and uninstall do not install a missing runtime: an older one (a plugin
:: update that is not installed yet) does them, and without one Sonara only
:: stays off. A runtime that lost only sonara.exe (antivirus) can still run, and
:: nothing else can end it: the install brings sonara.exe back.
:off
set "W1=0"
set "W2=0"
set "W3=0"
call :pick sonara.exe sonara.exe
if defined BEST (
    set "EXE=%ROOT%\!BEST!\sonara.exe"
    goto :run
)
set "HOME_DIR=%SONARA_HOME%"
if not defined HOME_DIR set "HOME_DIR=%BASE%"
if not exist "%HOME_DIR%" mkdir "%HOME_DIR%"
type nul >"%HOME_DIR%\stopped" || exit /b 1
call :pick sonarad.exe sonarad.exe
if defined BEST goto :install
echo Sonara's runtime %VER% is not installed: nothing to %~1. It stays off until it is started again.
exit /b 0

:: BEST: the newest version folder in ROOT, not older than W1.W2.W3, that
:: holds the files %1 and %2. Not defined when there is none.
:pick
set "BEST="
set "B1=-1"
set "B2=-1"
set "B3=-1"
if not exist "%ROOT%" exit /b 0
if not defined W1 exit /b 0
for /d %%D in ("%ROOT%\*") do (
    if exist "%%~fD\%~1" if exist "%%~fD\%~2" (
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
