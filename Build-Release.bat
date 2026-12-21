@echo off
setlocal
cd /d "%~dp0"
call "%~dp0msvc-env.bat"
rem Release build. Skia's prebuilt library needs the DLL C++ runtime (there is no static
rem one), so the installer ships msvcp140 / vcruntime140 next to the exe. A bare exe
rem without them does not start on PCs without the Visual C++ Redistributable, which is
rem why there is no portable exe any more.
set RUSTFLAGS=
cargo build --release
if errorlevel 1 goto end
echo.
echo Done: target\release\SimplePlayer.exe

rem The C++ runtime DLLs for the installer, from this Visual Studio's redistributable
if not exist vendor\crt mkdir vendor\crt
del /q vendor\crt\*.dll 2>nul
for /d %%d in ("%VCToolsRedistDir%x64\Microsoft.VC*.CRT") do (
  for %%f in (msvcp140.dll vcruntime140.dll vcruntime140_1.dll) do copy /y "%%d\%%f" vendor\crt\ >nul
)
if not exist vendor\crt\msvcp140.dll (
  echo C++ runtime DLLs not found under "%VCToolsRedistDir%" - can't build the installer
  goto end
)
echo C++ runtime: vendor\crt

rem FFmpeg for the installer: the decode-only LGPL build from tools\ffmpeg-lite (see its
rem README) goes in vendor\ffmpeg.exe. Without it the installer is built without FFmpeg.
if exist vendor\ffmpeg.exe (
  copy /y tools\ffmpeg-lite\FFmpeg-LICENSE.txt vendor\FFmpeg-LICENSE.txt >nul
  echo FFmpeg: bundled into the installer
) else (
  echo FFmpeg: vendor\ffmpeg.exe not found - installer without FFmpeg ^(see tools\ffmpeg-lite\README.md^)
)

rem Installer (needs NSIS: https://nsis.sourceforge.io)
for /f "tokens=2 delims== " %%v in ('findstr /b "version" Cargo.toml') do set VER=%%~v
set MAKENSIS=
where makensis >nul 2>nul && set MAKENSIS=makensis
if not defined MAKENSIS if exist "%ProgramFiles(x86)%\NSIS\makensis.exe" set MAKENSIS="%ProgramFiles(x86)%\NSIS\makensis.exe"
if not defined MAKENSIS if exist "%ProgramFiles%\NSIS\makensis.exe" set MAKENSIS="%ProgramFiles%\NSIS\makensis.exe"
if not defined MAKENSIS (
  echo NSIS not found - skipping the installer. Install NSIS to also build dist\SimplePlayer-Setup-%VER%.exe
  explorer /select,"%~dp0target\release\SimplePlayer.exe"
  goto end
)
%MAKENSIS% /V2 /DVERSION=%VER% installer\SimplePlayer.nsi
if errorlevel 1 goto end
echo.
echo Done: dist\SimplePlayer-Setup-%VER%.exe
explorer /select,"%~dp0dist\SimplePlayer-Setup-%VER%.exe"
:end
pause
