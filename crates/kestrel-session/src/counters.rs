//! Broker-wide traffic counters, for `$SYS`, `stats` and Prometheus
//! (ADR-081).
//!
//! An `AtomicU64` is an integer several threads may add to without a lock.
//! `Relaxed` ordering is enough: each counter is independent, nothing else is
//! synchronised through it.

use std::sync::atomic::{AtomicU64, Ordering};

/// One counter that only grows.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    /// Adds 1.
    pub fn increment(&self) {
        self.add(1);
    }

    /// Adds `n`.
    pub fn add(&self, n: usize) {
        self.0
            .fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// The value now.
    #[must_use]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// What all connections have done since start. One per broker, shared by
/// `Arc`; a fixed set of integers, so it never grows.
#[derive(Debug, Default)]
pub struct Counters {
    /// PUBLISH packets received.
    pub messages_received: Counter,
    /// PUBLISH packets sent.
    pub messages_sent: Counter,
    /// Bytes of MQTT packets received.
    pub bytes_received: Counter,
    /// Bytes of MQTT packets sent.
    pub bytes_sent: Counter,
    /// PUBLISH packets refused by the ACL or the `$SYS` / `$CONTROL` rules.
    pub publishes_denied: Counter,
    /// Failed logins (bad password, unknown user, throttled, bad certificate
    /// identity). A CONNECT without credentials refused because anonymous
    /// access is off is *not* counted here (health checks send those); it
    /// is counted in `refused`.
    pub auth_failures: Counter,
    /// Connections refused: limits, rate, failed login, anonymous attempts
    /// while anonymous access is off, protocol errors.
    pub refused: Counter,
}
