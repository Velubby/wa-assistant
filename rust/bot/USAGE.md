# Cara pakai `wa-bot`

Bot ini **hanya** berisi fitur anti-delete. Semua command lama dari bot Node
(`!yt`, `!ig`, `!sticker`, `!ocr`, `!jarvis`, dst.) belum diport.

---

## 1. Fitur yang tersedia

| Fitur | Status |
|---|---|
| Menangkap pesan masuk ke cache | ✅ |
| Anti-delete: teks + media via CDN relay (tanpa re-upload) | ✅ |
| Arsip media ke Discord (download + upload, WhatsApp hanya teks) | ✅ opsional |
| Anti-delete **status WhatsApp** (`status@broadcast`) | ✅ |
| Nama grup asli di notifikasi | ✅ |
| `!antidelete on` / `off` | ✅ |
| `!stats` — CPU, RAM (cgroup-aware), load, dan info server | ✅ |
| `!ping` — Pong + latency, uptime, dan RAM bot | ✅ |
| `!help` — daftar command | ✅ |
| `!health` — ringkasan status & counter | ✅ |
| `!version` — versi bot | ✅ |
| `!cache` — ukuran cache (khusus owner) | ✅ |
| `!rvo` — buka media view once (download + re-upload), hasil ke chat pribadi | ✅ image, video, audio |
| `!repair` — hapus sesi & pairing ulang sebagai Android companion (khusus owner) | ✅ |
| Deteksi pesan diedit + notifikasi sebelum/sesudah | ✅ |
| Semua tipe pesan dikenali (lokasi, kontak, polling, tombol, dll.) | ✅ |
| `!ping`, `!stats`, `!help`, `!health`, `!version` terbuka untuk semua | ✅ |
| `!antidelete`, `!cache`, `!rvo` & `!repair` hanya untuk `OWNER_JID` (opsional) | ✅ |
| `!rvo` stealth: tanpa balasan di chat asal | ✅ |
| Cooldown command publik + balasan command dihapus otomatis | ✅ |
| Guard backlog: command lama diabaikan, notifikasi dibatasi | ✅ |
| Dedup notifikasi saat offline drain terputus | ✅ |
| Endpoint `GET /health`: uptime, RAM (RSS), dan counter | ✅ |
| Login pairing code / QR, sesi tersimpan di Postgres/Neon (diskless) | ✅ |
| Cache tanpa batas (`CACHE_MAX=0`, `CACHE_TTL_DAYS=0`) | ✅ opsional |
| Skip newsletter/channel (tanpa nilai anti-delete) | ✅ |
| Command lain (downloader, stiker, OCR, Jarvis) | ❌ |

---

## 2. Menjalankan

### Lokal (Windows)

```bat
cd C:\ivan-dev\wa-assistant\rust\bot
.\run.bat
```

`run.bat` akan:

- memakai port `8787` (bisa diubah lewat `PORT`),
- menyimpan sesi di Postgres/Neon lewat `DATABASE_URL`; tanpa itu sesi hanya
  ada di RAM dan hilang saat bot berhenti,
- mencetak QR **hanya kalau belum ada sesi tersimpan**.

### Konfigurasi pribadi (`run.local.bat`)

`run.bat` otomatis memanggil `run.local.bat` kalau file itu ada. File tersebut
sudah masuk `.gitignore`, jadi aman untuk menyimpan nomor asli.

```bat
rem isi run.local.bat
set OWNER_JID=6281234567890@s.whatsapp.net
set TARGET_JID=6281234567890@s.whatsapp.net
```

Jangan menambahkan `setlocal` di `run.local.bat` — variabel harus terbaca oleh
`run.bat`.

Pairing code (tanpa scan QR):

```bat
.\run.bat 6281234567890
```

### Konfigurasi lewat environment

| Variable | Default | Arti |
|---|---|---|
| `PORT` | `8080` (`run.bat`: `8787`) | Port HTTP health check |
| `TARGET_JID` | **nomor akun bot sendiri** | Tujuan notifikasi, format `628xx@s.whatsapp.net` |
| `PAIR_PHONE` | kosong → QR | Nomor untuk login pairing code; `+`, spasi, dan tanda hubung otomatis dibuang |
| `DATABASE_URL` | kosong → RAM saja | Connection string Postgres/Neon untuk snapshot sesi |
| `DB_FLUSH_INTERVAL_SECS` | `900` | Interval tulis snapshot sesi (detik); Neon tetap bisa auto-suspend di antaranya |
| `COMPANION_PLATFORM` | `android` | Profil companion saat pairing: `android` menerima view-once dari pengguna lain; `web` = perilaku lama (view-once dibatasi WhatsApp). Sesi yang sudah terpairing perlu `!repair` untuk pindah profil |
| `WA_VERSION` | versi bawaan library | Pin versi WhatsApp (`major.minor.revision`, mis. `2.3000.1052559453`). Build ini memakai versi bawaan library dan tidak memanggil `web.whatsapp.com/sw.js`, sehingga aman dari HTTP 429 |
| `CACHE_MAX` | `500` | Jumlah pesan maksimum di cache (lihat §4) |
| `CACHE_TTL_DAYS` | `7` | Umur maksimum entri cache, dalam hari |
| `COMMAND_MAX_AGE_SECS` | `300` | Command lebih tua dari ini diabaikan (backlog offline) |
| `COMMAND_COOLDOWN_SECS` | `5` | Jeda minimum antar `!ping`/`!stats` dari pengirim yang sama (`0` = nonaktif) |
| `COMMAND_REPLY_TTL_SECS` | `30` | Balasan command dihapus otomatis setelah ini (`0` = tetap) |
| `OWNER_JID` | kosong = semua orang | Daftar JID yang boleh menjalankan `!antidelete`, `!cache`, `!rvo`, dan `!repair`, pisahkan koma |
| `DISCORD_WEBHOOK_URL` | kosong = nonaktif | URL webhook Discord untuk arsip media; simpan sebagai secret |
| `DISCORD_MAX_FILE_MB` | `20` | Batas ukuran file arsip (Discord free tier 20 MB per Agustus 2026) |
| `DISCORD_INCLUDE_STATUS` | `false` | Ikut mengarsipkan media status yang dihapus |
| `DISCORD_FALLBACK_FORWARD` | `true` | Teruskan media ke WhatsApp kalau arsip Discord gagal |
| `BACKLOG_MAX_AGE_HOURS` | `24` | Revoke lebih tua dari ini tidak diteruskan (`0` = tanpa batas) |
| `BACKLOG_MAX_NOTIFICATIONS` | `30` | Maks notifikasi backlog per startup (`0` = tanpa batas) |
| `RUST_LOG` | kosong (`run.bat`: `warn`) | `info` untuk melihat log koneksi |

Contoh mengirim notifikasi ke nomor lain — isi di `run.local.bat`:

```bat
set TARGET_JID=6281234567890@s.whatsapp.net
```

> Kalau `TARGET_JID` tidak diset, notifikasi masuk ke **"pesan ke diri sendiri"**
> akun yang dipairing. Tidak ada nomor hardcoded di kode.

---

## 3. Command

Bot memproses command berikut (tidak peka huruf besar/kecil):

| Perintah | Efek |
|---|---|
| `!stats` | Balas CPU, RAM, load, uptime server, dan info host |
| `!ping` | Balas `Pong!` + latency, uptime, dan RAM bot |
| `!help` | Daftar command yang tersedia |
| `!health` | Ringkasan status, cache, dan counter |
| `!version` | Versi bot |
| `!cache` | Ukuran cache, TTL, dan RAM (khusus owner) |
| `!antidelete` | Balas status anti-delete sekarang |
| `!antidelete on` | Nyalakan anti-delete |
| `!antidelete off` | Matikan anti-delete |
| `!antidelete 1` / `true` / `enable` | Sama dengan `on` |
| `!antidelete 0` / `false` / `disable` | Sama dengan `off` |
| `!rvo` (reply pesan view once) | Download media view once, upload ulang dengan kunci bot, kirim ke chat pribadi — tanpa balasan di chat asal |
| `!repair` | Hapus snapshot sesi lalu keluar; Render me-restart bot dan meminta pairing code baru (khusus owner) |

Balasan command publik (`!ping`, `!stats`, `!help`, `!health`, `!version`)
dihapus otomatis setelah `COMMAND_REPLY_TTL_SECS` detik. `!antidelete` dan
`!cache` juga memakai mekanisme yang sama. `!rvo` tidak pernah membalas.

Contoh:

```
!antidelete        → 🛡️ Anti-Delete
                     Status: ✅ Aktif
                     Ubah: !antidelete on | !antidelete off
!antidelete off    → 🛡️ Anti-delete: ⛔ Nonaktif
!ping              → 🏓 Pong!
                     ━━━━━━━━━━━━━━━
                     📡 Latency: 419 ms
                     🕐 Waktu: Jumat, 05 Desember 2026 pukul 15.04.12
                     ⏱️ Uptime: 1m 23s
                     💾 RAM Bot: 98.7 MB

                     ✅ Status: Online
!stats             → 📊 Statistik Bot
                     📡 Latency: 419 ms
                     🕐 Waktu: Jumat, 05 Desember 2026 pukul 15.04.12

                     🤖 BOT INFO
                     ├ Uptime Bot: 1m 23s
                     ├ Versi: v1.0.0
                     └ Platform: linux (x86_64)

                     🖥️ SERVER INFO
                     ├ Hostname: srv-xxxx
                     ├ Uptime Server: 3d 4h 5m
                     └ CPU: Intel Xeon (8 core, limit 0.1 vCPU)

                     📊 RESOURCE USAGE
                     ├ CPU Usage: 8.5% [█░░░░░░░░░]
                     ├ Load Avg: 0.12 | 0.08 | 0.05
                     ├ RAM: 210.4 MB / 512.0 MB (41.1%)
                     │  [████░░░░░░]
                     └ RAM Bot: 98.7 MB

                     ✅ Status: Online
```

### Keamanan command

`!ping`, `!stats`, `!help`, `!health`, dan `!version` **selalu terbuka untuk
semua orang**, termasuk saat `OWNER_JID` diset.

Kalau `OWNER_JID` diset, hanya JID tersebut (dan akun bot sendiri) yang boleh
menjalankan `!antidelete`, `!cache`, `!rvo`, dan `!repair`. Pesan dari nomor lain
diabaikan **tanpa balasan** (stealth), termasuk kalau format command-nya salah.

```bat
set OWNER_JID=628111@s.whatsapp.net
rem beberapa owner sekaligus:
set OWNER_JID=628111@s.whatsapp.net,628222@s.whatsapp.net
```

Kalau `OWNER_JID` kosong, semua orang bisa menjalankan `!antidelete`, `!cache`,
`!rvo`, dan `!repair` — bot menulis peringatan di log saat startup.

`!ping` dan `!stats` punya cooldown per pengirim+chat (`COMMAND_COOLDOWN_SECS`,
default 5 detik). Command yang masuk saat cooldown aktif diabaikan tanpa balasan,
supaya satu orang tidak membanjiri grup. Command owner tidak dibatasi.

### Command dari backlog offline

Saat bot mati, WhatsApp menahan pesan yang masuk lalu mengirimnya begitu bot
connect lagi. Command dari backlog yang lebih tua dari `COMMAND_MAX_AGE_SECS`
(default 300 detik) **diabaikan**, supaya `!antidelete off` atau `!rvo` lama
tidak tereksekusi saat startup. Anti-delete tetap memproses pesan offline
tersebut, jadi pesan yang dihapus saat bot mati masih bisa ditangkap.

Notifikasi anti-delete dari backlog juga dibatasi supaya tidak membanjiri chat:

- Revoke lebih tua dari `BACKLOG_MAX_AGE_HOURS` (default 24 jam) tidak diteruskan.
- Maksimal `BACKLOG_MAX_NOTIFICATIONS` (default 30) notifikasi backlog per
  startup; sisanya dilewati dan bot mengirim satu pesan peringatan.
- Revoke yang dikirim ulang karena offline drain terputus tidak menghasilkan
  notifikasi ganda.

### Catatan `!rvo`

- Harus **reply** pesan view once (bukan kirim biasa).
- Mendukung wrapper `viewOnceMessageV2`, `viewOnceMessageV2Extension`, legacy
  `viewOnceMessage`, dan `ephemeralMessage`, untuk image/video/audio.
- Kalau salinan quote tidak membawa flag `viewOnce` atau metadata lengkap, bot
  memakai salinan asli dari cache berdasarkan `stanza_id`. Pesan asli harus
  masih ada di cache (belum terkena TTL/eviction).
- Media diunduh pakai kunci asli lalu di-upload ulang dengan kunci bot —
  jadi butuh bandwidth dan sedikit RAM (proses, bukan disimpan).
- Hasil media dikirim ke `TARGET_JID` (atau chat sendiri kalau belum diset),
  bukan ke grup tempat command diketik.
- **Tidak ada balasan apa pun di chat asal**, baik berhasil maupun gagal.
  Kalau metadata tidak lengkap atau proses gagal, penyebabnya hanya dicatat
  di log bot.
- Sejak November 2026 WhatsApp tidak lagi mengirim media view-once ke companion
  kelas web; perangkat hanya menerima placeholder `<unavailable>`. Karena itu
  bot sekarang pairing sebagai companion Android (`COMPANION_PLATFORM=android`,
  default). Sesi lama yang sudah terpairing sebagai web **tidak** bisa berubah
  profil tanpa pairing ulang: jalankan `!repair`, hapus perangkat lama di
  WhatsApp → *Linked devices*, lalu masukkan pairing code baru dari log.
- Kalau `!repair` dijalankan, snapshot sesi di Postgres dihapus lebih dulu dan
  bot keluar dengan kode 1 supaya Render me-restart-nya. Kalau penghapusan
  gagal, bot membalas error dan tetap berjalan.
- Pairing sebagai Android masih eksperimental; kalau WhatsApp menutup celah ini
  di kemudian hari, set `COMPANION_PLATFORM=web` dan `!rvo` hanya bisa membuka
  view-once yang dikirim ke akun bot sendiri.

### Catatan arsip Discord

Kalau `DISCORD_WEBHOOK_URL` diset, media yang dihapus **tidak** diteruskan ke
WhatsApp. Bot mengunduh file asli dari CDN WhatsApp, mengunggahnya ke Discord,
lalu mengirim satu notifikasi teks ke `TARGET_JID`.

- Buat webhook di **Discord → Server Settings → Integrations → Webhooks**.
  Gunakan channel privat; isi media dan metadata chat akan tersimpan di sana.
- Webhook adalah secret. Jangan commit URL-nya ke Git.
- Mendukung gambar, video, audio, dokumen, dan stiker. Batas default 20 MB
  (`DISCORD_MAX_FILE_MB`), mengikuti limit upload Discord free tier.
- Arsip berjalan di background dengan antrean terbatas, retry untuk `429`/`5xx`,
  dan timeout. Kalau gagal atau file terlalu besar, bot mengirim peringatan lalu
  meneruskan media ke WhatsApp (`DISCORD_FALLBACK_FORWARD=true`).
- `DISCORD_INCLUDE_STATUS=true` ikut mengarsipkan media status.
- `!rvo` **tidak** dikirim ke Discord; hasilnya tetap hanya ke chat pribadi.
- Antrean arsip ada di memori. Job yang belum selesai hilang kalau bot restart.
  Discord bukan backup permanen tanpa batas.

---

## 4. Cara kerja anti-delete

1. Setiap pesan masuk disimpan ke cache **in-memory**:
   - maksimal **`CACHE_MAX` pesan** (default 500; entri tertua dibuang lebih
     dulu / FIFO),
   - kedaluwarsa **`CACHE_TTL_DAYS` hari** (default 7),
   - pesan yang diedit memperbarui entri lama dan dipindah ke urutan terbaru
     supaya tidak cepat terbuang.
2. Saat ada event *revoke* ("hapus untuk semua orang"), bot mencari pesan aslinya
   di cache lalu mengirim salinannya ke tujuan.
3. Revoke yang dilakukan oleh akun bot sendiri **diabaikan** (tidak memicu notifikasi).
4. Saat ada **edit** pesan, bot memperbarui cache lalu mengirim notifikasi
   sebelum/sesudah (kalau anti-delete aktif). Edit dari akun bot sendiri
   diabaikan.

Tipe pesan yang dikenali: teks, gambar, video, audio, stiker, dokumen, lokasi,
live location, kontak, polling, vote polling, acara, panggilan, undangan grup,
produk, pesanan, invoice, pembayaran, tombol, daftar, template, interaktif,
reaksi, pin, keep, album, undangan channel, dan status. Kalau Discord diset,
media diarsipkan ke Discord; tanpa Discord, tipe media/struktural diteruskan
dengan `forward_message`. Tipe yang tidak bisa di-forward dikirim sebagai
notifikasi teks berisi ringkasannya.

Format notifikasi yang dikirim:

```
🗑️ *Pesan Dihapus!*
━━━━━━━━━━━━━━━
👤 Dari: <nama pengirim>
📍 Di: Grup | Chat Pribadi
📤 Dikirim: 25/11/2026 18:30:00
🗑️ Dihapus: 25/11/2026 18:31:12

💬 <isi pesan>
```

Notifikasi edit memakai format:

```
✏️ *Pesan Diedit!*
━━━━━━━━━━━━━━━
👤 Dari: <nama pengirim>
📍 Di: Grup | Chat Pribadi
📤 Dikirim: 25/11/2026 18:30:00
✏️ Diedit: 25/11/2026 18:31:12

📝 *Sebelum:*
<isi lama>

📝 *Sesudah:*
<isi baru>
```

Semua waktu memakai zona **Asia/Jakarta (WIB)**.

Nama pengirim memakai **push name** WhatsApp. Library tidak menyediakan toko
kontak untuk chat pribadi, jadi nama kontak yang tersimpan di buku telepon
tidak bisa dibaca; kalau push name kosong, bot memakai nomor telepon.

### Batasan penting

- **Cache hilang saat bot restart.** Pesan yang masuk sebelum restart lalu
  dihapus setelah restart tidak akan tertangkap.
- **Jumlah pesan terbatas (`CACHE_MAX`).** Di grup ramai, pesan lama bisa
  terbuang sebelum sempat dihapus. Naikkan `CACHE_MAX` kalau perlu (lihat §7).
  Eviction sekarang benar-benar FIFO berdasarkan urutan masuk, bukan memilih
  kunci `HashMap` secara acak.
- **Nama grup** diambil dari metadata grup; kalau gagal dibaca, tampil `Grup`.
- **Nama pengirim** memakai push name WhatsApp; nama kontak tersimpan tidak
  tersedia dari library. Kalau push name kosong, nomor telepon yang dipakai.
- **Media diteruskan lewat `forward_message`.** Library me-relay blob CDN asli,
  jadi tidak ada download/re-upload (hemat RAM & bandwidth). Kalau forward gagal,
  bot mengirim pesan peringatan sebagai gantinya. Kalau Discord diset, media
  diunduh dan diunggah ke Discord; file yang melebihi `DISCORD_MAX_FILE_MB`
  atau gagal diunggah memakai fallback WhatsApp.
- **Arsip Discord punya batas.** Ukuran file mengikuti limit Discord, antrean
  ada di memori, dan file bisa hilang kalau channel/server Discord dihapus.
  Ini bukan backup permanen tanpa batas.
- **Edit hanya bisa dipulihkan kalau pesan aslinya masih di cache.** Kalau parent
  sudah terbuang/kedaluwarsa, edit dihitung sebagai `edits_missed`.
- **Balasan command dihapus otomatis** setelah `COMMAND_REPLY_TTL_SECS`; ini
  berlaku juga untuk balasan `!antidelete` dan `!cache`.
- **Status WhatsApp tidak dibuang.** Status masuk ke cache terpisah (maks. 500)
  dan notifikasinya memakai judul `🗑️ *Status Dihapus!*` + `📍 Di: Status`.
- **Newsletter/channel diabaikan** supaya tidak memenuhi cache.

---

## 5. Health check

```
GET http://127.0.0.1:8787/health
```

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
  "commands_restricted": true,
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
  "discord_queue_full": 0
}
```

| Field | Arti |
|---|---|
| `version` | Versi binary |
| `uptime_secs` | Detik sejak bot start |
| `rss_mb` | RAM fisik yang dipakai proses (resident set size) |
| `cached_messages` / `cache_max` / `cache_ttl_days` | Isi dan batas cache pesan |
| `status_cached` | Jumlah status di cache terpisah (maks. 500) |
| `captured` | Total pesan yang pernah masuk & disimpan |
| `recovered` | Total pesan dihapus yang berhasil diteruskan |
| `media_recovered` | Bagian dari `recovered` yang berupa media |
| `revoked_ignored_self` | Revoke oleh akun bot sendiri yang diabaikan |
| `revoke_misses` | Revoke yang tidak ketemu di cache (misal pesan sebelum start / sudah terbuang) |
| `view_once_unavailable` | View-once dari pengguna lain yang hanya diterima sebagai placeholder (media ditahan WhatsApp dari perangkat tertaut) |
| `commands_restricted` | `true` = `OWNER_JID` diset, command owner dibatasi |
| `commands_skipped` / `commands_denied` | Command backlog lama / dari non-owner yang diabaikan |
| `commands_cooldown` | Command publik yang diabaikan karena cooldown |
| `duplicates_ignored` | Revoke duplikat yang tidak dinotifikasi ulang |
| `edits_captured` / `edits_recovered` / `edits_missed` | Edit yang memperbarui cache / dinotifikasi / parent-nya sudah tidak ada |
| `backlog_forwarded` / `backlog_skipped` | Notifikasi backlog yang diteruskan / dilewati |
| `send_failures` | Kegagalan kirim notifikasi |
| `discord_enabled` / `discord_max_file_mb` | Status arsip Discord dan batas ukuran file |
| `discord_queued` | Job media yang diserahkan ke worker arsip |
| `discord_archived` / `discord_failed` | Media yang berhasil / gagal diarsipkan |
| `discord_too_large` / `discord_skipped` | Media yang dilewati karena ukuran / metadata tidak didukung |
| `discord_queue_full` | Job yang memakai fallback WhatsApp karena antrean penuh |

---

## 6. Troubleshooting

| Gejala | Penyebab / solusi |
|---|---|
| `Only one usage of each socket address` | Port dipakai proses lain — set `PORT` lain, mis. `set PORT=8788` |
| Notifikasi tidak muncul | Jendela/terminal bot tertutup, atau pesan dikirim sebelum bot start |
| Notifikasi masuk ke nomor sendiri | Normal kalau `TARGET_JID` belum diset |
| QR tidak terbaca | Perbesar font console (Properties → Font → Consolas 16) atau pakai pairing code |
| Tidak ada baris `Pairing code:` di log Render | Pastikan service benar-benar restart setelah `!repair` (kalau statusnya *Crashed*, klik *Restart*). Log harus menampilkan `Waiting for pairing code...`; kalau ada `PAIR_PHONE empty or invalid; falling back to QR`, isi `PAIR_PHONE` lalu redeploy. Build terbaru otomatis mencoba ulang kode yang gagal (maksimal 4 kali, dengan backoff) setelah putus koneksi; kalau log berhenti di `giving up until the next restart`, restart service atau jalankan `!repair`. `feature-not-available` berarti akun menolak link nomor — pakai QR. Log lama yang berisi `failed to resolve app version ... 429` sudah diatasi: build terbaru memakai versi bawaan library, bukan fetch `sw.js`. |
| Diminta pairing terus | `DATABASE_URL` kosong/gagal ditulis, atau snapshot sesi di Neon terhapus — cek log `Snapshot failed`/`Snapshot loaded`, lalu pair ulang |
| Log `Got LoggedOut connect failure` (401) | Sesi tersimpan sudah tidak berlaku (device di-unlink/ditolak server). Build terbaru menghapus snapshot otomatis; restart service sekali lagi untuk pairing ulang. Kalau masih lama, hapus manual: `DELETE FROM wa_bot_state;` |
| Deploy Render *failed* padahal bot lama masih membalas | Deploy zero-downtime menyalakan instance baru sebelum instance lama dihentikan; keduanya memakai identitas WhatsApp yang sama sehingga koneksi baru ditolak `conflict=replaced`. Build terbaru menahan `/health` tetap 200 lalu mencoba ulang 90 detik kemudian, setelah Render mengirim SIGTERM ke instance lama. Pastikan hanya satu service Render yang memakai sesi/`DATABASE_URL` ini, lalu deploy ulang. |
| Media gagal tampil | Batasan yang sudah diketahui (lihat §4) |
| `!rvo` gagal untuk view-once orang lain | Cek log `RVO:`. `cache=placeholder` (dan `!health` menaikkan `view_once_unavailable`) berarti sesi masih companion web — jalankan `!repair`, hapus perangkat lama di WhatsApp → *Linked devices*, lalu masukkan pairing code baru. `cache=miss`/`incomplete` berarti media tidak tersimpan (restart, eviction, atau pesan lama) — kirim ulang view-once lalu `!rvo` sebelum cache penuh. |
| Media tidak masuk Discord | Cek `DISCORD_WEBHOOK_URL`, ukuran file vs `DISCORD_MAX_FILE_MB`, dan log `Discord: archive failed`. Gangguan `not_connected` sesaat dicoba ulang otomatis setelah reconnect; kegagalan permanen tetap memakai fallback ke WhatsApp. |

Untuk melihat log koneksi:

```bat
set RUST_LOG=info
.\run.bat
```

---

## 7. Menyetel ukuran cache

Default `CACHE_MAX=500` dipilih supaya RAM tetap kecil di instance 512 MB.
Satu entri hanya menyimpan **protobuf pesan** (teks, caption, id media) — bukan
berkas medianya — jadi kira-kira **1–3 KB per entri**:

| `CACHE_MAX` | Perkiraan RAM | Cocok untuk |
|---|---|---|
| 500 (default) | ~1–2 MB | chat pribadi / grup kecil |
| 2.000 | ~3–6 MB | grup aktif |
| 10.000 | ~15–30 MB | grup sangat ramai |

Naikkan kalau grup kamu ramai dan pesan sering terhapus lebih lambat dari laju
pesan masuk:

```bat
set CACHE_MAX=2000
set CACHE_TTL_DAYS=7
.\run.bat
```

Angka ini hanya perkiraan; pantau lewat `cached_messages` di `/health`.
