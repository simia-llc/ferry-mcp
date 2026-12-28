@echo off
rem Build ferry-mcp.exe for 64-bit Windows (win-x64) as a release, and copy it to a folder.
rem Usage: publish.cmd <output folder>
rem It needs the Rust toolchain for x86_64-pc-windows-msvc and the Visual Studio C++ build tools ("Desktop development
rem with C++"), which bring the linker and the Windows SDK. Set CARGO to a cargo executable, or use cargo from PATH.
rem Set CARGO_TARGET_DIR to keep the build output outside this folder.
rem The versions come from Cargo.lock and the settings from Cargo.toml and .cargo\config.toml. The name of the folder
rem that holds the crates is replaced in the executable, so a build shows no path of the computer that made it.
setlocal
if "%~1"=="" (echo usage: publish.cmd ^<output folder^> & exit /b 2)
if "%CARGO%"=="" set CARGO=cargo
set CRATES=%CARGO_HOME%
if "%CRATES%"=="" set CRATES=%USERPROFILE%\.cargo
set TARGET=x86_64-pc-windows-msvc
set OUT=%~f1
cd /d "%~dp0"
if "%CARGO_TARGET_DIR%"=="" set CARGO_TARGET_DIR=%~dp0target
rem A RUSTFLAGS variable would replace the settings in .cargo\config.toml.
set RUSTFLAGS=
set CARGO_ENCODED_RUSTFLAGS=
"%CARGO%" build --release --locked --target %TARGET% --config "target.%TARGET%.rustflags=['--remap-path-prefix', '%CRATES%=/cargo']"
if errorlevel 1 exit /b 1
if not exist "%OUT%" mkdir "%OUT%"
copy /y "%CARGO_TARGET_DIR%\%TARGET%\release\ferry-mcp.exe" "%OUT%\ferry-mcp.exe" >nul
if errorlevel 1 (echo Copying ferry-mcp.exe to %OUT% failed. & exit /b 1)
