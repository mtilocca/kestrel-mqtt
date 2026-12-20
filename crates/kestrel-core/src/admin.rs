//! What the admin interface (`$CONTROL`, ADR-071/080) can ask the router,
//! and which topics belong to the broker itself.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::types::ClientId;

/// Is `topic` in a tree only the broker may publish to (`$SYS`, `$CONTROL`)?
/// Clients can never publish there, with or without an ACL rule, and nothing
/// in `$CONTROL` is ever routed.
#[must_use]
pub fn is_broker_topic(topic: &str) -> bool {
    // The first level: `split` always yields at least one item.
    matches!(topic.split('/').next(), Some("$SYS" | "$CONTROL"))
}

/// A connected client, as `clients/list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSummary {
    /// MQTT client id.
    pub client_id: ClientId,
    /// Authenticated user; `None` = anonymous.
    pub username: Option<Arc<str>>,
    /// Remote address (`None` in tests with in-memory pipes).
    pub peer: Option<SocketAddr>,
    /// Time since the router registered the connection.
    pub connected_for: Duration,
    /// Number of subscriptions.
    pub subscriptions: usize,
}

/// A stored session, as `sessions/list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// MQTT client id.
    pub client_id: ClientId,
    /// The user who owns it; `None` = anonymous.
    pub username: Option<Arc<str>>,
    /// Is a client connected to it right now?
    pub connected: bool,
    /// Granted Session Expiry Interval, seconds.
    pub expiry_secs: u32,
    /// Messages waiting in the session queue.
    pub queued: usize,
    /// Number of subscriptions.
    pub subscriptions: usize,
}

/// One page of a list, sorted by client id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListPage<T> {
    /// The items.
    pub items: Vec<T>,
    /// There are more after the last one.
    pub more: bool,
}

/// The client ids after `after`, in order, at most `limit`, and whether more
/// follow. Sorting a `Vec` of pointers each time is fine: the number of
/// sessions is bounded and admin requests are rare.
pub(crate) fn page_of<'a>(
    ids: impl Iterator<Item = &'a ClientId>,
    after: Option<&str>,
    limit: usize,
) -> (Vec<&'a ClientId>, bool) {
    let mut ids: Vec<&ClientId> = ids
        .filter(|id| after.is_none_or(|after| &***id > after))
        .collect();
    ids.sort_unstable();
    let more = ids.len() > limit;
    ids.truncate(limit);
    (ids, more)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_topics() {
        for topic in ["$SYS", "$SYS/a", "$CONTROL", "$CONTROL/kestrel/v1/reload"] {
            assert!(is_broker_topic(topic), "{topic}");
        }
        for topic in ["a/$SYS", "$SYSTEM", "$share/g/a", "sys", "/$SYS"] {
            assert!(!is_broker_topic(topic), "{topic}");
        }
    }

    #[test]
    fn pages_are_sorted_and_start_after() {
        let ids: Vec<ClientId> = ["c", "a", "d", "b"].map(ClientId::from).into();
        let (page, more) = page_of(ids.iter(), None, 2);
        assert_eq!(page.iter().map(|i| &***i).collect::<Vec<_>>(), ["a", "b"]);
        assert!(more);
        let (page, more) = page_of(ids.iter(), Some("b"), 2);
        assert_eq!(page.iter().map(|i| &***i).collect::<Vec<_>>(), ["c", "d"]);
        assert!(!more);
    }
}
