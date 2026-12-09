@echo off
cd /d "%~dp0"
where cargo >nul 2>&1
if errorlevel 1 (
    echo cargo not found. Install Rust: https://rustup.rs
    pause
    exit /b 1
)
cargo build --release
if errorlevel 1 (
    pause
    exit /b 1
)
copy /y target\release\netscope.exe netscope.exe >nul
netscope.exe
