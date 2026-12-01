@echo off
rem Project-local cargo wrapper (pure ASCII so cmd.exe under GBK/CP936 parses cleanly).
rem
rem Uses an isolated CARGO_HOME (official sparse crates.io) and ASCII CARGO_TARGET_DIR
rem so non-ASCII workspace paths do not break GNU ld, without modifying global config.
rem
rem Usage:
rem   cargo.cmd test --workspace --offline
rem   cargo.cmd fetch
rem   cargo.cmd run -p demo
setlocal
if not defined CARGO_HOME set "CARGO_HOME=E:\cordis-cache\cargo-home"
if not exist "%CARGO_HOME%" mkdir "%CARGO_HOME%"
rem Redirect target and temp dirs to ASCII paths on E: for GNU ld compatibility and to keep C: clean.
if not defined CARGO_TARGET_DIR set "CARGO_TARGET_DIR=E:\cordis-cache\rust-cordis-target"
if not defined CORDIS_TMP_DIR set "CORDIS_TMP_DIR=E:\cordis-cache\tmp"
if not exist "%CORDIS_TMP_DIR%" mkdir "%CORDIS_TMP_DIR%"
set "TEMP=%CORDIS_TMP_DIR%"
set "TMP=%CORDIS_TMP_DIR%"
rem Set CARGO_HTTP_PROXY / HTTPS_PROXY in your environment if a proxy is needed.
rem Avoid -C prefer-dynamic failures in windows-gnu proc-macro lib tests without external mingw.
if not defined RUSTFLAGS set "RUSTFLAGS=-C prefer-dynamic=no"
rem Always invoke cargo.exe (not bare `cargo`) to avoid recursing into cargo.cmd.
rem Add the active toolchain's self-contained binutils (dlltool.exe) to PATH for proc-macros.
set "CORDIS_TOOLCHAIN="
set "CORDIS_ARG=%~1"
if "%CORDIS_ARG:~0,1%"=="+" set "CORDIS_TOOLCHAIN=%CORDIS_ARG:~1%"
if not defined CORDIS_TOOLCHAIN if not defined RUSTUP_TOOLCHAIN (
  set "CORDIS_PINNED_CH="
  if exist "%~dp0rust-toolchain.toml" (
    for /f "usebackq tokens=2 delims==" %%a in (`findstr /r /c:"^[ 	]*channel[ 	]*=" "%~dp0rust-toolchain.toml"`) do set "CORDIS_PINNED_CH=%%a"
  )
  if defined CORDIS_PINNED_CH (
    setlocal enabledelayedexpansion
    set "CH=!CORDIS_PINNED_CH:"=!"
    set "CH=!CH: =!"
    set "RESOLVED_TC="
    set "RHOME=!RUSTUP_HOME!"
    if not defined RHOME set "RHOME=!USERPROFILE!\.rustup"
    if exist "!RHOME!\toolchains\!CH!-x86_64-pc-windows-gnu" (
      set "RESOLVED_TC=!CH!-x86_64-pc-windows-gnu"
    ) else if exist "!RHOME!\toolchains\stable-x86_64-pc-windows-gnu" (
      for /f "usebackq tokens=2" %%v in (`rustup run stable-x86_64-pc-windows-gnu rustc --version 2^>nul`) do (
        if "%%v"=="!CH!" set "RESOLVED_TC=stable-x86_64-pc-windows-gnu"
      )
    )
    for /f "delims=" %%t in ("!RESOLVED_TC!") do (
      endlocal
      set "RUSTUP_TOOLCHAIN=%%t"
    )
    if errorlevel 1 endlocal
  )
)
if defined CORDIS_TOOLCHAIN (
  for /f "usebackq delims=" %%i in (`rustup run %CORDIS_TOOLCHAIN% rustc --print sysroot 2^>nul`) do set "CORDIS_SYSROOT=%%i"
) else (
  for /f "usebackq delims=" %%i in (`rustc.exe --print sysroot 2^>nul`) do set "CORDIS_SYSROOT=%%i"
)
if exist "%CORDIS_SYSROOT%\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained\dlltool.exe" set "PATH=%CORDIS_SYSROOT%\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained;%PATH%"
cargo.exe %*
set "CORDIS_EXIT_CODE=%ERRORLEVEL%"
endlocal & exit /b %CORDIS_EXIT_CODE%
