//! Retained messages, sessions and pending Wills on disk, with redb
//! (ADR-084, ADR-086). Only built with the `persistence` feature.
//!
//! ```text
//!   startup:  open file ─► check format ─► read all records ─► apply the
//!             downtime ─► Restored (to the router, before any listener)
//!   running:  router ── Batch ──► writer thread ── one redb transaction ──► file
//!   shutdown: router ── final Batch ──► writer thread writes, fsyncs, exits
//! ```
//!
//! **The file** (`kestrel.redb`, mode 0600) has three tables:
//!
//! | table      | key          | value                                   |
//! |------------|--------------|-----------------------------------------|
//! | `meta`     | `format`     | format version (refuse a newer one)     |
//! |            | `saved_at`   | wall clock of the newest batch, unix s  |
//! | `retained` | topic        | postcard-encoded record                 |
//! | `sessions` | client id    | postcard-encoded record                 |
//!
//! postcard is not self-describing: **any change to a record struct below
//! needs a new `FORMAT` number** (and a reader for the old one, or a clear
//! refusal).
//!
//! **Time.** Everything stored is wall-clock (unix seconds), because the
//! router's `Instant`s die with the process. At startup the downtime is
//! `now - saved_at`; if the clock is *earlier* than `saved_at` (a gateway
//! without a battery clock booting in 1970) the downtime is taken as zero,
//! so a wrong clock never expires everything.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use kestrel_codec::{PacketId, QoS, RetainHandling, SubscriptionOptions};
use kestrel_core::persist::{
    Batch, Change, PersistSink, PersistStats, Persistence, Restored, RestoredSession,
    SessionSnapshot, SubscriptionRecord, unix_now,
};
use kestrel_core::{
    AuthMethod, ClientId, Delivery, Inflight, InflightStage, Message, MessageProperties, Principal,
};
use kestrel_topic::{TopicFilter, TopicName};
use redb::{Database, Durability, ReadableDatabase, ReadableTable, StorageError, TableDefinition};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tracing::{error, info, warn};

/// The record format this build writes and reads.
const FORMAT: u64 = 1;

/// redb's own page cache. Its default is 1 GiB; on a 256 MB gateway that is
/// a leak waiting to happen. Counted in the startup memory summary.
pub const CACHE_BYTES: usize = 4 * 1024 * 1024;

/// With `sync = "never"`, redb keeps commits in memory until one is
/// durable: force one at least this often, so memory stays bounded.
const NEVER_SYNC_MAX_AGE: Duration = Duration::from_secs(60);

/// How long a graceful shutdown waits for the last write.
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);

const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const RETAINED: TableDefinition<&str, &[u8]> = TableDefinition::new("retained");
const SESSIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("sessions");

/// How hard a commit pushes the data to the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// One durable commit per flush interval (the default).
    Interval,
    /// One durable commit per change (the router flushes after every
    /// command): safest, most wear.
    EveryWrite,
    /// Commits are not forced to disk (a durable one at least once a
    /// minute, and at shutdown): fastest, least wear.
    Never,
}

/// What to do with a file that cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCorrupt {
    /// Rename it to `kestrel.redb.corrupt-<unix time>` and start empty.
    MoveAside,
    /// Refuse to start.
    Fail,
}

/// Settings of the store (`[persistence]` in the config file).
#[derive(Debug, Clone)]
pub struct StoreConfig {
    /// The file.
    pub path: PathBuf,
    /// Commit durability.
    pub sync: SyncMode,
    /// How often changes are written (ignored for `every-write`).
    pub flush_interval: Duration,
    /// The file stops taking new changes when it is this big.
    pub max_bytes: u64,
    /// Unreadable file: move aside or fail.
    pub on_corrupt: OnCorrupt,
}

/// Why [`open`] refused to go on. A disk that merely can't be used is *not*
/// an error: the broker then runs from memory (logged, counted).
#[derive(Debug)]
pub enum OpenError {
    /// The file was written by a newer Kestrel.
    Newer {
        /// Its format.
        found: u64,
        /// What this build reads.
        supported: u64,
    },
    /// Another process has the file open (a second broker on the same
    /// state directory).
    Locked,
    /// Unreadable, and `on_corrupt = "fail"`.
    Corrupt(String),
    /// Anything else that makes starting unsafe.
    Other(String),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Newer { found, supported } => write!(
                f,
                "the persistence file has format {found}, but this Kestrel reads up to format \
                 {supported}: it was written by a newer version; run that version, or move the \
                 file away to start empty"
            ),
            Self::Locked => f.write_str(
                "the persistence file is in use by another process (is a second broker running \
                 with the same state_dir?)",
            ),
            Self::Corrupt(why) => write!(
                f,
                "the persistence file cannot be read ({why}) and persistence.on_corrupt = \
                 \"fail\""
            ),
            Self::Other(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for OpenError {}

// ---------------------------------------------------------------------------
// Records (the file format)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct MessageRec {
    topic: String,
    payload: Vec<u8>,
    qos: u8,
    retain: bool,
    payload_format_utf8: Option<bool>,
    /// Absolute end of the Message Expiry Interval, unix seconds.
    expires_at_unix: Option<u64>,
    content_type: Option<String>,
    response_topic: Option<String>,
    correlation_data: Option<Vec<u8>>,
    user_properties: Vec<(String, String)>,
    origin: Option<String>,
}

impl MessageRec {
    /// `None` = the message has expired already (not worth storing).
    fn from_message(m: &Message, now_unix: u64) -> Option<Self> {
        let expires_at_unix = match m.properties.message_expiry_interval {
            None => None,
            Some(secs) => {
                let deadline = m.published_at + Duration::from_secs(u64::from(secs));
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                let left = deadline.saturating_duration_since(now).as_secs().max(1);
                Some(now_unix.saturating_add(left))
            }
        };
        let p = &m.properties;
        Some(Self {
            topic: m.topic.as_str().to_owned(),
            payload: m.payload.to_vec(),
            qos: m.qos as u8,
            retain: m.retain,
            payload_format_utf8: p.payload_format_utf8,
            expires_at_unix,
            content_type: p.content_type.clone(),
            response_topic: p.response_topic.as_ref().map(|t| t.as_str().to_owned()),
            correlation_data: p.correlation_data.as_ref().map(|d| d.to_vec()),
            user_properties: p.user_properties.clone(),
            origin: m.origin.as_ref().map(ToString::to_string),
        })
    }

    /// `None` = expired by `now_unix`, or not a valid message.
    fn into_message(self, now_unix: u64) -> Option<Message> {
        let message_expiry_interval = match self.expires_at_unix {
            None => None,
            Some(at) => {
                let left = at.saturating_sub(now_unix);
                if left == 0 {
                    return None;
                }
                Some(u32::try_from(left).unwrap_or(u32::MAX))
            }
        };
        Some(Message {
            topic: TopicName::parse(&self.topic).ok()?,
            payload: self.payload.into(),
            qos: QoS::try_from(self.qos).ok()?,
            retain: self.retain,
            properties: MessageProperties {
                payload_format_utf8: self.payload_format_utf8,
                message_expiry_interval,
                content_type: self.content_type,
                response_topic: self
                    .response_topic
                    .map(|t| TopicName::parse(&t))
                    .transpose()
                    .ok()?,
                correlation_data: self.correlation_data.map(Into::into),
                user_properties: self.user_properties,
            },
            origin: self.origin.map(Into::into),
            // Counts from the restart now; the interval above is what is left.
            published_at: Instant::now(),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct RetainedRec {
    saved_at: u64,
    message: MessageRec,
}

#[derive(Serialize, Deserialize)]
struct DeliveryRec {
    message: MessageRec,
    qos: u8,
    retain: bool,
    subscription_identifiers: Vec<u32>,
}

impl DeliveryRec {
    fn from_delivery(d: &Delivery, now_unix: u64) -> Option<Self> {
        Some(Self {
            message: MessageRec::from_message(&d.message, now_unix)?,
            qos: d.qos as u8,
            retain: d.retain,
            subscription_identifiers: d.subscription_identifiers.clone(),
        })
    }

    fn into_delivery(self, now_unix: u64) -> Option<Delivery> {
        Some(Delivery {
            message: Arc::new(self.message.into_message(now_unix)?),
            qos: QoS::try_from(self.qos).ok()?,
            retain: self.retain,
            subscription_identifiers: self.subscription_identifiers,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[allow(
    clippy::enum_variant_names,
    reason = "the names mirror InflightStage, which the router already uses"
)]
enum StageRec {
    AwaitPubAck(DeliveryRec),
    AwaitPubRec(DeliveryRec),
    AwaitPubComp,
}

#[derive(Serialize, Deserialize)]
struct InflightRec {
    packet_id: u16,
    stage: StageRec,
}

#[derive(Serialize, Deserialize)]
struct SubRec {
    filter: String,
    max_qos: u8,
    no_local: bool,
    retain_as_published: bool,
    retain_handling: u8,
    identifier: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct OwnerRec {
    username: Option<String>,
    /// 0 anonymous, 1 password, 2 certificate.
    method: u8,
    client_id: String,
}

#[derive(Serialize, Deserialize)]
struct SessionRec {
    saved_at: u64,
    owner: OwnerRec,
    expiry_secs: u32,
    expires_at_unix: Option<u64>,
    subscriptions: Vec<SubRec>,
    outbound: Vec<InflightRec>,
    inbound_awaiting_pubrel: Vec<u16>,
    queue: Vec<DeliveryRec>,
    /// The pending Will and when it is due, unix seconds.
    will: Option<(MessageRec, u64)>,
}

fn method_byte(method: AuthMethod) -> u8 {
    match method {
        AuthMethod::Anonymous => 0,
        AuthMethod::Password => 1,
        AuthMethod::Certificate => 2,
    }
}

fn byte_method(byte: u8) -> Option<AuthMethod> {
    match byte {
        0 => Some(AuthMethod::Anonymous),
        1 => Some(AuthMethod::Password),
        2 => Some(AuthMethod::Certificate),
        _ => None,
    }
}

impl SessionRec {
    fn from_snapshot(s: &SessionSnapshot, saved_at: u64) -> Self {
        let delivery = |d: &Delivery| DeliveryRec::from_delivery(d, saved_at);
        Self {
            saved_at,
            owner: OwnerRec {
                username: s.owner.username.as_ref().map(ToString::to_string),
                method: method_byte(s.owner.method),
                client_id: s.owner.client_id.to_string(),
            },
            expiry_secs: s.expiry_secs,
            expires_at_unix: s.expires_at_unix,
            subscriptions: s
                .subscriptions
                .iter()
                .map(|r| SubRec {
                    filter: r.filter.as_str().to_owned(),
                    max_qos: r.options.max_qos as u8,
                    no_local: r.options.no_local,
                    retain_as_published: r.options.retain_as_published,
                    retain_handling: r.options.retain_handling as u8,
                    identifier: r.identifier,
                })
                .collect(),
            // An expired message is dropped; its packet id goes with it.
            outbound: s
                .outbound
                .iter()
                .filter_map(|i| {
                    let stage = match &i.stage {
                        InflightStage::AwaitPubAck(d) => StageRec::AwaitPubAck(delivery(d)?),
                        InflightStage::AwaitPubRec(d) => StageRec::AwaitPubRec(delivery(d)?),
                        InflightStage::AwaitPubComp => StageRec::AwaitPubComp,
                    };
                    Some(InflightRec {
                        packet_id: i.packet_id.get(),
                        stage,
                    })
                })
                .collect(),
            inbound_awaiting_pubrel: s.inbound_awaiting_pubrel.iter().map(|p| p.get()).collect(),
            queue: s.queue.iter().filter_map(delivery).collect(),
            will: s.will.as_ref().and_then(|w| {
                Some((
                    MessageRec::from_message(&w.message, saved_at)?,
                    w.due_at_unix,
                ))
            }),
        }
    }

    /// `None` = unreadable, or the session is over. `now` is the effective
    /// time (never before `saved_at`).
    fn into_restored(self, client_id: &str, now: u64) -> Option<RestoredSession> {
        let owner = Principal {
            username: self.owner.username.map(Into::into),
            method: byte_method(self.owner.method)?,
            client_id: self.owner.client_id.into(),
        };
        // Offline when saved: its own deadline. Online when saved: it
        // started counting at the save.
        let ends_at = self
            .expires_at_unix
            .unwrap_or_else(|| self.saved_at.saturating_add(u64::from(self.expiry_secs)));
        let remaining_secs = ends_at.saturating_sub(now);
        let subscriptions = self
            .subscriptions
            .into_iter()
            .filter_map(|r| {
                Some(SubscriptionRecord {
                    filter: TopicFilter::parse(&r.filter).ok()?,
                    options: SubscriptionOptions {
                        max_qos: QoS::try_from(r.max_qos).ok()?,
                        no_local: r.no_local,
                        retain_as_published: r.retain_as_published,
                        retain_handling: RetainHandling::try_from(r.retain_handling).ok()?,
                    },
                    identifier: r.identifier,
                })
            })
            .collect();
        let outbound = self
            .outbound
            .into_iter()
            .filter_map(|i| {
                let stage = match i.stage {
                    StageRec::AwaitPubAck(d) => InflightStage::AwaitPubAck(d.into_delivery(now)?),
                    StageRec::AwaitPubRec(d) => InflightStage::AwaitPubRec(d.into_delivery(now)?),
                    StageRec::AwaitPubComp => InflightStage::AwaitPubComp,
                };
                Some(Inflight {
                    packet_id: PacketId::new(i.packet_id)?,
                    stage,
                })
            })
            .collect();
        let will = self.will.and_then(|(message, due_at)| {
            Some((message.into_message(now)?, due_at.saturating_sub(now)))
        });
        let snapshot = SessionSnapshot {
            owner,
            expiry_secs: self.expiry_secs,
            expires_at_unix: None,
            subscriptions,
            outbound,
            inbound_awaiting_pubrel: self
                .inbound_awaiting_pubrel
                .into_iter()
                .filter_map(PacketId::new)
                .collect(),
            queue: self
                .queue
                .into_iter()
                .filter_map(|d| d.into_delivery(now))
                .collect(),
            will: None,
        };
        Some(RestoredSession {
            client_id: ClientId::from(client_id),
            saved_at_unix: self.saved_at,
            snapshot,
            remaining_secs,
            will,
        })
    }
}

fn encode<T: Serialize>(value: &T) -> Option<Vec<u8>> {
    postcard::to_stdvec(value).ok()
}

// ---------------------------------------------------------------------------
// Opening and loading
// ---------------------------------------------------------------------------

/// Opens (or creates) the file, reads everything in it and starts the
/// writer thread.
///
/// * `Ok(Some(_))`: persistence works; give it to the router.
/// * `Ok(None)`: the disk can't be used (logged as an ERROR, counted by
///   nobody yet: there is no router): the broker runs from memory.
/// * `Err(_)`: do not start (newer format, file in use, or `on_corrupt =
///   "fail"`).
///
/// `keep_owner` says whether a stored session's owner may still exist: a
/// user deleted from the password file while the broker was down loses their
/// sessions (ADR-083).
pub fn open(
    config: &StoreConfig,
    keep_owner: &dyn Fn(&Principal) -> bool,
) -> Result<Option<Persistence>, OpenError> {
    let Some(mut db) = open_database(config)? else {
        return Ok(None);
    };
    check_format(&db)?;
    let stats = Arc::new(PersistStats::new());
    let (restored, live_bytes) = load(&db, keep_owner, &stats);
    compact_if_wasteful(&mut db, &config.path, live_bytes);
    stats.set_bytes(file_len(&config.path));

    let (tx, rx) = mpsc::sync_channel(1);
    let busy = Arc::new(AtomicBool::new(false));
    let writer = Writer {
        db,
        config: config.clone(),
        stats: Arc::clone(&stats),
        pending: HashMap::new(),
        failing: false,
        unsynced: false,
        last_durable: std::time::Instant::now(),
    };
    let thread_busy = Arc::clone(&busy);
    let join = thread::Builder::new()
        .name("kestrel-persist".into())
        .spawn(move || writer.run(&rx, &thread_busy))
        .map_err(|e| OpenError::Other(format!("could not start the persistence thread: {e}")))?;
    let flush_interval = match config.sync {
        SyncMode::EveryWrite => Duration::ZERO,
        SyncMode::Interval | SyncMode::Never => config.flush_interval,
    };
    Ok(Some(Persistence {
        restored,
        sink: Box::new(ThreadSink {
            tx: Some(tx),
            busy,
            join: Some(join),
            stats: Arc::clone(&stats),
        }),
        stats,
        flush_interval,
    }))
}

/// Opens the redb file, creating it (mode 0600) if needed. Handles a
/// corrupt file by `config.on_corrupt`.
fn open_database(config: &StoreConfig) -> Result<Option<Database>, OpenError> {
    if let Some(dir) = config.path.parent()
        && !dir.as_os_str().is_empty()
        && let Err(err) = create_private_dir(dir)
    {
        error!(%err, dir = %dir.display(), "persistence: cannot create the directory; running without persistence");
        return Ok(None);
    }
    for attempt in 0..2 {
        if let Err(err) = prepare_file(&config.path) {
            error!(%err, path = %config.path.display(), "persistence: cannot create the file; running without persistence");
            return Ok(None);
        }
        let opened = redb::Builder::new()
            .set_cache_size(CACHE_BYTES)
            // Reads the whole file once: a damaged page is found now, with
            // an error, instead of as a panic later (a panic aborts us).
            .set_check_integrity_on_open(true)
            .create(&config.path);
        match opened {
            Ok(db) => return Ok(Some(db)),
            Err(redb::DatabaseError::DatabaseAlreadyOpen) => return Err(OpenError::Locked),
            // A file shorter than redb's header is "unexpected end of file":
            // damaged, not a disk problem.
            Err(redb::DatabaseError::Storage(StorageError::Io(err)))
                if !matches!(
                    err.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                ) =>
            {
                error!(%err, path = %config.path.display(), "persistence: cannot use the file; running without persistence");
                return Ok(None);
            }
            Err(err) => {
                // Not a redb file, a damaged one, or too old: unreadable.
                if config.on_corrupt == OnCorrupt::Fail {
                    return Err(OpenError::Corrupt(err.to_string()));
                }
                if attempt == 1 {
                    return Err(OpenError::Other(format!(
                        "the persistence file cannot be opened even after moving the old one aside: {err}"
                    )));
                }
                let aside = move_aside(&config.path).map_err(|e| {
                    OpenError::Other(format!(
                        "the persistence file is unreadable ({err}) and could not be moved aside: {e}"
                    ))
                })?;
                error!(
                    %err,
                    moved_to = %aside.display(),
                    "persistence: the file could not be read; moved aside, starting empty"
                );
            }
        }
    }
    Ok(None)
}

fn move_aside(path: &Path) -> io::Result<PathBuf> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".corrupt-{}", unix_now()));
    let aside = PathBuf::from(name);
    fs::rename(path, &aside)?;
    Ok(aside)
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    // Only the directories that don't exist yet get 0700; an existing one
    // (the state directory made earlier) is left alone.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// Makes sure the file exists with mode 0600 before redb opens it (redb
/// would create it with the process umask). An empty file is a valid start
/// for redb.
#[cfg(unix)]
fn prepare_file(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    // An existing file keeps its old mode with `.mode()`: tighten it.
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn prepare_file(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map(|_| ())
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}

/// Reads the format version (writing it into a new file) and refuses a
/// newer one.
fn check_format(db: &Database) -> Result<(), OpenError> {
    let other =
        |what: &str, e: &dyn fmt::Display| OpenError::Other(format!("persistence: {what}: {e}"));
    let txn = db.begin_write().map_err(|e| other("begin", &e))?;
    {
        let mut meta = txn.open_table(META).map_err(|e| other("open table", &e))?;
        // Creates both data tables on a new file.
        txn.open_table(RETAINED)
            .map_err(|e| other("open table", &e))?;
        txn.open_table(SESSIONS)
            .map_err(|e| other("open table", &e))?;
        let found = meta
            .get("format")
            .map_err(|e| other("read", &e))?
            .map(|v| v.value());
        match found {
            Some(found) if found > FORMAT => {
                return Err(OpenError::Newer {
                    found,
                    supported: FORMAT,
                });
            }
            Some(_) => {}
            None => {
                meta.insert("format", FORMAT)
                    .map_err(|e| other("write", &e))?;
            }
        }
    }
    txn.commit().map_err(|e| other("commit", &e))
}

/// Reads every record. Returns what to restore and the bytes of live data
/// (to decide on compaction). Bad records are skipped, logged and counted.
fn load(
    db: &Database,
    keep_owner: &dyn Fn(&Principal) -> bool,
    stats: &PersistStats,
) -> (Restored, u64) {
    let mut restored = Restored::default();
    let mut live = 0u64;
    let Ok(txn) = db.begin_read() else {
        stats.count_error();
        error!("persistence: cannot read the file; starting empty");
        return (restored, 0);
    };
    let last_saved = txn
        .open_table(META)
        .ok()
        .and_then(|t| t.get("saved_at").ok().flatten().map(|v| v.value()))
        .unwrap_or(0);
    let wall = unix_now();
    if wall < last_saved {
        warn!(
            clock = wall,
            saved_at = last_saved,
            "persistence: the system clock is earlier than the time the data was saved (a \
             gateway without a battery clock?); treating the downtime as zero, nothing expires \
             because of it"
        );
    }
    // Never earlier than the last save: the downtime is zero, not negative.
    let now = wall.max(last_saved);

    let mut unreadable = 0u64;
    let mut removed_owners = 0u64;
    let mut retained: Vec<(u64, Message)> = Vec::new();
    if let Ok(table) = txn.open_table(RETAINED)
        && let Ok(rows) = table.iter()
    {
        for row in rows.flatten() {
            let (topic, value) = (row.0.value().to_owned(), row.1.value());
            live = live.saturating_add(value.len() as u64);
            restored.file_topics.push(topic);
            match postcard::from_bytes::<RetainedRec>(value) {
                Ok(rec) => {
                    if let Some(message) = rec.message.into_message(now) {
                        retained.push((rec.saved_at, message));
                    }
                }
                Err(_) => unreadable += 1,
            }
        }
    }
    let mut sessions: Vec<RestoredSession> = Vec::new();
    if let Ok(table) = txn.open_table(SESSIONS)
        && let Ok(rows) = table.iter()
    {
        for row in rows.flatten() {
            let (id, value) = (row.0.value().to_owned(), row.1.value());
            live = live.saturating_add(value.len() as u64);
            restored.file_sessions.push(ClientId::from(id.as_str()));
            match postcard::from_bytes::<SessionRec>(value) {
                Ok(rec) => {
                    if let Some(session) = rec.into_restored(&id, now) {
                        if session.remaining_secs == 0 {
                            // Ended while the broker was down: not restored,
                            // and not "dropped" either (the router deletes
                            // the record).
                        } else if keep_owner(&session.snapshot.owner) {
                            sessions.push(session);
                        } else {
                            removed_owners += 1;
                        }
                    } else {
                        unreadable += 1;
                    }
                }
                Err(_) => unreadable += 1,
            }
        }
    }
    // Newest first: if the budgets are smaller than before, the oldest go.
    retained.sort_by_key(|(saved, _)| std::cmp::Reverse(*saved));
    sessions.sort_by_key(|s| std::cmp::Reverse(s.saved_at_unix));
    restored.retained = retained.into_iter().map(|(_, m)| m).collect();
    restored.sessions = sessions;
    if unreadable > 0 {
        for _ in 0..unreadable {
            stats.count_error();
        }
        error!(
            unreadable,
            "persistence: skipped records that could not be decoded"
        );
    }
    if removed_owners > 0 {
        info!(
            removed_owners,
            "persistence: removed sessions whose user no longer exists"
        );
    }
    (restored, live)
}

/// Compacts when the file is much bigger than the data in it (redb keeps
/// freed pages). Simple rule: at least 4 MiB of waste, and more waste than
/// data.
fn compact_if_wasteful(db: &mut Database, path: &Path, live_bytes: u64) {
    let len = file_len(path);
    let waste = len.saturating_sub(live_bytes);
    if waste < 4 * 1024 * 1024 || waste < live_bytes {
        return;
    }
    match db.compact(redb::CompactionMode::Balanced) {
        Ok(_) => info!(
            before = len,
            after = file_len(path),
            "persistence: compacted the file"
        ),
        Err(err) => warn!(%err, "persistence: compaction failed (the file stays as it is)"),
    }
}

// ---------------------------------------------------------------------------
// The writer thread
// ---------------------------------------------------------------------------

enum Msg {
    Batch(Batch),
    /// The last batch; answers when it is durably written.
    Finish(Batch, mpsc::Sender<()>),
}

/// What the router sees: a sink that hands batches to the thread.
#[derive(Debug)]
struct ThreadSink {
    tx: Option<SyncSender<Msg>>,
    /// True from `submit` until the thread has written the batch.
    busy: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    stats: Arc<PersistStats>,
}

impl PersistSink for ThreadSink {
    fn ready(&self) -> bool {
        self.tx.is_some() && !self.busy.load(Ordering::Acquire)
    }

    fn submit(&mut self, batch: Batch) {
        let Some(tx) = &self.tx else { return };
        self.busy.store(true, Ordering::Release);
        // Never blocks: the channel has room for one and `ready()` said
        // nothing is being written. If it fails anyway, count it.
        if tx.try_send(Msg::Batch(batch)).is_err() {
            self.busy.store(false, Ordering::Release);
            self.stats.count_error();
        }
    }

    fn finish(&mut self, batch: Batch) {
        let Some(tx) = self.tx.take() else { return };
        let (done_tx, done_rx) = mpsc::channel();
        if tx.send(Msg::Finish(batch, done_tx)).is_err() {
            return; // the thread is gone
        }
        if done_rx.recv_timeout(FINISH_TIMEOUT).is_err() {
            error!(
                "persistence: the final write did not finish in time; some recent changes may be lost"
            );
            return;
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// One thing to do to the file.
enum Op {
    Put(Vec<u8>),
    Delete,
}

#[derive(Hash, PartialEq, Eq)]
enum Key {
    Retained(String),
    Session(String),
}

struct Writer {
    db: Database,
    config: StoreConfig,
    stats: Arc<PersistStats>,
    /// Changes not yet committed (a failed write keeps them for the next
    /// try; a newer change to the same key replaces the older one).
    pending: HashMap<Key, Op>,
    /// The last write failed (so the ERROR is logged once, not per flush).
    failing: bool,
    /// Non-durable commits exist (`sync = "never"`).
    unsynced: bool,
    last_durable: std::time::Instant,
}

impl Writer {
    fn run(mut self, rx: &Receiver<Msg>, busy: &AtomicBool) {
        loop {
            match rx.recv() {
                Ok(Msg::Batch(batch)) => {
                    self.apply(batch, false);
                    busy.store(false, Ordering::Release);
                }
                Ok(Msg::Finish(batch, done)) => {
                    self.apply(batch, true);
                    busy.store(false, Ordering::Release);
                    let _ = done.send(());
                    return;
                }
                Err(_) => {
                    // The router went away without a final batch.
                    self.apply(
                        Batch {
                            changes: Vec::new(),
                            saved_at_unix: unix_now(),
                        },
                        true,
                    );
                    return;
                }
            }
        }
    }

    /// Merges `batch` into `pending` and tries to commit it all.
    fn apply(&mut self, batch: Batch, last: bool) {
        let over_cap = file_len(&self.config.path) >= self.config.max_bytes;
        let mut dropped = 0u64;
        for change in batch.changes {
            let (key, op) = match change {
                Change::PutRetained(message) => {
                    let Some(rec) = MessageRec::from_message(&message, batch.saved_at_unix) else {
                        // Expired already: the stored one must go too.
                        self.pending
                            .insert(Key::Retained(message.topic.as_str().to_owned()), Op::Delete);
                        continue;
                    };
                    let topic = rec.topic.clone();
                    let bytes = encode(&RetainedRec {
                        saved_at: batch.saved_at_unix,
                        message: rec,
                    });
                    (Key::Retained(topic), bytes.map(Op::Put))
                }
                Change::DeleteRetained(topic) => (Key::Retained(topic), Some(Op::Delete)),
                Change::PutSession(id, snapshot) => {
                    let rec = SessionRec::from_snapshot(&snapshot, batch.saved_at_unix);
                    (Key::Session(id.to_string()), encode(&rec).map(Op::Put))
                }
                Change::DeleteSession(id) => (Key::Session(id.to_string()), Some(Op::Delete)),
            };
            match op {
                // `max_bytes` (ADR-084): over it, new data is not stored;
                // deletions still go through (they make room).
                Some(Op::Put(_)) if over_cap => dropped += 1,
                Some(op) => {
                    self.pending.insert(key, op);
                }
                None => self.stats.count_error(),
            }
        }
        if dropped > 0 {
            self.stats.count_dropped(dropped);
            warn!(
                dropped,
                max_bytes = self.config.max_bytes,
                "persistence: the file reached persistence.max_bytes; new changes are not stored"
            );
        }
        if self.pending.is_empty() && !(last && self.unsynced) {
            self.stats.flushed(batch.saved_at_unix);
            return;
        }
        let durable = last
            || match self.config.sync {
                SyncMode::Interval | SyncMode::EveryWrite => true,
                SyncMode::Never => self.last_durable.elapsed() >= NEVER_SYNC_MAX_AGE,
            };
        match self.commit(batch.saved_at_unix, durable) {
            Ok(()) => {
                if self.failing {
                    self.failing = false;
                    info!("persistence: writing works again");
                }
                self.pending.clear();
                if durable {
                    self.unsynced = false;
                    self.last_durable = std::time::Instant::now();
                } else {
                    self.unsynced = true;
                }
                self.stats.flushed(batch.saved_at_unix);
                self.stats.set_bytes(file_len(&self.config.path));
            }
            Err(err) => {
                self.stats.count_error();
                if !self.failing {
                    self.failing = true;
                    error!(
                        %err,
                        "persistence: writing to disk failed; the broker keeps serving from \
                         memory and tries again at the next flush"
                    );
                }
            }
        }
    }

    /// One transaction for everything in `pending`.
    fn commit(&self, saved_at: u64, durable: bool) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = self.db.begin_write()?;
        txn.set_durability(if durable {
            Durability::Immediate
        } else {
            Durability::None
        })?;
        {
            let mut retained = txn.open_table(RETAINED)?;
            let mut sessions = txn.open_table(SESSIONS)?;
            let mut meta = txn.open_table(META)?;
            for (key, op) in &self.pending {
                match (key, op) {
                    (Key::Retained(topic), Op::Put(bytes)) => {
                        retained.insert(topic.as_str(), bytes.as_slice())?;
                    }
                    (Key::Retained(topic), Op::Delete) => {
                        retained.remove(topic.as_str())?;
                    }
                    (Key::Session(id), Op::Put(bytes)) => {
                        sessions.insert(id.as_str(), bytes.as_slice())?;
                    }
                    (Key::Session(id), Op::Delete) => {
                        sessions.remove(id.as_str())?;
                    }
                }
            }
            meta.insert("saved_at", saved_at)?;
        }
        txn.commit()?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::assert_is_empty, reason = "test code: readability over style")]
mod tests {
    use super::*;
    use kestrel_core::persist::WillRecord;

    /// A scratch directory that is removed afterwards.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("kestrel-persist-{name}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
        fn file(&self) -> PathBuf {
            self.0.join("kestrel.redb")
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn config(dir: &Scratch) -> StoreConfig {
        StoreConfig {
            path: dir.file(),
            sync: SyncMode::Interval,
            flush_interval: Duration::from_secs(1),
            max_bytes: 64 * 1024 * 1024,
            on_corrupt: OnCorrupt::MoveAside,
        }
    }

    fn message(topic: &str, payload: &str, expiry: Option<u32>) -> Message {
        Message {
            topic: TopicName::parse(topic).unwrap(),
            payload: payload.as_bytes().to_vec().into(),
            qos: QoS::AtLeastOnce,
            retain: true,
            properties: MessageProperties {
                message_expiry_interval: expiry,
                user_properties: vec![("k".into(), "v".into())],
                ..MessageProperties::default()
            },
            origin: Some("pub".into()),
            published_at: Instant::now(),
        }
    }

    fn snapshot(expiry_secs: u32, expires_at_unix: Option<u64>) -> SessionSnapshot {
        let delivery = Delivery {
            message: Arc::new(message("t/q", "queued", None)),
            qos: QoS::AtLeastOnce,
            retain: false,
            subscription_identifiers: vec![7],
        };
        SessionSnapshot {
            owner: Principal {
                username: Some("alice".into()),
                method: AuthMethod::Password,
                client_id: "dev1".into(),
            },
            expiry_secs,
            expires_at_unix,
            subscriptions: vec![SubscriptionRecord {
                filter: TopicFilter::parse("a/+/b").unwrap(),
                options: SubscriptionOptions {
                    max_qos: QoS::ExactlyOnce,
                    no_local: true,
                    retain_as_published: false,
                    retain_handling: RetainHandling::DoNotSend,
                },
                identifier: Some(3),
            }],
            outbound: vec![
                Inflight {
                    packet_id: PacketId::new(5).unwrap(),
                    stage: InflightStage::AwaitPubAck(delivery.clone()),
                },
                Inflight {
                    packet_id: PacketId::new(6).unwrap(),
                    stage: InflightStage::AwaitPubComp,
                },
            ],
            inbound_awaiting_pubrel: vec![PacketId::new(9).unwrap()],
            queue: vec![delivery],
            will: Some(WillRecord {
                message: message("will/t", "bye", None),
                due_at_unix: unix_now() + 30,
            }),
        }
    }

    /// Writes `changes` as if saved at `saved_at`, then closes the store.
    fn write(config: &StoreConfig, saved_at: u64, changes: Vec<Change>) {
        let mut p = open(config, &|_| true).unwrap().unwrap();
        p.sink.finish(Batch {
            changes,
            saved_at_unix: saved_at,
        });
    }

    fn reopen(config: &StoreConfig, keep: &dyn Fn(&Principal) -> bool) -> Restored {
        let mut p = open(config, keep).unwrap().unwrap();
        let restored = std::mem::take(&mut p.restored);
        p.sink.finish(Batch {
            changes: Vec::new(),
            saved_at_unix: unix_now(),
        });
        restored
    }

    #[test]
    fn retained_and_session_round_trip() {
        let dir = Scratch::new("roundtrip");
        let cfg = config(&dir);
        let now = unix_now();
        write(
            &cfg,
            now,
            vec![
                Change::PutRetained(Arc::new(message("r/1", "one", Some(100)))),
                Change::PutSession("dev1".into(), Box::new(snapshot(600, Some(now + 600)))),
            ],
        );
        let restored = reopen(&cfg, &|_| true);
        assert_eq!(restored.retained.len(), 1);
        let m = &restored.retained[0];
        assert_eq!(m.topic.as_str(), "r/1");
        assert_eq!(&m.payload[..], b"one");
        assert_eq!(m.properties.user_properties, vec![("k".into(), "v".into())]);
        let left = m.properties.message_expiry_interval.unwrap();
        assert!((98..=100).contains(&left), "{left}");

        assert_eq!(restored.sessions.len(), 1);
        let s = &restored.sessions[0];
        assert_eq!(&*s.client_id, "dev1");
        assert!((598..=600).contains(&s.remaining_secs));
        let snap = &s.snapshot;
        assert_eq!(snap.owner.username.as_deref(), Some("alice"));
        assert_eq!(snap.subscriptions.len(), 1);
        assert_eq!(snap.subscriptions[0].filter.as_str(), "a/+/b");
        assert!(snap.subscriptions[0].options.no_local);
        assert_eq!(snap.subscriptions[0].identifier, Some(3));
        assert_eq!(snap.outbound.len(), 2);
        assert_eq!(snap.inbound_awaiting_pubrel.len(), 1);
        assert_eq!(snap.queue.len(), 1);
        assert_eq!(&snap.queue[0].message.payload[..], b"queued");
        let (will, due_in) = s.will.as_ref().unwrap();
        assert_eq!(will.topic.as_str(), "will/t");
        assert!(*due_in <= 30);
    }

    #[test]
    fn downtime_expires_sessions_and_messages() {
        let dir = Scratch::new("downtime");
        let cfg = config(&dir);
        let now = unix_now();
        // Saved 1000 s ago: the session ended 400 s ago, the message 900 s ago.
        let saved = now - 1000;
        write(
            &cfg,
            saved,
            vec![
                Change::PutRetained(Arc::new(message("r/old", "x", Some(100)))),
                Change::PutRetained(Arc::new(message("r/fresh", "y", Some(5000)))),
                Change::PutSession("gone".into(), Box::new(snapshot(600, Some(saved + 600)))),
                Change::PutSession("alive".into(), Box::new(snapshot(5000, Some(saved + 5000)))),
            ],
        );
        let restored = reopen(&cfg, &|_| true);
        let topics: Vec<&str> = restored.retained.iter().map(|m| m.topic.as_str()).collect();
        assert_eq!(topics, vec!["r/fresh"]);
        let ids: Vec<&str> = restored.sessions.iter().map(|s| &*s.client_id).collect();
        // `gone` ended while the broker was down. It is still listed as
        // "in the file" so the router deletes the record.
        assert_eq!(ids, vec!["alive"]);
        assert_eq!(restored.file_sessions.len(), 2);
        let alive = &restored.sessions[0];
        assert!(alive.remaining_secs > 3900, "{}", alive.remaining_secs);
        assert!(alive.will.as_ref().is_some_and(|(_, due)| *due <= 30));
    }

    #[test]
    fn a_clock_that_went_backwards_means_no_downtime() {
        let dir = Scratch::new("clock");
        let cfg = config(&dir);
        // Saved "in the future": the clock now is earlier than the file.
        let saved = unix_now() + 10_000;
        write(
            &cfg,
            saved,
            vec![
                Change::PutRetained(Arc::new(message("r/1", "one", Some(100)))),
                Change::PutSession("dev1".into(), Box::new(snapshot(600, Some(saved + 600)))),
            ],
        );
        let restored = reopen(&cfg, &|_| true);
        // Nothing expired although `now < saved_at`.
        assert_eq!(restored.retained.len(), 1);
        assert_eq!(restored.sessions.len(), 1);
        assert!(restored.sessions[0].remaining_secs >= 599);
    }

    #[test]
    fn sessions_of_removed_users_are_not_restored() {
        let dir = Scratch::new("owner");
        let cfg = config(&dir);
        let now = unix_now();
        write(
            &cfg,
            now,
            vec![Change::PutSession(
                "dev1".into(),
                Box::new(snapshot(600, Some(now + 600))),
            )],
        );
        let restored = reopen(&cfg, &|owner| owner.username.as_deref() != Some("alice"));
        assert!(restored.sessions.is_empty());
        // Still in the file's list, so the router deletes the record.
        assert_eq!(restored.file_sessions.len(), 1);
    }

    #[test]
    fn newer_format_is_refused_and_a_garbage_file_is_moved_aside() {
        let dir = Scratch::new("format");
        let cfg = config(&dir);
        write(&cfg, unix_now(), Vec::new());
        // Pretend a newer Kestrel wrote it.
        {
            let db = Database::create(&cfg.path).unwrap();
            let txn = db.begin_write().unwrap();
            txn.open_table(META)
                .unwrap()
                .insert("format", FORMAT + 1)
                .unwrap();
            txn.commit().unwrap();
        }
        let err = open(&cfg, &|_| true).unwrap_err();
        assert!(matches!(err, OpenError::Newer { .. }), "{err}");
        assert!(file_len(&cfg.path) > 0, "the file is left alone");

        // Not a redb file at all.
        fs::write(&cfg.path, b"this is not a database, not even close").unwrap();
        let mut failing = cfg.clone();
        failing.on_corrupt = OnCorrupt::Fail;
        let r = open(&failing, &|_| true);
        assert!(matches!(r, Err(OpenError::Corrupt(_))), "{r:?}");
        let mut p = open(&cfg, &|_| true).unwrap().unwrap();
        assert!(p.restored.sessions.is_empty());
        p.sink.finish(Batch {
            changes: Vec::new(),
            saved_at_unix: unix_now(),
        });
        let aside: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Scratch::new("mode");
        let cfg = config(&dir);
        write(&cfg, unix_now(), Vec::new());
        let mode = fs::metadata(&cfg.path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn max_bytes_stops_new_puts_but_not_deletes() {
        let dir = Scratch::new("cap");
        let mut cfg = config(&dir);
        cfg.max_bytes = 1; // always over
        let now = unix_now();
        let mut p = open(&cfg, &|_| true).unwrap().unwrap();
        p.sink.finish(Batch {
            changes: vec![Change::PutRetained(Arc::new(message("r/1", "one", None)))],
            saved_at_unix: now,
        });
        assert_eq!(p.stats.dropped(), 1);
        cfg.max_bytes = 64 * 1024 * 1024;
        assert!(reopen(&cfg, &|_| true).retained.is_empty());
    }
}
