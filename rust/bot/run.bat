@echo off
setlocal
title WA Bot
mode con: cols=100 lines=45 >nul 2>&1
chcp 65001 >nul
cd /d "%~dp0"

if not defined PORT set PORT=8787
if not defined RUST_LOG set RUST_LOG=warn
if not "%~1"=="" set PAIR_PHONE=%~1

rem Tujuan notifikasi anti-delete.
rem Kalau tidak diset, bot mengirim ke nomor akunnya sendiri ("pesan ke diri sendiri").
rem Isi TARGET_JID di run.local.bat, bukan di file ini.

rem Batasi command ke nomor owner (pisahkan koma untuk beberapa nomor).
rem Kalau tidak diset, semua orang bisa menjalankan command.
rem Isi OWNER_JID di run.local.bat, bukan di file ini.

rem Cache: 0 = tanpa batas jumlah pesan, 0 hari = tanpa kedaluwarsa.
rem Default kalau tidak diset: CACHE_MAX=500, CACHE_TTL_DAYS=7
set CACHE_MAX=0
set CACHE_TTL_DAYS=0

rem Konfigurasi pribadi (OWNER_JID, TARGET_JID, cache, dll).
rem File ini di-ignore git, jadi nomor asli tidak ikut ke repo.
if exist "%~dp0run.local.bat" call "%~dp0run.local.bat"

echo ==================================================
echo   WA Bot - anti-delete
echo --------------------------------------------------
echo   PORT       : %PORT%
if defined PAIR_PHONE (
  echo   PAIR_PHONE : %PAIR_PHONE%  ^(pairing code^)
) else (
  echo   PAIR_PHONE : -  ^(QR code^)
)
echo ==================================================
echo.

target\debug\wa-bot.exe

echo.
echo ==== Bot berhenti (exit code %ERRORLEVEL%) ====
echo Tekan tombol apa saja untuk menutup jendela ini.
pause >nul
