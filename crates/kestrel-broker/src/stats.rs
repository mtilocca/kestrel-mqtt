//! The broker's statistics: one [`Stats`] snapshot behind `$SYS/kestrel/…`,
//! the `stats` command and Prometheus (ADR-081).

use std::sync::Arc;
use std::time::Duration;

use kestrel_codec::QoS;
use kestrel_core::{Message, MessageProperties, RouterHandle};
use kestrel_session::{Counters, ReadBudget};
use kestrel_topic::TopicName;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::control::{SYS_PREFIX, Stats};

/// Where the numbers come from.
#[derive(Debug)]
pub(crate) struct StatsSource {
    pub(crate) router: RouterHandle,
    pub(crate) counters: Arc<Counters>,
    /// The connection-side byte budgets (large reads, large writes, in-flight).
    pub(crate) budgets: Vec<ReadBudget>,
    pub(crate) max_connections: usize,
    pub(crate) started: Instant,
}

fn to_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

impl StatsSource {
    /// The values now. Cheap (atomics, plus one small file read for the
    /// memory size); not an exact instant: counters keep moving while read.
    pub(crate) fn snapshot(&self) -> Stats {
        let router = self.router.stats();
        let counters = &self.counters;
        let budget_used = [
            to_u64(router.queued_bytes()),
            to_u64(router.session_queue_bytes()),
            to_u64(self.router.in_flight_bytes()),
            router.subscription_bytes(),
            router.retained_bytes(),
        ]
        .into_iter()
        .chain(self.budgets.iter().map(|b| to_u64(b.used())))
        .fold(0, u64::saturating_add);
        // Without persistence the counters don't exist: all zero.
        let persist = router.persistence();
        Stats {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            uptime_seconds: self.started.elapsed().as_secs(),
            clients_connected: router.clients_connected(),
            clients_maximum: to_u64(self.max_connections),
            clients_refused_total: counters.refused.get(),
            auth_failures_total: counters.auth_failures.get(),
            sessions_count: router.sessions(),
            messages_received_total: counters.messages_received.get(),
            messages_sent_total: counters.messages_sent.get(),
            bytes_received_total: counters.bytes_received.get(),
            bytes_sent_total: counters.bytes_sent.get(),
            messages_dropped_total: router
                .dropped_deliveries()
                .saturating_add(router.discarded_writes())
                .saturating_add(router.expired()),
            messages_denied_total: router
                .denied_deliveries()
                .saturating_add(router.denied_wills())
                .saturating_add(counters.publishes_denied.get()),
            retained_count: router.retained_count(),
            retained_bytes: router.retained_bytes(),
            memory_rss_bytes: rss_bytes(),
            memory_budget_used_bytes: budget_used,
            persistence_enabled: persist.map_or(0, |p| u64::from(p.enabled())),
            persistence_errors_total: persist.map_or(0, kestrel_core::PersistStats::errors),
            persistence_bytes: persist.map_or(0, kestrel_core::PersistStats::bytes),
            persistence_last_flush_age_seconds: persist
                .map_or(0, kestrel_core::PersistStats::last_flush_age_seconds),
            persistence_dropped_total: persist.map_or(0, kestrel_core::PersistStats::dropped),
        }
    }
}

/// Resident memory of this process: `VmRSS` in `/proc/self/status` (Linux);
/// 0 where there is no such file (the alternative needs `unsafe` or a crate).
fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| parse_rss(&status))
        .unwrap_or(0)
}

/// `VmRSS:      1234 kB` → bytes.
fn parse_rss(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    kib.checked_mul(1024)
}

/// One retained QoS 0 message per value, plus `version`.
fn sys_messages(stats: &Stats) -> Vec<Message> {
    std::iter::once(("version", stats.version.clone()))
        .chain(
            stats
                .values()
                .map(|(name, value)| (name, value.to_string())),
        )
        .filter_map(|(name, value)| {
            Some(Message {
                topic: TopicName::parse(&format!("{SYS_PREFIX}{name}")).ok()?,
                payload: value.into_bytes().into(),
                qos: QoS::AtMostOnce,
                retain: true,
                properties: MessageProperties::default(),
                origin: None,
                published_at: Instant::now(),
            })
        })
        .collect()
}

/// Publishes `$SYS/kestrel/…` now and then every `every`, until shutdown.
pub(crate) async fn publish_sys(
    source: Arc<StatsSource>,
    every: Duration,
    shutdown: CancellationToken,
) {
    let mut ticks = tokio::time::interval(every.max(Duration::from_secs(1)));
    // After a stall, carry on from now rather than publishing a burst.
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticks.tick() => {}
            () = shutdown.cancelled() => return,
        }
        let messages = sys_messages(&source.snapshot());
        if source.router.publish_sys(messages).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_is_read_from_proc_status() {
        let status = "Name:\tkestrel\nVmRSS:\t    2048 kB\nThreads:\t1\n";
        assert_eq!(parse_rss(status), Some(2 * 1024 * 1024));
        assert_eq!(parse_rss("Name: x\n"), None);
    }

    #[test]
    fn every_value_becomes_a_sys_topic() {
        let messages = sys_messages(&Stats {
            version: "9.9".into(),
            clients_connected: 3,
            ..Stats::default()
        });
        assert_eq!(messages.len(), 22);
        let payload = |topic: &str| {
            messages
                .iter()
                .find(|m| m.topic.as_str() == topic)
                .map(|m| m.payload.to_vec())
        };
        assert_eq!(payload("$SYS/kestrel/version"), Some(b"9.9".to_vec()));
        assert_eq!(
            payload("$SYS/kestrel/clients/connected"),
            Some(b"3".to_vec())
        );
    }
}
