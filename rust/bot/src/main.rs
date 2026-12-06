// WhatsApp anti-delete bot
// Copyright 2026 Velubby
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::{extract::State, response::Json, routing::get, serve, Router};
use serde::Serialize;
use tokio::sync::{mpsc, Mutex, RwLock};
use tracing::{debug, error, info, warn};
use whatsapp_rust::download::{DownloadLimits, DownloadParams};
use whatsapp_rust::pair_code::{PairCodeOptions, PairCodeRejection};
use whatsapp_rust::prelude::*;
use whatsapp_rust::send::{RevokeType, SendError};
use whatsapp_rust::types::events::{PairingCodeError, UnavailableType};
use whatsapp_rust::upload::UploadOptions;
use whatsapp_rust::version::{WA_WEB_VERSION, WA_WEB_VERSION_STR};
use whatsapp_rust::wacore::download::MediaType;
use whatsapp_rust::wacore::store::DevicePropsOverride;
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::ClientProfile;
use whatsapp_rust::ErrorChainExt;

mod store;

use store::PostgresStore;

#[derive(Clone)]
struct AppState {
    message_cache: Arc<Mutex<MessageCache>>,
    anti_delete_enabled: Arc<RwLock<bool>>,
    target_jid: Option<Jid>,
    started_at: Arc<Instant>,
    /// Counters for the lightweight stats feature.
    stats: Arc<Mutex<Stats>>,
    /// Separate, much smaller cache for status@broadcast updates.
    status_cache: Arc<Mutex<MessageCache>>,
    /// True when OWNER_JID is set, i.e. !antidelete and !rvo are restricted.
    commands_restricted: bool,
    /// Discord webhook archive. None when DISCORD_WEBHOOK_URL is unset.
    discord: Option<DiscordArchive>,
    /// Diskless session backend (RAM + periodic Postgres/Neon snapshot).
    session_store: PostgresStore,
    /// How often the session snapshot is flushed, for `/health` only.
    db_flush_interval_secs: u64,
}

#[derive(Clone)]
struct DiscordArchive {
    config: DiscordConfig,
    tx: mpsc::Sender<DiscordJob>,
}

#[derive(Clone)]
struct DiscordConfig {
    webhook_url: String,
    max_file_bytes: u64,
    include_status: bool,
    fallback_forward: bool,
    http: reqwest::Client,
}

/// One media message waiting to be downloaded and archived on Discord.
struct DiscordJob {
    client: Arc<Client>,
    cached: CachedMessage,
    destination: Jid,
    location: String,
    deleted_at: String,
    is_status: bool,
}

/// Download metadata shared by every supported media type.
struct MediaInfo {
    kind: &'static str,
    mime: String,
    sha: Vec<u8>,
    enc_sha: Vec<u8>,
    length: u64,
    key: Vec<u8>,
    path: String,
    file_name: Option<String>,
    media_type: MediaType,
}

struct RawMedia<'a> {
    kind: &'static str,
    mime: Option<&'a str>,
    sha: Option<&'a [u8]>,
    enc_sha: Option<&'a [u8]>,
    length: Option<u64>,
    key: Option<&'a [u8]>,
    direct_path: Option<&'a str>,
    url: Option<&'a str>,
    file_name: Option<&'a str>,
    media_type: MediaType,
    default_mime: &'static str,
}

enum ArchiveFailure {
    TooLarge { size: u64, limit: u64 },
    Unsupported,
    Failed(anyhow::Error),
}

#[derive(Default)]
struct Stats {
    captured: u64,
    recovered: u64,
    media_recovered: u64,
    revoked_ignored_self: u64,
    revoke_misses: u64,
    /// View-once placeholders WhatsApp withheld from this linked device.
    view_once_unavailable: u64,
    statuses_captured: u64,
    statuses_recovered: u64,
    /// Commands skipped because they came from the offline backlog.
    commands_skipped: u64,
    /// Commands rejected because the sender is not an owner.
    commands_denied: u64,
    /// Revoke notifications skipped as duplicates.
    duplicates_ignored: u64,
    /// Message edits found in the cache and refreshed.
    edits_captured: u64,
    /// Edit notifications successfully sent.
    edits_recovered: u64,
    /// Edits for a parent that was no longer in the cache.
    edits_missed: u64,
    /// Public commands ignored because their per-sender cooldown was active.
    commands_cooldown: u64,
    /// Backlog revokes forwarded / skipped by the flood guard.
    backlog_forwarded: u64,
    backlog_skipped: u64,
    /// Send failures while relaying anti-delete notifications.
    send_failures: u64,
    /// Whether the "backlog cap reached" notice was already sent.
    backlog_notice_sent: bool,
    /// Media messages handed to the Discord archive worker.
    discord_queued: u64,
    /// Media files successfully uploaded to Discord.
    discord_archived: u64,
    /// Discord archive attempts that failed during download/upload.
    discord_failed: u64,
    /// Media files skipped because they exceed DISCORD_MAX_FILE_MB.
    discord_too_large: u64,
    /// Media types without usable download metadata.
    discord_skipped: u64,
    /// Jobs dropped because the local Discord queue was full or closed.
    discord_queue_full: u64,
}

/// Cache tag for a view-once whose media WhatsApp withheld from this linked
/// device. Keeping the placeholder lets a later REVOKE still produce an
/// anti-delete notification (without the media).
const VIEW_ONCE_UNAVAILABLE: &str = "view_once_unavailable";

/// How many times an operation interrupted by a transport drop is retried.
const TRANSIENT_ATTEMPTS: u32 = 3;
/// How long a retry waits for the auto-reconnect loop to restore the session.
const RECONNECT_WAIT: Duration = Duration::from_secs(120);
/// Pairing-code retry budget per process, and the delays between attempts.
const PAIR_MAX_ATTEMPTS: u32 = 4;
const PAIR_RETRY_DELAY: Duration = Duration::from_secs(5);
const PAIR_RETRY_THROTTLED: Duration = Duration::from_secs(60);
const PAIR_RETRY_SERVER: Duration = Duration::from_secs(30);
const PAIR_SOCKET_WAIT: Duration = Duration::from_secs(60);

/// Render keeps the previous instance (and its WhatsApp socket) alive for 60
/// seconds after the new instance passes its health check, then gives it up to
/// 30 more seconds to exit. A new instance that reaches WhatsApp during that
/// window is rejected with `conflict=replaced`, which the library treats as
/// terminal. Wait out the overlap instead of exiting.
const CONFLICT_RETRY_WAIT: Duration = Duration::from_secs(90);
/// A replaced conflict this soon after a bot start is the deploy overlap, not
/// a long-running session being taken over by a newer instance.
const CONFLICT_STARTUP_WINDOW: Duration = Duration::from_secs(30);

struct MessageCache {
    messages: HashMap<String, CachedMessage>,
    /// Insertion order used for eviction. Existing ids are moved to the back.
    order: VecDeque<String>,
    /// 0 = no cap (grows for the lifetime of the process).
    max_size: usize,
    /// None = entries never expire by age.
    ttl: Option<Duration>,
}

#[derive(Clone)]
struct CachedMessage {
    id: String,
    from: Jid,
    sender: Jid,
    sender_name: String,
    body: String,
    msg_type: String,
    message: Arc<wa::Message>,
    timestamp: u64,
    cached_at: u64,
}

#[derive(Serialize)]
struct HealthResponse {
    status: String,
    version: String,
    uptime_secs: u64,
    cached_messages: usize,
    cache_max: usize,
    cache_ttl_days: u64,
    status_cached: usize,
    anti_delete_enabled: bool,
    /// Resident set size in megabytes (physical RAM held by this process).
    rss_mb: f64,
    captured: u64,
    recovered: u64,
    media_recovered: u64,
    revoked_ignored_self: u64,
    revoke_misses: u64,
    view_once_unavailable: u64,
    statuses_captured: u64,
    statuses_recovered: u64,
    commands_restricted: bool,
    commands_skipped: u64,
    commands_denied: u64,
    commands_cooldown: u64,
    duplicates_ignored: u64,
    edits_captured: u64,
    edits_recovered: u64,
    edits_missed: u64,
    backlog_forwarded: u64,
    backlog_skipped: u64,
    send_failures: u64,
    discord_enabled: bool,
    discord_max_file_mb: u64,
    discord_queued: u64,
    discord_archived: u64,
    discord_failed: u64,
    discord_too_large: u64,
    discord_skipped: u64,
    discord_queue_full: u64,
    /// True when DATABASE_URL is configured (no query is made here).
    session_persistent: bool,
    db_flush_interval_secs: u64,
}

/// Samples this process's resident memory without an external command.
fn rss_mb() -> f64 {
    let pid = sysinfo::Pid::from_u32(std::process::id());
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), false);
    sys.process(pid)
        .map(|p| p.memory() as f64 / 1024.0 / 1024.0)
        .unwrap_or(0.0)
}

/// Cached sysinfo handle. CPU usage is a delta between two refreshes, so the
/// handle is created once and reused instead of being rebuilt per command.
struct SystemMonitor {
    sys: sysinfo::System,
    cpu_usage: f32,
    last_cpu_refresh: Option<Instant>,
}

static SYSTEM_MONITOR: std::sync::OnceLock<std::sync::Mutex<SystemMonitor>> =
    std::sync::OnceLock::new();

fn system_monitor() -> &'static std::sync::Mutex<SystemMonitor> {
    SYSTEM_MONITOR.get_or_init(|| {
        let sys = sysinfo::System::new_with_specifics(
            sysinfo::RefreshKind::nothing()
                .with_memory(sysinfo::MemoryRefreshKind::everything())
                .with_cpu(sysinfo::CpuRefreshKind::everything()),
        );
        std::sync::Mutex::new(SystemMonitor {
            sys,
            cpu_usage: 0.0,
            last_cpu_refresh: None,
        })
    })
}

/// Warms up the CPU baseline so the first `!ping`/`!stats` has a real delta.
fn prime_system_monitor() {
    system_snapshot();
}

/// Host/container resources shown by `!ping` and `!stats`.
struct SystemSnapshot {
    cpu_usage: f32,
    cpu_cores: usize,
    cpu_brand: String,
    cpu_quota: Option<f64>,
    load: Option<(f64, f64, f64)>,
    mem_used: u64,
    mem_total: u64,
    hostname: String,
    server_uptime_secs: u64,
}

fn system_snapshot() -> SystemSnapshot {
    let monitor = system_monitor();
    let mut monitor = monitor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // sysinfo refuses to update CPU usage more often than this interval.
    if monitor
        .last_cpu_refresh
        .is_none_or(|at| at.elapsed() >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL)
    {
        monitor.sys.refresh_cpu_usage();
        monitor.cpu_usage = monitor.sys.global_cpu_usage();
        monitor.last_cpu_refresh = Some(Instant::now());
    }
    monitor.sys.refresh_memory();

    let cores = monitor.sys.cpus().len().max(1);
    let brand = monitor
        .sys
        .cpus()
        .first()
        .map(|cpu| cpu.brand().trim().to_string())
        .filter(|brand| !brand.is_empty())
        .unwrap_or_else(|| "Unknown CPU".to_string());

    // Render caps CPU through a cgroup quota (Free = 0.1 core). Report usage
    // relative to that quota instead of the host's whole core count.
    let quota = cpu_quota_cores();
    let usage = match quota {
        Some(quota) if quota > 0.0 && quota < cores as f64 => {
            (monitor.cpu_usage as f64 * cores as f64 / quota).min(100.0) as f32
        }
        _ => monitor.cpu_usage,
    };

    // Prefer the cgroup limit: Render Free shows 512 MB even though
    // /proc/meminfo exposes the host's full RAM.
    let (mem_used, mem_total) = match monitor.sys.cgroup_limits() {
        Some(limits) if limits.total_memory > 0 => (
            limits.total_memory.saturating_sub(limits.free_memory),
            limits.total_memory,
        ),
        _ => (monitor.sys.used_memory(), monitor.sys.total_memory()),
    };

    #[cfg(unix)]
    let load = {
        let load = sysinfo::System::load_average();
        Some((load.one, load.five, load.fifteen))
    };
    #[cfg(not(unix))]
    let load = None;

    SystemSnapshot {
        cpu_usage: usage,
        cpu_cores: cores,
        cpu_brand: brand,
        cpu_quota: quota,
        load,
        mem_used,
        mem_total,
        hostname: sysinfo::System::host_name().unwrap_or_else(|| "unknown".to_string()),
        server_uptime_secs: sysinfo::System::uptime(),
    }
}

/// CPU quota in cores for the current cgroup, when the runtime sets one.
#[cfg(target_os = "linux")]
fn cpu_quota_cores() -> Option<f64> {
    fn read(path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    // cgroup v2: "max 100000" (no limit) or "<quota> <period>".
    if let Some(raw) = read("/sys/fs/cgroup/cpu.max") {
        let mut parts = raw.split_whitespace();
        let quota = parts.next()?;
        let period = parts.next()?.parse::<f64>().ok()?;
        if quota != "max" && period > 0.0 {
            if let Ok(quota) = quota.parse::<f64>() {
                if quota > 0.0 {
                    return Some(quota / period);
                }
            }
        }
    }

    // cgroup v1 fallback.
    let quota = read("/sys/fs/cgroup/cpu/cpu.cfs_quota_us")?
        .trim()
        .parse::<f64>()
        .ok()?;
    let period = read("/sys/fs/cgroup/cpu/cpu.cfs_period_us")?
        .trim()
        .parse::<f64>()
        .ok()?;
    (quota > 0.0 && period > 0.0).then_some(quota / period)
}

#[cfg(not(target_os = "linux"))]
fn cpu_quota_cores() -> Option<f64> {
    None
}

fn format_mem(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{:.1} MB", mb)
    }
}

fn format_cores(cores: f64) -> String {
    let rounded = (cores * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < f64::EPSILON {
        format!("{rounded:.0}")
    } else {
        format!("{rounded:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

fn usage_bar(percent: f32) -> String {
    const WIDTH: usize = 10;
    let filled = ((percent.clamp(0.0, 100.0) / 100.0) * WIDTH as f32).round() as usize;
    let mut bar = String::with_capacity(WIDTH);
    for index in 0..WIDTH {
        bar.push(if index < filled { '█' } else { '░' });
    }
    bar
}

fn format_datetime_id(now: chrono::DateTime<chrono::Utc>) -> String {
    use chrono::Datelike;

    const DAYS: [&str; 7] = [
        "Senin", "Selasa", "Rabu", "Kamis", "Jumat", "Sabtu", "Minggu",
    ];
    const MONTHS: [&str; 12] = [
        "Januari",
        "Februari",
        "Maret",
        "April",
        "Mei",
        "Juni",
        "Juli",
        "Agustus",
        "September",
        "Oktober",
        "November",
        "Desember",
    ];

    let local = now.with_timezone(&chrono_tz::Asia::Jakarta);
    format!(
        "{}, {:02} {} {} pukul {}",
        DAYS[local.weekday().num_days_from_monday() as usize],
        local.day(),
        MONTHS[local.month0() as usize],
        local.year(),
        local.format("%H.%M.%S")
    )
}

/// Age of the incoming message: phone -> WhatsApp -> bot.
fn message_latency_ms(info: &MessageInfo) -> i64 {
    let now = chrono::Utc::now();
    // The envelope's `sts` attribute carries microseconds; the `t` attribute
    // (and therefore `info.timestamp`) only has second precision.
    if let Some(server_us) = info.server_timestamp_us {
        let elapsed_us = now.timestamp_micros() - server_us;
        // Ignore implausible values (unit/clock mismatch) and fall back.
        if (0..86_400_000_000).contains(&elapsed_us) {
            return elapsed_us / 1000;
        }
    }
    now.signed_duration_since(info.timestamp)
        .num_milliseconds()
        .max(0)
}

/// Quick liveness card: latency, local time, bot uptime and process RAM.
fn ping_report(started: &Instant, latency_ms: i64) -> String {
    format!(
        "🏓 *Pong!*\n━━━━━━━━━━━━━━━\n📡 Latency: {} ms\n🕐 Waktu: {}\n⏱️ Uptime: {}\n💾 RAM Bot: {:.1} MB\n\n✅ Status: Online",
        latency_ms,
        format_datetime_id(chrono::Utc::now()),
        format_uptime(started.elapsed().as_secs()),
        rss_mb(),
    )
}

/// Full resource card: host/CPU, cgroup memory and load average.
fn stats_report(started: &Instant, latency_ms: i64) -> String {
    let snapshot = system_snapshot();
    let mut report = format!(
        "📊 *Statistik Bot*\n━━━━━━━━━━━━━━━\n📡 Latency: {} ms\n🕐 Waktu: {}\n\n🤖 *BOT INFO*\n├ Uptime Bot: {}\n├ Versi: v{}\n└ Platform: {} ({})\n",
        latency_ms,
        format_datetime_id(chrono::Utc::now()),
        format_uptime(started.elapsed().as_secs()),
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );

    let cpu_limit = match snapshot.cpu_quota {
        Some(quota) if quota > 0.0 && quota < snapshot.cpu_cores as f64 => {
            format!(", limit {} vCPU", format_cores(quota))
        }
        _ => String::new(),
    };
    report.push_str(&format!(
        "\n🖥️ *SERVER INFO*\n├ Hostname: {}\n├ Uptime Server: {}\n└ CPU: {} ({} core{})\n",
        snapshot.hostname,
        format_uptime(snapshot.server_uptime_secs),
        snapshot.cpu_brand,
        snapshot.cpu_cores,
        cpu_limit,
    ));

    let ram_pct = if snapshot.mem_total > 0 {
        snapshot.mem_used as f64 / snapshot.mem_total as f64 * 100.0
    } else {
        0.0
    };
    report.push_str(&format!(
        "\n📊 *RESOURCE USAGE*\n├ CPU Usage: {:.1}% [{}]\n",
        snapshot.cpu_usage,
        usage_bar(snapshot.cpu_usage),
    ));
    if let Some((one, five, fifteen)) = snapshot.load {
        report.push_str(&format!(
            "├ Load Avg: {one:.2} | {five:.2} | {fifteen:.2}\n"
        ));
    }
    report.push_str(&format!(
        "├ RAM: {} / {} ({:.1}%)\n│  [{}]\n└ RAM Bot: {:.1} MB\n\n✅ Status: Online",
        format_mem(snapshot.mem_used),
        format_mem(snapshot.mem_total),
        ram_pct,
        usage_bar(ram_pct as f32),
        rss_mb(),
    ));

    report
}

impl MessageCache {
    fn new(max_size: usize, ttl: Option<Duration>) -> Self {
        Self {
            messages: HashMap::new(),
            order: VecDeque::new(),
            max_size,
            ttl,
        }
    }

    fn is_expired(ttl: &Option<Duration>, cached_at: u64, now: u64) -> bool {
        match ttl {
            Some(ttl) => now.saturating_sub(cached_at) >= ttl.as_secs(),
            None => false,
        }
    }

    fn purge_expired(&mut self, now: u64) {
        if self.ttl.is_none() {
            return;
        }
        let ttl = &self.ttl;
        self.messages
            .retain(|_, v| !Self::is_expired(ttl, v.cached_at, now));
        self.order.retain(|k| self.messages.contains_key(k));
    }

    fn insert(&mut self, msg: CachedMessage) {
        let now = current_timestamp();
        self.purge_expired(now);

        let id = msg.id.clone();
        if self.messages.remove(&id).is_some() {
            self.order.retain(|k| k != &id);
        }

        // Evict only when a finite cap is configured (max_size == 0 means unlimited).
        if self.max_size > 0 {
            while self.messages.len() >= self.max_size {
                match self.order.pop_front() {
                    Some(oldest) => {
                        self.messages.remove(&oldest);
                    }
                    None => break,
                }
            }
        }

        self.messages.insert(id.clone(), msg);
        self.order.push_back(id);
    }

    /// Removes and returns an entry (used by revoke handling).
    fn get(&mut self, id: &str) -> Option<CachedMessage> {
        let now = current_timestamp();
        self.purge_expired(now);
        let found = self.messages.remove(id);
        if found.is_some() {
            self.order.retain(|k| k != id);
        }
        found
    }

    /// Returns a clone without removing the entry (used by !rvo, which must
    /// not consume a message that anti-delete may still need).
    fn peek(&mut self, id: &str) -> Option<CachedMessage> {
        let now = current_timestamp();
        self.purge_expired(now);
        self.messages.get(id).cloned()
    }

    /// Applies an edit to the cached parent and returns the previous entry.
    fn update_from_edit(&mut self, id: &str, edited: &wa::Message) -> Option<CachedMessage> {
        let now = current_timestamp();
        self.purge_expired(now);

        let old = self.messages.get(id)?.clone();
        let entry = self.messages.get_mut(id)?;
        entry.body = extract_message_text(edited);
        entry.msg_type = classify_message_type(edited);
        entry.message = Arc::new(edited.clone());
        entry.cached_at = now;
        let updated = entry.clone();

        // Refresh recency so an actively edited message is not the next eviction.
        self.order.retain(|k| k != id);
        self.order.push_back(id.to_string());

        let _ = updated;
        Some(old)
    }

    fn len(&self) -> usize {
        self.messages.len()
    }

    fn max_size(&self) -> usize {
        self.max_size
    }

    fn ttl_days(&self) -> u64 {
        self.ttl.map(|ttl| ttl.as_secs() / 86_400).unwrap_or(0)
    }
}

/// Small FIFO + TTL set used to drop duplicate revoke notifications when an
/// interrupted offline drain redelivers the same message.
struct RecentSet {
    seen: HashMap<String, u64>,
    order: VecDeque<String>,
    max_size: usize,
    ttl_secs: u64,
}

impl RecentSet {
    fn new(max_size: usize, ttl: Duration) -> Self {
        Self {
            seen: HashMap::new(),
            order: VecDeque::new(),
            max_size,
            ttl_secs: ttl.as_secs(),
        }
    }

    fn purge(&mut self, now: u64) {
        if self.ttl_secs == 0 {
            return;
        }
        self.seen
            .retain(|_, at| now.saturating_sub(*at) < self.ttl_secs);
        self.order.retain(|k| self.seen.contains_key(k));
    }

    /// Returns true when the key is new, false when it was already seen.
    fn mark_at(&mut self, key: &str, now: u64) -> bool {
        self.purge(now);
        if self.seen.contains_key(key) {
            return false;
        }
        if self.max_size > 0 {
            while self.seen.len() >= self.max_size {
                match self.order.pop_front() {
                    Some(old) => {
                        self.seen.remove(&old);
                    }
                    None => break,
                }
            }
        }
        self.seen.insert(key.to_string(), now);
        self.order.push_back(key.to_string());
        true
    }

    fn mark(&mut self, key: &str) -> bool {
        self.mark_at(key, current_timestamp())
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn format_time(timestamp: u64) -> String {
    use chrono::{DateTime, Utc};
    DateTime::<Utc>::from_timestamp(timestamp as i64, 0)
        .map(|dt| {
            dt.with_timezone(&chrono_tz::Asia::Jakarta)
                .format("%d/%m/%Y %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "Unknown".to_string())
}

/// Draws the pairing payload as a scannable QR in the terminal.
fn print_qr(data: &str) {
    match qrcode::QrCode::new(data.as_bytes()) {
        Ok(code) => {
            let art = code
                .render::<qrcode::render::unicode::Dense1x2>()
                .quiet_zone(true)
                .build();
            println!(
                "\n=== Scan in WhatsApp > Linked devices > Link a device ===\n\n{}\n\n(QR is valid for ~20 seconds; a new one is printed automatically.)\n",
                art
            );
        }
        Err(e) => {
            println!("Failed to render QR ({e}). Raw payload:\n{data}\n");
        }
    }
}

/// Parses `WA_VERSION` as a `major.minor.revision` triple.
fn parse_wa_version(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.trim().split('.');
    let primary = parts.next()?.parse().ok()?;
    let secondary = parts.next()?.parse().ok()?;
    let tertiary = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((primary, secondary, tertiary))
}

/// Whether a failure was the transport going away instead of an operation
/// being refused. The client's run loop reconnects on its own, so these are
/// worth retrying rather than reporting as permanent failures.
fn is_transient_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is_transport_unavailable()
}

/// Waits for the reconnect loop to restore a usable session. Returns false
/// when the wait times out; the caller keeps the original error.
async fn wait_for_reconnect(client: &Client, attempt: u32) -> bool {
    if attempt > 1 {
        tokio::time::sleep(Duration::from_secs(u64::from(attempt - 1) * 5)).await;
    }
    match client.wait_for_session_ready(RECONNECT_WAIT).await {
        Ok(()) => {
            info!("Connection restored; retrying interrupted operation");
            true
        }
        Err(error) => {
            warn!(
                "Reconnect wait timed out after {}s: {error}",
                RECONNECT_WAIT.as_secs()
            );
            false
        }
    }
}

/// Boxed send future so a retry loop can call `send_message`/`forward_message`
/// without naming their opaque return types.
type SendFuture = Pin<Box<dyn Future<Output = std::result::Result<(), SendError>> + Send>>;

/// Runs a send operation, retrying it after the client reconnects when the
/// only thing that failed was the transport. `operation` must clone what it
/// needs so every attempt owns a fresh request.
async fn send_with_reconnect<F>(client: &Arc<Client>, label: &str, mut operation: F) -> Result<()>
where
    F: FnMut() -> SendFuture,
{
    for attempt in 1..=TRANSIENT_ATTEMPTS {
        match operation().await {
            Ok(()) => return Ok(()),
            Err(error) if is_transient_error(&error) && attempt < TRANSIENT_ATTEMPTS => {
                warn!(
                    "{label} interrupted by disconnect (attempt {attempt}/{TRANSIENT_ATTEMPTS}); waiting for reconnect"
                );
                if !wait_for_reconnect(client, attempt).await {
                    return Err(error.into());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("the retry loop returns on every path")
}

/// Decides how long to wait before requesting a replacement pair code.
/// `None` means the server's refusal is final, so retrying would only spend
/// the per-number budget.
fn pair_retry_delay(error: &PairingCodeError) -> Option<Duration> {
    match error.rejection {
        Some(PairCodeRejection::FeatureNotAvailable) | Some(PairCodeRejection::Forbidden) => None,
        _ => Some(error.backoff.unwrap_or_else(|| match error.rejection {
            Some(rejection) if rejection.is_throttled() => PAIR_RETRY_THROTTLED,
            Some(PairCodeRejection::InternalServerError) => PAIR_RETRY_SERVER,
            _ => PAIR_RETRY_DELAY,
        })),
    }
}

/// Schedules a replacement code after a failed request. The library suppresses
/// this event for a request that lost the flow to another caller, so only
/// failures that actually ended the flow arrive here.
fn schedule_pair_retry(
    error: PairingCodeError,
    client: Arc<Client>,
    options: PairCodeOptions,
    failures: Arc<AtomicU32>,
    queued: Arc<AtomicBool>,
) {
    if client.is_logged_in() {
        return;
    }
    let Some(delay) = pair_retry_delay(&error) else {
        error!("Pairing code refused permanently: {}", error.error);
        if error.rejection == Some(PairCodeRejection::FeatureNotAvailable) {
            error!("Phone-number linking is disabled for this account; use QR instead");
        }
        return;
    };
    let attempt = failures.fetch_add(1, Ordering::Relaxed) + 1;
    if attempt > PAIR_MAX_ATTEMPTS {
        error!(
            "Pairing code failed {attempt} times; giving up until the next restart ({})",
            error.error
        );
        return;
    }
    warn!(
        "Pairing code request failed (attempt {attempt}/{PAIR_MAX_ATTEMPTS}): {}; retrying in {}s",
        error.error,
        delay.as_secs()
    );
    queue_pair_request(client, options, queued, delay);
}

/// Spawns one code request. The guard keeps error/refresh handlers from
/// stacking requests; it is released before `pair_with_code` so the event that
/// call dispatches can queue the next attempt.
fn queue_pair_request(
    client: Arc<Client>,
    options: PairCodeOptions,
    queued: Arc<AtomicBool>,
    delay: Duration,
) {
    if queued.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if client.is_logged_in() {
            queued.store(false, Ordering::SeqCst);
            return;
        }
        // A reconnect may still be in backoff. Waiting here avoids spending
        // retry attempts on a socket that is not there yet.
        if let Err(error) = client.wait_for_socket_ready(PAIR_SOCKET_WAIT).await {
            warn!("Pairing code retry is waiting for a connection: {error}");
        }
        queued.store(false, Ordering::SeqCst);
        if client.is_logged_in() {
            return;
        }
        debug!("Requesting a replacement pairing code");
        if let Err(error) = client.pair_with_code(options).await {
            debug!("Pairing code retry failed: {error}");
        }
    });
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    info!("Starting WhatsApp anti-delete bot");

    // CPU usage is sampled as a delta; prime it now so the first !ping/!stats
    // already reports the average since startup instead of an empty window.
    prime_system_monitor();

    // No hardcoded recipient. When TARGET_JID is unset, notifications go to this
    // bot's own account ("message yourself") instead of leaking to a stranger.
    let target_jid: Option<Jid> = match std::env::var("TARGET_JID") {
        Ok(v) if !v.trim().is_empty() => Some(
            v.trim()
                .parse::<Jid>()
                .map_err(|e| anyhow::anyhow!("Invalid TARGET_JID ({v}): {e}"))?,
        ),
        _ => None,
    };

    // Accept "+62 812-3456-7890" style input: `pair_with_code` builds the JID
    // from this value verbatim, so only digits may remain.
    let pair_phone = std::env::var("PAIR_PHONE")
        .ok()
        .map(|v| v.chars().filter(char::is_ascii_digit).collect::<String>())
        .filter(|v| !v.is_empty());
    // Since November 2026 WhatsApp withholds view-once media from web-class
    // companions; phone-class companions still receive it. Pairing as Android
    // is the only way `!rvo` can recover view-once messages sent by others.
    // Set COMPANION_PLATFORM=web to get the old behavior back.
    let companion_platform = std::env::var("COMPANION_PLATFORM")
        .unwrap_or_else(|_| "android".to_string())
        .trim()
        .to_ascii_lowercase();
    let android_companion = companion_platform != "web";
    if !matches!(companion_platform.as_str(), "android" | "web") {
        warn!(
            "Unknown COMPANION_PLATFORM={:?}; using android",
            companion_platform
        );
    }

    // The library normally fetches the current WhatsApp Web version from
    // web.whatsapp.com/sw.js. Cloud IPs (Render included) frequently get HTTP
    // 429 there, which aborts the connect before a pairing code can be issued.
    // Pin the version compiled into the library; WA_VERSION can override it.
    let wa_version = match std::env::var("WA_VERSION") {
        Ok(raw) if !raw.trim().is_empty() => match parse_wa_version(&raw) {
            Some(version) => {
                info!(
                    "WhatsApp version: {}.{}.{} (WA_VERSION)",
                    version.0, version.1, version.2
                );
                version
            }
            None => {
                warn!(
                    "Invalid WA_VERSION={:?}; using built-in {}",
                    raw, WA_WEB_VERSION_STR
                );
                WA_WEB_VERSION
            }
        },
        _ => {
            info!("WhatsApp version: {} (built-in)", WA_WEB_VERSION_STR);
            WA_WEB_VERSION
        }
    };
    let port: u16 = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".to_string())
        .parse()?;
    // Diskless session: the protocol store runs in RAM and snapshots to
    // Postgres/Neon every DB_FLUSH_INTERVAL_SECS (default 15 minutes). When
    // DATABASE_URL is unset, the session is RAM-only (local development).
    let database_url = std::env::var("DATABASE_URL").ok();
    let db_flush_interval_secs: u64 = std::env::var("DB_FLUSH_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(900)
        .max(1);
    let session_store = PostgresStore::connect(database_url.as_deref()).await?;
    if session_store.is_persistent() {
        info!(
            "Storage: Postgres/Neon (snapshot every {}s)",
            db_flush_interval_secs
        );
    }

    // Cache shape is configurable. `CACHE_MAX=0` disables the cap entirely and
    // `CACHE_TTL_DAYS=0` disables expiry, so nothing is ever evicted.
    // The default keeps RAM tiny on a 512 MB Render tier.
    let cache_max: usize = std::env::var("CACHE_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let cache_ttl_days: u64 = std::env::var("CACHE_TTL_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(7);
    let cache_ttl =
        (cache_ttl_days > 0).then(|| Duration::from_secs(cache_ttl_days * 24 * 60 * 60));

    // WhatsApp menahan pesan selama device offline lalu mengirimnya saat
    // reconnect (offline sync). Command dari backlog itu tidak boleh dijalankan
    // saat startup, jadi command yang lebih tua dari batas ini diabaikan.
    let command_max_age_secs: i64 = std::env::var("COMMAND_MAX_AGE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);

    // Public commands are rate-limited per sender+chat. 0 disables the limit.
    let command_cooldown_secs: u64 = std::env::var("COMMAND_COOLDOWN_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    // Command replies are revoked after this many seconds. 0 keeps them.
    let command_reply_ttl_secs: u64 = std::env::var("COMMAND_REPLY_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);

    // Command access: !ping, !stats, !help, !health and !version are public.
    // Empty OWNER_JID keeps !antidelete, !rvo and !cache open to everyone
    // (legacy behavior); otherwise only these JIDs (comma-separated) may run
    // them. Messages from the bot's own account are always allowed.
    let owner_jids: Vec<Jid> = match std::env::var("OWNER_JID") {
        Ok(v) if !v.trim().is_empty() => v
            .split(',')
            .map(|raw| {
                raw.trim()
                    .parse::<Jid>()
                    .map_err(|e| anyhow::anyhow!("invalid OWNER_JID ({}): {e}", raw.trim()))
            })
            .collect::<Result<Vec<_>>>()?,
        _ => Vec::new(),
    };
    if owner_jids.is_empty() {
        warn!("OWNER_JID empty: owner commands are open to everyone");
    } else {
        let list = owner_jids
            .iter()
            .map(|j| j.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        info!("Owner commands: {}", list);
    }

    // Backlog anti-delete flood guard. Revokes from the offline drain older
    // than the age limit are dropped, and at most `max_notifications` backlog
    // notices are forwarded per startup (0 = no limit).
    let backlog_max_age_hours: i64 = std::env::var("BACKLOG_MAX_AGE_HOURS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    let backlog_max_notifications: u64 = std::env::var("BACKLOG_MAX_NOTIFICATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);

    let stats = Arc::new(Mutex::new(Stats::default()));
    let discord = match load_discord_config()? {
        Some(config) => {
            // Bounded queue: a dead webhook must not grow memory without limit.
            let (tx, rx) = mpsc::channel::<DiscordJob>(64);
            let worker_config = config.clone();
            let worker_stats = stats.clone();
            tokio::spawn(discord_worker(rx, worker_config, worker_stats));
            info!(
                "Discord archive: on (max {} MB)",
                config.max_file_bytes / (1024 * 1024)
            );
            Some(DiscordArchive { config, tx })
        }
        None => {
            info!("Discord: disabled");
            None
        }
    };

    let state = AppState {
        message_cache: Arc::new(Mutex::new(MessageCache::new(cache_max, cache_ttl))),
        anti_delete_enabled: Arc::new(RwLock::new(true)),
        target_jid: target_jid.clone(),
        started_at: Arc::new(Instant::now()),
        stats: stats.clone(),
        status_cache: Arc::new(Mutex::new(MessageCache::new(500, None))),
        commands_restricted: !owner_jids.is_empty(),
        discord,
        session_store: session_store.clone(),
        db_flush_interval_secs,
    };

    // Health check server for Render
    let health_state = state.clone();
    let health_router = Router::new()
        .route("/health", get(health_check))
        .with_state(health_state);

    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", port)).await?;
    info!("Health server: 0.0.0.0:{}", port);
    tokio::spawn(async move {
        if let Err(e) = serve(listener, health_router).await {
            error!("Health server failed: {}", e);
        }
    });

    // One shutdown signal for the whole process. It outlives individual bot
    // builds so a SIGTERM that lands while a conflict retry is being rebuilt is
    // not missed and Render never has to SIGKILL the process before the final
    // snapshot.
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    // Write-behind flusher. The first device save after pairing wakes it
    // immediately so a restart does not force another pairing; later saves ride
    // the normal interval, keeping Neon asleep between snapshots.
    if session_store.is_persistent() {
        let flusher = session_store.clone();
        let interval = Duration::from_secs(db_flush_interval_secs);
        tokio::spawn(async move {
            loop {
                let from_hint = tokio::select! {
                    _ = tokio::time::sleep(interval) => false,
                    _ = flusher.wait_for_save_hint() => true,
                };
                if let Err(e) = flusher.flush_now().await {
                    warn!("Snapshot failed: {e}");
                    // Retry once after a minute: a suspended Neon compute often
                    // rejects the first connection while waking. If it still
                    // fails, wait for the normal interval so a down database is
                    // not hammered.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    if let Err(e) = flusher.flush_now().await {
                        warn!("Snapshot retry failed: {e}");
                    }
                }
                if from_hint {
                    // Pairing writes sync keys and identities shortly after the
                    // device save. One settle flush captures that tail so an
                    // immediate restart does not lose the new session.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    if let Err(e) = flusher.flush_now().await {
                        warn!("Post-pairing snapshot failed: {e}");
                    }
                }
            }
        });
    }

    let mut session_rejected = false;
    let mut skip_final_flush = false;

    // Rebuild the bot when a Render deploy overlaps with the previous instance.
    // Each build starts a fresh client over the same in-memory backend, so the
    // handlers and caches above survive the reconnect.
    loop {
        let run_started = Instant::now();
        let mut builder = Bot::builder()
            .with_backend(session_store.clone())
            .with_version(wa_version)
            .skip_history_sync();

        let restored_session = session_store.has_saved_session().await;
        if restored_session {
            info!("WhatsApp session restored; skipping pairing");
        } else if let Some(phone) = pair_phone.clone() {
            info!("Waiting for pairing code...");
            let pair_options = PairCodeOptions {
                phone_number: phone,
                ..Default::default()
            };
            // The library's `with_pair_code` task is one-shot: it requests a code
            // once and never retries. A short network flap at startup (common on
            // Render) would leave the bot unpaired until the next manual restart.
            // These handlers turn the error/refresh events into bounded retries.
            let pair_failures = Arc::new(AtomicU32::new(0));
            let pair_queued = Arc::new(AtomicBool::new(false));

            let issued_failures = pair_failures.clone();
            let error_client_options = pair_options.clone();
            let error_failures = pair_failures.clone();
            let error_queued = pair_queued.clone();
            let refresh_options = pair_options.clone();
            let refresh_queued = pair_queued.clone();

            builder = builder
            .with_pair_code(pair_options)
            .on_pair_code(move |code, timeout| {
                let failures = issued_failures.clone();
                async move {
                    failures.store(0, Ordering::Relaxed);
                    println!("Pairing code: {} (valid for {}s)", code, timeout.as_secs());
                }
            })
            .on_pair_code_error(move |err, client| {
                let options = error_client_options.clone();
                let failures = error_failures.clone();
                let queued = error_queued.clone();
                async move {
                    schedule_pair_retry(err, client, options, failures, queued);
                }
            })
            .on_pair_code_refresh(move |force_manual, client| {
                let options = refresh_options.clone();
                let queued = refresh_queued.clone();
                async move {
                    if client.is_logged_in() {
                        return;
                    }
                    warn!(
                        "Pairing code expired or was refused (force_manual={force_manual}); requesting a replacement"
                    );
                    queue_pair_request(client, options, queued, Duration::from_secs(1));
                }
            });
        } else {
            info!("PAIR_PHONE empty or invalid; falling back to QR");
            builder = builder.on_qr_code(|code, _timeout| async move {
                print_qr(code.as_str());
            });
        }

        // ---- handler 0: cache view-once placeholders ----
        // A web-class companion only receives <unavailable type="view_once"> for
        // view-once media sent by others. Caching a placeholder makes a later
        // delete detectable even though the media itself is not on this device.
        let stub_cache = state.message_cache.clone();
        let stub_stats = state.stats.clone();
        builder = builder.on_event_for(
            &[EventKind::UndecryptableMessage],
            move |event: Arc<Event>, _client: Arc<Client>| {
                let cache = stub_cache.clone();
                let stats = stub_stats.clone();
                async move {
                    let Event::UndecryptableMessage(stub) = event.as_ref() else {
                        return;
                    };
                    if !stub.is_unavailable || stub.unavailable_type != UnavailableType::ViewOnce {
                        return;
                    }

                    let info = &stub.info;
                    let id = info.id.to_string();
                    // The concrete message may already be cached (phone-class
                    // companion) or the stub may be redelivered. Keep the first
                    // entry and count each withheld view-once exactly once.
                    let mut cache = cache.lock().await;
                    if cache.peek(&id).is_some() {
                        return;
                    }
                    info!("View-once unavailable: {}", info.id);
                    cache.insert(CachedMessage {
                        id,
                        from: info.source.chat.clone(),
                        sender: info.source.sender.clone(),
                        sender_name: sender_name_for(info),
                        body: "Media view once tidak tersedia untuk perangkat tertaut".to_string(),
                        msg_type: VIEW_ONCE_UNAVAILABLE.to_string(),
                        message: Arc::new(wa::Message::default()),
                        timestamp: info.timestamp.timestamp() as u64,
                        cached_at: current_timestamp(),
                    });
                    drop(cache);
                    stats.lock().await.view_once_unavailable += 1;
                }
            },
        );

        // ---- handler 1: cache incoming messages ----
        let cache_a = state.message_cache.clone();
        let stats_a = state.stats.clone();
        let status_a = state.status_cache.clone();
        builder = builder.on_message(move |ctx: MessageContext| {
            let cache = cache_a.clone();
            let stats = stats_a.clone();
            let status = status_a.clone();
            let msg = ctx.message.clone();
            let info = ctx.info.clone();

            async move {
                if msg.protocol_message.is_set() {
                    return;
                }

                let from = info.source.chat.clone();
                // Newsletters/channels are noisy and have no anti-delete value.
                if from.is_newsletter() {
                    return;
                }

                // Status updates go into a separate, small cache (max 500).
                if from.is_status_broadcast() {
                    let mut sc = status.lock().await;
                    sc.insert(CachedMessage {
                        id: info.id.to_string(),
                        from: from.clone(),
                        sender: info.source.sender.clone(),
                        sender_name: sender_name_for(&info),
                        body: extract_message_text(msg.as_ref()),
                        msg_type: classify_message_type(msg.as_ref()),
                        message: msg.clone(),
                        timestamp: info.timestamp.timestamp() as u64,
                        cached_at: current_timestamp(),
                    });
                    stats.lock().await.statuses_captured += 1;
                    return;
                }

                let sender_jid = info.source.sender.clone();
                let sender_name = sender_name_for(&info);

                let body = extract_message_text(msg.as_ref());
                let msg_type = classify_message_type(msg.as_ref());

                let cached = CachedMessage {
                    id: info.id.to_string(),
                    from: info.source.chat.clone(),
                    sender: sender_jid,
                    sender_name,
                    body,
                    msg_type: msg_type.clone(),
                    message: msg.clone(),
                    timestamp: info.timestamp.timestamp() as u64,
                    cached_at: current_timestamp(),
                };

                cache.lock().await.insert(cached);
                stats.lock().await.captured += 1;
                debug!("Cache {}: {}", msg_type, info.id);
            }
        });

        // ---- handler 2: revoke -> anti-delete ----
        let cache_b = state.message_cache.clone();
        let anti_delete_b = state.anti_delete_enabled.clone();
        let target_b = state.target_jid.clone();
        let stats_b = state.stats.clone();
        let status_b = state.status_cache.clone();
        let discord_b = state.discord.clone();
        // 1000 recent revokes, 1 hour TTL: enough to swallow a redelivered drain.
        let dedup_b = Arc::new(Mutex::new(RecentSet::new(1000, Duration::from_secs(3600))));
        let backlog_age = backlog_max_age_hours;
        let backlog_max = backlog_max_notifications;

        builder = builder.on_event_for(
        &[EventKind::Messages],
        move |event: Arc<Event>, client: Arc<Client>| {
            let cache = cache_b.clone();
            let anti_delete = anti_delete_b.clone();
            let target = target_b.clone();
            let stats = stats_b.clone();
            let status = status_b.clone();
            let dedup = dedup_b.clone();
            let discord = discord_b.clone();
            let client = client.clone();

            async move {
                let Event::Messages(msgs) = event.as_ref() else {
                    return;
                };

                for inbound in msgs {
                    let msg = &inbound.message;
                    if !msg.protocol_message.is_set() {
                        continue;
                    }
                    let Some(proto) = msg.protocol_message.as_option() else {
                        continue;
                    };
                    if proto.r#type != Some(wa::message::protocol_message::Type::REVOKE) {
                        continue;
                    }

                    let revoked_id = proto
                        .key
                        .as_option()
                        .and_then(|k| k.id.clone())
                        .unwrap_or_default();
                    if revoked_id.is_empty() {
                        continue;
                    }

                    // Status deletions live in the separate status cache.
                    let is_status_revoke = inbound.info.source.chat.is_status_broadcast();
                    let cached = if is_status_revoke {
                        let mut sc = status.lock().await;
                        let found = sc.get(&revoked_id);
                        drop(sc);
                        match found {
                            Some(c) => c,
                            None => {
                                stats.lock().await.revoke_misses += 1;
                                continue;
                            }
                        }
                    } else {
                        let mut cache_guard = cache.lock().await;
                        let found = cache_guard.get(&revoked_id);
                        drop(cache_guard);
                        match found {
                            Some(c) => c,
                            None => {
                                stats.lock().await.revoke_misses += 1;
                                continue;
                            }
                        }
                    };

                    if !*anti_delete.read().await {
                        continue;
                    }

                    // Ignore revokes performed by this bot's own account.
                    let own_jid = client.pn();
                    if let Some(ref own) = own_jid {
                        if cached.sender == *own {
                            stats.lock().await.revoked_ignored_self += 1;
                            continue;
                        }
                    }

                    // Destination: TARGET_JID when set, otherwise this bot's own
                    // number ("message yourself"). Never a hardcoded stranger.
                    let destination = match target {
                        Some(ref jid) => jid.clone(),
                        None => match own_jid {
                            Some(jid) => jid,
                            None => {
                                warn!(
                                    "No TARGET_JID and bot number unknown; skipping {}",
                                    revoked_id
                                );
                                continue;
                            }
                        },
                    };

                    // Drop revokes that are too old: a long downtime must not
                    // replay weeks of deletions into the target chat.
                    let age_secs = chrono::Utc::now()
                        .signed_duration_since(inbound.info.timestamp)
                        .num_seconds();
                    if backlog_age > 0 && age_secs > backlog_age * 3600 {
                        stats.lock().await.backlog_skipped += 1;
                        debug!(
                            "Anti-delete: skipping old revoke {} ({}h)",
                            revoked_id,
                            age_secs / 3600
                        );
                        continue;
                    }

                    // A redelivered revoke (interrupted offline drain) must not
                    // produce a second notification. Dedup runs before the
                    // backlog cap so redeliveries cannot consume its slots.
                    let dedup_key = format!("{}:{}", cached.from, revoked_id);
                    if !dedup.lock().await.mark(&dedup_key) {
                        stats.lock().await.duplicates_ignored += 1;
                        debug!("Anti-delete: duplicate {} skipped", revoked_id);
                        continue;
                    }

                    // Cap backlog notifications per startup. Live revokes are
                    // never capped; only messages replayed by offline sync.
                    if inbound.info.is_offline {
                        let (allowed, notify) = {
                            let mut s = stats.lock().await;
                            if backlog_max > 0 && s.backlog_forwarded >= backlog_max {
                                s.backlog_skipped += 1;
                                let notify = !s.backlog_notice_sent;
                                s.backlog_notice_sent = true;
                                (false, notify)
                            } else {
                                s.backlog_forwarded += 1;
                                (true, false)
                            }
                        };
                        if !allowed {
                            if notify {
                                let mut notice = wa::Message::default();
                                notice.conversation = Some(format!(
                                    "⚠️ *Backlog Anti-Delete*\n━━━━━━━━━━━━━━━\nNotifikasi lama melebihi batas {}.\nSisanya dilewati agar chat tidak dibanjiri.",
                                    backlog_max
                                ));
                                let _ = client.send_message(destination.clone(), notice).await;
                            }
                            continue;
                        }
                    }

                    info!(
                        "Anti-delete: {} from {} -> {}",
                        revoked_id, cached.sender_name, destination
                    );

                    let deleted_at = format_time(current_timestamp());
                    let sent_at = format_time(cached.timestamp);
                    let location = chat_location(&client, &cached.from, is_status_revoke).await;

                    let title = if is_status_revoke {
                        "Status Dihapus!"
                    } else {
                        "Pesan Dihapus!"
                    };
                    let type_line = if cached.msg_type == "text" {
                        String::new()
                    } else {
                        format!("📎 Tipe: {}\n", message_type_label(&cached.msg_type))
                    };
                    let header = format!(
                        "🗑️ *{}*\n━━━━━━━━━━━━━━━\n👤 Dari: {}\n📍 Di: {}\n📤 Dikirim: {}\n🗑️ Dihapus: {}\n{}",
                        title, cached.sender_name, location, sent_at, deleted_at, type_line
                    );

                    let is_media = is_media_type(&cached.msg_type);
                    let mut archive_queued = false;

                    // With a Discord webhook configured, media is archived there
                    // and WhatsApp only gets a text notification. Non-media keeps
                    // the normal forwarding path. Status media is opt-in.
                    if let Some(archive) = discord
                        .as_ref()
                        .filter(|a| !is_status_revoke || a.config.include_status)
                    {
                        if is_media && extract_media_info(&cached.message).is_some() {
                            let job = DiscordJob {
                                client: client.clone(),
                                cached: cached.clone(),
                                destination: destination.clone(),
                                location: location.clone(),
                                deleted_at: deleted_at.clone(),
                                is_status: is_status_revoke,
                            };
                            match archive.tx.try_send(job) {
                                Ok(()) => {
                                    archive_queued = true;
                                    stats.lock().await.discord_queued += 1;
                                }
                                Err(_) => {
                                    stats.lock().await.discord_queue_full += 1;
                                    warn!("Discord queue full: {} to WhatsApp", revoked_id);
                                }
                            }
                        }
                    }

                    let send_result = if archive_queued {
                        send_archive_notification(&client, &destination, &cached, &header).await
                    } else {
                        send_cached_message(&client, &destination, &cached, &header).await
                    };

                    match send_result {
                        Ok(()) => {
                            let mut s = stats.lock().await;
                            s.recovered += 1;
                            if is_media {
                                s.media_recovered += 1;
                            }
                            if is_status_revoke {
                                s.statuses_recovered += 1;
                            }
                        }
                        Err(e) => {
                            warn!("Anti-delete send failed {}: {e}", revoked_id);
                            stats.lock().await.send_failures += 1;
                        }
                    }
                }
            }
        },
    );

        // ---- handler 3: edits, commands and !rvo ----
        let anti_delete_c = state.anti_delete_enabled.clone();
        let started_c = state.started_at.clone();
        let target_c = state.target_jid.clone();
        let stats_c = state.stats.clone();
        let cache_c = state.message_cache.clone();
        let status_c = state.status_cache.clone();
        let discord_c = state.discord.clone();
        let store_c = state.session_store.clone();
        // Cloned outside the move closure so the loop can rebuild the bot without
        // moving the owner list out of `main`.
        let owner_jids_c = owner_jids.clone();
        let command_max_age = command_max_age_secs;
        let cooldown = Arc::new(Mutex::new(RecentSet::new(
            2000,
            Duration::from_secs(command_cooldown_secs.max(1)),
        )));
        builder = builder.on_message(move |ctx: MessageContext| {
        let anti_delete = anti_delete_c.clone();
        let started = started_c.clone();
        let target = target_c.clone();
        let stats = stats_c.clone();
        let cache = cache_c.clone();
        let status = status_c.clone();
        let cooldown = cooldown.clone();
        let owners = owner_jids_c.clone();
        let discord = discord_c.clone();
        let store = store_c.clone();

        async move {
            // New-style edits are decrypted and rewrapped as
            // protocol_message.edited_message before handlers run, so both
            // legacy and new-style edits arrive here with the same shape.
            if handle_message_edit(&ctx, &cache, &anti_delete, &target, &stats).await {
                return;
            }

            let body = extract_message_text(ctx.message.as_ref());
            let trimmed = body.trim();
            if !trimmed.starts_with('!') {
                return;
            }
            let Some((command, arg)) = parse_command(trimmed) else {
                return;
            };

            // Backlog offline ikut masuk ke handler ini. Command lama seperti
            // `!antidelete off` atau `!rvo` tidak boleh jalan saat startup.
            // Anti-delete (handler 1/2) tetap memproses pesan offline.
            if is_stale(ctx.info.timestamp, command_max_age, chrono::Utc::now()) {
                stats.lock().await.commands_skipped += 1;
                debug!(
                    "Skipping stale command {} (offline={}, id={})",
                    command, ctx.info.is_offline, ctx.info.id
                );
                return;
            }

            // !ping, !stats, !help, !health dan !version publik. Command lain
            // (!antidelete, !rvo, !cache) hanya untuk OWNER_JID atau akun bot
            // sendiri; non-owner diabaikan tanpa balasan (stealth).
            if !is_public_command(command)
                && !is_authorized(
                    &ctx.info.source.sender,
                    ctx.info.source.sender_alt.as_ref(),
                    ctx.info.source.is_from_me,
                    &owners,
                )
            {
                stats.lock().await.commands_denied += 1;
                debug!(
                    "Command {} denied from {}",
                    command, ctx.info.source.sender
                );
                return;
            }

            // Cooldown publik per pengirim+chat supaya satu orang tidak
            // membanjiri grup. Command owner tidak dibatasi.
            if is_rate_limited_command(command) && command_cooldown_secs > 0 {
                let key = format!(
                    "{}:{}:{}",
                    ctx.info.source.chat,
                    ctx.info.source.sender,
                    command.to_ascii_lowercase()
                );
                if !cooldown.lock().await.mark(&key) {
                    stats.lock().await.commands_cooldown += 1;
                    debug!("Command {} in cooldown, skipped", command);
                    return;
                }
            }

            if command.eq_ignore_ascii_case("!ping") {
                let latency = message_latency_ms(&ctx.info);
                reply_temporary(
                    &ctx,
                    ping_report(&started, latency),
                    command_reply_ttl_secs,
                )
                .await;
                return;
            }

            if command.eq_ignore_ascii_case("!stats") {
                let latency = message_latency_ms(&ctx.info);
                reply_temporary(
                    &ctx,
                    stats_report(&started, latency),
                    command_reply_ttl_secs,
                )
                .await;
                return;
            }

            if command.eq_ignore_ascii_case("!help") {
                reply_temporary(&ctx, help_text(), command_reply_ttl_secs).await;
                return;
            }

            if command.eq_ignore_ascii_case("!version") {
                reply_temporary(
                    &ctx,
                    format!(
                        "🤖 *wa-bot* v{}\n━━━━━━━━━━━━━━━\nAnti-delete WhatsApp · cache in-memory",
                        env!("CARGO_PKG_VERSION")
                    ),
                    command_reply_ttl_secs,
                )
                .await;
                return;
            }

            if command.eq_ignore_ascii_case("!health") {
                let cached = cache.lock().await.len();
                let statuses = status.lock().await.len();
                let enabled = *anti_delete.read().await;
                let (
                    captured,
                    recovered,
                    edits,
                    failures,
                    discord_queued,
                    discord_archived,
                    discord_failed,
                    discord_too_large,
                    discord_skipped,
                    discord_queue_full,
                ) = {
                    let s = stats.lock().await;
                    (
                        s.captured,
                        s.recovered,
                        s.edits_captured,
                        s.send_failures,
                        s.discord_queued,
                        s.discord_archived,
                        s.discord_failed,
                        s.discord_too_large,
                        s.discord_skipped,
                        s.discord_queue_full,
                    )
                };
                let discord_line = match discord.as_ref() {
                    Some(a) => {
                        let pending = discord_queued.saturating_sub(
                            discord_archived
                                + discord_failed
                                + discord_too_large
                                + discord_skipped,
                        );
                        let mut line = format!(
                            "📦 Arsip Discord: ✅ *aktif* ({} MB · {} sukses · {} gagal · {} antre)",
                            a.config.max_file_bytes / (1024 * 1024),
                            discord_archived,
                            discord_failed + discord_too_large + discord_skipped,
                            pending
                        );
                        if discord_queue_full > 0 {
                            line.push_str(&format!(" · {} queue penuh", discord_queue_full));
                        }
                        line
                    }
                    None => "📦 Arsip Discord: ⛔ *nonaktif*".to_string(),
                };
                reply_temporary(
                    &ctx,
                    format!(
                        "🩺 *Health*\n━━━━━━━━━━━━━━━\n✅ Status: ok\n⏱️ Uptime: {}\n🛡️ Anti-delete: {} *{}*\n🗂️ Cache: {} pesan\n📸 Status: {} update\n📥 Tertangkap: {}\n♻️ Dipulihkan: {}\n✏️ Edit terdeteksi: {}\n⚠️ Gagal kirim: {}\n{}",
                        format_uptime(started.elapsed().as_secs()),
                        anti_delete_label(enabled).0,
                        anti_delete_label(enabled).1,
                        cached,
                        statuses,
                        captured,
                        recovered,
                        edits,
                        failures,
                        discord_line
                    ),
                    command_reply_ttl_secs,
                )
                .await;
                return;
            }

            if command.eq_ignore_ascii_case("!cache") {
                let cache_guard = cache.lock().await;
                let cached = cache_guard.len();
                let max = cache_guard.max_size();
                let ttl_days = cache_guard.ttl_days();
                drop(cache_guard);
                let statuses = status.lock().await.len();
                reply_temporary(
                    &ctx,
                    format!(
                        "🗂️ *Cache*\n━━━━━━━━━━━━━━━\n📦 Pesan: {} / {}\n⏳ TTL: {}\n📸 Status: {} / 500\n💾 RAM: {:.1} MB",
                        cached,
                        if max == 0 {
                            "tanpa batas".to_string()
                        } else {
                            max.to_string()
                        },
                        if ttl_days == 0 {
                            "tanpa kedaluwarsa".to_string()
                        } else {
                            format!("{} hari", ttl_days)
                        },
                        statuses,
                        rss_mb()
                    ),
                    command_reply_ttl_secs,
                )
                .await;
                return;
            }

            if command.eq_ignore_ascii_case("!repair") {
                match store.clear_snapshot().await {
                    Ok(()) => {
                        reply_temporary(
                            &ctx,
                            "♻️ *Repair sesi*\n━━━━━━━━━━━━━━━\nSnapshot sesi dihapus. Bot akan restart dan meminta pairing code baru.\n\nHapus perangkat lama di WhatsApp → *Linked devices* dulu, lalu masukkan kode baru dari log Render.",
                            0,
                        )
                        .await;
                        warn!("!repair: snapshot cleared, exiting for re-pair");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        std::process::exit(1);
                    }
                    Err(e) => {
                        error!("!repair failed: {e}");
                        reply_temporary(
                            &ctx,
                            format!("⚠️ Gagal menghapus sesi: {e}"),
                            command_reply_ttl_secs,
                        )
                        .await;
                    }
                }
                return;
            }

            if command.eq_ignore_ascii_case("!rvo") {
                // Stealth: jangan pernah balas ke chat asal, berhasil atau tidak.
                if let Err(e) = handle_rvo(&ctx, target.clone(), &cache).await {
                    warn!("RVO failed: {e}");
                }
                return;
            }

            if !command.eq_ignore_ascii_case("!antidelete") {
                return;
            }

            let enabled = match arg.map(|a| a.to_ascii_lowercase()) {
                None => {
                    let (icon, label) = anti_delete_label(*anti_delete.read().await);
                    reply_temporary(
                        &ctx,
                        format!(
                            "🛡️ *Anti-Delete*\n━━━━━━━━━━━━━━━\nStatus: {} *{}*\nUbah: *!antidelete on* | *!antidelete off*",
                            icon, label
                        ),
                        command_reply_ttl_secs,
                    )
                    .await;
                    return;
                }
                Some(a) if matches!(a.as_str(), "on" | "enable" | "true" | "1") => true,
                Some(a) if matches!(a.as_str(), "off" | "disable" | "false" | "0") => false,
                Some(_) => {
                    reply_temporary(
                        &ctx,
                        "⚠️ Format salah.\nGunakan: *!antidelete on* atau *!antidelete off*",
                        command_reply_ttl_secs,
                    )
                    .await;
                    return;
                }
            };

            *anti_delete.write().await = enabled;
            let (icon, label) = anti_delete_label(enabled);
            reply_temporary(
                &ctx,
                format!("🛡️ Anti-delete: {} *{}*", icon, label),
                command_reply_ttl_secs,
            )
            .await;
        }
    });

        let bot = builder.build().await?;
        info!("Bot ready");

        // Pair as a phone-class companion. WhatsApp (November 2026) no longer
        // fans view-once media out to web-class linked devices; they get an empty
        // <unavailable type="view_once"> stub. Android companions still receive
        // the encrypted media, which is what !rvo needs.
        if android_companion {
            let client = bot.client();
            client
                .set_client_profile(ClientProfile::android("13"))
                .await;
            let already_paired = client.pn().is_some();
            if !already_paired {
                client
                    .set_device_props(
                        DevicePropsOverride::new()
                            .with_os("Android")
                            .with_platform_type(wa::device_props::PlatformType::ANDROID_PHONE),
                    )
                    .await;
            }
            if already_paired {
                info!("Profile: Android 13 (existing session)");
            } else {
                info!("Profile: Android 13");
            }
        } else {
            info!("Profile: Web");
        }

        let mut bot = bot.spawn();

        // Render sends SIGTERM on deploy/restart; Ctrl+C covers local runs. The
        // graceful shutdown flushes the client's last protocol state, then the
        // final snapshot below stores it in Postgres/Neon before exit.
        let replaced = tokio::select! {
            outcome = &mut bot => {
                // A stored session can be invalidated from the phone (unlinked)
                // or rejected by the server. Keeping it would make every restart
                // load the same dead device and fail with 401 before pairing.
                // Delete it so the next start offers a fresh pairing code.
                session_rejected = matches!(
                    &outcome,
                    BotRunOutcome::Completed(RunCompletionReason::AutoReconnectDisabled {
                        protocol_error: Some(ProtocolTerminalReason::ConnectFailure(reason)),
                        ..
                    }) if reason.is_logged_out()
                ) || matches!(
                    &outcome,
                    BotRunOutcome::Completed(RunCompletionReason::AutoReconnectDisabled {
                        protocol_error: Some(ProtocolTerminalReason::Conflict(
                            ConflictKind::DeviceRemoved
                        )),
                        ..
                    })
                );
                let replaced = matches!(
                    &outcome,
                    BotRunOutcome::Completed(RunCompletionReason::AutoReconnectDisabled {
                        protocol_error: Some(ProtocolTerminalReason::Conflict(
                            ConflictKind::Replaced
                        )),
                        ..
                    })
                );
                if replaced {
                    warn!("WhatsApp closed the connection: session replaced");
                    // Stop the rejected client's background work before the
                    // retry builds a new client over the same backend.
                    let report = bot.shutdown().await;
                    info!("Replaced client stopped: {:?}", report.run);
                } else {
                    info!("Bot stopped: {:?}", outcome);
                }
                replaced
            }
            _ = shutdown_rx.changed() => {
                info!("Shutting down...");
                let report = bot.shutdown().await;
                info!("Shutdown complete: {:?}", report.run);
                false
            }
        };

        if !replaced {
            break;
        }

        // An instance that served for a while is the old deploy: a newer
        // instance has taken over, so persist this state and exit quietly.
        if run_started.elapsed() >= CONFLICT_STARTUP_WINDOW {
            info!("Session taken over by a newer instance; exiting");
            break;
        }

        // This instance started during a deploy and reached WhatsApp before
        // Render stopped the previous one. Keep /health green and wait for the
        // old socket to disappear; the next build then connects normally.
        warn!(
            "Session still held by the previous Render instance; retrying in {}s",
            CONFLICT_RETRY_WAIT.as_secs()
        );
        tokio::select! {
            _ = tokio::time::sleep(CONFLICT_RETRY_WAIT) => {}
            _ = shutdown_rx.changed() => {
                info!("Shutting down while waiting for the previous instance");
                skip_final_flush = true;
                break;
            }
        }
    }

    if session_rejected {
        match session_store.clear_snapshot().await {
            Ok(()) => warn!("Session rejected by server; snapshot cleared"),
            Err(e) => error!("Snapshot clear failed: {e}"),
        }
    } else if skip_final_flush {
        warn!("Final snapshot skipped: this instance never served the session");
    } else {
        // A Neon compute may need a moment to wake from autosuspend, so give the
        // last snapshot a second attempt before Render's grace period expires.
        let mut flushed = !session_store.is_persistent();
        for attempt in 1..=2 {
            match session_store.flush_now().await {
                Ok(()) => {
                    flushed = true;
                    break;
                }
                Err(e) => {
                    error!("Final snapshot failed ({attempt}/2): {e}");
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        }
        if flushed && session_store.is_persistent() {
            info!("Final snapshot saved");
        }
    }

    Ok(())
}

/// Resolves on SIGTERM (Render) or Ctrl+C (local).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                warn!("Failed to install SIGTERM handler: {error}");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn health_check(State(state): State<AppState>) -> Json<HealthResponse> {
    let (cached_messages, cache_max, cache_ttl_days) = {
        let cache = state.message_cache.lock().await;
        (cache.len(), cache.max_size(), cache.ttl_days())
    };
    let status_cached = state.status_cache.lock().await.len();
    let enabled = *state.anti_delete_enabled.read().await;
    let (discord_enabled, discord_max_file_mb) = match state.discord.as_ref() {
        Some(archive) => (true, archive.config.max_file_bytes / (1024 * 1024)),
        None => (false, 0),
    };
    let s = state.stats.lock().await;

    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_secs: state.started_at.elapsed().as_secs(),
        cached_messages,
        cache_max,
        cache_ttl_days,
        status_cached,
        anti_delete_enabled: enabled,
        rss_mb: rss_mb(),
        captured: s.captured,
        recovered: s.recovered,
        media_recovered: s.media_recovered,
        revoked_ignored_self: s.revoked_ignored_self,
        revoke_misses: s.revoke_misses,
        view_once_unavailable: s.view_once_unavailable,
        statuses_captured: s.statuses_captured,
        statuses_recovered: s.statuses_recovered,
        commands_restricted: state.commands_restricted,
        commands_skipped: s.commands_skipped,
        commands_denied: s.commands_denied,
        commands_cooldown: s.commands_cooldown,
        duplicates_ignored: s.duplicates_ignored,
        edits_captured: s.edits_captured,
        edits_recovered: s.edits_recovered,
        edits_missed: s.edits_missed,
        backlog_forwarded: s.backlog_forwarded,
        backlog_skipped: s.backlog_skipped,
        send_failures: s.send_failures,
        discord_enabled,
        discord_max_file_mb,
        discord_queued: s.discord_queued,
        discord_archived: s.discord_archived,
        discord_failed: s.discord_failed,
        discord_too_large: s.discord_too_large,
        discord_skipped: s.discord_skipped,
        discord_queue_full: s.discord_queue_full,
        session_persistent: state.session_store.is_persistent(),
        db_flush_interval_secs: state.db_flush_interval_secs,
    })
}

/// Splits the first token from an optional argument.
fn parse_command(text: &str) -> Option<(&str, Option<&str>)> {
    let mut parts = text.split_whitespace();
    let command = parts.next()?;
    Some((command, parts.next()))
}

/// True when `timestamp` is older than `max_age_secs`; 0 disables the check.
fn is_stale(
    timestamp: chrono::DateTime<chrono::Utc>,
    max_age_secs: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if max_age_secs <= 0 {
        return false;
    }
    now.signed_duration_since(timestamp).num_seconds() > max_age_secs
}

/// Commands that anyone may use, even when OWNER_JID restricts the rest.
fn is_public_command(command: &str) -> bool {
    command.eq_ignore_ascii_case("!ping")
        || command.eq_ignore_ascii_case("!stats")
        || command.eq_ignore_ascii_case("!help")
        || command.eq_ignore_ascii_case("!health")
        || command.eq_ignore_ascii_case("!version")
}

/// Public commands that get the per-sender cooldown.
fn is_rate_limited_command(command: &str) -> bool {
    command.eq_ignore_ascii_case("!ping") || command.eq_ignore_ascii_case("!stats")
}

fn help_text() -> String {
    [
        "🤖 *Bantuan wa-bot*",
        "━━━━━━━━━━━━━━━",
        "🏓 *!ping* — latency, uptime & RAM bot",
        "📊 *!stats* — CPU, RAM, load & info server",
        "🩺 *!health* — status & counter",
        "ℹ️ *!version* — versi bot",
        "",
        "🔒 *Khusus owner:*",
        "🗂️ *!cache* — ukuran cache",
        "🛡️ *!antidelete* — status / on / off",
        "👁️ *!rvo* — buka media view once (reply pesan)",
        "♻️ *!repair* — hapus sesi & pairing ulang (Android companion)",
        "",
        "!ping & !stats punya cooldown; balasan command dihapus otomatis.",
    ]
    .join("\n")
}

/// Push name is the only per-message display name the library exposes.
/// Fall back to the phone number when WhatsApp did not include one.
fn sender_name_for(info: &MessageInfo) -> String {
    if !info.push_name.is_empty() {
        info.push_name.to_string()
    } else {
        info.source
            .sender
            .to_string()
            .split('@')
            .next()
            .unwrap_or("Unknown")
            .to_string()
    }
}

/// Owners are matched by canonical JID, including the sender's alternate
/// identity (PN vs LID). An empty list keeps the legacy "anyone" behavior.
fn is_authorized(sender: &Jid, sender_alt: Option<&Jid>, is_from_me: bool, owners: &[Jid]) -> bool {
    if owners.is_empty() || is_from_me {
        return true;
    }
    owners.iter().any(|owner| {
        sender.is_same_chat_as(owner) || sender_alt.is_some_and(|alt| alt.is_same_chat_as(owner))
    })
}

fn anti_delete_label(enabled: bool) -> (&'static str, &'static str) {
    if enabled {
        ("✅", "Aktif")
    } else {
        ("⛔", "Nonaktif")
    }
}

fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    let seconds = secs % 60;
    if days > 0 {
        format!("{}d {}h {}m", days, hours, minutes)
    } else if hours > 0 {
        format!("{}h {}m {}s", hours, minutes, seconds)
    } else if minutes > 0 {
        format!("{}m {}s", minutes, seconds)
    } else {
        format!("{}s", seconds)
    }
}

/// Sends a command reply and revokes it after `ttl_secs` when enabled.
async fn reply_temporary(ctx: &MessageContext, text: impl Into<String>, ttl_secs: u64) {
    match ctx.reply(text).await {
        Ok(sent) => {
            if ttl_secs == 0 {
                return;
            }
            let client = ctx.client.clone();
            let chat = ctx.info.source.chat.clone();
            let message_id = sent.message_id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(ttl_secs)).await;
                if let Err(e) = client
                    .revoke_message_raw(chat, message_id, RevokeType::Sender)
                    .await
                {
                    debug!("Reply revoke failed: {e}");
                }
            });
        }
        Err(e) => warn!("Reply failed: {e}"),
    }
}

/// Handles legacy and new-style MESSAGE_EDIT envelopes. Returns true when the
/// message was an edit, even if it could not be matched to a cached parent.
async fn handle_message_edit(
    ctx: &MessageContext,
    cache: &Arc<Mutex<MessageCache>>,
    anti_delete: &Arc<RwLock<bool>>,
    target: &Option<Jid>,
    stats: &Arc<Mutex<Stats>>,
) -> bool {
    let Some(proto) = ctx.message.protocol_message.as_option() else {
        return false;
    };
    if proto.r#type != Some(wa::message::protocol_message::Type::MESSAGE_EDIT) {
        return false;
    }

    let Some(parent_id) = proto.key.as_option().and_then(|k| k.id.clone()) else {
        return true;
    };
    let Some(edited) = proto.edited_message.as_option() else {
        return true;
    };

    let old = {
        let mut cache_guard = cache.lock().await;
        cache_guard.update_from_edit(&parent_id, edited)
    };
    let Some(old) = old else {
        stats.lock().await.edits_missed += 1;
        debug!("Edit {}: parent {} not in cache", ctx.info.id, parent_id);
        return true;
    };
    stats.lock().await.edits_captured += 1;

    // Cache refresh happens even when notifications are disabled.
    if !*anti_delete.read().await {
        return true;
    }

    // Ignore edits made from the bot's own account, including its own replies.
    if ctx.info.source.is_from_me {
        return true;
    }
    let own_jid = ctx.client.pn();
    if let Some(ref own) = own_jid {
        if old.sender == *own {
            return true;
        }
    }

    // Status edits are not part of the anti-delete notification path.
    if old.from.is_status_broadcast() {
        return true;
    }

    let new_type = classify_message_type(edited);
    let new_body = extract_message_text(edited);
    if old.msg_type == new_type && old.body.trim() == new_body.trim() {
        return true;
    }

    let destination = match target {
        Some(jid) => jid.clone(),
        None => match own_jid {
            Some(jid) => jid,
            None => {
                warn!(
                    "No TARGET_JID and bot number unknown; skipping edit {}",
                    parent_id
                );
                return true;
            }
        },
    };

    let location = chat_location(&ctx.client, &old.from, false).await;
    let text = format!(
        "✏️ *Pesan Diedit!*\n━━━━━━━━━━━━━━━\n👤 Dari: {}\n📍 Di: {}\n📤 Dikirim: {}\n✏️ Diedit: {}\n\n📝 *Sebelum:*\n{}\n\n📝 *Sesudah:*\n{}",
        old.sender_name,
        location,
        format_time(old.timestamp),
        format_time(current_timestamp()),
        display_body(&old.msg_type, &old.body),
        display_body(&new_type, &new_body),
    );

    let mut out = wa::Message::default();
    out.conversation = Some(text);
    match ctx.client.send_message(destination, out).await {
        Ok(_) => {
            stats.lock().await.edits_recovered += 1;
            info!("Edit: {} by {}", parent_id, old.sender_name);
        }
        Err(e) => {
            warn!("Edit send failed {}: {e}", parent_id);
            stats.lock().await.send_failures += 1;
        }
    }
    true
}

/// Human-readable chat location used by both revoke and edit notifications.
async fn chat_location(client: &Client, chat: &Jid, is_status: bool) -> String {
    if is_status || chat.is_status_broadcast() {
        return "Status".to_string();
    }
    if chat.to_string().ends_with("@g.us") {
        match client.groups().fetch_metadata(chat).await {
            Ok(meta) => match meta.subject {
                Some(s) if !s.trim().is_empty() => s,
                _ => "Grup (tanpa nama)".to_string(),
            },
            Err(e) => {
                debug!("Group name fetch failed {}: {e}", chat);
                "Grup".to_string()
            }
        }
    } else {
        "Chat Pribadi".to_string()
    }
}

fn display_body(msg_type: &str, body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("[{}]", message_type_label(msg_type))
    } else {
        truncate_text(trimmed, 1500)
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn extract_message_text(msg: &wa::Message) -> String {
    let msg = msg.get_base_message();

    if let Some(conv) = &msg.conversation {
        return conv.clone();
    }
    if msg.extended_text_message.is_set() {
        return msg.extended_text_message.text.clone().unwrap_or_default();
    }
    if msg.image_message.is_set() {
        return msg.image_message.caption.clone().unwrap_or_default();
    }
    if msg.instant_image_message.is_set() {
        return msg
            .instant_image_message
            .caption
            .clone()
            .unwrap_or_default();
    }
    if msg.video_message.is_set() {
        return msg.video_message.caption.clone().unwrap_or_default();
    }
    if msg.ptv_message.is_set() {
        return msg.ptv_message.caption.clone().unwrap_or_default();
    }
    if msg.document_message.is_set() {
        let doc = &msg.document_message;
        return doc
            .caption
            .clone()
            .or_else(|| doc.file_name.clone())
            .or_else(|| doc.title.clone())
            .unwrap_or_default();
    }
    if msg.location_message.is_set() {
        let loc = &msg.location_message;
        return loc
            .name
            .clone()
            .or_else(|| loc.address.clone())
            .or_else(|| loc.comment.clone())
            .unwrap_or_default();
    }
    if msg.live_location_message.is_set() {
        return msg
            .live_location_message
            .caption
            .clone()
            .unwrap_or_default();
    }
    if msg.contact_message.is_set() {
        return msg.contact_message.display_name.clone().unwrap_or_default();
    }
    if msg.contacts_array_message.is_set() {
        return msg
            .contacts_array_message
            .display_name
            .clone()
            .unwrap_or_default();
    }
    if msg.poll_creation_message.is_set() {
        return msg.poll_creation_message.name.clone().unwrap_or_default();
    }
    if msg.event_message.is_set() {
        let event = &msg.event_message;
        return event
            .name
            .clone()
            .or_else(|| event.description.clone())
            .unwrap_or_default();
    }
    if msg.event_invite_message.is_set() {
        let event = &msg.event_invite_message;
        return event
            .event_title
            .clone()
            .or_else(|| event.caption.clone())
            .unwrap_or_default();
    }
    if msg.group_invite_message.is_set() {
        let invite = &msg.group_invite_message;
        return invite
            .group_name
            .clone()
            .or_else(|| invite.caption.clone())
            .unwrap_or_default();
    }
    if msg.product_message.is_set() {
        let product = &msg.product_message;
        return product
            .product
            .as_option()
            .and_then(|p| p.title.clone())
            .or_else(|| product.body.clone())
            .unwrap_or_default();
    }
    if msg.order_message.is_set() {
        let order = &msg.order_message;
        return order
            .order_title
            .clone()
            .or_else(|| order.message.clone())
            .unwrap_or_default();
    }
    if msg.invoice_message.is_set() {
        return msg.invoice_message.note.clone().unwrap_or_default();
    }
    if msg.buttons_message.is_set() {
        return msg.buttons_message.content_text.clone().unwrap_or_default();
    }
    if msg.buttons_response_message.is_set() {
        return msg
            .buttons_response_message
            .selected_button_id
            .clone()
            .unwrap_or_default();
    }
    if msg.list_message.is_set() {
        let list = &msg.list_message;
        return list
            .title
            .clone()
            .or_else(|| list.description.clone())
            .unwrap_or_default();
    }
    if msg.list_response_message.is_set() {
        let list = &msg.list_response_message;
        return list
            .title
            .clone()
            .or_else(|| list.description.clone())
            .or_else(|| {
                list.single_select_reply
                    .as_option()
                    .and_then(|r| r.selected_row_id.clone())
            })
            .unwrap_or_default();
    }
    if msg.template_button_reply_message.is_set() {
        let reply = &msg.template_button_reply_message;
        return reply
            .selected_display_text
            .clone()
            .or_else(|| reply.selected_id.clone())
            .unwrap_or_default();
    }
    if msg.interactive_message.is_set() {
        return msg
            .interactive_message
            .body
            .as_option()
            .and_then(|b| b.text.clone())
            .unwrap_or_default();
    }
    if msg.interactive_response_message.is_set() {
        return msg
            .interactive_response_message
            .body
            .as_option()
            .and_then(|b| b.text.clone())
            .unwrap_or_default();
    }
    if msg.reaction_message.is_set() {
        return msg.reaction_message.text.clone().unwrap_or_default();
    }
    if msg.sticker_pack_message.is_set() {
        let pack = &msg.sticker_pack_message;
        return pack
            .name
            .clone()
            .or_else(|| pack.caption.clone())
            .unwrap_or_default();
    }
    String::new()
}

fn classify_message_type(msg: &wa::Message) -> String {
    let msg = msg.get_base_message();

    if msg.conversation.is_some() || msg.extended_text_message.is_set() {
        return "text".to_string();
    }
    if msg.image_message.is_set() || msg.instant_image_message.is_set() {
        return "image".to_string();
    }
    if msg.video_message.is_set() || msg.ptv_message.is_set() {
        return "video".to_string();
    }
    if msg.audio_message.is_set() || msg.audio_sticker_message.is_set() {
        return "audio".to_string();
    }
    if msg.sticker_message.is_set()
        || msg.lottie_sticker_message.is_set()
        || msg.sticker_pack_message.is_set()
    {
        return "sticker".to_string();
    }
    if msg.document_message.is_set() {
        return "document".to_string();
    }
    if msg.location_message.is_set() {
        return "location".to_string();
    }
    if msg.live_location_message.is_set() {
        return "live_location".to_string();
    }
    if msg.contact_message.is_set() || msg.contacts_array_message.is_set() {
        return "contact".to_string();
    }
    if msg.poll_creation_message.is_set()
        || msg.poll_creation_message_v2.is_set()
        || msg.poll_creation_message_v3.is_set()
        || msg.poll_creation_message_v5.is_set()
        || msg.poll_creation_message_v6.is_set()
        || msg.poll_result_snapshot_message.is_set()
        || msg.poll_result_snapshot_message_v3.is_set()
    {
        return "poll".to_string();
    }
    if msg.poll_update_message.is_set() {
        return "poll_vote".to_string();
    }
    if msg.event_message.is_set() || msg.event_invite_message.is_set() {
        return "event".to_string();
    }
    if msg.call.is_set()
        || msg.call_log_messsage.is_set()
        || msg.scheduled_call_creation_message.is_set()
        || msg.bcall_message.is_set()
    {
        return "call".to_string();
    }
    if msg.group_invite_message.is_set() {
        return "group_invite".to_string();
    }
    if msg.product_message.is_set() {
        return "product".to_string();
    }
    if msg.order_message.is_set() {
        return "order".to_string();
    }
    if msg.invoice_message.is_set() {
        return "invoice".to_string();
    }
    if msg.send_payment_message.is_set()
        || msg.request_payment_message.is_set()
        || msg.decline_payment_request_message.is_set()
        || msg.cancel_payment_request_message.is_set()
        || msg.payment_invite_message.is_set()
        || msg.payment_reminder_message.is_set()
        || msg.split_payment_message.is_set()
        || msg.split_payment_update_message.is_set()
    {
        return "payment".to_string();
    }
    if msg.buttons_message.is_set() {
        return "buttons".to_string();
    }
    if msg.buttons_response_message.is_set() {
        return "buttons_response".to_string();
    }
    if msg.list_message.is_set() {
        return "list".to_string();
    }
    if msg.list_response_message.is_set() {
        return "list_response".to_string();
    }
    if msg.template_message.is_set() {
        return "template".to_string();
    }
    if msg.template_button_reply_message.is_set() {
        return "template_reply".to_string();
    }
    if msg.interactive_message.is_set() {
        return "interactive".to_string();
    }
    if msg.interactive_response_message.is_set() {
        return "interactive_response".to_string();
    }
    if msg.reaction_message.is_set() || msg.enc_reaction_message.is_set() {
        return "reaction".to_string();
    }
    if msg.pin_in_chat_message.is_set() {
        return "pin".to_string();
    }
    if msg.keep_in_chat_message.is_set() {
        return "keep".to_string();
    }
    if msg.album_message.is_set() {
        return "album".to_string();
    }
    if msg.newsletter_admin_invite_message.is_set()
        || msg.newsletter_follower_invite_message_v2.is_set()
    {
        return "newsletter_invite".to_string();
    }
    if msg.status_mention_message.is_set()
        || msg.group_status_mention_message.is_set()
        || msg.group_status_message.is_set()
        || msg.group_status_message_v2.is_set()
        || msg.status_add_yours.is_set()
        || msg.status_question_answer_message.is_set()
    {
        return "status".to_string();
    }
    "other".to_string()
}

fn message_type_label(kind: &str) -> &'static str {
    match kind {
        "text" => "Teks",
        "image" => "Gambar",
        "video" => "Video",
        "audio" => "Audio",
        "sticker" => "Stiker",
        "document" => "Dokumen",
        "location" => "Lokasi",
        "live_location" => "Lokasi Live",
        "contact" => "Kontak",
        "poll" => "Polling",
        "poll_vote" => "Vote Polling",
        "event" => "Acara",
        "call" => "Panggilan",
        "group_invite" => "Undangan Grup",
        "product" => "Produk",
        "order" => "Pesanan",
        "invoice" => "Invoice",
        "payment" => "Pembayaran",
        "buttons" => "Tombol",
        "buttons_response" => "Pilihan Tombol",
        "list" => "Daftar",
        "list_response" => "Pilihan Daftar",
        "template" => "Template",
        "template_reply" => "Pilihan Template",
        "interactive" => "Interaktif",
        "interactive_response" => "Pilihan Interaktif",
        "reaction" => "Reaksi",
        "pin" => "Pin",
        "keep" => "Simpan",
        "album" => "Album",
        "newsletter_invite" => "Undangan Channel",
        "status" => "Status",
        "view_once_unavailable" => "View Once (tidak tersedia)",
        _ => "Pesan",
    }
}

fn is_media_type(kind: &str) -> bool {
    matches!(
        kind,
        "image" | "video" | "audio" | "sticker" | "document" | "album"
    )
}

/// Types that can be relayed with `forward_message`. Structured or
/// interaction-only messages are sent as a text notification instead.
fn is_forwardable_type(kind: &str) -> bool {
    !matches!(
        kind,
        "text"
            | "reaction"
            | "poll_vote"
            | "call"
            | "pin"
            | "keep"
            | "status"
            | "other"
            | "view_once_unavailable"
    )
}

// ---- Discord media archive ----

fn load_discord_config() -> Result<Option<DiscordConfig>> {
    let raw = match std::env::var("DISCORD_WEBHOOK_URL") {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    let webhook_url = raw.trim();
    if webhook_url.is_empty() {
        return Ok(None);
    }
    validate_discord_webhook(webhook_url)?;

    // Discord's free upload limit is 20 MB (August 2026). A boosted server can
    // accept more, so the value stays configurable up to 100 MB.
    let max_mb: u64 = std::env::var("DISCORD_MAX_FILE_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20)
        .clamp(1, 100);

    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()?;

    Ok(Some(DiscordConfig {
        webhook_url: webhook_url.to_string(),
        max_file_bytes: max_mb * 1024 * 1024,
        include_status: env_flag("DISCORD_INCLUDE_STATUS", false),
        fallback_forward: env_flag("DISCORD_FALLBACK_FORWARD", true),
        http,
    }))
}

fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

/// Accept only real Discord webhook URLs so a typo cannot send message
/// content (and the token) to an unrelated host.
fn validate_discord_webhook(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw)
        .map_err(|e| anyhow::anyhow!("Invalid DISCORD_WEBHOOK_URL: {e}"))?;
    if url.scheme() != "https" {
        anyhow::bail!("DISCORD_WEBHOOK_URL must use https");
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let is_discord = host == "discord.com"
        || host.ends_with(".discord.com")
        || host == "discordapp.com"
        || host.ends_with(".discordapp.com");
    if !is_discord {
        anyhow::bail!("DISCORD_WEBHOOK_URL must use a Discord domain");
    }
    let segments: Vec<&str> = url
        .path_segments()
        .map(|segments| segments.collect())
        .unwrap_or_default();
    let Some(index) = segments.iter().position(|segment| *segment == "webhooks") else {
        anyhow::bail!("DISCORD_WEBHOOK_URL is not a Discord webhook URL");
    };
    if segments.len() < index + 3
        || segments[index + 1].is_empty()
        || segments[index + 2].is_empty()
    {
        anyhow::bail!("DISCORD_WEBHOOK_URL has no webhook id/token");
    }
    Ok(())
}

/// Pulls the CDN metadata needed to download image, video, audio, document or
/// sticker bytes. Returns None for media without complete encrypted metadata.
fn extract_media_info(msg: &wa::Message) -> Option<MediaInfo> {
    // get_base_message() unwraps deviceSent/ephemeral/viewOnce/documentWithCaption/
    // edited envelopes, but not the FutureProof sticker wrappers.
    let mut base = msg.get_base_message();
    for _ in 0..3 {
        let next = base
            .lottie_sticker_message
            .as_option()
            .and_then(|wrapper| wrapper.message.as_option())
            .or_else(|| {
                base.audio_sticker_message
                    .as_option()
                    .and_then(|wrapper| wrapper.message.as_option())
            });
        match next {
            Some(inner) => base = inner,
            None => break,
        }
    }

    if let Some(m) = base
        .image_message
        .as_option()
        .or_else(|| base.instant_image_message.as_option())
    {
        return media_info(RawMedia {
            kind: "image",
            mime: m.mimetype.as_deref(),
            sha: m.file_sha256.as_deref(),
            enc_sha: m.file_enc_sha256.as_deref(),
            length: m.file_length,
            key: m.media_key.as_deref(),
            direct_path: m.direct_path.as_deref(),
            url: m.url.as_deref(),
            file_name: None,
            media_type: MediaType::Image,
            default_mime: "image/jpeg",
        });
    }

    if let Some(m) = base
        .video_message
        .as_option()
        .or_else(|| base.ptv_message.as_option())
    {
        return media_info(RawMedia {
            kind: "video",
            mime: m.mimetype.as_deref(),
            sha: m.file_sha256.as_deref(),
            enc_sha: m.file_enc_sha256.as_deref(),
            length: m.file_length,
            key: m.media_key.as_deref(),
            direct_path: m.direct_path.as_deref(),
            url: m.url.as_deref(),
            file_name: None,
            media_type: MediaType::Video,
            default_mime: "video/mp4",
        });
    }

    if let Some(m) = base.audio_message.as_option() {
        return media_info(RawMedia {
            kind: "audio",
            mime: m.mimetype.as_deref(),
            sha: m.file_sha256.as_deref(),
            enc_sha: m.file_enc_sha256.as_deref(),
            length: m.file_length,
            key: m.media_key.as_deref(),
            direct_path: m.direct_path.as_deref(),
            url: m.url.as_deref(),
            file_name: None,
            media_type: MediaType::Audio,
            default_mime: if m.ptt == Some(true) {
                "audio/ogg"
            } else {
                "audio/mpeg"
            },
        });
    }

    if let Some(m) = base.document_message.as_option() {
        return media_info(RawMedia {
            kind: "document",
            mime: m.mimetype.as_deref(),
            sha: m.file_sha256.as_deref(),
            enc_sha: m.file_enc_sha256.as_deref(),
            length: m.file_length,
            key: m.media_key.as_deref(),
            direct_path: m.direct_path.as_deref(),
            url: m.url.as_deref(),
            file_name: m.file_name.as_deref().or(m.title.as_deref()),
            media_type: MediaType::Document,
            default_mime: "application/octet-stream",
        });
    }

    if let Some(m) = base.sticker_message.as_option() {
        return media_info(RawMedia {
            kind: "sticker",
            mime: m.mimetype.as_deref(),
            sha: m.file_sha256.as_deref(),
            enc_sha: m.file_enc_sha256.as_deref(),
            length: m.file_length,
            key: m.media_key.as_deref(),
            direct_path: m.direct_path.as_deref(),
            url: m.url.as_deref(),
            file_name: None,
            media_type: MediaType::Sticker,
            default_mime: "image/webp",
        });
    }

    None
}

fn media_info(raw: RawMedia<'_>) -> Option<MediaInfo> {
    let sha = raw.sha?;
    let enc_sha = raw.enc_sha?;
    let key = raw.key?;
    let length = raw.length?;
    if length == 0 || sha.len() != 32 || enc_sha.len() != 32 || key.len() != 32 {
        return None;
    }
    let path = raw.direct_path.or(raw.url)?.trim();
    if path.is_empty() {
        return None;
    }
    let mime = raw
        .mime
        .map(str::trim)
        .filter(|mime| !mime.is_empty())
        .unwrap_or(raw.default_mime);

    Some(MediaInfo {
        kind: raw.kind,
        mime: mime.to_string(),
        sha: sha.to_vec(),
        enc_sha: enc_sha.to_vec(),
        length,
        key: key.to_vec(),
        path: path.to_string(),
        file_name: raw.file_name.map(str::to_string),
        media_type: raw.media_type,
    })
}

fn media_filename(media: &MediaInfo, id: &str) -> String {
    let ext = extension_for_mime(&media.mime);
    if let Some(raw) = media.file_name.as_deref() {
        let name = sanitize_filename(raw);
        if !name.is_empty() {
            let with_ext = if name.contains('.') {
                name
            } else {
                format!("{name}.{ext}")
            };
            return truncate_filename(&with_ext, 180);
        }
    }

    let id = sanitize_filename(id);
    let stem = if id.is_empty() {
        media.kind.to_string()
    } else {
        format!("{}-{}", media.kind, id)
    };
    truncate_filename(&format!("{stem}.{ext}"), 180)
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut out = String::new();
    for ch in base.chars() {
        if out.chars().count() >= 180 {
            break;
        }
        if ch.is_control() || matches!(ch, '"' | '\\' | '/' | ':' | '*' | '?' | '<' | '>' | '|') {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out.trim().trim_matches('.').to_string()
}

fn truncate_filename(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.chars().count() <= 10 => (stem, Some(ext)),
        _ => (name, None),
    };
    let ext_len = ext.map(|ext| ext.chars().count() + 1).unwrap_or(0);
    let keep = max_chars.saturating_sub(ext_len + 1);
    let mut out: String = stem.chars().take(keep).collect();
    out.push('~');
    if let Some(ext) = ext {
        out.push('.');
        out.push_str(ext);
    }
    out
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/3gpp" => "3gp",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/aac" => "aac",
        "audio/amr" => "amr",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        _ => "bin",
    }
}

async fn discord_worker(
    mut rx: mpsc::Receiver<DiscordJob>,
    config: DiscordConfig,
    stats: Arc<Mutex<Stats>>,
) {
    while let Some(job) = rx.recv().await {
        let mut attempt = 0u32;
        // A revoke often arrives just as the socket drops. Keep the media and
        // retry after the auto-reconnect instead of downgrading to a text
        // fallback that loses the attachment.
        let outcome = loop {
            attempt += 1;
            match archive_to_discord(&job, &config).await {
                Err(ArchiveFailure::Failed(error))
                    if is_transient_error(error.as_ref()) && attempt < TRANSIENT_ATTEMPTS =>
                {
                    warn!(
                        "Discord: archive {} interrupted by disconnect (attempt {attempt}/{TRANSIENT_ATTEMPTS})",
                        job.cached.id
                    );
                    if !wait_for_reconnect(&job.client, attempt).await {
                        break Err(ArchiveFailure::Failed(error));
                    }
                }
                other => break other,
            }
        };
        match outcome {
            Ok(()) => {
                stats.lock().await.discord_archived += 1;
                info!(
                    "Discord archived: {} from {}",
                    job.cached.id, job.cached.sender_name
                );
            }
            Err(failure) => {
                let reason = match failure {
                    ArchiveFailure::TooLarge { size, limit } => {
                        stats.lock().await.discord_too_large += 1;
                        format!(
                            "media {:.1} MB exceeds {} MB limit",
                            size as f64 / 1024.0 / 1024.0,
                            limit / (1024 * 1024)
                        )
                    }
                    ArchiveFailure::Unsupported => {
                        stats.lock().await.discord_skipped += 1;
                        "unsupported media type for archive".to_string()
                    }
                    ArchiveFailure::Failed(e) => {
                        stats.lock().await.discord_failed += 1;
                        e.to_string()
                    }
                };
                warn!("Discord: archive failed {}: {reason}", job.cached.id);
                fallback_after_failure(&job, &config, &stats, &reason).await;
            }
        }
    }
}

async fn archive_to_discord(
    job: &DiscordJob,
    config: &DiscordConfig,
) -> std::result::Result<(), ArchiveFailure> {
    let media = extract_media_info(&job.cached.message).ok_or(ArchiveFailure::Unsupported)?;
    if media.length > config.max_file_bytes {
        return Err(ArchiveFailure::TooLarge {
            size: media.length,
            limit: config.max_file_bytes,
        });
    }

    let params = DownloadParams::encrypted(
        media.path.as_str(),
        &media.key,
        &media.sha,
        &media.enc_sha,
        media.length,
        media.media_type,
    )
    .map_err(|e| ArchiveFailure::Failed(anyhow::anyhow!("invalid media metadata: {e}")))?;

    // Bound both wire and plaintext bytes; ureq supports streaming downloads.
    let limits = DownloadLimits::new(
        config.max_file_bytes.saturating_add(64 * 1024),
        config.max_file_bytes,
    );
    let bytes = job.client.download(&params, limits).await.map_err(|e| {
        ArchiveFailure::Failed(anyhow::Error::new(e).context("media download failed"))
    })?;

    if bytes.len() as u64 > config.max_file_bytes {
        return Err(ArchiveFailure::TooLarge {
            size: bytes.len() as u64,
            limit: config.max_file_bytes,
        });
    }

    let filename = media_filename(&media, &job.cached.id);
    let payload = discord_payload(job, &media, &filename);
    post_discord(config, payload, bytes, filename, media.mime.clone())
        .await
        .map_err(ArchiveFailure::Failed)
}

async fn fallback_after_failure(
    job: &DiscordJob,
    config: &DiscordConfig,
    stats: &Arc<Mutex<Stats>>,
    reason: &str,
) {
    let action = if config.fallback_forward {
        "Media diteruskan ke chat ini."
    } else {
        "Media tidak diteruskan (DISCORD_FALLBACK_FORWARD=false)."
    };
    let warning_text = truncate_text(
        &format!("⚠️ *Arsip Discord gagal*\n{reason}\n{action}"),
        700,
    );
    if let Err(e) = send_with_reconnect(&job.client, "Discord warning", || {
        let client = job.client.clone();
        let destination = job.destination.clone();
        let text = warning_text.clone();
        Box::pin(async move { client.send_text(destination, text).await.map(|_| ()) })
    })
    .await
    {
        warn!("Discord warning failed {}: {e}", job.cached.id);
        stats.lock().await.send_failures += 1;
    }
    if config.fallback_forward {
        if let Err(e) = send_with_reconnect(&job.client, "Discord fallback forward", || {
            let client = job.client.clone();
            let destination = job.destination.clone();
            let message = job.cached.message.clone();
            Box::pin(async move {
                client
                    .forward_message(destination, message.as_ref())
                    .await
                    .map(|_| ())
            })
        })
        .await
        {
            warn!("Discord: fallback forward {} failed: {e}", job.cached.id);
            stats.lock().await.send_failures += 1;
        }
    }
}

fn discord_payload(job: &DiscordJob, media: &MediaInfo, filename: &str) -> serde_json::Value {
    let type_label = message_type_label(media.kind);
    let title = if job.is_status {
        "Status Dihapus"
    } else {
        "Pesan Dihapus"
    };
    let caption = job.cached.body.trim();

    let mut embed = serde_json::json!({
        "title": truncate_text(&format!("🗑️ {} — {}", title, type_label), 250),
        "color": 0xED4245,
        "fields": [
            {"name": "👤 Dari", "value": truncate_text(&job.cached.sender_name, 512), "inline": true},
            {"name": "📍 Di", "value": truncate_text(&job.location, 512), "inline": true},
            {"name": "📤 Dikirim", "value": format_time(job.cached.timestamp), "inline": true},
            {"name": "🗑️ Dihapus", "value": truncate_text(&job.deleted_at, 512), "inline": true},
            {"name": "📎 Tipe", "value": type_label, "inline": true},
        ],
        "footer": {"text": "wa-assistant"},
        "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    });
    if !caption.is_empty() {
        embed["description"] = serde_json::Value::String(truncate_text(caption, 3500));
    }

    let mut payload = serde_json::json!({
        "username": "wa-assistant",
        "embeds": [embed],
        "attachments": [{"id": 0, "filename": filename}],
        "allowed_mentions": {"parse": []},
    });
    if !caption.is_empty() {
        payload["attachments"][0]["description"] =
            serde_json::Value::String(truncate_text(caption, 1024));
    }
    payload
}

async fn post_discord(
    config: &DiscordConfig,
    payload: serde_json::Value,
    bytes: Vec<u8>,
    filename: String,
    mime: String,
) -> Result<()> {
    let payload_json = payload.to_string();
    let mut last_error = None;

    for attempt in 1..=3u32 {
        let part = reqwest::multipart::Part::bytes(bytes.clone()).file_name(filename.clone());
        let part = match part.mime_str(&mime) {
            Ok(part) => part,
            Err(_) => reqwest::multipart::Part::bytes(bytes.clone()).file_name(filename.clone()),
        };
        let form = reqwest::multipart::Form::new()
            .text("payload_json", payload_json.clone())
            .part("files[0]", part);

        match config
            .http
            .post(&config.webhook_url)
            .multipart(form)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => {
                let status = response.status();
                let header_retry = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<f64>().ok());
                let body = response.text().await.unwrap_or_default();
                let retry_after = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| value.get("retry_after").and_then(|v| v.as_f64()))
                    .or(header_retry);

                if attempt < 3 && (status.as_u16() == 429 || status.is_server_error()) {
                    let wait = retry_after
                        .unwrap_or(f64::from(attempt) * 2.0)
                        .clamp(0.5, 30.0);
                    warn!("Discord webhook {status} ({attempt}/3), retry {wait:.1}s");
                    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                    continue;
                }
                anyhow::bail!(
                    "Discord webhook {}: {}",
                    status,
                    truncate_text(body.trim(), 300)
                );
            }
            Err(error) => {
                // reqwest errors normally include the URL; strip it so the
                // webhook token never reaches the logs.
                let message = error.without_url().to_string();
                if attempt < 3 {
                    warn!("Discord webhook ({attempt}/3): {message}");
                    tokio::time::sleep(Duration::from_secs(u64::from(attempt) * 2)).await;
                    continue;
                }
                last_error = Some(message);
            }
        }
    }

    Err(anyhow::anyhow!(
        "Discord webhook failed: {}",
        last_error.unwrap_or_else(|| "unknown".to_string())
    ))
}

/// WhatsApp sees only this compact text bubble for archived media; the file
/// itself goes to Discord.
async fn send_archive_notification(
    client: &Arc<Client>,
    target: &Jid,
    cached: &CachedMessage,
    header: &str,
) -> Result<()> {
    let caption = cached.body.trim();
    let mut text = header.trim_end().to_string();
    text.push('\n');
    if !caption.is_empty() {
        text.push_str("📝 ");
        text.push_str(&truncate_text(caption, 1500));
        text.push('\n');
    }
    text.push_str("📦 Arsip: Discord");

    send_with_reconnect(client, "Discord archive notice", || {
        let client = client.clone();
        let target = target.clone();
        let text = text.clone();
        Box::pin(async move { client.send_text(target, text).await.map(|_| ()) })
    })
    .await
}

/// Follows device-sent, ephemeral, caption and edit envelopes plus every
/// view-once wrapper. Returns the innermost message and whether a view-once
/// wrapper was seen: WhatsApp does not always set the inline `view_once` flag
/// on the inner media, especially inside `viewOnceMessageV2Extension`.
fn unwrap_view_once(msg: &wa::Message) -> (&wa::Message, bool) {
    let mut current = msg;
    let mut wrapped = false;
    for _ in 0..8 {
        let next = current
            .device_sent_message
            .as_option()
            .and_then(|w| w.message.as_option())
            .or_else(|| {
                current
                    .ephemeral_message
                    .as_option()
                    .and_then(|w| w.message.as_option())
            })
            .or_else(|| {
                current
                    .document_with_caption_message
                    .as_option()
                    .and_then(|w| w.message.as_option())
            })
            .or_else(|| {
                current
                    .edited_message
                    .as_option()
                    .and_then(|w| w.message.as_option())
            });
        if let Some(inner) = next {
            current = inner;
            continue;
        }

        let next = current
            .view_once_message
            .as_option()
            .and_then(|w| w.message.as_option())
            .or_else(|| {
                current
                    .view_once_message_v2
                    .as_option()
                    .and_then(|w| w.message.as_option())
            })
            .or_else(|| {
                current
                    .view_once_message_v2_extension
                    .as_option()
                    .and_then(|w| w.message.as_option())
            });
        match next {
            Some(inner) => {
                wrapped = true;
                current = inner;
            }
            None => break,
        }
    }
    (current, wrapped)
}

/// Returns the inner media when `msg` is a view-once image, video, video note
/// or audio. A view-once wrapper is enough on its own: clients such as
/// `viewOnceMessageV2Extension` may omit the inline `view_once` flag, while a
/// bare media message still needs the flag to qualify.
fn view_once_media(msg: &wa::Message) -> Option<&wa::Message> {
    let (base, wrapped) = unwrap_view_once(msg);
    let inline = base
        .image_message
        .as_option()
        .and_then(|m| m.view_once)
        .or_else(|| base.video_message.as_option().and_then(|m| m.view_once))
        .or_else(|| base.audio_message.as_option().and_then(|m| m.view_once))
        .or_else(|| base.ptv_message.as_option().and_then(|m| m.view_once));
    if !wrapped && inline != Some(true) {
        return None;
    }

    let is_media = base.image_message.is_set()
        || base.video_message.is_set()
        || base.audio_message.is_set()
        || base.ptv_message.is_set();
    is_media.then_some(base)
}

/// Classifies what `!rvo` found in the cache, so the log distinguishes real
/// media from a withheld placeholder or an entry lost to eviction/restart.
fn view_once_cache_state(entry: Option<&CachedMessage>) -> &'static str {
    match entry {
        None => "miss",
        Some(entry) if entry.msg_type == VIEW_ONCE_UNAVAILABLE => "placeholder",
        Some(entry) => {
            let (base, _) = unwrap_view_once(entry.message.as_ref());
            if extract_media_info(base).is_some() {
                "hit"
            } else {
                "incomplete"
            }
        }
    }
}

/// !rvo — reveal a quoted view-once media by downloading it with its original
/// CDN metadata and re-uploading it under a fresh key we own.
///
/// Stealth by design: this never replies in the source chat, whether it
/// succeeds or fails. The result goes to the private target, and errors are
/// only logged.
async fn handle_rvo(
    ctx: &MessageContext,
    target: Option<Jid>,
    cache: &Arc<Mutex<MessageCache>>,
) -> Result<()> {
    let context = ctx
        .message
        .get_base_message()
        .extended_text_message
        .as_option()
        .and_then(|e| e.context_info.as_option());

    let Some(context) = context else {
        anyhow::bail!("no message was replied to");
    };

    let stanza_id = context.stanza_id.as_deref().filter(|id| !id.is_empty());
    let quoted = context.quoted_message.as_option();

    // Prefer the copy cached when the original arrived: the quoting client
    // may strip view-once metadata from the quoted copy, while the cached
    // original still carries the media key and CDN path. The cache is only a
    // fallback, never a reason to reveal a regular (non view-once) message.
    let cached_entry = match stanza_id {
        Some(id) => cache.lock().await.peek(id),
        None => None,
    };
    let cache_state = view_once_cache_state(cached_entry.as_ref());
    let cached = cached_entry.map(|cached| cached.message);
    let cache_used = cached
        .as_deref()
        .is_some_and(|msg| view_once_media(msg).is_some());

    let source = match cached {
        Some(msg) if cache_used => msg,
        _ => match quoted {
            Some(q) => Arc::new(q.clone()),
            None => anyhow::bail!("no message was replied to"),
        },
    };

    let Some(base) = view_once_media(source.as_ref()) else {
        warn!(
            "RVO: no view-once media (stanza={:?}, quoted={}, cache={cache_state})",
            stanza_id,
            quoted.is_some()
        );
        anyhow::bail!("the replied message is not supported view-once media");
    };

    let Some(media) = extract_media_info(base) else {
        warn!(
            "RVO: view-once metadata incomplete (stanza={:?}, cache={cache_state})",
            stanza_id
        );
        anyhow::bail!("media metadata incomplete");
    };
    if !matches!(media.kind, "image" | "video" | "audio") {
        anyhow::bail!("unsupported view-once media type: {}", media.kind);
    }

    let params = DownloadParams::encrypted(
        &media.path,
        &media.key,
        &media.sha,
        &media.enc_sha,
        media.length,
        media.media_type,
    )?;

    let bytes = ctx
        .client
        .download(&params, DownloadLimits::default())
        .await?;

    let uploaded = ctx
        .client
        .upload(bytes, media.media_type, UploadOptions::default())
        .await?;

    let mut out = wa::Message::default();
    match media.kind {
        "image" => {
            let mut m = wa::message::ImageMessage::default();
            m.mimetype = Some(media.mime.clone());
            m.file_length = Some(uploaded.file_length);
            m.file_sha256 = Some(uploaded.file_sha256.to_vec());
            m.file_enc_sha256 = Some(uploaded.file_enc_sha256.to_vec());
            m.media_key = Some(uploaded.media_key.to_vec());
            m.media_key_timestamp = Some(uploaded.media_key_timestamp);
            m.direct_path = Some(uploaded.direct_path.clone());
            m.url = Some(uploaded.url.clone());
            out.image_message = MessageField::some(m);
        }
        "video" => {
            let mut m = wa::message::VideoMessage::default();
            m.mimetype = Some(media.mime.clone());
            m.file_length = Some(uploaded.file_length);
            m.file_sha256 = Some(uploaded.file_sha256.to_vec());
            m.file_enc_sha256 = Some(uploaded.file_enc_sha256.to_vec());
            m.media_key = Some(uploaded.media_key.to_vec());
            m.media_key_timestamp = Some(uploaded.media_key_timestamp);
            m.direct_path = Some(uploaded.direct_path.clone());
            m.url = Some(uploaded.url.clone());
            out.video_message = MessageField::some(m);
        }
        _ => {
            let mut m = wa::message::AudioMessage::default();
            m.mimetype = Some(media.mime.clone());
            m.file_length = Some(uploaded.file_length);
            m.file_sha256 = Some(uploaded.file_sha256.to_vec());
            m.file_enc_sha256 = Some(uploaded.file_enc_sha256.to_vec());
            m.media_key = Some(uploaded.media_key.to_vec());
            m.media_key_timestamp = Some(uploaded.media_key_timestamp);
            m.direct_path = Some(uploaded.direct_path.clone());
            m.url = Some(uploaded.url.clone());
            out.audio_message = MessageField::some(m);
        }
    }
    // Hasil !rvo selalu ke chat pribadi (TARGET_JID / chat sendiri), bukan ke grup.
    let destination = match target {
        Some(jid) => jid,
        None => match ctx.client.pn() {
            Some(jid) => jid,
            None => anyhow::bail!("bot number unknown; media not sent"),
        },
    };
    send_with_reconnect(&ctx.client, "RVO media", || {
        let client = Arc::clone(&ctx.client);
        let destination = destination.clone();
        let message = out.clone();
        Box::pin(async move { client.send_message(destination, message).await.map(|_| ()) })
    })
    .await?;
    Ok(())
}

async fn send_cached_message(
    client: &Arc<Client>,
    target: &Jid,
    cached: &CachedMessage,
    header: &str,
) -> Result<()> {
    if is_forwardable_type(&cached.msg_type) {
        // Header bubble, then the relayed payload (forward keeps the CDN blob
        // and any interactive/structured fields WhatsApp included).
        let header_text = header.to_string();
        send_with_reconnect(client, "Anti-delete header", || {
            let client = Arc::clone(client);
            let target = target.clone();
            let text = header_text.clone();
            Box::pin(async move { client.send_text(target, text).await.map(|_| ()) })
        })
        .await?;

        if let Err(e) = send_with_reconnect(client, "Anti-delete forward", || {
            let client = Arc::clone(client);
            let target = target.clone();
            let message = cached.message.clone();
            Box::pin(async move {
                client
                    .forward_message(target, message.as_ref())
                    .await
                    .map(|_| ())
            })
        })
        .await
        {
            warn!("Forward failed {}: {e}", cached.msg_type);
            let fallback_text = format!(
                "⚠️ {} gagal diteruskan.",
                message_type_label(&cached.msg_type)
            );
            send_with_reconnect(client, "Anti-delete fallback", || {
                let client = Arc::clone(client);
                let target = target.clone();
                let text = fallback_text.clone();
                Box::pin(async move { client.send_text(target, text).await.map(|_| ()) })
            })
            .await?;
        }
    } else {
        // Single bubble: header + original text. No separate header bubble.
        let text = format!(
            "{}💬 {}",
            header,
            display_body(&cached.msg_type, &cached.body)
        );
        send_with_reconnect(client, "Anti-delete text", || {
            let client = Arc::clone(client);
            let target = target.clone();
            let text = text.clone();
            Box::pin(async move { client.send_text(target, text).await.map(|_| ()) })
        })
        .await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jid(raw: &str) -> Jid {
        raw.parse().expect("valid test JID")
    }

    #[test]
    fn parse_command_matches_only_the_first_token() {
        assert_eq!(parse_command("!stats"), Some(("!stats", None)));
        assert_eq!(
            parse_command("!antidelete off"),
            Some(("!antidelete", Some("off")))
        );
        assert_eq!(
            parse_command("!antidelete  off  extra"),
            Some(("!antidelete", Some("off")))
        );
        assert_eq!(
            parse_command("!statsfoo").map(|(c, _)| c),
            Some("!statsfoo")
        );
        assert_eq!(parse_command("   "), None);
    }

    #[test]
    fn uptime_is_human_readable() {
        assert_eq!(format_uptime(0), "0s");
        assert_eq!(format_uptime(59), "59s");
        assert_eq!(format_uptime(61), "1m 1s");
        assert_eq!(format_uptime(3_661), "1h 1m 1s");
        assert_eq!(format_uptime(90_061), "1d 1h 1m");
    }

    #[test]
    fn resource_bars_clamp_and_scale() {
        assert_eq!(usage_bar(0.0), "░░░░░░░░░░");
        assert_eq!(usage_bar(50.0), "█████░░░░░");
        assert_eq!(usage_bar(100.0), "██████████");
        assert_eq!(usage_bar(150.0), "██████████");
    }

    #[test]
    fn memory_is_formatted_with_units() {
        assert_eq!(format_mem(512 * 1024 * 1024), "512.0 MB");
        assert_eq!(format_mem(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn core_quotas_are_compact() {
        assert_eq!(format_cores(0.1), "0.1");
        assert_eq!(format_cores(0.5), "0.5");
        assert_eq!(format_cores(2.0), "2");
    }

    #[test]
    fn report_time_uses_indonesian_names() {
        let new_year = chrono::DateTime::from_timestamp(0, 0).expect("valid timestamp");
        assert_eq!(
            format_datetime_id(new_year),
            "Kamis, 01 Januari 1970 pukul 07.00.00"
        );
    }

    #[test]
    fn ping_is_compact_and_stats_is_detailed() {
        let started = Instant::now();

        let ping = ping_report(&started, 419);
        assert!(ping.contains("📡 Latency: 419 ms"));
        assert!(ping.contains("RAM Bot"));
        assert!(!ping.contains("CPU Usage"));
        assert!(!ping.contains("SERVER INFO"));

        let stats = stats_report(&started, 419);
        assert!(stats.contains("📊 *Statistik Bot*"));
        assert!(stats.contains("🖥️ *SERVER INFO*"));
        assert!(stats.contains("📊 *RESOURCE USAGE*"));
        assert!(stats.contains("📡 Latency: 419 ms"));
    }

    #[test]
    fn ping_and_stats_are_public_commands() {
        assert!(is_public_command("!ping"));
        assert!(is_public_command("!PING"));
        assert!(is_public_command("!stats"));
        assert!(is_public_command("!Stats"));
        assert!(is_public_command("!help"));
        assert!(is_public_command("!health"));
        assert!(is_public_command("!version"));
        assert!(!is_public_command("!antidelete"));
        assert!(!is_public_command("!rvo"));
        assert!(!is_public_command("!repair"));
        assert!(!is_public_command("!cache"));
        assert!(!is_public_command("!unknown"));

        assert!(is_rate_limited_command("!ping"));
        assert!(is_rate_limited_command("!STATS"));
        assert!(!is_rate_limited_command("!help"));
    }

    #[test]
    fn authorization_checks_sender_and_alt_identity() {
        let owner = jid("628111@s.whatsapp.net");
        let stranger = jid("628999@s.whatsapp.net");
        let stranger_lid = jid("123456@lid");
        let owners = std::slice::from_ref(&owner);

        assert!(is_authorized(&stranger, None, false, &[]));
        assert!(!is_authorized(&stranger, None, false, owners));
        assert!(is_authorized(&owner, None, false, owners));
        assert!(is_authorized(&stranger_lid, Some(&owner), false, owners));
        assert!(is_authorized(&stranger, None, true, owners));
    }

    #[test]
    fn stale_timestamps_are_detected() {
        let now = chrono::Utc::now();
        assert!(!is_stale(now, 300, now));
        assert!(is_stale(now - chrono::Duration::seconds(301), 300, now));
        assert!(!is_stale(now - chrono::Duration::seconds(301), 0, now));
    }

    #[test]
    fn recent_set_dedups_evicts_and_expires() {
        let mut set = RecentSet::new(2, Duration::from_secs(10));
        assert!(set.mark_at("x", 100));
        assert!(!set.mark_at("x", 100));

        assert!(set.mark_at("a", 101));
        assert!(set.mark_at("b", 102));
        assert!(set.mark_at("c", 103)); // evicts a (FIFO)
        assert!(set.mark_at("a", 104)); // evicts b
        assert!(set.mark_at("b", 105)); // b was evicted, so new again
        assert!(!set.mark_at("b", 106));
        assert!(set.mark_at("b", 200)); // TTL expired
    }

    fn cached(id: &str, body: &str) -> CachedMessage {
        let mut message = wa::Message::default();
        message.conversation = Some(body.to_string());
        CachedMessage {
            id: id.to_string(),
            from: jid("120363000000000000@g.us"),
            sender: jid("628111@s.whatsapp.net"),
            sender_name: "Tester".to_string(),
            body: body.to_string(),
            msg_type: "text".to_string(),
            message: Arc::new(message),
            timestamp: 1_700_000_000,
            cached_at: current_timestamp(),
        }
    }

    #[test]
    fn cache_evicts_the_oldest_insert_instead_of_a_random_key() {
        let mut cache = MessageCache::new(2, None);
        cache.insert(cached("a", "a"));
        cache.insert(cached("b", "b"));
        cache.insert(cached("c", "c"));
        assert_eq!(cache.len(), 2);
        assert!(cache.get("a").is_none(), "a is the oldest and must go");

        // Re-inserting b refreshes its position, so the next eviction is c.
        cache.insert(cached("b", "b2"));
        cache.insert(cached("d", "d"));
        assert!(cache.get("c").is_none(), "c became the oldest");
        assert!(cache.get("b").is_some(), "b was refreshed and must stay");
        assert!(cache.get("d").is_some());
    }

    #[test]
    fn cache_purges_entries_past_the_ttl() {
        let mut cache = MessageCache::new(0, Some(Duration::from_secs(10)));
        cache.insert(cached("a", "a"));
        cache.messages.get_mut("a").unwrap().cached_at = current_timestamp() - 11;
        cache.purge_expired(current_timestamp());
        assert_eq!(cache.len(), 0);
        assert!(!cache.order.iter().any(|id| id == "a"));
    }

    #[test]
    fn transport_failures_are_retryable() {
        assert!(is_transient_error(
            &whatsapp_rust::ClientError::NotConnected
        ));
        assert!(!is_transient_error(
            &whatsapp_rust::ClientError::NotLoggedIn
        ));
    }

    #[test]
    fn view_once_cache_state_distinguishes_real_media_from_stubs() {
        assert_eq!(view_once_cache_state(None), "miss");

        let mut placeholder = cached("p", "view once unavailable");
        placeholder.msg_type = VIEW_ONCE_UNAVAILABLE.to_string();
        assert_eq!(view_once_cache_state(Some(&placeholder)), "placeholder");

        let incomplete = cached("i", "no media");
        assert_eq!(view_once_cache_state(Some(&incomplete)), "incomplete");

        let media = CachedMessage {
            id: "h".to_string(),
            from: jid("120363000000000000@g.us"),
            sender: jid("628111@s.whatsapp.net"),
            sender_name: "Tester".to_string(),
            body: String::new(),
            msg_type: "image".to_string(),
            message: Arc::new(wrapped_view_once(image_message(), 2)),
            timestamp: 1_700_000_000,
            cached_at: current_timestamp(),
        };
        assert_eq!(view_once_cache_state(Some(&media)), "hit");
    }

    #[test]
    fn edit_updates_the_cached_parent_body_and_recency() {
        let mut cache = MessageCache::new(10, None);
        cache.insert(cached("parent", "before"));

        let mut edited = wa::Message::default();
        edited.conversation = Some("after".to_string());
        let old = cache
            .update_from_edit("parent", &edited)
            .expect("parent is cached");
        assert_eq!(old.body, "before");

        let updated = cache.get("parent").expect("still cached");
        assert_eq!(updated.body, "after");
        assert_eq!(updated.msg_type, "text");

        let missing = cache.update_from_edit("missing", &edited);
        assert!(missing.is_none());
    }

    #[test]
    fn message_types_cover_structured_and_unknown_payloads() {
        let mut location = wa::message::LocationMessage::default();
        location.name = Some("Kantor".to_string());
        let mut msg = wa::Message::default();
        msg.location_message = MessageField::some(location);
        assert_eq!(classify_message_type(&msg), "location");
        assert_eq!(extract_message_text(&msg), "Kantor");
        assert!(is_forwardable_type("location"));

        let mut contact = wa::message::ContactMessage::default();
        contact.display_name = Some("Budi".to_string());
        let mut msg = wa::Message::default();
        msg.contact_message = MessageField::some(contact);
        assert_eq!(classify_message_type(&msg), "contact");
        assert_eq!(extract_message_text(&msg), "Budi");

        let mut reaction = wa::message::ReactionMessage::default();
        reaction.text = Some("👍".to_string());
        let mut msg = wa::Message::default();
        msg.reaction_message = MessageField::some(reaction);
        assert_eq!(classify_message_type(&msg), "reaction");
        assert!(!is_forwardable_type("reaction"));

        let msg = wa::Message::default();
        assert_eq!(classify_message_type(&msg), "other");
    }

    fn image_message() -> wa::Message {
        let mut image = wa::message::ImageMessage::default();
        image.mimetype = Some("image/jpeg".to_string());
        image.file_sha256 = Some(vec![1; 32]);
        image.file_enc_sha256 = Some(vec![2; 32]);
        image.media_key = Some(vec![3; 32]);
        image.file_length = Some(4096);
        image.direct_path = Some("/v/t62.7118-24/abc".to_string());
        let mut msg = wa::Message::default();
        msg.image_message = MessageField::some(image);
        msg
    }

    /// 0 = legacy, 1 = V2, 2 = V2 extension.
    fn wrapped_view_once(inner: wa::Message, kind: u8) -> wa::Message {
        let mut wrapper = wa::message::FutureProofMessage::default();
        wrapper.message = MessageField::some(inner);
        let mut outer = wa::Message::default();
        match kind {
            0 => outer.view_once_message = MessageField::some(wrapper),
            1 => outer.view_once_message_v2 = MessageField::some(wrapper),
            _ => outer.view_once_message_v2_extension = MessageField::some(wrapper),
        }
        outer
    }

    #[test]
    fn view_once_media_accepts_every_wrapper_without_inner_flag() {
        // WhatsApp clients often omit `view_once` on the inner media; the
        // wrapper itself is the source of truth.
        assert!(view_once_media(&image_message()).is_none());

        for kind in 1..=3 {
            let wrapped = wrapped_view_once(image_message(), kind);
            assert!(
                view_once_media(&wrapped).is_some(),
                "wrapper kind {kind} must be recognized as view once"
            );
        }
    }

    #[test]
    fn view_once_media_unwraps_ephemeral_and_keeps_plain_media_rejected() {
        let mut ephemeral = wa::message::FutureProofMessage::default();
        ephemeral.message = MessageField::some(wrapped_view_once(image_message(), 2));
        let mut outer = wa::Message::default();
        outer.ephemeral_message = MessageField::some(ephemeral);
        assert!(view_once_media(&outer).is_some());

        let mut image = image_message();
        image.image_message.as_option_mut().unwrap().view_once = Some(false);
        assert!(view_once_media(&image).is_none());
    }

    #[test]
    fn view_once_media_accepts_inline_flag_without_wrapper() {
        let mut image = image_message();
        image.image_message.as_option_mut().unwrap().view_once = Some(true);
        assert!(view_once_media(&image).is_some());
    }

    #[test]
    fn view_once_placeholder_is_reported_but_not_forwarded() {
        assert_eq!(
            message_type_label(VIEW_ONCE_UNAVAILABLE),
            "View Once (tidak tersedia)"
        );
        assert!(!is_forwardable_type(VIEW_ONCE_UNAVAILABLE));
        assert!(!is_media_type(VIEW_ONCE_UNAVAILABLE));
    }

    #[test]
    fn cache_peek_leaves_the_entry_for_anti_delete() {
        let mut cache = MessageCache::new(10, None);
        cache.insert(cached("a", "a"));
        assert!(cache.peek("a").is_some());
        assert!(cache.peek("a").is_some(), "peek must not remove the entry");
        assert!(
            cache.get("a").is_some(),
            "revoke handling must still get it"
        );
        assert!(cache.peek("a").is_none());
    }

    #[test]
    fn media_info_extracts_encrypted_download_metadata() {
        let info = extract_media_info(&image_message()).expect("image metadata");
        assert_eq!(info.kind, "image");
        assert_eq!(info.mime, "image/jpeg");
        assert_eq!(info.length, 4096);
        assert_eq!(info.path, "/v/t62.7118-24/abc");
        assert_eq!(info.sha.len(), 32);
        assert_eq!(info.key.len(), 32);
    }

    #[test]
    fn media_info_rejects_incomplete_metadata() {
        let mut image = wa::message::ImageMessage::default();
        image.file_length = Some(10);
        let mut msg = wa::Message::default();
        msg.image_message = MessageField::some(image);
        assert!(extract_media_info(&msg).is_none());
    }

    #[test]
    fn media_filename_sanitizes_paths_and_keeps_extensions() {
        let info = MediaInfo {
            kind: "document",
            mime: "application/pdf".to_string(),
            sha: vec![0; 32],
            enc_sha: vec![0; 32],
            length: 10,
            key: vec![0; 32],
            path: "/x".to_string(),
            file_name: Some("../../etc/passwd".to_string()),
            media_type: MediaType::Document,
        };
        assert_eq!(media_filename(&info, "ABC/123"), "passwd.pdf");
        assert_eq!(extension_for_mime("audio/ogg; codecs=opus"), "ogg");
    }

    #[test]
    fn discord_webhook_validation_accepts_only_discord_https() {
        assert!(validate_discord_webhook("https://discord.com/api/webhooks/123/token").is_ok());
        assert!(validate_discord_webhook("https://ptb.discord.com/api/webhooks/123/token").is_ok());
        assert!(validate_discord_webhook("http://discord.com/api/webhooks/123/token").is_err());
        assert!(validate_discord_webhook("https://example.com/api/webhooks/123/token").is_err());
        assert!(validate_discord_webhook("https://discord.com/api/webhooks/123").is_err());
    }
}
