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

//! Diskless session storage for Render Free + Neon Postgres.
//!
//! The WhatsApp protocol backend is kept entirely in RAM
//! ([`InMemoryBackend`]); Neon only receives a periodic snapshot. Reads and
//! writes never touch the network, so Neon can scale to zero between flushes.
//! A snapshot is a single Postgres row, written in one transaction, which makes
//! a crash leave either the previous or the new session state — never a mix.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result as AnyResult};
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;
use tokio::sync::{Mutex, Notify};
use tracing::{info, warn};
use whatsapp_rust::wacore::appstate::hash::HashState;
use whatsapp_rust::wacore::appstate::processor::AppStateMutationMAC;
use whatsapp_rust::wacore::store::error::Result as StoreResult;
use whatsapp_rust::wacore::store::traits::{
    merge_msg_secret_expiry, merge_msg_secret_message_ts, AppStateSyncKey, AppSyncStore,
    DeviceListRecord, DeviceStore, LidPnMappingEntry, MsgSecretEntry, MsgSecretStore,
    PendingInboundKey, PendingInboundLease, PendingInboundMutation, PendingInboundPayload,
    PendingInboundRecord, PendingInboundRevision, ProtocolStore, SignalStore, StoredMessageSecret,
    TcTokenEntry,
};
use whatsapp_rust::wacore::store::{Device, InMemoryBackend};

/// The single row that holds the whole session. Keeping one row makes the
/// snapshot atomic without a multi-table transaction, and keeps a flush to one
/// round trip.
const SNAPSHOT_ID: i16 = 1;
const SNAPSHOT_TABLE: &str = "wa_bot_state";

/// Everything required to rebuild the in-memory backend after a restart.
///
/// Only protocol/session state lives here. The anti-delete message cache stays
/// in `main.rs` and is intentionally not persisted.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Snapshot {
    schema: u32,
    device: Option<Device>,
    identities: HashMap<String, [u8; 32]>,
    sessions: HashMap<String, Vec<u8>>,
    prekeys: HashMap<u32, Vec<u8>>,
    signed_prekeys: HashMap<u32, Vec<u8>>,
    sender_keys: HashMap<String, Vec<u8>>,
    sync_keys: HashMap<Vec<u8>, AppStateSyncKey>,
    latest_sync_key_id: Option<Vec<u8>>,
    versions: HashMap<String, HashState>,
    mutation_macs: HashMap<(String, Vec<u8>), Vec<u8>>,
    sender_key_devices: HashMap<String, HashMap<String, bool>>,
    lid_mappings: HashMap<String, LidPnMappingEntry>,
    base_keys: HashMap<(String, String), (Vec<u8>, i64)>,
    device_lists: HashMap<String, DeviceListRecord>,
    group_metadata: HashMap<String, Vec<u8>>,
    tc_tokens: HashMap<String, TcTokenEntry>,
    sent_messages: HashMap<(String, String), (Vec<u8>, i64)>,
    pending_inbound: HashMap<(String, String, String), (Vec<u8>, i64)>,
    msg_secrets: HashMap<(String, String, String), (Vec<u8>, i64, i64)>,
}

struct Cache {
    snapshot: Snapshot,
    dirty: bool,
}

struct Persist {
    pool: Option<PgPool>,
    cache: Mutex<Cache>,
    /// Serializes flushes end to end. Without this, a shutdown flush could
    /// finish before an older interval flush and then be overwritten by it.
    flush_gate: Mutex<()>,
    /// Serializes protocol writes with their shadow update. Without it, two
    /// writers can land on the in-memory backend in one order and the shadow
    /// map in the other, so a restart would restore a different value than the
    /// running process.
    write_gate: Mutex<()>,
    /// False until a snapshot containing the paired device has been written.
    /// The first device save (pairing) is flushed promptly instead of waiting
    /// for the interval, so a restart does not force the user to pair again.
    first_flush_done: AtomicBool,
    /// Set when WhatsApp invalidated the stored session (401 logout or a
    /// `device_removed` conflict). Later flushes are suppressed so shutdown
    /// cannot recreate the row that was just deleted.
    invalidated: AtomicBool,
    save_hint: Notify,
}

/// A write-behind backend: protocol operations run against
/// [`InMemoryBackend`], and a background task copies the state to Postgres.
///
/// Clone is cheap; every clone shares the same RAM state and flusher.
#[derive(Clone)]
pub struct PostgresStore {
    inner: Arc<InMemoryBackend>,
    persist: Arc<Persist>,
}

impl PostgresStore {
    /// Create a purely in-memory store (local development, tests, or when
    /// `DATABASE_URL` is unset). No session survives a restart.
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(InMemoryBackend::new()),
            persist: Arc::new(Persist {
                pool: None,
                cache: Mutex::new(Cache {
                    snapshot: Snapshot::default(),
                    dirty: false,
                }),
                flush_gate: Mutex::new(()),
                write_gate: Mutex::new(()),
                first_flush_done: AtomicBool::new(true),
                invalidated: AtomicBool::new(false),
                save_hint: Notify::new(),
            }),
        }
    }

    /// Connect to Neon (or any Postgres) and restore the last snapshot.
    ///
    /// `None`/empty falls back to [`PostgresStore::in_memory`] with a warning.
    pub async fn connect(database_url: Option<&str>) -> AnyResult<Self> {
        let Some(url) = database_url.map(str::trim).filter(|url| !url.is_empty()) else {
            warn!("DATABASE_URL empty: session is RAM-only");
            return Ok(Self::in_memory());
        };

        let pool = PgPoolOptions::new()
            .max_connections(2)
            // Close idle connections before Neon's 5-minute autosuspend so the
            // pool never holds a socket the compute already dropped. The next
            // flush opens a fresh connection and wakes the compute.
            .idle_timeout(Duration::from_secs(60))
            .max_lifetime(Duration::from_secs(30 * 60))
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            .context("failed to connect to Postgres/Neon (DATABASE_URL)")?;

        sqlx::query(&format!(
            "CREATE TABLE IF NOT EXISTS {SNAPSHOT_TABLE} (
                id SMALLINT PRIMARY KEY,
                payload BYTEA NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )"
        ))
        .execute(&pool)
        .await
        .context("failed to create the session snapshot table")?;

        let row = sqlx::query(&format!(
            "SELECT payload FROM {SNAPSHOT_TABLE} WHERE id = $1"
        ))
        .bind(SNAPSHOT_ID)
        .fetch_optional(&pool)
        .await
        .context("failed to read session snapshot from Postgres/Neon")?;

        let inner = InMemoryBackend::new();
        let (snapshot, persisted_device) = match row {
            Some(row) => {
                let payload: Vec<u8> = row.try_get("payload")?;
                let mut snapshot: Snapshot = bincode::deserialize(&payload)
                    .context("session snapshot in Postgres/Neon is corrupt (bincode)")?;

                // A snapshot whose device has no phone number (pn) was written
                // before pairing completed: the backend materializes a default
                // device row at client startup, and an early flush can save it.
                // Replaying that device makes the next start attempt to
                // authenticate an unregistered session, which the server
                // rejects with 401 forever. Treat it as an empty database.
                if !snapshot.device.as_ref().is_some_and(Device::is_registered) {
                    warn!("Snapshot not registered ({} bytes); deleted", payload.len());
                    sqlx::query(&format!("DELETE FROM {SNAPSHOT_TABLE} WHERE id = $1"))
                        .bind(SNAPSHOT_ID)
                        .execute(&pool)
                        .await
                        .context("failed to delete unregistered session snapshot")?;
                    (Snapshot::default(), false)
                } else {
                    replay(&inner, &snapshot).await?;
                    // The in-memory backend stamps replayed base keys, sent
                    // messages, and pending inbound rows with the current time.
                    // Mirror that in the shadow; keeping the old timestamps would
                    // let a later retention sweep drop rows the live backend still
                    // holds, and lose them on the next restart.
                    reset_replay_timestamps(&mut snapshot);
                    info!("Snapshot loaded ({} bytes)", payload.len());
                    (snapshot, true)
                }
            }
            None => {
                info!("Postgres empty: new pairing");
                (Snapshot::default(), false)
            }
        };

        Ok(Self {
            inner: Arc::new(inner),
            persist: Arc::new(Persist {
                pool: Some(pool),
                cache: Mutex::new(Cache {
                    snapshot,
                    dirty: false,
                }),
                flush_gate: Mutex::new(()),
                write_gate: Mutex::new(()),
                // A restored session is already safe on Neon; only a fresh
                // pairing needs the early wake-up.
                first_flush_done: AtomicBool::new(persisted_device),
                invalidated: AtomicBool::new(false),
                save_hint: Notify::new(),
            }),
        })
    }

    /// True when a Postgres/Neon connection is configured.
    pub fn is_persistent(&self) -> bool {
        self.persist.pool.is_some()
    }

    /// True when the in-memory store holds a registered device backed by a
    /// saved Postgres snapshot. Pairing handlers are only useful while this is
    /// false.
    ///
    /// A restored snapshot sets the first-flush flag at load time; a fresh
    /// pairing sets it after the first device snapshot is written. Checking the
    /// device as well keeps a flush of the pre-pairing device row from making
    /// this look paired before registration completes.
    pub async fn has_saved_session(&self) -> bool {
        if !self.is_persistent() || !self.persist.first_flush_done.load(Ordering::Acquire) {
            return false;
        }
        self.persist
            .cache
            .lock()
            .await
            .snapshot
            .device
            .as_ref()
            .is_some_and(Device::is_registered)
    }

    async fn begin_write(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.persist.write_gate.lock().await
    }

    /// Wake the flusher for the first snapshot after pairing. Later saves use
    /// the normal interval so Neon is not queried on every device update.
    fn hint_first_flush(&self) {
        if self.is_persistent() && !self.persist.first_flush_done.load(Ordering::Acquire) {
            self.persist.save_hint.notify_one();
        }
    }

    /// Wait for a first-flush hint from [`PostgresStore::save`].
    pub async fn wait_for_save_hint(&self) {
        self.persist.save_hint.notified().await;
    }

    /// Persist the current snapshot now. No-op for an in-memory store or when
    /// nothing changed.
    pub async fn flush_now(&self) -> AnyResult<()> {
        let Some(pool) = self.persist.pool.as_ref() else {
            return Ok(());
        };
        let _flush = self.persist.flush_gate.lock().await;
        if self.persist.invalidated.load(Ordering::Acquire) {
            return Ok(());
        }

        let (payload, has_device) = {
            let mut cache = self.persist.cache.lock().await;
            if !cache.dirty {
                return Ok(());
            }
            let payload = bincode::serialize(&cache.snapshot)
                .context("failed to serialize session snapshot")?;
            let has_device = cache.snapshot.device.is_some();
            // A write that lands during the Postgres round trip sets dirty back
            // to true, so the next flush picks it up. On failure we restore it
            // explicitly below.
            cache.dirty = false;
            (payload, has_device)
        };

        let result = sqlx::query(&format!(
            "INSERT INTO {SNAPSHOT_TABLE} (id, payload, updated_at)
             VALUES ($1, $2, NOW())
             ON CONFLICT (id) DO UPDATE
             SET payload = EXCLUDED.payload, updated_at = NOW()"
        ))
        .bind(SNAPSHOT_ID)
        .bind(&payload)
        .execute(pool)
        .await;

        match result {
            Ok(_) => {
                // Only a snapshot that actually contains the paired device
                // counts as the first flush. Before pairing, an interval flush
                // must not consume the early wake-up meant for pairing.
                if has_device {
                    self.persist.first_flush_done.store(true, Ordering::Release);
                }
                info!("Snapshot written ({} bytes)", payload.len());
                Ok(())
            }
            Err(error) => {
                self.persist.cache.lock().await.dirty = true;
                Err(anyhow::Error::new(error)
                    .context("failed to write session snapshot to Postgres/Neon"))
            }
        }
    }

    /// Delete the persisted snapshot and refuse further flushes in this
    /// process.
    ///
    /// Called when WhatsApp rejects the stored credentials (401 logout or a
    /// `device_removed` conflict). Without this, the next start would replay
    /// the same dead device and the bot could never offer a fresh pairing.
    pub async fn clear_snapshot(&self) -> AnyResult<()> {
        self.persist.invalidated.store(true, Ordering::Release);
        let Some(pool) = self.persist.pool.as_ref() else {
            let mut cache = self.persist.cache.lock().await;
            cache.snapshot = Snapshot::default();
            cache.dirty = false;
            return Ok(());
        };
        let _flush = self.persist.flush_gate.lock().await;

        sqlx::query(&format!("DELETE FROM {SNAPSHOT_TABLE} WHERE id = $1"))
            .bind(SNAPSHOT_ID)
            .execute(pool)
            .await
            .context("failed to delete session snapshot from Postgres/Neon")?;

        let mut cache = self.persist.cache.lock().await;
        cache.snapshot = Snapshot::default();
        cache.dirty = false;
        Ok(())
    }
}

/// Align relative timestamps with the fresh ones the in-memory backend assigns
/// during replay. Absolute timestamps (TC tokens, message-secret expiry) are
/// intentionally left untouched.
fn reset_replay_timestamps(snapshot: &mut Snapshot) {
    let now = now_secs();
    for (_, created_at) in snapshot.base_keys.values_mut() {
        *created_at = now;
    }
    for (_, inserted_at) in snapshot.sent_messages.values_mut() {
        *inserted_at = now;
    }
    for (_, inserted_at) in snapshot.pending_inbound.values_mut() {
        *inserted_at = now;
    }
}

/// Replay a persisted snapshot into a fresh in-memory backend.
async fn replay(inner: &InMemoryBackend, snapshot: &Snapshot) -> AnyResult<()> {
    if let Some(device) = &snapshot.device {
        inner.save(device).await?;
    }

    for (address, key) in &snapshot.identities {
        inner.put_identity(address, *key).await?;
    }
    for (id, record) in &snapshot.prekeys {
        inner.store_prekey(*id, record, true).await?;
    }
    for (id, record) in &snapshot.signed_prekeys {
        inner.store_signed_prekey(*id, record).await?;
    }
    for (address, record) in &snapshot.sessions {
        inner.put_session(address, record).await?;
    }
    for (address, record) in &snapshot.sender_keys {
        inner.put_sender_key(address, record).await?;
    }

    // App state sync: the latest key must be set last because `set_sync_key`
    // records it as the current key.
    for (key_id, key) in &snapshot.sync_keys {
        if snapshot.latest_sync_key_id.as_deref() != Some(key_id.as_slice()) {
            inner.set_sync_key(key_id, key.clone()).await?;
        }
    }
    if let Some(latest_id) = &snapshot.latest_sync_key_id {
        if let Some((key_id, key)) = snapshot.sync_keys.get_key_value(latest_id) {
            inner.set_sync_key(key_id, key.clone()).await?;
        }
    }
    for (name, version) in &snapshot.versions {
        inner.set_version(name, version.clone()).await?;
    }
    let mut mutation_macs: HashMap<&str, Vec<AppStateMutationMAC>> = HashMap::new();
    for ((name, index_mac), value_mac) in &snapshot.mutation_macs {
        mutation_macs
            .entry(name.as_str())
            .or_default()
            .push(AppStateMutationMAC {
                index_mac: index_mac.clone(),
                value_mac: value_mac.clone(),
            });
    }
    for (name, macs) in mutation_macs {
        inner.put_mutation_macs(name, 0, &macs).await?;
    }

    for (group_jid, devices) in &snapshot.sender_key_devices {
        let entries: Vec<(&str, bool)> = devices
            .iter()
            .map(|(device, has_key)| (device.as_str(), *has_key))
            .collect();
        inner.set_sender_key_status(group_jid, &entries).await?;
    }
    for entry in snapshot.lid_mappings.values() {
        inner.put_lid_mapping(entry).await?;
    }
    for ((address, message_id), (base_key, _)) in &snapshot.base_keys {
        // The in-memory backend timestamps a replayed base key with the current
        // time. That only extends its retention window, which is safe.
        inner.save_base_key(address, message_id, base_key).await?;
    }
    for record in snapshot.device_lists.values() {
        inner.update_device_list(record.clone()).await?;
    }
    for (group_jid, blob) in &snapshot.group_metadata {
        inner.put_group_metadata(group_jid, blob).await?;
    }
    for (jid, entry) in &snapshot.tc_tokens {
        inner.put_tc_token(jid, entry).await?;
    }
    for ((chat_jid, message_id), (payload, _)) in &snapshot.sent_messages {
        inner
            .store_sent_message(chat_jid, message_id, payload)
            .await?;
    }
    for ((chat, sender, id), (message, _)) in &snapshot.pending_inbound {
        inner
            .store_pending_inbound(chat, sender, id, message)
            .await?;
    }
    if !snapshot.msg_secrets.is_empty() {
        let mut entries = Vec::with_capacity(snapshot.msg_secrets.len());
        for ((chat, sender, msg_id), (secret, expires_at, message_ts)) in &snapshot.msg_secrets {
            entries.push(MsgSecretEntry {
                chat: Arc::from(chat.as_str()),
                sender: Arc::from(sender.as_str()),
                msg_id: Arc::from(msg_id.as_str()),
                secret: secret
                    .as_slice()
                    .try_into()
                    .context("session snapshot contains a message secret with the wrong length")?,
                expires_at: *expires_at,
                message_ts: *message_ts,
            });
        }
        inner.put_msg_secrets(entries).await?;
    }

    Ok(())
}

#[async_trait]
impl SignalStore for PostgresStore {
    async fn put_identity(&self, address: &str, key: [u8; 32]) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.put_identity(address, key).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.identities.insert(address.to_string(), key);
        cache.dirty = true;
        Ok(())
    }

    async fn load_identity(&self, address: &str) -> StoreResult<Option<[u8; 32]>> {
        self.inner.load_identity(address).await
    }

    async fn delete_identity(&self, address: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_identity(address).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.identities.remove(address);
        cache.dirty = true;
        Ok(())
    }

    async fn get_session(&self, address: &str) -> StoreResult<Option<Bytes>> {
        self.inner.get_session(address).await
    }

    async fn put_session(&self, address: &str, session: &[u8]) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.put_session(address, session).await?;
        let mut cache = self.persist.cache.lock().await;
        cache
            .snapshot
            .sessions
            .insert(address.to_string(), session.to_vec());
        cache.dirty = true;
        Ok(())
    }

    async fn delete_session(&self, address: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_session(address).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.sessions.remove(address);
        cache.dirty = true;
        Ok(())
    }

    async fn has_session(&self, address: &str) -> StoreResult<bool> {
        self.inner.has_session(address).await
    }

    async fn has_signal_state_for_user(&self, user: &str) -> StoreResult<bool> {
        self.inner.has_signal_state_for_user(user).await
    }

    async fn store_prekey(&self, id: u32, record: &[u8], uploaded: bool) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.store_prekey(id, record, uploaded).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.prekeys.insert(id, record.to_vec());
        cache.dirty = true;
        Ok(())
    }

    async fn load_prekey(&self, id: u32) -> StoreResult<Option<Bytes>> {
        self.inner.load_prekey(id).await
    }

    async fn mark_prekeys_uploaded(&self, ids: &[u32]) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.mark_prekeys_uploaded(ids).await
    }

    async fn remove_prekey(&self, id: u32) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.remove_prekey(id).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.prekeys.remove(&id);
        cache.dirty = true;
        Ok(())
    }

    async fn get_max_prekey_id(&self) -> StoreResult<u32> {
        self.inner.get_max_prekey_id().await
    }

    async fn store_signed_prekey(&self, id: u32, record: &[u8]) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.store_signed_prekey(id, record).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.signed_prekeys.insert(id, record.to_vec());
        cache.dirty = true;
        Ok(())
    }

    async fn load_signed_prekey(&self, id: u32) -> StoreResult<Option<Vec<u8>>> {
        self.inner.load_signed_prekey(id).await
    }

    async fn load_all_signed_prekeys(&self) -> StoreResult<Vec<(u32, Vec<u8>)>> {
        self.inner.load_all_signed_prekeys().await
    }

    async fn remove_signed_prekey(&self, id: u32) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.remove_signed_prekey(id).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.signed_prekeys.remove(&id);
        cache.dirty = true;
        Ok(())
    }

    async fn put_sender_key(&self, address: &str, record: &[u8]) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.put_sender_key(address, record).await?;
        let mut cache = self.persist.cache.lock().await;
        cache
            .snapshot
            .sender_keys
            .insert(address.to_string(), record.to_vec());
        cache.dirty = true;
        Ok(())
    }

    async fn get_sender_key(&self, address: &str) -> StoreResult<Option<Vec<u8>>> {
        self.inner.get_sender_key(address).await
    }

    async fn delete_sender_key(&self, address: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_sender_key(address).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.sender_keys.remove(address);
        cache.dirty = true;
        Ok(())
    }
}

#[async_trait]
impl AppSyncStore for PostgresStore {
    async fn get_sync_key(&self, key_id: &[u8]) -> StoreResult<Option<AppStateSyncKey>> {
        self.inner.get_sync_key(key_id).await
    }

    async fn set_sync_key(&self, key_id: &[u8], key: AppStateSyncKey) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.set_sync_key(key_id, key.clone()).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.sync_keys.insert(key_id.to_vec(), key);
        cache.snapshot.latest_sync_key_id = Some(key_id.to_vec());
        cache.dirty = true;
        Ok(())
    }

    async fn get_version(&self, name: &str) -> StoreResult<Option<HashState>> {
        self.inner.get_version(name).await
    }

    async fn delete_version(&self, name: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_version(name).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.versions.remove(name);
        cache.dirty = true;
        Ok(())
    }

    async fn set_version(&self, name: &str, state: HashState) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.set_version(name, state.clone()).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.versions.insert(name.to_string(), state);
        cache.dirty = true;
        Ok(())
    }

    async fn put_mutation_macs(
        &self,
        name: &str,
        version: u64,
        mutations: &[AppStateMutationMAC],
    ) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner
            .put_mutation_macs(name, version, mutations)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        for mutation in mutations {
            cache.snapshot.mutation_macs.insert(
                (name.to_string(), mutation.index_mac.clone()),
                mutation.value_mac.clone(),
            );
        }
        cache.dirty = true;
        Ok(())
    }

    async fn get_mutation_mac(&self, name: &str, index_mac: &[u8]) -> StoreResult<Option<Vec<u8>>> {
        self.inner.get_mutation_mac(name, index_mac).await
    }

    async fn delete_mutation_macs(&self, name: &str, index_macs: &[Vec<u8>]) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_mutation_macs(name, index_macs).await?;
        let mut cache = self.persist.cache.lock().await;
        for index_mac in index_macs {
            cache
                .snapshot
                .mutation_macs
                .remove(&(name.to_string(), index_mac.clone()));
        }
        cache.dirty = true;
        Ok(())
    }

    async fn commit_patch(
        &self,
        name: &str,
        state: HashState,
        removed_index_macs: &[Vec<u8>],
        added: &[AppStateMutationMAC],
    ) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner
            .commit_patch(name, state.clone(), removed_index_macs, added)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.versions.insert(name.to_string(), state);
        for index_mac in removed_index_macs {
            cache
                .snapshot
                .mutation_macs
                .remove(&(name.to_string(), index_mac.clone()));
        }
        for mutation in added {
            cache.snapshot.mutation_macs.insert(
                (name.to_string(), mutation.index_mac.clone()),
                mutation.value_mac.clone(),
            );
        }
        cache.dirty = true;
        Ok(())
    }

    async fn clear_mutation_macs(&self, name: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.clear_mutation_macs(name).await?;
        let mut cache = self.persist.cache.lock().await;
        cache
            .snapshot
            .mutation_macs
            .retain(|(collection, _), _| collection != name);
        cache.dirty = true;
        Ok(())
    }

    async fn get_latest_sync_key_id(&self) -> StoreResult<Option<Vec<u8>>> {
        self.inner.get_latest_sync_key_id().await
    }
}

#[async_trait]
impl ProtocolStore for PostgresStore {
    async fn get_sender_key_devices(&self, group_jid: &str) -> StoreResult<Vec<(String, bool)>> {
        self.inner.get_sender_key_devices(group_jid).await
    }

    async fn set_sender_key_status(
        &self,
        group_jid: &str,
        entries: &[(&str, bool)],
    ) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.set_sender_key_status(group_jid, entries).await?;
        let mut cache = self.persist.cache.lock().await;
        let devices = cache
            .snapshot
            .sender_key_devices
            .entry(group_jid.to_string())
            .or_default();
        for (device, has_key) in entries {
            devices.insert((*device).to_string(), *has_key);
        }
        cache.dirty = true;
        Ok(())
    }

    async fn clear_sender_key_devices(&self, group_jid: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.clear_sender_key_devices(group_jid).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.sender_key_devices.remove(group_jid);
        cache.dirty = true;
        Ok(())
    }

    async fn delete_sender_key_device_rows(&self, device_jids: &[&str]) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner
            .delete_sender_key_device_rows(device_jids)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        for devices in cache.snapshot.sender_key_devices.values_mut() {
            devices.retain(|device, _| !device_jids.contains(&device.as_str()));
        }
        cache.dirty = true;
        Ok(())
    }

    async fn clear_all_sender_key_devices(&self) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.clear_all_sender_key_devices().await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.sender_key_devices.clear();
        cache.dirty = true;
        Ok(())
    }

    async fn get_lid_mapping(&self, lid: &str) -> StoreResult<Option<LidPnMappingEntry>> {
        self.inner.get_lid_mapping(lid).await
    }

    async fn get_pn_mapping(&self, phone: &str) -> StoreResult<Option<LidPnMappingEntry>> {
        self.inner.get_pn_mapping(phone).await
    }

    async fn put_lid_mapping(&self, entry: &LidPnMappingEntry) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.put_lid_mapping(entry).await?;
        let mut cache = self.persist.cache.lock().await;
        cache
            .snapshot
            .lid_mappings
            .insert(entry.lid.clone(), entry.clone());
        cache.dirty = true;
        Ok(())
    }

    async fn get_all_lid_mappings(&self) -> StoreResult<Vec<LidPnMappingEntry>> {
        self.inner.get_all_lid_mappings().await
    }

    async fn save_base_key(
        &self,
        address: &str,
        message_id: &str,
        base_key: &[u8],
    ) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner
            .save_base_key(address, message_id, base_key)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.base_keys.insert(
            (address.to_string(), message_id.to_string()),
            (base_key.to_vec(), now_secs()),
        );
        cache.dirty = true;
        Ok(())
    }

    async fn has_same_base_key(
        &self,
        address: &str,
        message_id: &str,
        current_base_key: &[u8],
    ) -> StoreResult<bool> {
        self.inner
            .has_same_base_key(address, message_id, current_base_key)
            .await
    }

    async fn delete_base_key(&self, address: &str, message_id: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_base_key(address, message_id).await?;
        let mut cache = self.persist.cache.lock().await;
        cache
            .snapshot
            .base_keys
            .remove(&(address.to_string(), message_id.to_string()));
        cache.dirty = true;
        Ok(())
    }

    async fn delete_expired_base_keys(&self, cutoff_timestamp: i64) -> StoreResult<u32> {
        let _write = self.begin_write().await;
        let removed = self
            .inner
            .delete_expired_base_keys(cutoff_timestamp)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        let before = cache.snapshot.base_keys.len();
        cache
            .snapshot
            .base_keys
            .retain(|_, (_, created_at)| *created_at >= cutoff_timestamp);
        // Retention sweeps run every few hours even when nothing expired. Only
        // a real removal should wake Neon for a snapshot write.
        cache.dirty |= cache.snapshot.base_keys.len() != before;
        Ok(removed)
    }

    async fn update_device_list(&self, record: DeviceListRecord) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.update_device_list(record.clone()).await?;
        let mut cache = self.persist.cache.lock().await;
        cache
            .snapshot
            .device_lists
            .insert(record.user.to_string(), record);
        cache.dirty = true;
        Ok(())
    }

    async fn get_devices(&self, user: &str) -> StoreResult<Option<DeviceListRecord>> {
        self.inner.get_devices(user).await
    }

    async fn delete_devices(&self, user: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_devices(user).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.device_lists.remove(user);
        cache.dirty = true;
        Ok(())
    }

    async fn get_group_metadata(&self, group_jid: &str) -> StoreResult<Option<Vec<u8>>> {
        self.inner.get_group_metadata(group_jid).await
    }

    async fn put_group_metadata(&self, group_jid: &str, blob: &[u8]) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.put_group_metadata(group_jid, blob).await?;
        let mut cache = self.persist.cache.lock().await;
        cache
            .snapshot
            .group_metadata
            .insert(group_jid.to_string(), blob.to_vec());
        cache.dirty = true;
        Ok(())
    }

    async fn delete_group_metadata(&self, group_jid: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_group_metadata(group_jid).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.group_metadata.remove(group_jid);
        cache.dirty = true;
        Ok(())
    }

    async fn get_tc_token(&self, jid: &str) -> StoreResult<Option<TcTokenEntry>> {
        self.inner.get_tc_token(jid).await
    }

    async fn put_tc_token(&self, jid: &str, entry: &TcTokenEntry) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.put_tc_token(jid, entry).await?;
        let mut cache = self.persist.cache.lock().await;
        cache
            .snapshot
            .tc_tokens
            .insert(jid.to_string(), entry.clone());
        cache.dirty = true;
        Ok(())
    }

    async fn delete_tc_token(&self, jid: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_tc_token(jid).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.tc_tokens.remove(jid);
        cache.dirty = true;
        Ok(())
    }

    async fn get_all_tc_token_jids(&self) -> StoreResult<Vec<String>> {
        self.inner.get_all_tc_token_jids().await
    }

    async fn delete_expired_tc_tokens(
        &self,
        token_cutoff: i64,
        sender_cutoff: i64,
    ) -> StoreResult<u32> {
        let _write = self.begin_write().await;
        let removed = self
            .inner
            .delete_expired_tc_tokens(token_cutoff, sender_cutoff)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        let before = cache.snapshot.tc_tokens.len();
        cache.snapshot.tc_tokens.retain(|_, entry| {
            let token_live = !entry.token.is_empty() && entry.token_timestamp >= token_cutoff;
            let sender_live = entry
                .sender_timestamp
                .is_some_and(|timestamp| timestamp >= sender_cutoff);
            token_live || sender_live
        });
        cache.dirty |= cache.snapshot.tc_tokens.len() != before;
        Ok(removed)
    }

    async fn touch_tc_token_sender_timestamp(
        &self,
        jid: &str,
        sender_timestamp: i64,
    ) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner
            .touch_tc_token_sender_timestamp(jid, sender_timestamp)
            .await?;
        self.copy_tc_token(jid).await?;
        Ok(())
    }

    async fn store_received_tc_token(
        &self,
        jid: &str,
        token: &[u8],
        token_timestamp: i64,
    ) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner
            .store_received_tc_token(jid, token, token_timestamp)
            .await?;
        self.copy_tc_token(jid).await?;
        Ok(())
    }

    async fn store_sent_message(
        &self,
        chat_jid: &str,
        message_id: &str,
        payload: &[u8],
    ) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner
            .store_sent_message(chat_jid, message_id, payload)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.sent_messages.insert(
            (chat_jid.to_string(), message_id.to_string()),
            (payload.to_vec(), now_secs()),
        );
        cache.dirty = true;
        Ok(())
    }

    async fn get_sent_message(
        &self,
        chat_jid: &str,
        message_id: &str,
    ) -> StoreResult<Option<Vec<u8>>> {
        self.inner.get_sent_message(chat_jid, message_id).await
    }

    async fn take_sent_message(
        &self,
        chat_jid: &str,
        message_id: &str,
    ) -> StoreResult<Option<Vec<u8>>> {
        let _write = self.begin_write().await;
        let payload = self.inner.take_sent_message(chat_jid, message_id).await?;
        if payload.is_some() {
            let mut cache = self.persist.cache.lock().await;
            cache
                .snapshot
                .sent_messages
                .remove(&(chat_jid.to_string(), message_id.to_string()));
            cache.dirty = true;
        }
        Ok(payload)
    }

    async fn delete_expired_sent_messages(&self, cutoff_timestamp: i64) -> StoreResult<u32> {
        let _write = self.begin_write().await;
        let removed = self
            .inner
            .delete_expired_sent_messages(cutoff_timestamp)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        let before = cache.snapshot.sent_messages.len();
        cache
            .snapshot
            .sent_messages
            .retain(|_, (_, timestamp)| *timestamp >= cutoff_timestamp);
        cache.dirty |= cache.snapshot.sent_messages.len() != before;
        Ok(removed)
    }

    async fn store_pending_inbound(
        &self,
        chat: &str,
        sender: &str,
        id: &str,
        message: &[u8],
    ) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner
            .store_pending_inbound(chat, sender, id, message)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.pending_inbound.insert(
            (chat.to_string(), sender.to_string(), id.to_string()),
            (message.to_vec(), now_secs()),
        );
        cache.dirty = true;
        Ok(())
    }

    async fn get_pending_inbound(
        &self,
        chat: &str,
        sender: &str,
        id: &str,
    ) -> StoreResult<Option<Vec<u8>>> {
        self.inner.get_pending_inbound(chat, sender, id).await
    }

    async fn delete_pending_inbound(&self, chat: &str, sender: &str, id: &str) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.delete_pending_inbound(chat, sender, id).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.pending_inbound.remove(&(
            chat.to_string(),
            sender.to_string(),
            id.to_string(),
        ));
        cache.dirty = true;
        Ok(())
    }

    async fn read_pending_inbound_bounded(
        &self,
        key: PendingInboundKey<'_>,
        max_bytes: usize,
        lease: PendingInboundLease,
    ) -> StoreResult<Option<PendingInboundRecord>> {
        self.inner
            .read_pending_inbound_bounded(key, max_bytes, lease)
            .await
    }

    async fn read_pending_inbound_group_bounded(
        &self,
        key: PendingInboundKey<'_>,
        max_bytes: usize,
        lease: PendingInboundLease,
    ) -> StoreResult<Option<(String, PendingInboundRecord)>> {
        self.inner
            .read_pending_inbound_group_bounded(key, max_bytes, lease)
            .await
    }

    async fn replace_pending_inbound_if(
        &self,
        key: PendingInboundKey<'_>,
        expected: PendingInboundRevision,
        replacement: PendingInboundPayload,
        max_bytes: usize,
    ) -> StoreResult<PendingInboundMutation> {
        let _write = self.begin_write().await;
        let outcome = self
            .inner
            .replace_pending_inbound_if(key, expected, replacement, max_bytes)
            .await?;
        if outcome == PendingInboundMutation::Applied {
            let stored = self
                .inner
                .get_pending_inbound(key.chat, key.sender, key.id)
                .await?;
            let mut cache = self.persist.cache.lock().await;
            let row = (
                key.chat.to_string(),
                key.sender.to_string(),
                key.id.to_string(),
            );
            match stored {
                Some(message) => {
                    cache
                        .snapshot
                        .pending_inbound
                        .insert(row, (message, now_secs()));
                }
                None => {
                    cache.snapshot.pending_inbound.remove(&row);
                }
            }
            cache.dirty = true;
        }
        Ok(outcome)
    }

    async fn delete_pending_inbound_if(
        &self,
        key: PendingInboundKey<'_>,
        expected: PendingInboundRevision,
        max_bytes: usize,
        lease: PendingInboundLease,
    ) -> StoreResult<PendingInboundMutation> {
        let _write = self.begin_write().await;
        let outcome = self
            .inner
            .delete_pending_inbound_if(key, expected, max_bytes, lease)
            .await?;
        if outcome == PendingInboundMutation::Applied {
            let mut cache = self.persist.cache.lock().await;
            cache.snapshot.pending_inbound.remove(&(
                key.chat.to_string(),
                key.sender.to_string(),
                key.id.to_string(),
            ));
            cache.dirty = true;
        }
        Ok(outcome)
    }

    async fn delete_expired_pending_inbound(&self, cutoff_timestamp: i64) -> StoreResult<u32> {
        let _write = self.begin_write().await;
        let removed = self
            .inner
            .delete_expired_pending_inbound(cutoff_timestamp)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        let before = cache.snapshot.pending_inbound.len();
        cache
            .snapshot
            .pending_inbound
            .retain(|_, (_, inserted_at)| *inserted_at >= cutoff_timestamp);
        cache.dirty |= cache.snapshot.pending_inbound.len() != before;
        Ok(removed)
    }
}

impl PostgresStore {
    async fn copy_tc_token(&self, jid: &str) -> StoreResult<()> {
        if let Some(entry) = self.inner.get_tc_token(jid).await? {
            let mut cache = self.persist.cache.lock().await;
            cache.snapshot.tc_tokens.insert(jid.to_string(), entry);
            cache.dirty = true;
        }
        Ok(())
    }
}

#[async_trait]
impl DeviceStore for PostgresStore {
    async fn save(&self, device: &Device) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.save(device).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.device = Some(device.clone());
        cache.dirty = true;
        drop(cache);
        self.hint_first_flush();
        Ok(())
    }

    async fn initialize_mobile_device(&self, device: &Device) -> StoreResult<()> {
        let _write = self.begin_write().await;
        self.inner.initialize_mobile_device(device).await?;
        let mut cache = self.persist.cache.lock().await;
        cache.snapshot.device = Some(device.clone());
        cache.dirty = true;
        drop(cache);
        self.hint_first_flush();
        Ok(())
    }

    async fn load(&self) -> StoreResult<Option<Device>> {
        self.inner.load().await
    }

    async fn exists(&self) -> StoreResult<bool> {
        self.inner.exists().await
    }

    async fn create(&self) -> StoreResult<i32> {
        let _write = self.begin_write().await;
        let id = self.inner.create().await?;
        if let Some(device) = self.inner.load().await? {
            let mut cache = self.persist.cache.lock().await;
            cache.snapshot.device = Some(device);
            cache.dirty = true;
        }
        Ok(id)
    }

    async fn resource_report(&self) -> whatsapp_rust::wacore::stats::StorageResourceReport {
        self.inner.resource_report().await
    }

    async fn maintenance(&self) -> StoreResult<()> {
        self.inner.maintenance().await
    }
}

#[async_trait]
impl MsgSecretStore for PostgresStore {
    async fn put_msg_secrets(&self, entries: Vec<MsgSecretEntry>) -> StoreResult<usize> {
        let _write = self.begin_write().await;
        let shadow = entries.clone();
        let stored = self.inner.put_msg_secrets(entries).await?;
        let mut cache = self.persist.cache.lock().await;
        for entry in shadow {
            let key = (
                entry.chat.to_string(),
                entry.sender.to_string(),
                entry.msg_id.to_string(),
            );
            match cache.snapshot.msg_secrets.get_mut(&key) {
                Some((secret, expires_at, message_ts)) => {
                    *secret = entry.secret.to_vec();
                    *expires_at = merge_msg_secret_expiry(*expires_at, entry.expires_at);
                    *message_ts = merge_msg_secret_message_ts(*message_ts, entry.message_ts);
                }
                None => {
                    cache.snapshot.msg_secrets.insert(
                        key,
                        (entry.secret.to_vec(), entry.expires_at, entry.message_ts),
                    );
                }
            }
        }
        // The in-memory backend evicts low-deadline rows over its own cap on
        // insert. Keeping those rows in the shadow is harmless: replay re-adds
        // them and the backend trims them again. Dropping rows the backend
        // still holds would be the harmful direction, so no local cap here.
        cache.dirty = true;
        Ok(stored)
    }

    async fn get_stored_msg_secret(
        &self,
        chat: &str,
        sender: &str,
        msg_id: &str,
    ) -> StoreResult<Option<StoredMessageSecret>> {
        self.inner.get_stored_msg_secret(chat, sender, msg_id).await
    }

    async fn delete_expired_msg_secrets(&self, cutoff_timestamp: i64) -> StoreResult<u32> {
        let _write = self.begin_write().await;
        let removed = self
            .inner
            .delete_expired_msg_secrets(cutoff_timestamp)
            .await?;
        let mut cache = self.persist.cache.lock().await;
        let before = cache.snapshot.msg_secrets.len();
        cache
            .snapshot
            .msg_secrets
            .retain(|_, (_, expires_at, _)| *expires_at == 0 || *expires_at > cutoff_timestamp);
        cache.dirty |= cache.snapshot.msg_secrets.len() != before;
        Ok(removed)
    }
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::wacore::store::traits::{DeviceStore, SignalStore};

    #[tokio::test]
    async fn snapshot_round_trips_through_bincode_and_replay() {
        let store = PostgresStore::in_memory();
        store
            .put_identity("alice@s.whatsapp.net", [7u8; 32])
            .await
            .unwrap();
        store
            .put_session("alice:1@s.whatsapp.net", b"session-bytes")
            .await
            .unwrap();
        store
            .put_sender_key("group@g.us", b"sender-key")
            .await
            .unwrap();

        let payload = {
            let cache = store.persist.cache.lock().await;
            bincode::serialize(&cache.snapshot).unwrap()
        };
        let snapshot: Snapshot = bincode::deserialize(&payload).unwrap();
        let restored = InMemoryBackend::new();
        replay(&restored, &snapshot).await.unwrap();

        assert_eq!(
            restored
                .load_identity("alice@s.whatsapp.net")
                .await
                .unwrap(),
            Some([7u8; 32])
        );
        assert_eq!(
            restored
                .get_session("alice:1@s.whatsapp.net")
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            b"session-bytes"
        );
        assert_eq!(
            restored
                .get_sender_key("group@g.us")
                .await
                .unwrap()
                .unwrap(),
            b"sender-key"
        );
    }

    #[tokio::test]
    async fn flush_without_a_database_is_a_noop() {
        let store = PostgresStore::in_memory();
        store
            .put_identity("bob@s.whatsapp.net", [1u8; 32])
            .await
            .unwrap();
        store.flush_now().await.unwrap();
        assert!(!store.is_persistent());
        assert!(!store.has_saved_session().await);
    }

    #[tokio::test]
    async fn device_round_trips_through_the_snapshot() {
        let store = PostgresStore::in_memory();
        let device = Device::new();
        store.save(&device).await.unwrap();

        let snapshot = {
            let cache = store.persist.cache.lock().await;
            bincode::deserialize::<Snapshot>(&bincode::serialize(&cache.snapshot).unwrap()).unwrap()
        };
        assert!(snapshot.device.is_some());
        assert!(store.exists().await.unwrap());
    }
}
