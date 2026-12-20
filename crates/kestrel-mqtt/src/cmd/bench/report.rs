//! What a run produces, and how it is printed: a table for people, JSON
//! (schema `kestrel-bench/1`) and one CSV row.
//!
//! The JSON field names are a contract: the benchmark scripts and
//! `docs/benchmarks.md` read them. Adding a field is fine; renaming or
//! removing one needs a new `schema` number.

use std::fmt::Write as _;

use kestrel_broker::control::Stats;
use serde::Serialize;

use super::hist::Histogram;

/// The value of the `schema` field.
pub const SCHEMA: &str = "kestrel-bench/1";

/// One benchmark run.
#[derive(Debug, Serialize)]
pub struct Report {
    pub schema: &'static str,
    pub kestrel_version: &'static str,
    pub label: Option<String>,
    pub started_unix: u64,
    pub target: Target,
    pub config: Config,
    pub throughput: Option<Throughput>,
    pub connections: Option<Connections>,
    pub generator: Generator,
    pub broker: Option<BrokerProcess>,
    pub broker_stats: Option<BrokerStats>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub tls: bool,
}

#[derive(Debug, Serialize)]
pub struct Config {
    /// `fanout`, `fanin`, `pair` or `connections`.
    pub scenario: String,
    pub publishers: usize,
    pub subscribers: usize,
    pub payload_bytes: usize,
    pub qos: u8,
    /// Messages per second per publisher; 0 = as fast as the broker allows.
    pub rate_per_publisher: u64,
    pub duration_secs: u64,
    pub warmup_secs: u64,
    pub topics: usize,
    /// QoS 1/2 messages a publisher keeps in flight.
    pub window: usize,
    /// Publishers pause above this many undelivered messages (0 = never).
    pub outstanding_limit: u64,
    pub latency_measured: bool,
}

#[derive(Debug, Serialize)]
pub struct Throughput {
    pub sent_messages: u64,
    pub sent_bytes: u64,
    pub sent_per_sec: f64,
    pub sent_bytes_per_sec: f64,
    /// Acknowledged by the broker (QoS 1/2 only).
    pub acked_messages: u64,
    /// Messages the broker refused (reason code 0x80 or above).
    pub publish_refused: u64,
    /// Deliveries we should see: sent x copies per message.
    pub expected_deliveries: u64,
    pub received_messages: u64,
    pub received_bytes: u64,
    pub received_per_sec: f64,
    pub received_bytes_per_sec: f64,
    /// `expected - received`, never below 0.
    pub lost_messages: u64,
    pub loss_percent: f64,
    /// A message arriving twice in a row from the same publisher.
    pub duplicates: u64,
    /// A message arriving after a later one from the same publisher.
    pub out_of_order: u64,
    /// Payloads that didn't carry our header (not ours).
    pub foreign_messages: u64,
    /// Connections that ended during the run.
    pub dropped_connections: u64,
    pub latency: Option<Latency>,
}

#[derive(Debug, Serialize)]
pub struct Latency {
    pub count: u64,
    pub min_ns: u64,
    pub mean_ns: u64,
    pub p50_ns: u64,
    pub p90_ns: u64,
    pub p99_ns: u64,
    pub p999_ns: u64,
    pub max_ns: u64,
}

impl Latency {
    /// Summarises a histogram; `None` when nothing was recorded.
    #[must_use]
    pub fn from_histogram(h: &Histogram) -> Option<Self> {
        (h.count() > 0).then(|| Self {
            count: h.count(),
            min_ns: h.min(),
            mean_ns: h.mean(),
            p50_ns: h.quantile(0.50),
            p90_ns: h.quantile(0.90),
            p99_ns: h.quantile(0.99),
            p999_ns: h.quantile(0.999),
            max_ns: h.max(),
        })
    }
}

#[derive(Debug, Serialize)]
pub struct Connections {
    pub requested: usize,
    pub established: usize,
    pub failed: usize,
    pub connect_secs: f64,
    pub connects_per_sec: f64,
    pub connect_latency: Option<Latency>,
    /// Broker memory before and with all connections open (from the
    /// broker process or its statistics), and the difference per connection.
    pub rss_before_bytes: Option<u64>,
    pub rss_after_bytes: Option<u64>,
    pub rss_per_connection_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Generator {
    /// Average CPU of the load generator over the measured window, in
    /// percent of ONE core (200 = two cores busy).
    pub cpu_percent: Option<f64>,
    pub cpus: usize,
    pub worker_threads: usize,
}

#[derive(Debug, Serialize)]
pub struct BrokerProcess {
    pub pid: u32,
    /// Average over the measured window, percent of one core.
    pub cpu_percent_avg: Option<f64>,
    pub rss_bytes_peak: u64,
    pub rss_bytes_avg: u64,
    pub samples: usize,
}

#[derive(Debug, Serialize)]
pub struct BrokerStats {
    pub before: Stats,
    pub after: Stats,
    pub delta: StatsDelta,
}

/// After minus before, for the counters that matter for a benchmark.
#[derive(Debug, Serialize)]
pub struct StatsDelta {
    pub messages_received: u64,
    pub messages_sent: u64,
    pub bytes_received: u64,
    pub bytes_sent: u64,
    pub messages_dropped: u64,
    pub messages_denied: u64,
    pub clients_refused: u64,
    pub memory_rss_bytes_after: u64,
}

impl StatsDelta {
    #[must_use]
    pub fn between(before: &Stats, after: &Stats) -> Self {
        Self {
            messages_received: after
                .messages_received_total
                .saturating_sub(before.messages_received_total),
            messages_sent: after
                .messages_sent_total
                .saturating_sub(before.messages_sent_total),
            bytes_received: after
                .bytes_received_total
                .saturating_sub(before.bytes_received_total),
            bytes_sent: after
                .bytes_sent_total
                .saturating_sub(before.bytes_sent_total),
            messages_dropped: after
                .messages_dropped_total
                .saturating_sub(before.messages_dropped_total),
            messages_denied: after
                .messages_denied_total
                .saturating_sub(before.messages_denied_total),
            clients_refused: after
                .clients_refused_total
                .saturating_sub(before.clients_refused_total),
            memory_rss_bytes_after: after.memory_rss_bytes,
        }
    }
}

// --- rendering ----------------------------------------------------------------

/// `1234567` ns -> `1.23 ms`.
#[must_use]
pub fn fmt_ns(ns: u64) -> String {
    let n = ns as f64;
    if ns < 1_000 {
        format!("{ns} ns")
    } else if ns < 1_000_000 {
        format!("{:.1} µs", n / 1e3)
    } else if ns < 1_000_000_000 {
        format!("{:.2} ms", n / 1e6)
    } else {
        format!("{:.2} s", n / 1e9)
    }
}

/// `1536` -> `1.5 KiB`.
#[must_use]
pub fn fmt_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", b / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GiB", b / (1024.0 * 1024.0 * 1024.0))
    }
}

/// The human-readable summary.
#[must_use]
#[allow(clippy::too_many_lines, reason = "one line of output per metric")]
pub fn table(r: &Report) -> String {
    let mut out = String::new();
    let c = &r.config;
    let scheme = if r.target.tls { "TLS" } else { "plain TCP" };
    let _ = writeln!(
        out,
        "kestrel bench {}   ({} on {}:{})",
        r.kestrel_version, scheme, r.target.host, r.target.port
    );
    if let Some(label) = &r.label {
        let _ = writeln!(out, "label            {label}");
    }
    if let Some(t) = &r.throughput {
        let rate = if c.rate_per_publisher == 0 {
            "as fast as possible".to_owned()
        } else {
            format!("{} msg/s each", c.rate_per_publisher)
        };
        let _ = writeln!(
            out,
            "scenario         {} · {} publishers, {} subscribers · QoS {} · {} B payload · {}",
            c.scenario, c.publishers, c.subscribers, c.qos, c.payload_bytes, rate
        );
        let _ = writeln!(
            out,
            "duration         {} s measured after {} s warm-up",
            c.duration_secs, c.warmup_secs
        );
        let _ = writeln!(
            out,
            "sent             {:>12} msgs   {:>12.0} msg/s   {}/s",
            t.sent_messages,
            t.sent_per_sec,
            fmt_bytes(t.sent_bytes_per_sec as u64)
        );
        let _ = writeln!(
            out,
            "received         {:>12} msgs   {:>12.0} msg/s   {}/s",
            t.received_messages,
            t.received_per_sec,
            fmt_bytes(t.received_bytes_per_sec as u64)
        );
        let _ = writeln!(
            out,
            "expected         {:>12} deliveries",
            t.expected_deliveries
        );
        let _ = writeln!(
            out,
            "lost             {:>12}  ({:.3} %)",
            t.lost_messages, t.loss_percent
        );
        let _ = writeln!(out, "duplicates       {:>12}", t.duplicates);
        let _ = writeln!(out, "out of order     {:>12}", t.out_of_order);
        if c.qos > 0 {
            let _ = writeln!(
                out,
                "acknowledged     {:>12}  (refused {})",
                t.acked_messages, t.publish_refused
            );
        }
        match &t.latency {
            Some(l) => {
                let _ = writeln!(
                    out,
                    "latency          p50 {}   p90 {}   p99 {}   p99.9 {}   max {}",
                    fmt_ns(l.p50_ns),
                    fmt_ns(l.p90_ns),
                    fmt_ns(l.p99_ns),
                    fmt_ns(l.p999_ns),
                    fmt_ns(l.max_ns)
                );
            }
            None => {
                let _ = writeln!(out, "latency          not measured");
            }
        }
    }
    if let Some(n) = &r.connections {
        let _ = writeln!(
            out,
            "connections      {} requested, {} established, {} failed",
            n.requested, n.established, n.failed
        );
        let _ = writeln!(
            out,
            "connect rate     {:.0} connections/s  ({:.2} s in total)",
            n.connects_per_sec, n.connect_secs
        );
        if let Some(l) = &n.connect_latency {
            let _ = writeln!(
                out,
                "connect time     p50 {}   p99 {}   max {}",
                fmt_ns(l.p50_ns),
                fmt_ns(l.p99_ns),
                fmt_ns(l.max_ns)
            );
        }
        if let (Some(before), Some(after), Some(per)) = (
            n.rss_before_bytes,
            n.rss_after_bytes,
            n.rss_per_connection_bytes,
        ) {
            let _ = writeln!(
                out,
                "broker memory    {} idle -> {} with connections = {} per connection",
                fmt_bytes(before),
                fmt_bytes(after),
                fmt_bytes(per)
            );
        }
    }
    match r.generator.cpu_percent {
        Some(cpu) => {
            let _ = writeln!(
                out,
                "generator CPU    {cpu:.0} % of one core  ({} CPUs, {} worker threads)",
                r.generator.cpus, r.generator.worker_threads
            );
        }
        None => {
            let _ = writeln!(out, "generator CPU    unknown");
        }
    }
    if let Some(b) = &r.broker {
        let cpu = b
            .cpu_percent_avg
            .map_or("?".to_owned(), |c| format!("{c:.0} % of one core"));
        let _ = writeln!(
            out,
            "broker (pid {})  CPU {cpu} · RSS peak {} avg {} ({} samples)",
            b.pid,
            fmt_bytes(b.rss_bytes_peak),
            fmt_bytes(b.rss_bytes_avg),
            b.samples
        );
    }
    if let Some(s) = &r.broker_stats {
        let d = &s.delta;
        let _ = writeln!(
            out,
            "broker counters  in {} msgs · out {} msgs · dropped {} · denied {} · refused clients {} · RSS now {}",
            d.messages_received,
            d.messages_sent,
            d.messages_dropped,
            d.messages_denied,
            d.clients_refused,
            fmt_bytes(d.memory_rss_bytes_after)
        );
    }
    for w in &r.warnings {
        let _ = writeln!(out, "WARNING: {w}");
    }
    out
}

/// The CSV header line, in the order of [`csv_row`].
pub const CSV_HEADER: &str = "schema,label,scenario,tls,publishers,subscribers,payload_bytes,qos,rate_per_publisher,duration_secs,\
sent_per_sec,received_per_sec,received_bytes_per_sec,lost_messages,loss_percent,duplicates,out_of_order,\
latency_p50_ns,latency_p90_ns,latency_p99_ns,latency_p999_ns,latency_max_ns,\
connects_per_sec,rss_per_connection_bytes,generator_cpu_percent,broker_cpu_percent,broker_rss_peak_bytes,dropped_connections,warnings";

/// One CSV line. Text fields never contain a comma or a quote (the label is
/// cleaned), so no quoting is needed.
#[must_use]
pub fn csv_row(r: &Report) -> String {
    let c = &r.config;
    let t = r.throughput.as_ref();
    let l = t.and_then(|t| t.latency.as_ref());
    let n = r.connections.as_ref();
    let opt = |v: Option<String>| v.unwrap_or_default();
    let label = r
        .label
        .clone()
        .unwrap_or_default()
        .replace([',', '"', '\n'], " ");
    [
        SCHEMA.to_owned(),
        label,
        c.scenario.clone(),
        r.target.tls.to_string(),
        c.publishers.to_string(),
        c.subscribers.to_string(),
        c.payload_bytes.to_string(),
        c.qos.to_string(),
        c.rate_per_publisher.to_string(),
        c.duration_secs.to_string(),
        opt(t.map(|t| format!("{:.1}", t.sent_per_sec))),
        opt(t.map(|t| format!("{:.1}", t.received_per_sec))),
        opt(t.map(|t| format!("{:.1}", t.received_bytes_per_sec))),
        opt(t.map(|t| t.lost_messages.to_string())),
        opt(t.map(|t| format!("{:.4}", t.loss_percent))),
        opt(t.map(|t| t.duplicates.to_string())),
        opt(t.map(|t| t.out_of_order.to_string())),
        opt(l.map(|l| l.p50_ns.to_string())),
        opt(l.map(|l| l.p90_ns.to_string())),
        opt(l.map(|l| l.p99_ns.to_string())),
        opt(l.map(|l| l.p999_ns.to_string())),
        opt(l.map(|l| l.max_ns.to_string())),
        opt(n.map(|n| format!("{:.1}", n.connects_per_sec))),
        opt(n
            .and_then(|n| n.rss_per_connection_bytes)
            .map(|v| v.to_string())),
        opt(r.generator.cpu_percent.map(|v| format!("{v:.1}"))),
        opt(r
            .broker
            .as_ref()
            .and_then(|b| b.cpu_percent_avg)
            .map(|v| format!("{v:.1}"))),
        opt(r.broker.as_ref().map(|b| b.rss_bytes_peak.to_string())),
        opt(t.map(|t| t.dropped_connections.to_string())),
        r.warnings.len().to_string(),
    ]
    .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample_report() -> Report {
        let mut h = Histogram::new();
        for v in [100_000, 200_000, 300_000] {
            h.record(v);
        }
        Report {
            schema: SCHEMA,
            kestrel_version: "0.0.0",
            label: Some("a, \"b\"".to_owned()),
            started_unix: 1,
            target: Target {
                host: "localhost".into(),
                port: 1883,
                tls: false,
            },
            config: Config {
                scenario: "fanout".into(),
                publishers: 1,
                subscribers: 2,
                payload_bytes: 64,
                qos: 1,
                rate_per_publisher: 0,
                duration_secs: 5,
                warmup_secs: 1,
                topics: 1,
                window: 32,
                outstanding_limit: 0,
                latency_measured: true,
            },
            throughput: Some(Throughput {
                sent_messages: 10,
                sent_bytes: 640,
                sent_per_sec: 2.0,
                sent_bytes_per_sec: 128.0,
                acked_messages: 10,
                publish_refused: 0,
                expected_deliveries: 20,
                received_messages: 20,
                received_bytes: 1280,
                received_per_sec: 4.0,
                received_bytes_per_sec: 256.0,
                lost_messages: 0,
                loss_percent: 0.0,
                duplicates: 0,
                out_of_order: 0,
                foreign_messages: 0,
                dropped_connections: 0,
                latency: Latency::from_histogram(&h),
            }),
            connections: None,
            generator: Generator {
                cpu_percent: Some(12.0),
                cpus: 4,
                worker_threads: 4,
            },
            broker: None,
            broker_stats: None,
            warnings: vec![],
        }
    }

    #[test]
    fn json_has_the_schema_and_parses() {
        let json = serde_json::to_string(&sample_report()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["schema"], "kestrel-bench/1");
        assert_eq!(v["throughput"]["received_messages"], 20);
        assert!(v["connections"].is_null());
    }

    #[test]
    fn csv_row_matches_the_header() {
        let row = csv_row(&sample_report());
        assert_eq!(row.split(',').count(), CSV_HEADER.split(',').count());
        assert!(row.contains("a   b"), "label cleaned: {row}");
    }

    #[test]
    fn table_mentions_the_essentials() {
        let text = table(&sample_report());
        for word in ["fanout", "plain TCP", "p99", "lost", "generator CPU"] {
            assert!(text.contains(word), "{word} missing in\n{text}");
        }
    }

    #[test]
    fn units() {
        assert_eq!(fmt_ns(999), "999 ns");
        assert_eq!(fmt_ns(1_500_000), "1.50 ms");
        assert_eq!(fmt_bytes(1536), "1.5 KiB");
    }
}
