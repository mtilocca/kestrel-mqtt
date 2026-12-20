//! The admin protocol (`$CONTROL/kestrel/v1/…`) and the broker's statistics
//! (`$SYS/kestrel/…`), as Rust types.
//!
//! **Contract (docs/16-release-0.2.0-plan.md, ADR-071):** shared by both 0.2.0
//! writers. Writer B answers these requests in the broker; Writer A's
//! `kestrel admin` sends them. Change them only by agreement.
//!
//! ```text
//!   admin client                                     broker
//!   SUBSCRIBE $CONTROL/kestrel/v1/reply/<client id>
//!   PUBLISH   $CONTROL/kestrel/v1/clients/list  ──►  1. is this user an admin? (ACL)
//!             Response Topic = the reply topic      2. run the command
//!             Correlation Data = anything      ◄──  PUBLISH to the reply topic,
//!             payload = JSON parameters              same Correlation Data, a `Reply`
//! ```
//!
//! Rules the broker enforces (ADR-071):
//! * `$CONTROL` messages are **never** routed to subscribers, retained or
//!   queued, and their payloads are never logged (they can hold passwords).
//! * Publishing needs the ACL's `write` permission on the command topic (the
//!   built-in `admin` role has it); otherwise PUBACK `0x87`.
//! * The Response Topic must be the requester's own reply topic
//!   ([`reply_topic`]); the answer goes to that connection only.
//! * Every command that changes something is logged (who, what; no secrets).

use serde::{Deserialize, Serialize};

/// Prefix of every admin topic; the number is the protocol version.
pub const CONTROL_PREFIX: &str = "$CONTROL/kestrel/v1/";

/// Prefix of the statistics topics.
pub const SYS_PREFIX: &str = "$SYS/kestrel/";

/// The command names: the part of the topic after [`CONTROL_PREFIX`].
/// Slashes keep them grantable one group at a time in ACL rules.
pub mod command {
    /// Connected clients, one page: [`Page`](super::Page) → [`ClientInfo`](super::ClientInfo).
    pub const CLIENTS_LIST: &str = "clients/list";
    /// Disconnect a client: [`ClientRef`](super::ClientRef).
    pub const CLIENTS_KICK: &str = "clients/kick";
    /// Sessions, online and offline: [`Page`](super::Page) → [`SessionInfo`](super::SessionInfo).
    pub const SESSIONS_LIST: &str = "sessions/list";
    /// Delete a session (and disconnect its client): [`ClientRef`](super::ClientRef).
    pub const SESSIONS_DELETE: &str = "sessions/delete";
    /// Users in the password file: [`Page`](super::Page) → [`UserInfo`](super::UserInfo).
    pub const USERS_LIST: &str = "users/list";
    /// Add a user: [`UserPassword`](super::UserPassword).
    pub const USERS_ADD: &str = "users/add";
    /// Change a password: [`UserPassword`](super::UserPassword).
    pub const USERS_SET_PASSWORD: &str = "users/set-password";
    /// Delete a user: [`UserRef`](super::UserRef).
    pub const USERS_DELETE: &str = "users/delete";
    /// The ACL in force: no parameters → [`AclDocument`](super::AclDocument).
    pub const ACL_GET: &str = "acl/get";
    /// Replace the ACL: [`AclDocument`](super::AclDocument). Only when the ACL
    /// lives in its own file (`acl.file`), so the operator's main config is
    /// never rewritten; otherwise [`ErrorCode::ReadOnly`](super::ErrorCode).
    pub const ACL_SET: &str = "acl/set";
    /// Same as SIGHUP: no parameters.
    pub const RELOAD: &str = "reload";
    /// Current statistics: no parameters → [`Stats`](super::Stats).
    pub const STATS: &str = "stats";
}

/// Largest and default number of items in one page of a list command, so a
/// reply always stays small (bounded memory on the broker and the client).
pub const MAX_PAGE: u32 = 500;
/// Items per page when the request doesn't say.
pub const DEFAULT_PAGE: u32 = 100;

/// The topic a requester must subscribe to and name as Response Topic.
#[must_use]
pub fn reply_topic(client_id: &str) -> String {
    format!("{CONTROL_PREFIX}reply/{client_id}")
}

/// Parameters of the list commands. All optional: `{}` is the first page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    /// Items to return (default [`DEFAULT_PAGE`], at most [`MAX_PAGE`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Start after this name (the previous reply's `next`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// One page of a list, sorted by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing<T> {
    /// The items.
    pub items: Vec<T>,
    /// Pass as [`Page::after`] for the next page; absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// Names one client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientRef {
    /// The MQTT client id.
    pub client_id: String,
}

/// Names one user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserRef {
    /// The user name.
    pub username: String,
}

/// A user with a new password. `Debug` hides the password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserPassword {
    /// The user name.
    pub username: String,
    /// The password, sent over the TLS connection; hashed by the broker.
    pub password: String,
}

impl core::fmt::Debug for UserPassword {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserPassword")
            .field("username", &self.username)
            .field("password", &"<hidden>")
            .finish()
    }
}

/// A connected client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// MQTT client id.
    pub client_id: String,
    /// Authenticated user; absent = anonymous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Remote address, `ip:port`.
    pub peer: String,
    /// Seconds since CONNECT.
    pub connected_secs: u64,
    /// Number of subscriptions.
    pub subscriptions: u32,
}

/// A session the broker holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// MQTT client id.
    pub client_id: String,
    /// The user who owns it; absent = anonymous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Is a client connected to it right now?
    pub connected: bool,
    /// Session Expiry Interval, seconds.
    pub expiry_secs: u32,
    /// Messages waiting for the client.
    pub queued_messages: u64,
    /// Number of subscriptions.
    pub subscriptions: u32,
}

/// A user in the password file, with its ACL roles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInfo {
    /// The user name.
    pub username: String,
    /// Role names from the ACL.
    pub roles: Vec<String>,
}

/// The ACL as JSON: the same shape as the `[acl]` config section.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclDocument {
    /// Named roles.
    #[serde(default)]
    pub roles: Vec<AclRole>,
    /// User → roles.
    #[serde(default)]
    pub users: Vec<AclUser>,
    /// Roles of anonymous clients.
    #[serde(default)]
    pub anonymous_roles: Vec<String>,
}

/// One role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclRole {
    /// Role name.
    pub name: String,
    /// Its rules.
    pub rules: Vec<AclRule>,
}

/// One rule: exactly one of `allow` or `deny`, as in the config file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclRule {
    /// `"read"`, `"write"` or `"readwrite"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<String>,
    /// `true` = a deny rule (wins over any allow).
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub deny: bool,
    /// Topic pattern with `+`, `#`, `%u`, `%c`.
    pub topic: String,
}

/// One user's roles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclUser {
    /// The user name.
    pub name: String,
    /// Role names.
    pub roles: Vec<String>,
}

/// The broker's statistics. **One type, three outputs**: the `stats` command
/// returns it as JSON; `$SYS/kestrel/…` publishes each value as a decimal
/// string (topic names from [`Stats::values`], plus `version` as text); the
/// Prometheus endpoint exports the same names with `/` as `_` and the prefix
/// `kestrel_`.
///
/// Names ending `_total` only ever grow (Prometheus counters); the others are
/// current values (gauges).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    /// Broker version, e.g. `0.2.0`.
    pub version: String,
    /// Seconds since start.
    pub uptime_seconds: u64,
    /// Clients connected now.
    pub clients_connected: u64,
    /// `limits.max_connections`.
    pub clients_maximum: u64,
    /// Connections refused (limits, rate, failed login, anonymous attempts
    /// while anonymous access is off, protocol errors).
    pub clients_refused_total: u64,
    /// Failed logins: wrong password, unknown user, throttled. Not a CONNECT
    /// without credentials (health checks), which only counts as refused.
    pub auth_failures_total: u64,
    /// Sessions held, online and offline.
    pub sessions_count: u64,
    /// PUBLISH packets received from clients.
    pub messages_received_total: u64,
    /// PUBLISH packets sent to clients.
    pub messages_sent_total: u64,
    /// Bytes received on all listeners (MQTT bytes, not TLS framing).
    pub bytes_received_total: u64,
    /// Bytes sent.
    pub bytes_sent_total: u64,
    /// Deliveries dropped (full queues or budgets, expired).
    pub messages_dropped_total: u64,
    /// Publishes and deliveries refused by the ACL.
    pub messages_denied_total: u64,
    /// Retained messages stored now.
    pub retained_count: u64,
    /// Their payload and topic bytes.
    pub retained_bytes: u64,
    /// Resident memory of the process; 0 where it can't be read.
    pub memory_rss_bytes: u64,
    /// Bytes currently held against the broker's memory budgets.
    pub memory_budget_used_bytes: u64,
    /// 1 while sessions and retained messages are written to disk, 0 when
    /// persistence is off or could not start (ADR-084). The persistence
    /// fields have serde defaults, so an older client still reads a newer
    /// broker's reply and the other way round.
    #[serde(default)]
    pub persistence_enabled: u64,
    /// Failed disk writes and unreadable records.
    #[serde(default)]
    pub persistence_errors_total: u64,
    /// Size of the persistence file.
    #[serde(default)]
    pub persistence_bytes: u64,
    /// Seconds the oldest change has waited to reach the disk; 0 = up to
    /// date. Above the flush interval for long: writes are failing.
    #[serde(default)]
    pub persistence_last_flush_age_seconds: u64,
    /// Changes not stored: the file is at `persistence.max_bytes`, or a
    /// record did not fit the memory budgets at startup.
    #[serde(default)]
    pub persistence_dropped_total: u64,
}

impl Stats {
    /// Every number with its topic name under [`SYS_PREFIX`]: the single
    /// list behind `$SYS` and Prometheus, so they can't disagree.
    #[must_use]
    pub fn values(&self) -> [(&'static str, u64); 21] {
        [
            ("uptime_seconds", self.uptime_seconds),
            ("clients/connected", self.clients_connected),
            ("clients/maximum", self.clients_maximum),
            ("clients/refused_total", self.clients_refused_total),
            ("auth/failures_total", self.auth_failures_total),
            ("sessions/count", self.sessions_count),
            ("messages/received_total", self.messages_received_total),
            ("messages/sent_total", self.messages_sent_total),
            ("bytes/received_total", self.bytes_received_total),
            ("bytes/sent_total", self.bytes_sent_total),
            ("messages/dropped_total", self.messages_dropped_total),
            ("messages/denied_total", self.messages_denied_total),
            ("retained/count", self.retained_count),
            ("retained/bytes", self.retained_bytes),
            ("memory/rss_bytes", self.memory_rss_bytes),
            ("memory/budget_used_bytes", self.memory_budget_used_bytes),
            ("persistence/enabled", self.persistence_enabled),
            ("persistence/errors_total", self.persistence_errors_total),
            ("persistence/bytes", self.persistence_bytes),
            (
                "persistence/last_flush_age_seconds",
                self.persistence_last_flush_age_seconds,
            ),
            ("persistence/dropped_total", self.persistence_dropped_total),
        ]
    }
}

/// Why a command failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// No such command.
    UnknownCommand,
    /// The payload isn't valid JSON for this command, or a value is invalid.
    BadRequest,
    /// No such client, session or user.
    NotFound,
    /// The user already exists.
    Conflict,
    /// This setting can't be changed here (e.g. the ACL is inline in the
    /// main config, or there is no password file).
    ReadOnly,
    /// The broker failed to do it (details in its log).
    Internal,
}

/// The reply payload: `{"ok":true,"data":…}` or
/// `{"ok":false,"error":{"code":"not_found","message":"…"}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply<T> {
    /// Did the command succeed?
    pub ok: bool,
    /// Its result (absent on failure, and for commands without one).
    #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    /// What went wrong (present when `ok` is false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ReplyError>,
}

/// See [`Reply::error`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyError {
    /// Machine-readable reason.
    pub code: ErrorCode,
    /// One sentence for the operator.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_json_shape() {
        let ok: Reply<UserRef> = Reply {
            ok: true,
            data: Some(UserRef {
                username: "a".into(),
            }),
            error: None,
        };
        assert_eq!(
            serde_json::to_string(&ok).ok().as_deref(),
            Some(r#"{"ok":true,"data":{"username":"a"}}"#)
        );
        let failed = r#"{"ok":false,"error":{"code":"not_found","message":"no such user"}}"#;
        let parsed: Result<Reply<UserRef>, _> = serde_json::from_str(failed);
        assert_eq!(
            parsed.ok().and_then(|r| r.error).map(|e| e.code),
            Some(ErrorCode::NotFound)
        );
    }

    #[test]
    fn requests_reject_unknown_fields() {
        assert!(serde_json::from_str::<Page>("{}").is_ok());
        assert!(serde_json::from_str::<Page>(r#"{"limt":1}"#).is_err());
    }

    #[test]
    fn password_is_not_printed() {
        let u = UserPassword {
            username: "u".into(),
            password: "s3cret".into(),
        };
        assert!(!format!("{u:?}").contains("s3cret"));
    }

    #[test]
    fn stats_names_are_unique() {
        let values = Stats::default().values();
        for (i, (name, _)) in values.iter().enumerate() {
            assert!(values.iter().skip(i + 1).all(|(other, _)| other != name));
        }
    }

    #[test]
    fn stats_from_an_older_broker_still_parse() {
        // Without the persistence fields (a 0.2.0-rc broker).
        let json = r#"{"version":"0.2.0","uptime_seconds":1,"clients_connected":0,
            "clients_maximum":1,"clients_refused_total":0,"auth_failures_total":0,
            "sessions_count":0,"messages_received_total":0,"messages_sent_total":0,
            "bytes_received_total":0,"bytes_sent_total":0,"messages_dropped_total":0,
            "messages_denied_total":0,"retained_count":0,"retained_bytes":0,
            "memory_rss_bytes":0,"memory_budget_used_bytes":0}"#;
        let parsed: Result<Stats, _> = serde_json::from_str(json);
        assert_eq!(parsed.ok().map(|s| s.persistence_enabled), Some(0));
    }

    #[test]
    fn reply_topic_is_per_client() {
        assert_eq!(reply_topic("ops"), "$CONTROL/kestrel/v1/reply/ops");
    }
}
