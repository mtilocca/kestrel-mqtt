//! The line between the router and the disk (ADR-084, ADR-086).
//!
//! This module has **no disk code**: only plain data and one trait. The
//! router (which never does I/O) hands [`Batch`]es of owned copies to a
//! [`PersistSink`]; `kestrel-broker`'s `persistence` module implements the
//! sink with redb on its own thread. At startup the same module gives the
//! router what it loaded as a [`Restored`].
//!
//! ```text
//!   router actor                                    persistence thread
//!   ─────────────                                   ──────────────────
//!   dirty set (topics, client ids)
//!        │  every flush_interval, if the thread is idle
//!        ▼
//!   Batch { Put/Delete changes }  ── sink.submit ──►  one redb transaction
//!                                                          │
//!   (never waits)  ◄── "ready" flag cleared when done ─────┘
//! ```
//!
//! Times on disk are **wall-clock** (`unix seconds`): the router's own clock
//! is `tokio::time::Instant`, which stops existing when the process ends.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kestrel_codec::{PacketId, SubscriptionOptions};
use kestrel_topic::TopicFilter;

use crate::auth::Principal;
use crate::types::{ClientId, Delivery, Inflight, Message};

/// Seconds since 1970 by the wall clock (0 if the clock is before that).
#[must_use]
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One subscription of a stored session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionRecord {
    /// The filter (`$share/...` included).
    pub filter: TopicFilter,
    /// Max QoS, No Local, Retain As Published, Retain Handling.
    pub options: SubscriptionOptions,
    /// Subscription Identifier of the SUBSCRIBE, if any.
    pub identifier: Option<u32>,
}

/// A delayed Will waiting for its time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WillRecord {
    /// What will be published.
    pub message: Message,
    /// When, as unix seconds.
    pub due_at_unix: u64,
}

/// Everything stored about one persistent session (Session Expiry > 0).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSnapshot {
    /// Who created it (ADR-039).
    pub owner: Principal,
    /// Granted Session Expiry Interval, seconds.
    pub expiry_secs: u32,
    /// When it ends, unix seconds, if no client is connected right now;
    /// `None` while a client is connected (the end then counts from the
    /// moment this was saved).
    pub expires_at_unix: Option<u64>,
    /// Its subscriptions.
    pub subscriptions: Vec<SubscriptionRecord>,
    /// Outbound QoS 1/2 handshakes saved at its last disconnect.
    pub outbound: Vec<Inflight>,
    /// Inbound QoS 2 packet ids awaiting PUBREL.
    pub inbound_awaiting_pubrel: Vec<PacketId>,
    /// QoS 1/2 deliveries waiting for the client, oldest first.
    pub queue: Vec<Delivery>,
    /// A delayed Will, if one is pending.
    pub will: Option<WillRecord>,
}

/// One change to the file.
#[derive(Debug)]
pub enum Change {
    /// Store (or replace) the retained message of its topic.
    PutRetained(Arc<Message>),
    /// Remove the retained message of this topic.
    DeleteRetained(String),
    /// Store (or replace) a session.
    PutSession(ClientId, Box<SessionSnapshot>),
    /// Remove a session.
    DeleteSession(ClientId),
}

/// What one flush writes, in one transaction.
#[derive(Debug)]
pub struct Batch {
    /// The changes since the last flush (each topic / client at most once).
    pub changes: Vec<Change>,
    /// The wall clock when the batch was made (stored as "saved at": the
    /// reference for the downtime after a restart).
    pub saved_at_unix: u64,
}

/// Where the router sends batches.
pub trait PersistSink: Send {
    /// Can a batch be taken right now? `false` while the previous one is
    /// still being written: the router then keeps collecting changes (they
    /// merge in its dirty set, so memory stays bounded) and asks again at
    /// the next flush tick.
    fn ready(&self) -> bool;
    /// Hands a batch over without waiting for the disk.
    fn submit(&mut self, batch: Batch);
    /// The last batch, at shutdown: returns when it is written.
    fn finish(&mut self, batch: Batch);
}

/// What the router needs from a running persistence layer. Built by
/// `kestrel-broker`, consumed by the router.
#[derive(Debug)]
pub struct Persistence {
    /// What was found in the file at startup.
    pub restored: Restored,
    /// The writer.
    pub sink: Box<dyn PersistSink>,
    /// Counters shared with the writer thread.
    pub stats: Arc<PersistStats>,
    /// How often changes are flushed (zero = after every command).
    pub flush_interval: Duration,
}

impl core::fmt::Debug for dyn PersistSink {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("PersistSink")
    }
}

/// A cheap-to-clone box around [`Persistence`], so `BrokerConfig` can stay
/// `Clone`: whoever starts the router takes it out (once).
#[derive(Clone, Default, Debug)]
pub struct PersistenceSlot(Arc<Mutex<Option<Persistence>>>);

impl PersistenceSlot {
    /// A slot holding `persistence`.
    #[must_use]
    pub fn new(persistence: Persistence) -> Self {
        Self(Arc::new(Mutex::new(Some(persistence))))
    }

    /// Takes it out; `None` the second time (or if the lock is poisoned).
    #[must_use]
    pub fn take(&self) -> Option<Persistence> {
        self.0.lock().ok()?.take()
    }
}

/// A session found in the file, with the downtime already applied.
#[derive(Debug)]
pub struct RestoredSession {
    /// Its client id.
    pub client_id: ClientId,
    /// When this record was written (to keep the newest if there is no room).
    pub saved_at_unix: u64,
    /// The stored data (its `expires_at_unix` is ignored here).
    pub snapshot: SessionSnapshot,
    /// Seconds the session still lives, counted from now.
    pub remaining_secs: u64,
    /// The pending Will, if any, and the seconds until it is due (0 = now).
    pub will: Option<(Message, u64)>,
}

/// What was in the file at startup: the unexpired part, newest first.
#[derive(Debug, Default)]
pub struct Restored {
    /// Retained messages (expiry already shortened by the downtime).
    pub retained: Vec<Message>,
    /// Persistent sessions.
    pub sessions: Vec<RestoredSession>,
    /// Every topic that has a record in the file, expired ones included
    /// (the router deletes the ones it did not restore).
    pub file_topics: Vec<String>,
    /// Every client id that has a record in the file.
    pub file_sessions: Vec<ClientId>,
}

/// Counters of the persistence layer, written by the writer thread and the
/// router, read for `$SYS`, `stats` and Prometheus.
#[derive(Debug, Default)]
pub struct PersistStats {
    enabled: AtomicBool,
    errors: AtomicU64,
    dropped: AtomicU64,
    bytes: AtomicU64,
    /// Unix seconds since which some change is not in the file yet; 0 = the
    /// file is up to date.
    unflushed_since: AtomicU64,
}

impl PersistStats {
    /// Counters for a running persistence layer.
    #[must_use]
    pub fn new() -> Self {
        let stats = Self::default();
        stats.enabled.store(true, Ordering::Relaxed);
        stats
    }

    /// Persistence is on and working (`false` after it gave up, or when off).
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Turns it off (after a startup failure that left the broker in memory).
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    /// Failed writes (and unreadable records at startup).
    #[must_use]
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Counts one error.
    pub fn count_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Changes not stored: over `max_bytes`, or dropped at startup because
    /// they did not fit the memory budgets.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Counts `n` dropped changes.
    pub fn count_dropped(&self, n: u64) {
        self.dropped.fetch_add(n, Ordering::Relaxed);
    }

    /// Size of the file, bytes.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Records the file size.
    pub fn set_bytes(&self, bytes: u64) {
        self.bytes.store(bytes, Ordering::Relaxed);
    }

    /// The router saw a change that is not in the file yet.
    pub fn mark_unflushed(&self) {
        // Keeps the oldest time if one is already set.
        let _ = self.unflushed_since.compare_exchange(
            0,
            unix_now(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// A batch made at `batch_unix` is safely written: changes up to then
    /// are in the file.
    pub fn flushed(&self, batch_unix: u64) {
        let since = self.unflushed_since.load(Ordering::Relaxed);
        if since <= batch_unix {
            self.unflushed_since.store(0, Ordering::Relaxed);
        }
    }

    /// How long the oldest change has waited to reach the file, seconds;
    /// 0 when the file is up to date (or persistence is off). Staying above
    /// the flush interval means writes are failing or stuck.
    #[must_use]
    pub fn last_flush_age_seconds(&self) -> u64 {
        match self.unflushed_since.load(Ordering::Relaxed) {
            0 => 0,
            since => unix_now().saturating_sub(since),
        }
    }
}
