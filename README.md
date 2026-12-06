# WhatsApp Anti-Delete Bot

Bot WhatsApp untuk memulihkan pesan dan media yang dihapus, mendeteksi pesan
yang diedit, lalu meneruskan salinannya ke chat tujuan yang dikonfigurasi.
Dibangun dengan Rust dan berjalan sebagai satu binary tanpa runtime tambahan.

## Daftar isi

- [Ringkasan](#ringkasan)
- [Fitur](#fitur)
- [Command](#command)
- [Cara kerja](#cara-kerja)
- [Struktur repositori](#struktur-repositori)
- [Prasyarat](#prasyarat)
- [Menjalankan](#menjalankan)
  - [Docker](#docker)
  - [Lokal (Windows)](#lokal-windows)
  - [Build dari source](#build-dari-source)
- [Konfigurasi](#konfigurasi)
- [Health check](#health-check)
- [Batasan](#batasan)
- [Privasi dan keamanan](#privasi-dan-keamanan)
- [Lisensi](#lisensi)
- [Disclaimer](#disclaimer)

## Ringkasan

Bot terhubung sebagai perangkat tertaut WhatsApp (multi-device), menyimpan pesan masuk di cache in-memory yang
dibatasi jumlah dan umurnya, lalu memantau event revoke dan edit. Saat pesan
dihapus, bot mencari salinan aslinya di cache dan mengirimkannya ke
`TARGET_JID` beserta metadata pengirim, chat, dan waktu.

Pada anti-delete, media dapat diarsipkan ke Discord melalui webhook: bot
mengunduh file asli lalu mengunggahnya ke Discord, sehingga WhatsApp hanya
menerima notifikasi teks. Tanpa `DISCORD_WEBHOOK_URL`, media diteruskan melalui
`forward_message` seperti biasa. Cache pesan bersifat sementara, sedangkan state
sesi WhatsApp berjalan di RAM dan di-snapshot ke Postgres/Neon (`DATABASE_URL`)
secara berkala sehingga bertahan setelah restart tanpa disk lokal.

## Fitur

- **Anti-delete semua tipe pesan** — teks, gambar, video, audio, stiker,
  dokumen, lokasi, live location, kontak, polling, event, panggilan, undangan
  grup, produk, pesanan, invoice, pembayaran, tombol, daftar, template,
  interaktif, reaksi, pin, album, dan tipe struktural lainnya.
- **Anti-delete status WhatsApp** — status (`status@broadcast`) yang dihapus
  diteruskan dengan judul khusus.
- **Deteksi edit** — mendukung format lama dan format terenkripsi; cache
  diperbarui dan notifikasi sebelum/sesudah dikirim.
- **Arsip media Discord (opsional)** — jika `DISCORD_WEBHOOK_URL` diset,
  gambar/video/audio/dokumen/stiker yang dihapus diunduh lalu diunggah ke
  Discord; WhatsApp hanya menerima satu notifikasi teks. Status bisa ikut
  diarsipkan lewat `DISCORD_INCLUDE_STATUS`.
- **Fallback media** — jika arsip Discord gagal atau file melebihi batas,
  media diteruskan ke WhatsApp agar tidak hilang (`DISCORD_FALLBACK_FORWARD`).
- **Notifikasi terstruktur** — menampilkan nama pengirim, nama grup atau chat
  pribadi, waktu kirim, dan waktu hapus.
- **Fallback teks** — tipe pesan yang tidak bisa di-forward dikirim sebagai
  ringkasan teks, bukan dibuang.
- **Command operasional** — `!ping`, `!stats`, `!help`, `!health`, `!version`,
  `!antidelete`, `!cache`, `!rvo`, dan `!repair`.
- **View-once dari pengguna lain** — bot pairing sebagai companion Android
  (default) sehingga menerima media view-once yang dikirim orang lain; sesi web
  lama perlu `!repair` sekali untuk pairing ulang.
- **Kontrol akses** — command sensitif dapat dibatasi ke `OWNER_JID`;
  non-owner diabaikan tanpa balasan.
- **Perlindungan backlog** — command lama dari antrean offline diabaikan;
  notifikasi backlog dibatasi dan dideduplikasi.
- **Health check** — endpoint `GET /health` untuk monitoring.
- **Sesi persisten** — login pairing code atau QR; state protokol disimpan di
  RAM dan di-snapshot ke Postgres/Neon (`DATABASE_URL`) tanpa disk lokal.

Panduan penggunaan lengkap tersedia di [`rust/bot/USAGE.md`](rust/bot/USAGE.md).

## Command

| Command | Akses | Fungsi |
|---|---|---|
| `!ping` | Publik | Membalas `Pong!` beserta latensi. |
| `!stats` | Publik | Menampilkan uptime, RAM, dan ping. |
| `!help` | Publik | Menampilkan daftar command. |
| `!health` | Publik | Ringkasan status, cache, dan counter. |
| `!version` | Publik | Menampilkan versi bot. |
| `!antidelete` | Owner\* | Menampilkan status anti-delete. |
| `!antidelete on` / `!antidelete off` | Owner\* | Mengaktifkan atau mematikan anti-delete. |
| `!cache` | Owner\* | Menampilkan ukuran cache, TTL, dan RAM. |
| `!rvo` | Owner\* | Membuka media view-once (image/video/audio), termasuk yang dikirim pengguna lain pada companion Android; hasil dikirim ke `TARGET_JID`, bukan ke chat asal. |
| `!repair` | Owner\* | Menghapus snapshot sesi lalu keluar agar Render melakukan pairing ulang; dipakai setelah pindah ke companion Android atau saat sesi tertaut sudah basi. |

\* Owner-only jika `OWNER_JID` diset. Jika `OWNER_JID` kosong, command tersebut
terbuka untuk semua orang. `!ping`, `!stats`, `!help`, `!health`, dan `!version`
selalu publik. Non-owner yang menjalankan command owner diabaikan tanpa
balasan.

`!ping` dan `!stats` memiliki cooldown per pengirim+chat
(`COMMAND_COOLDOWN_SECS`). Balasan command dihapus otomatis setelah
`COMMAND_REPLY_TTL_SECS`, kecuali `!rvo` yang tidak pernah membalas di chat
asal. Command dari backlog yang lebih tua dari `COMMAND_MAX_AGE_SECS`
diabaikan.

## Cara kerja

1. **Cache** — setiap pesan masuk disimpan di memori dengan batas jumlah
   (`CACHE_MAX`) dan umur (`CACHE_TTL_DAYS`). Entri tertua dibuang lebih dulu
   (FIFO). Edit memperbarui entri dan memindahkannya ke urutan terbaru.
2. **Revoke** — saat event "delete for everyone" diterima, bot mencocokkan ID
   pesan dengan cache. Jika ditemukan, salinan dikirim ke `TARGET_JID` dengan
   header "Pesan Dihapus".
3. **Edit** — saat event edit diterima, entri cache diperbarui dan notifikasi
   sebelum/sesudah dikirim. Edit dari akun bot sendiri diabaikan.
4. **Media** — jika `DISCORD_WEBHOOK_URL` diset, media diunduh lalu diunggah
   ke Discord; WhatsApp hanya menerima notifikasi teks. Tanpa webhook, media
   diteruskan melalui `forward_message`, dan tipe yang tidak bisa di-forward
   dikirim sebagai ringkasan teks.
5. **Arsip Discord** — unggahan berjalan di background worker dengan antrean
   terbatas, retry untuk `429`/`5xx`, dan fallback ke WhatsApp jika gagal.
6. **Backlog** — pesan offline tetap diproses untuk anti-delete, tetapi command
   lama dan notifikasi backlog dibatasi agar tidak membanjiri chat.

## Struktur repositori

```text
.
├── README.md
├── LICENSE
├── NOTICE
├── Dockerfile.rust          # image Docker multi-stage
├── docker-compose.yml       # deployment Docker (sesi via Postgres/Neon)
├── update.sh / update.bat   # helper update untuk deployment Docker
└── rust/bot/
    ├── Cargo.toml
    ├── Cargo.lock
    ├── src/main.rs          # logika bot dan health server
    ├── src/store.rs         # store diskless: RAM + snapshot Postgres/Neon
    ├── README.md            # ringkasan teknis
    ├── USAGE.md             # panduan lengkap dan troubleshooting
    └── run.bat              # launcher Windows
```

## Prasyarat

- Akun WhatsApp yang akan dipakai bot. Nomor terpisah lebih aman agar sesi bot
  tidak bercampur dengan akun pribadi.
- Untuk deployment: Docker di VPS atau mesin sendiri.
- Untuk build lokal: Rust stable. Di Windows, gunakan toolchain MSVC dan
  Visual Studio Build Tools dengan workload C++.
- Port HTTP yang dapat diakses untuk health check.

## Menjalankan

### Docker

```bash
docker compose up -d --build
docker compose logs -f
```

Sesi tidak memakai volume lokal. Bot menyimpan state protokol di RAM dan
menuliskannya sebagai snapshot ke Postgres/Neon lewat `DATABASE_URL`; tanpa
variabel itu sesi hanya ada di RAM dan hilang saat container berhenti. Atur
`DATABASE_URL`, `PAIR_PHONE`, `TARGET_JID`, dan `OWNER_JID` di environment host
atau sesuaikan `docker-compose.yml` sebelum menjalankan compose.

Untuk menghentikan service:

```bash
docker compose down
```

### Lokal (Windows)

```bat
cd rust\bot
cargo build --release
.\run.bat
```

`run.bat` menggunakan port `8787`. Sesi memakai `DATABASE_URL` dari environment
(atau `run.local.bat`); tanpa itu sesi hanya ada di RAM dan perlu pairing ulang
setelah bot berhenti. Konfigurasi pribadi (`OWNER_JID`, `TARGET_JID`, dll.)
disimpan di `run.local.bat`; file tersebut di-ignore git dan otomatis dipanggil
oleh `run.bat`.

Login dengan pairing code:

```bat
.\run.bat 6281234567890
```

`run.bat` menetapkan `CACHE_MAX=0` dan `CACHE_TTL_DAYS=0` (tanpa batas) untuk
pemakaian lokal. Ubah nilai tersebut di `run.local.bat` jika ingin membatasi
cache.

### Build dari source

```bash
cd rust/bot
cargo build --release
cargo test
```

Menjalankan binary secara langsung:

```bash
PORT=8080 \
PAIR_PHONE=6281234567890 \
TARGET_JID=6281234567890@s.whatsapp.net \
DATABASE_URL=postgresql://user:password@host/db?sslmode=require \
DB_FLUSH_INTERVAL_SECS=900 \
./target/release/wa-bot
```

Di Windows, set variabel lingkungan lewat PowerShell lalu jalankan
`.\target\release\wa-bot.exe`, atau gunakan `run.bat`.

## Konfigurasi

| Variabel | Default | Keterangan |
|---|---|---|
| `PAIR_PHONE` | kosong → QR | Nomor untuk login pairing code (format internasional; `+`, spasi, dan tanda hubung dibuang otomatis). |
| `TARGET_JID` | akun bot sendiri | Chat tujuan notifikasi, mis. `6281234567890@s.whatsapp.net`. |
| `PORT` | `8080` | Port HTTP health check. |
| `DATABASE_URL` | kosong → RAM saja | Connection string Postgres/Neon untuk snapshot sesi. Tanpa ini sesi hilang saat restart. |
| `DB_FLUSH_INTERVAL_SECS` | `900` | Interval snapshot sesi ke Postgres/Neon (detik). Snapshot hanya ditulis jika ada perubahan. |
| `COMPANION_PLATFORM` | `android` | Profil companion saat pairing. `android` menerima view-once dari pengguna lain; `web` = perilaku lama (media ditahan WhatsApp). Sesi yang sudah terpairing perlu `!repair` untuk pindah profil. |
| `WA_VERSION` | versi bawaan library | Pin versi WhatsApp (`major.minor.revision`, mis. `2.3000.1052559453`). Default memakai versi bawaan library dan melewati fetch `sw.js`, sehingga tidak terkena HTTP 429 di Render. |
| `OWNER_JID` | kosong = semua orang | JID yang boleh menjalankan `!antidelete`, `!cache`, `!rvo`, dan `!repair`; pisahkan dengan koma. |
| `DISCORD_WEBHOOK_URL` | kosong = nonaktif | URL webhook Discord. Jika diset, media yang dihapus diarsipkan ke Discord dan WhatsApp hanya menerima teks. Simpan sebagai secret. |
| `DISCORD_MAX_FILE_MB` | `20` | Batas ukuran file arsip. Discord free tier 20 MB (Agustus 2026); server boost/Nitro bisa lebih besar. |
| `DISCORD_INCLUDE_STATUS` | `false` | Ikut mengarsipkan media status yang dihapus. |
| `DISCORD_FALLBACK_FORWARD` | `true` | Jika arsip Discord gagal, teruskan media ke WhatsApp. |
| `CACHE_MAX` | `500` | Jumlah maksimum pesan di cache; `0` = tanpa batas. |
| `CACHE_TTL_DAYS` | `7` | Umur maksimum entri cache dalam hari; `0` = tanpa kedaluwarsa. |
| `COMMAND_MAX_AGE_SECS` | `300` | Command lebih tua dari ini diabaikan. |
| `COMMAND_COOLDOWN_SECS` | `5` | Cooldown `!ping`/`!stats` per pengirim+chat; `0` = nonaktif. |
| `COMMAND_REPLY_TTL_SECS` | `30` | Balasan command dihapus setelah ini; `0` = tetap. |
| `BACKLOG_MAX_AGE_HOURS` | `24` | Revoke backlog lebih tua dari ini dilewati; `0` = tanpa batas. |
| `BACKLOG_MAX_NOTIFICATIONS` | `30` | Maksimum notifikasi backlog per startup; `0` = tanpa batas. |
| `RUST_LOG` | kosong | Filter log `tracing`, mis. `info` atau `debug`. |

Jika `TARGET_JID` tidak diset, notifikasi dikirim ke "pesan ke diri sendiri"
akun yang dipairing. Tidak ada nomor tujuan yang di-hardcode di kode.

Untuk arsip media, buat webhook di **Discord → Server Settings → Integrations →
Webhooks**, lalu isi `DISCORD_WEBHOOK_URL`. Gunakan channel privat karena isi
media dan metadata chat akan tersimpan di sana. Webhook ini adalah secret;
jangan commit ke repositori.

`run.bat` menggunakan `PORT=8787`, `CACHE_MAX=0`, `CACHE_TTL_DAYS=0`, dan
`RUST_LOG=warn` secara default. Nilai tersebut dapat di-override lewat
`run.local.bat`.

## Health check

```bash
curl http://127.0.0.1:8080/health
```

Contoh respons:

```json
{
  "status": "ok",
  "version": "1.0.0",
  "uptime_secs": 38,
  "cached_messages": 50,
  "cache_max": 500,
  "cache_ttl_days": 7,
  "status_cached": 0,
  "anti_delete_enabled": true,
  "rss_mb": 33.48,
  "captured": 50,
  "recovered": 0,
  "media_recovered": 0,
  "revoked_ignored_self": 0,
  "revoke_misses": 0,
  "view_once_unavailable": 0,
  "statuses_captured": 0,
  "statuses_recovered": 0,
  "commands_restricted": false,
  "commands_skipped": 0,
  "commands_denied": 0,
  "commands_cooldown": 0,
  "duplicates_ignored": 0,
  "edits_captured": 0,
  "edits_recovered": 0,
  "edits_missed": 0,
  "backlog_forwarded": 0,
  "backlog_skipped": 0,
  "send_failures": 0,
  "discord_enabled": true,
  "discord_max_file_mb": 20,
  "discord_queued": 0,
  "discord_archived": 0,
  "discord_failed": 0,
  "discord_too_large": 0,
  "discord_skipped": 0,
  "discord_queue_full": 0,
  "session_persistent": true,
  "db_flush_interval_secs": 900
}
```

Endpoint mengembalikan `ok` selama proses bot hidup. Endpoint ini hanya membaca
state di RAM: tidak memverifikasi koneksi WhatsApp dan tidak pernah query
Postgres/Neon, jadi ping monitoring tidak membangunkan compute Neon yang sedang
suspend. Gunakan log dan counter `send_failures` untuk mendeteksi masalah
pengiriman.

| Field | Arti |
|---|---|
| `cached_messages` / `status_cached` | Jumlah entri di cache pesan/status saat ini. |
| `captured` / `recovered` | Pesan yang masuk cache dan revoke yang berhasil diteruskan. |
| `media_recovered` | Revoke media yang berhasil diteruskan. |
| `revoked_ignored_self` | Revoke dari akun bot sendiri yang diabaikan. |
| `revoke_misses` | Revoke yang tidak menemukan pesan aslinya di cache. |
| `view_once_unavailable` | View-once dari pengguna lain yang diterima sebagai placeholder karena media ditahan WhatsApp dari perangkat tertaut. |
| `statuses_captured` / `statuses_recovered` | Status yang masuk cache dan berhasil dipulihkan. |
| `edits_captured` / `edits_recovered` / `edits_missed` | Edit yang terdeteksi, berhasil dipulihkan, dan tidak menemukan parent. |
| `commands_restricted` | `true` jika `OWNER_JID` diset. |
| `commands_skipped` / `commands_denied` / `commands_cooldown` | Command yang dilewati karena backlog, akses, atau cooldown. |
| `duplicates_ignored` | Revoke duplikat yang dilewati (mencegah notifikasi ganda). |
| `backlog_forwarded` / `backlog_skipped` | Notifikasi backlog yang diteruskan atau dilewati. |
| `send_failures` | Pengiriman notifikasi yang gagal. |
| `discord_enabled` | `true` jika `DISCORD_WEBHOOK_URL` diset. |
| `discord_max_file_mb` | Batas ukuran file arsip Discord saat ini. |
| `discord_queued` | Job media yang diserahkan ke worker arsip. |
| `discord_archived` / `discord_failed` | Media yang berhasil diarsipkan / gagal diarsipkan. |
| `discord_too_large` / `discord_skipped` | Media yang dilewati karena ukuran atau metadata tidak didukung. |
| `discord_queue_full` | Job yang jatuh ke fallback WhatsApp karena antrean penuh. |
| `session_persistent` | `true` jika `DATABASE_URL` diset (tanpa query ke database). |
| `db_flush_interval_secs` | Interval snapshot sesi yang aktif. |

Counter kumulatif bersifat monotonik sejak proses dimulai. Field cache,
`uptime_secs`, dan `rss_mb` menunjukkan nilai saat ini.

## Batasan

- **Cache in-memory** — cache hilang saat bot restart. Pesan yang masuk sebelum
  restart lalu dihapus setelah restart tidak dapat dipulihkan.
- **Kapasitas cache** — pada grup ramai, pesan lama dapat terbuang sebelum
  sempat dihapus. Naikkan `CACHE_MAX` bila diperlukan. Eviction bersifat FIFO.
- **Edit** — hanya dapat dipulihkan jika pesan aslinya masih ada di cache.
- **Media** — tanpa Discord, media diteruskan melalui `forward_message`. Jika
  gagal, bot mengirim pesan peringatan alih-alih media. Dengan Discord, media
  diunduh dan diunggah ke Discord; file yang lebih besar dari
  `DISCORD_MAX_FILE_MB` atau gagal diunggah akan memakai fallback WhatsApp.
- **Arsip Discord** — antrean arsip berada di memori, jadi job yang belum
  selesai hilang jika bot restart. Discord juga punya batas ukuran file dan
  retensi; ini bukan backup permanen tanpa batas.
- **Snapshot sesi berkala** — state protokol ditulis ke Postgres/Neon setiap
  `DB_FLUSH_INTERVAL_SECS`. Jika proses mati paksa (crash/OOM/`kill -9`),
  perubahan sejak snapshot terakhir bisa hilang; pairing tetap tersimpan.
  `SIGTERM` dan Ctrl+C memicu flush terakhir sebelum keluar.
- **Satu instance per sesi** — jangan jalankan dua proses dengan `DATABASE_URL`
  yang sama. Keduanya akan berebut koneksi WhatsApp dan saling menimpa snapshot.
  Deploy zero-downtime Render sempat membuat dua instance hidup bersamaan; build
  terbaru menahan `/health` tetap 200 dan menunggu 90 detik setelah
  `conflict=replaced` sebelum menyambung ulang, sehingga instance lama sempat
  dihentikan lebih dulu.
- **Nama pengirim** — menggunakan push name WhatsApp. Nama kontak yang tersimpan
  di buku telepon tidak tersedia melalui library.
- **Newsletter/channel** — diabaikan karena tidak memiliki nilai anti-delete.
- **View-once** — sejak November 2026 WhatsApp hanya mengirim media view-once
  dari pengguna lain ke companion kelas ponsel. Bot pairing sebagai Android
  secara default; sesi web lama harus `!repair` untuk pairing ulang. Pairing
  Android ini eksperimental dan bisa ditutup WhatsApp kapan saja;
  `COMPANION_PLATFORM=web` mengembalikan perilaku lama.
- **Command lama** — `!yt`, `!ig`, `!sticker`, `!ocr`, `!jarvis`, dan command
  lain dari bot Node sebelumnya belum tersedia.

## Privasi dan keamanan

- Cache anti-delete berada di RAM. State sesi/protokol WhatsApp juga berjalan di
  RAM lalu di-snapshot ke Postgres/Neon (`DATABASE_URL`); keduanya bukan cache
  pesan anti-delete dan tidak disimpan di disk lokal.
- Notifikasi berisi konten pesan yang dihapus dan dikirim ke `TARGET_JID`.
  Pastikan tujuan tersebut tepercaya.
- Jika `DISCORD_WEBHOOK_URL` diset, media dan metadata chat ikut dikirim ke
  Discord. Gunakan channel privat dan perlakukan URL webhook sebagai secret.
- Gunakan `OWNER_JID` untuk membatasi `!antidelete`, `!cache`, `!rvo`, dan
  `!repair`. Non-owner diabaikan tanpa balasan.
- Tidak ada nomor tujuan yang di-hardcode. Jika `TARGET_JID` kosong, notifikasi
  dikirim ke akun bot sendiri.
- Gunakan bot hanya pada chat yang Anda miliki atau yang telah memberikan izin.

## Lisensi

Dirilis di bawah [Apache License 2.0](LICENSE). Copyright 2026 Velubby.

Lihat [NOTICE](NOTICE) untuk informasi atribusi.

## Disclaimer

Proyek ini disediakan untuk penggunaan edukatif, arsip, administratif, dan/atau
penggunaan lain yang sah dan telah mendapat izin. Penulis tidak bertanggung
jawab atas penyalahgunaan, pelanggaran privasi, atau konsekuensi hukum yang
timbul. Gunakan hanya di lingkungan yang Anda miliki atau yang telah memberikan
izin eksplisit, serta patuhi hukum dan ketentuan platform yang berlaku.
