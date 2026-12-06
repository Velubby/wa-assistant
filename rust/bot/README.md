# wa-bot — WhatsApp anti-delete bot

Bot anti-delete WhatsApp yang berjalan sebagai binary mandiri.

## What it does

- Connects to WhatsApp as a linked device via [`whatsapp-rust`](https://crates.io/crates/whatsapp-rust)
  with a diskless store: the protocol backend runs in RAM and a background task
  snapshots it to Postgres/Neon (`DATABASE_URL`), so the session survives
  restarts without a persistent disk.
- Logs in with a pairing code when `PAIR_PHONE` is set, otherwise prints a QR code.
  Code requests are retried with bounded backoff after a failed stage 1,
  throttling, or a `PairingCodeRefresh`; `feature-not-available`/`forbidden`
  stop immediately.
- Caches incoming messages in a bounded in-memory map (500 entries, 7-day TTL,
  true FIFO eviction; edits refresh the entry and its recency).
- Recognises every WhatsApp message type it receives: text, image, video, audio,
  sticker, document, location, live location, contact, poll, event, group
  invite, product, order, invoice, payment, buttons, list, template,
  interactive, reaction, pin, album, and status.
- Intercepts `ProtocolMessage` `REVOKE` events, ignores revokes by the bot
  itself, looks the original up in the cache, and forwards a copy with a
  "message deleted" header to `TARGET_JID`. Sends interrupted by a short
  disconnect wait for the automatic reconnect and retry instead of being
  counted as permanent failures.
- Optionally archives deleted media to Discord when `DISCORD_WEBHOOK_URL` is
  set: the bot downloads image/video/audio/document/sticker bytes, uploads them
  to the webhook, and sends only a text notification to WhatsApp. A background
  worker with a bounded queue and retry handles the upload; transient
  `not_connected` failures are retried after reconnect, and permanent failures
  fall back to the normal WhatsApp forward when `DISCORD_FALLBACK_FORWARD=true`.
- Intercepts `MESSAGE_EDIT` events (legacy and secret-encrypted), refreshes the
  cached parent, and sends a before/after notification when anti-delete is on.
- Serves `GET /health` on `0.0.0.0:$PORT` for monitoring.
- `!antidelete on|off` toggles the feature at runtime (default: on).
- `!ping` is the quick card (latency, uptime, bot RAM); `!stats` is the full
  host report (CPU, host/server uptime, load average, and cgroup-aware RAM so
  Render's 512 MB limit is shown). `!help`, `!health`, and `!version` are also
  public. All five are open to everyone, even when `OWNER_JID` is set.
- Public `!ping`/`!stats` have a per-sender+chat cooldown
  (`COMMAND_COOLDOWN_SECS`), and command replies are revoked after
  `COMMAND_REPLY_TTL_SECS`.
- `!cache` shows cache size, TTL, and RAM (owner-only, like `!antidelete`).
- `!rvo` sends revealed view-once media to the private chat, not the group. It
  never replies in the source chat, whether it succeeds or fails. The quoted
  stanza is resolved from the cache first, so a quote with stripped metadata
  still works when the bot received the original. Since November 2026 WhatsApp
  withholds view-once media from web-class linked devices, so the bot pairs as
  an Android-style companion by default; those sessions still receive view-once
  media from other users. A web-paired session only receives a placeholder and
  must be re-paired once with `!repair`.
- `!repair` (owner-only) deletes the stored session snapshot and exits so the
  next Render start requests a fresh pairing code. Use it after switching
  `COMPANION_PLATFORM`, or when the linked-device entry is stale.
- Commands older than `COMMAND_MAX_AGE_SECS` (default 300) are ignored, so
  the offline backlog replayed on reconnect cannot trigger stale commands.
  Anti-delete still processes offline messages.
- When `OWNER_JID` is set (comma-separated), only those JIDs (and the bot's own
  account) may run `!antidelete`, `!cache`, `!rvo`, and `!repair`; everyone else
  is ignored silently.
- Sender names use the WhatsApp push name; the library exposes no private-chat
  contact store, so saved contact names are unavailable.
- Backlog notifications are capped per startup (`BACKLOG_MAX_NOTIFICATIONS`)
  and older than `BACKLOG_MAX_AGE_HOURS`; redelivered revokes are deduplicated
  with a small FIFO+TTL set.
- `/health` exposes counters for skipped/denied/cooldown commands, duplicates,
  edits, backlog, and send failures.

## Build

```sh
cargo build --release
cargo test
```

Windows needs the MSVC toolchain (`rustup default stable-msvc` plus VS Build
Tools with the C++ workload). No native database library is required; Postgres
access uses pure Rust `sqlx` with rustls.

## Session storage (diskless)

The WhatsApp protocol runs against an in-memory backend. Reads and writes never
touch the network; a background task writes the whole session as one snapshot
row to Postgres/Neon every `DB_FLUSH_INTERVAL_SECS` (default `900` seconds),
and only when something changed. The first save after pairing is flushed
immediately so a restart does not require pairing again. On `SIGTERM` (Render
deploy/restart) or Ctrl+C, the bot shuts down the client and performs a final
flush.

Snapshots written before pairing finished (no registered phone number) are
discarded at startup, so they cannot make the next run attempt to log in with a
half-registered device. If WhatsApp invalidates the stored session (401 logout
or the device is unlinked from the phone), the snapshot is deleted; the next
start prints a fresh pairing code instead of retrying the dead session.

Render's zero-downtime deploy starts the new instance before stopping the old
one. Both share the same WhatsApp device identity, so the new socket is rejected
with `conflict=replaced`, which the library treats as terminal. If that conflict
arrives within 30 seconds of startup, the bot keeps `/health` green, waits 90
seconds for Render to stop the previous instance, then builds a fresh client and
reconnects. A conflict on a long-running instance is a handoff from a newer
deploy: the snapshot is flushed and the process exits. The final snapshot is
skipped only when a startup conflict is cancelled before this instance ever
served the session.

`/health` reads RAM only and never queries Postgres, so a monitoring ping does
not wake a suspended Neon compute. Without `DATABASE_URL`, the session is
RAM-only and is lost on restart; that mode is intended for local development.

## Run

```sh
PORT=8080 \
PAIR_PHONE=6281234567890 \
TARGET_JID=6281234567890@s.whatsapp.net \
DATABASE_URL=postgresql://user:password@host/db?sslmode=require \
DB_FLUSH_INTERVAL_SECS=900 \
RUST_LOG=info \
./target/release/wa-bot
```

| Variable | Meaning |
|---|---|
| `PAIR_PHONE` | Phone number for pairing-code login (international digits; `+`, spaces, and dashes are stripped). Omit to use a QR code. |
| `TARGET_JID` | Chat that receives anti-delete notifications. If unset, notifications go to this bot's own account ("message yourself"). Never defaults to a hardcoded number. |
| `PORT` | HTTP health-check port (default `8080`). |
| `DATABASE_URL` | Postgres/Neon connection string. Unset/empty = RAM-only session (lost on restart). |
| `DB_FLUSH_INTERVAL_SECS` | How often a dirty session snapshot is written to Postgres/Neon (default `900`, minimum `1`). |
| `COMPANION_PLATFORM` | `android` (default) pairs as a phone-class companion so view-once media from other users is delivered; `web` restores the old web-class profile. Changing it on an already paired session requires `!repair` first. |
| `WA_VERSION` | Pin the WhatsApp version as `major.minor.revision` instead of using the library's built-in build. The pin also skips the `web.whatsapp.com/sw.js` fetch, which cloud IPs often get rate-limited (HTTP 429) on. Leave unset unless the built-in version is rejected. |
| `OWNER_JID` | Comma-separated JIDs allowed to run `!antidelete`, `!cache`, `!rvo`, and `!repair`. Empty = anyone (legacy). `!ping`/`!stats`/`!help`/`!health`/`!version` are always public. |
| `DISCORD_WEBHOOK_URL` | Optional Discord webhook. When set, deleted media is uploaded there and WhatsApp receives only a text notification. Keep it secret. |
| `DISCORD_MAX_FILE_MB` | Max archived file size in MB (default `20`; Discord free tier is 20 MB as of August 2026). |
| `DISCORD_INCLUDE_STATUS` | Also archive deleted status media (default `false`). |
| `DISCORD_FALLBACK_FORWARD` | Forward media to WhatsApp when the Discord archive fails (default `true`). |
| `COMMAND_MAX_AGE_SECS` | Commands older than this are ignored (default `300`). |
| `COMMAND_COOLDOWN_SECS` | Per-sender+chat cooldown for `!ping`/`!stats` (default `5`, `0` = off). |
| `COMMAND_REPLY_TTL_SECS` | Command replies are revoked after this many seconds (default `30`, `0` = keep). |
| `BACKLOG_MAX_AGE_HOURS` | Backlog revokes older than this are dropped (default `24`, `0` = no limit). |
| `BACKLOG_MAX_NOTIFICATIONS` | Max backlog notifications per startup (default `30`, `0` = no limit). |
| `RUST_LOG` | `tracing` filter, e.g. `info` or `debug`. |

## Scope

This binary implements the anti-delete core plus `!antidelete`, `!ping`,
`!stats`, `!help`, `!health`, `!version`, `!cache`, `!rvo`, and `!repair`, plus
edited-message detection and optional Discord media archiving. The old Node.js
bot has been removed from this repository — the former JavaScript commands
(downloaders, stickers, OCR, Jarvis AI) are **not** ported yet. See
[USAGE.md](USAGE.md) for the full feature list, configuration, and known
limitations.

## License

Apache License 2.0. See [LICENSE](../../LICENSE) and [NOTICE](../../NOTICE).
