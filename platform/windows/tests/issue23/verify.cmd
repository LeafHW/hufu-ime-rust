@echo off
setlocal
if "%~2"=="" (
  echo Usage: verify.cmd ^<absolute private feature-built DLL^> ^<new output directory^>
  exit /b 2
)
if not exist "%~f1" exit /b 2
if exist "%~f2" (
  echo Use a new directory for test binaries and private logs.
  exit /b 2
)
set "out=%~f2"
mkdir "%out%"
if errorlevel 1 exit /b 1
pushd "%out%"
if errorlevel 1 exit /b 1
cl /nologo /std:c17 /W3 /MT /O2 "%~dp0host.c" /Fe:host.exe /link user32.lib ole32.lib imm32.lib uuid.lib >cc.txt 2>&1
if errorlevel 1 exit /b 1
cl /nologo /W3 /MT /LD "%~dp0attach_failure.c" /Fe:attach_failure.dll >>cc.txt 2>&1
if errorlevel 1 exit /b 1
cl /nologo /EHsc /W3 /MT /O2 "%~dp0normal-input.cpp" /Fe:normal-input.exe /link user32.lib >>cc.txt 2>&1
if errorlevel 1 exit /b 1
copy /y "%~f1" issue23_fixture.dll >nul
if errorlevel 1 exit /b 1
set "TMP=%out%"
set "TEMP=%out%"
host.exe "%out%\issue23_fixture.dll" "%out%\attach_failure.dll" >run.txt 2>&1
set "verify_status=%errorlevel%"
type run.txt
popd
exit /b %verify_status%
