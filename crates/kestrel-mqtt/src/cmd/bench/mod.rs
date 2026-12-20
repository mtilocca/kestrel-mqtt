//! `kestrel bench`: a load generator that measures a broker (Kestrel or any
//! other MQTT 5 broker) the same way every time (ADR-090..093).
//!
//! ```text
//! kestrel bench --no-tls -p 1883 --scenario fanout --publishers 4 --subscribers 8 \
//!               --payload 64 --qos 1 --duration 20 --warmup 3 --broker-pid 1234 --json
//! kestrel bench --no-tls -p 1883 --connections-only --connections 1000
//! ```
//!
//! How a run goes:
//!
//! ```text
//!   connect subscribers + publishers ─► subscribe ─► [warm-up | measured window] ─► drain ─► report
//!                                                      publishers send, subscribers count
//! ```
//!
//! * Every payload carries its send time (ns on one monotonic clock) and a
//!   publisher number and sequence, so a subscriber can compute latency,
//!   loss, duplicates and reordering without talking to the publishers.
//!   Publishers and subscribers live in this one process, so there is one
//!   clock and no synchronisation problem (the price: the generator's own
//!   CPU is shared with the broker when both run on one machine, and we
//!   report it).
//! * A message counts if it was *sent* inside the measured window, wherever
//!   it arrives (a short drain period after the window lets late ones land).
//! * With `--rate`, the send time stamped in a message is the time it was
//!   *due*, not the time we managed to send it. If the broker (or we) fall
//!   behind, the waiting time shows up as latency instead of being hidden
//!   (this avoids "coordinated omission").
//! * Without `--rate` the generator sends as fast as the in-flight window
//!   allows (a closed loop). Latency then includes the queueing caused by
//!   running at saturation: read it as "latency under full load", and use
//!   `--rate` for latency at a realistic load.

// The numbers here are statistics: counts and nanoseconds converted to
// floating point for rates and percentages, where a rounding error in the
// 15th digit is irrelevant, and sizes that are far below 2^32.
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    reason = "statistics code: approximate floating-point rates and small sizes"
)]

mod hist;
mod payload;
mod report;
mod sample;
mod scenario;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, anyhow, bail};
use bytes::Bytes;
use clap::Args;
use kestrel_broker::control::Stats;
use kestrel_client::{
    AsyncClient, ClientError, ClientOptions, Messages, OutgoingMessage, PendingPublish, QoS,
    Subscription, SubscriptionOptions, TopicFilter, TopicName, Transport,
};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use self::hist::Histogram;
use self::payload::{MIN_PAYLOAD, Stamp};
use self::report::{
    BrokerProcess, BrokerStats, Config, Connections, Generator, Latency, Report, StatsDelta,
    Target, Throughput,
};
use self::scenario::Scenario;
use super::admin_remote;
use super::conn::{self, SecurityArgs, Target as ConnTarget, parse_qos, usage};

/// How many connections are opened at the same time (stays below the
/// broker's default `max_handshaking` of 100).
const CONNECT_PARALLELISM: usize = 50;
/// A subscriber with nothing new for this long, after the publishers have
/// finished, is done.
const IDLE_DONE: Duration = Duration::from_millis(500);
/// With QoS 1/2 and no `--rate`, publishers pause when this many messages are
/// undelivered: under the broker's per-client outbox (1000 messages by
/// default), so a closed-loop run measures throughput, not overflow.
const DEFAULT_OUTSTANDING: u64 = 500;
/// Settle time between "all connected" and the start of sending.
const SETTLE: Duration = Duration::from_millis(300);

/// Measure a broker's throughput, latency and connection handling.
#[derive(Debug, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent command-line switch"
)]
pub struct BenchArgs {
    /// Broker host name or IP address.
    #[arg(short = 'H', long, default_value = "localhost")]
    host: String,
    /// Broker port (default 8883, or 1883 with `--no-tls`).
    #[arg(short = 'p', long)]
    port: Option<u16>,
    #[command(flatten)]
    security: SecurityArgs,

    /// Traffic shape: `fanout` (every subscriber gets every message),
    /// `fanin` (a topic per publisher, one wildcard subscriber) or `pair`
    /// (publisher i to subscriber i).
    #[arg(long, value_enum, default_value_t = Scenario::Fanout)]
    scenario: Scenario,
    /// Number of publishing clients.
    #[arg(long, default_value_t = 1, value_name = "N")]
    publishers: usize,
    /// Number of subscribing clients.
    #[arg(long, default_value_t = 1, value_name = "M")]
    subscribers: usize,
    /// Payload size in bytes (at least 16: it carries the send time).
    #[arg(long, default_value_t = 64, value_name = "BYTES")]
    payload: usize,
    /// Quality of service of publishers and subscriptions: 0, 1 or 2.
    #[arg(short = 'q', long, default_value = "0", value_parser = parse_qos)]
    qos: QoS,
    /// Messages per second *per publisher*; 0 sends as fast as the broker
    /// lets it (closed loop, QoS 1/2 limited by `--window`).
    #[arg(long, default_value_t = 0, value_name = "MSGS_PER_SEC")]
    rate: u64,
    /// Measured seconds.
    #[arg(long, default_value_t = 10, value_name = "SECONDS")]
    duration: u64,
    /// Seconds of traffic before the measurement starts (not counted).
    #[arg(long, default_value_t = 2, value_name = "SECONDS")]
    warmup: u64,
    /// Number of topics (fanout: publishers share them; fanin: default one
    /// per publisher; pair: always one per pair). 0 = the scenario's default.
    #[arg(long, default_value_t = 0, value_name = "K")]
    topics: usize,
    /// QoS 1/2 messages each publisher keeps in flight.
    #[arg(long, default_value_t = 32, value_name = "N")]
    window: usize,
    /// With no `--rate`: pause the publishers while more than this many
    /// messages are undelivered (end-to-end flow control; 0 = never pause).
    /// Default 500 for QoS 1/2, off for QoS 0, where loss is the result.
    #[arg(long, value_name = "N")]
    outstanding: Option<u64>,
    /// Seconds to wait for late messages after the last publish.
    #[arg(long, default_value_t = 5, value_name = "SECONDS")]
    drain: u64,

    /// Only open connections and report the connect rate and the broker's
    /// memory per connection (each does CONNECT and one SUBSCRIBE).
    #[arg(long)]
    connections_only: bool,
    /// How many connections `--connections-only` opens.
    #[arg(long, default_value_t = 1000, value_name = "C")]
    connections: usize,

    /// Process id of the broker on this machine: its CPU and memory are
    /// sampled once a second.
    #[arg(long, value_name = "PID")]
    broker_pid: Option<u32>,
    /// Don't read `kestrel admin stats` before and after.
    #[arg(long)]
    no_admin_stats: bool,
    /// Don't measure latency. Required for a broker on another machine:
    /// the numbers would then contain the network, which this tool doesn't
    /// claim to measure.
    #[arg(long)]
    no_latency: bool,
    /// Worker threads of the load generator (0 = one per CPU).
    #[arg(long, default_value_t = 0, value_name = "N")]
    threads: usize,
    /// Free text stored in the output (e.g. `kestrel-256M-tls`).
    #[arg(long)]
    label: Option<String>,
    /// Print the result as JSON (schema `kestrel-bench/1`) instead of a table.
    #[arg(long, conflicts_with = "csv")]
    json: bool,
    /// Print the result as a CSV header and one row instead of a table.
    #[arg(long)]
    csv: bool,
    /// Also append the result as one CSV row to this file (the header is
    /// written when the file is new), whatever the output format.
    #[arg(long, value_name = "FILE")]
    csv_out: Option<PathBuf>,
}

/// Runs `kestrel bench`.
pub fn run(args: BenchArgs) -> ExitCode {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if args.threads > 0 {
        builder.worker_threads(args.threads);
    }
    match builder.build() {
        Ok(runtime) => conn::run_on(&runtime, "bench", execute(args)),
        Err(err) => {
            eprintln!("kestrel bench: cannot start the async runtime: {err}");
            ExitCode::from(1)
        }
    }
}

// --- the benchmark clock ------------------------------------------------------

/// Nanoseconds since the first call: one monotonic clock for every task.
fn now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

async fn sleep_until_ns(deadline: u64) {
    let now = now_ns();
    if deadline > now {
        tokio::time::sleep(Duration::from_nanos(deadline - now)).await;
    }
}

// --- connecting ------------------------------------------------------------------

/// Everything needed to open one more connection.
struct Link {
    host: String,
    port: u16,
    transport: Transport,
    username: Option<String>,
    password: Option<Bytes>,
    expected_ca: Option<String>,
    window: usize,
}

type Connected = (AsyncClient, Messages);

impl Link {
    async fn connect(&self, client_id: String) -> Result<Connected, ClientError> {
        let mut options = ClientOptions::new(client_id);
        options.username.clone_from(&self.username);
        options.password.clone_from(&self.password);
        // Let the broker send us more than the default 32 unacknowledged
        // QoS 1/2 messages, and keep as many of our own in flight as asked.
        options.receive_maximum = 256;
        options.max_inflight = u16::try_from(self.window).unwrap_or(u16::MAX);
        AsyncClient::connect_with((self.host.as_str(), self.port), &self.transport, options).await
    }

    /// Turns a failed connection into a message for people.
    fn explain(&self, err: ClientError) -> anyhow::Error {
        conn::explain(
            err,
            &ConnTarget {
                host: &self.host,
                port: self.port,
                expected_ca: self.expected_ca.as_deref(),
                other_address: "-H 127.0.0.1",
            },
        )
    }
}

/// One connection attempt: the result, and how long it took.
struct Attempt {
    result: Result<Connected, ClientError>,
    elapsed_ns: u64,
}

/// Opens one connection per id, `CONNECT_PARALLELISM` at a time; the results
/// come back in the order of `ids`.
async fn connect_many(link: &Arc<Link>, ids: Vec<String>) -> Vec<Attempt> {
    let gate = Arc::new(Semaphore::new(CONNECT_PARALLELISM));
    let mut tasks = JoinSet::new();
    for (index, id) in ids.into_iter().enumerate() {
        let (link, gate) = (Arc::clone(link), Arc::clone(&gate));
        tasks.spawn(async move {
            // A closed semaphore can't happen (we hold it); treat it as a failure anyway.
            let _permit = gate.acquire().await;
            let started = now_ns();
            let result = link.connect(id).await;
            (
                index,
                Attempt {
                    result,
                    elapsed_ns: now_ns() - started,
                },
            )
        });
    }
    let mut done = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok(item) = joined {
            done.push(item);
        }
    }
    done.sort_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, attempt)| attempt).collect()
}

/// The message for connections the broker did not accept.
fn refused_message(failed: usize, total: usize, first: &ClientError) -> String {
    let mut text = format!(
        "the broker refused or dropped {failed} of {total} connections (first error: {first}). \
         Raise `max_connections_per_ip` / `max_connection_rate_per_ip` (and `max_connections`) in the \
         broker's config; see scripts/bench/README.md"
    );
    if first.to_string().contains("Too many open files") {
        text.push_str(
            ". This machine ran out of file descriptors first: raise the limit with `ulimit -n 65536`",
        );
    }
    text
}

/// Closes connections politely, without waiting long for stragglers.
async fn close_all(clients: Vec<AsyncClient>) {
    let mut tasks = JoinSet::new();
    for client in clients {
        tasks.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(2), client.disconnect()).await;
        });
    }
    while tasks.join_next().await.is_some() {}
}

// --- publishers ------------------------------------------------------------------------

struct PubJob {
    id: u32,
    client: AsyncClient,
    topic: TopicName,
    qos: QoS,
    filler: Arc<Vec<u8>>,
    /// Nanoseconds between messages; 0 = as fast as possible.
    interval_ns: u64,
    window: usize,
    t0: u64,
    warmup_end: u64,
    end: u64,
    /// Stop sending while more than this many messages are undelivered
    /// (0 = no limit).
    outstanding_limit: u64,
    control: Arc<Control>,
}

#[derive(Debug, Default)]
struct PubOutcome {
    sent_messages: u64,
    sent_bytes: u64,
    acked: u64,
    refused: u64,
    error: Option<String>,
}

/// Records the outcome of one acknowledged (or refused) QoS 1/2 publish.
async fn settle(pending: PendingPublish, in_window: bool, out: &mut PubOutcome) {
    match pending.wait().await {
        Ok(_) => out.acked += u64::from(in_window),
        Err(ClientError::PublishRefused(_)) => out.refused += u64::from(in_window),
        Err(err) => {
            out.error.get_or_insert_with(|| err.to_string());
        }
    }
}

async fn publisher(job: PubJob) -> (PubOutcome, AsyncClient) {
    let mut out = PubOutcome::default();
    let mut in_flight: VecDeque<(PendingPublish, bool)> = VecDeque::with_capacity(job.window);
    sleep_until_ns(job.t0).await;
    let mut seq: u32 = 0;
    loop {
        // The stamp: when this message is due (paced) or when we send it.
        let stamp_ns = if job.interval_ns > 0 {
            let due = job.t0 + u64::from(seq) * job.interval_ns;
            sleep_until_ns(due).await;
            due
        } else {
            now_ns()
        };
        if job.outstanding_limit > 0 {
            // Closed loop with end-to-end flow control: wait until the
            // subscribers have caught up (a lossless QoS only; see ADR-091).
            while job.control.outstanding(job.id as usize) > job.outstanding_limit
                && now_ns() < job.end
            {
                tokio::time::sleep(Duration::from_micros(100)).await;
            }
        }
        let stamp_ns = if job.interval_ns == 0 {
            now_ns()
        } else {
            stamp_ns
        };
        if stamp_ns >= job.end || out.error.is_some() {
            break;
        }
        let stamp = Stamp {
            sent_ns: stamp_ns,
            publisher: job.id,
            seq,
        };
        let mut message =
            OutgoingMessage::new(job.topic.clone(), payload::encode(stamp, &job.filler));
        message.qos = job.qos;
        let in_window = stamp_ns >= job.warmup_end;
        // Honour the in-flight window: wait for the oldest acknowledgement.
        while in_flight.len() >= job.window {
            if let Some((pending, was_in_window)) = in_flight.pop_front() {
                settle(pending, was_in_window, &mut out).await;
            }
        }
        match job.client.publish_start(message).await {
            Ok(pending) => {
                // QoS 0 has nothing to wait for: dropping the handle is fine.
                if job.qos != QoS::AtMostOnce {
                    in_flight.push_back((pending, in_window));
                }
            }
            Err(err) => {
                out.error = Some(err.to_string());
                break;
            }
        }
        if let Some(counter) = job.control.sent.get(job.id as usize) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        if in_window {
            out.sent_messages += 1;
            out.sent_bytes += (MIN_PAYLOAD + job.filler.len()) as u64;
        }
        seq = seq.wrapping_add(1);
    }
    // Wait for the acknowledgements still on their way (not forever).
    let rest = async {
        while let Some((pending, was_in_window)) = in_flight.pop_front() {
            settle(pending, was_in_window, &mut out).await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), rest).await;
    (out, job.client)
}

// --- subscribers -------------------------------------------------------------------------

/// Shared between the coordinator, the publishers and the subscribers.
struct Control {
    /// 0 until the publishers are done, then the latest time (ns) to keep listening.
    drain_until_ns: AtomicU64,
    /// Messages published so far, per publisher (warm-up included).
    sent: Vec<AtomicU64>,
    /// Deliveries received so far, per subscriber (warm-up included);
    /// `u64::MAX` once that subscriber's connection has ended.
    received: Vec<AtomicU64>,
    /// Publisher i feeds subscriber i only (the `pair` scenario).
    paired: bool,
}

impl Control {
    fn new(publishers: usize, subscribers: usize, paired: bool) -> Self {
        let counters = |n: usize| (0..n).map(|_| AtomicU64::new(0)).collect();
        Self {
            drain_until_ns: AtomicU64::new(0),
            sent: counters(publishers),
            received: counters(subscribers),
            paired,
        }
    }

    /// How far the slowest subscriber that publisher `publisher` feeds is
    /// behind, in messages: the publishers' end-to-end flow control
    /// (`--outstanding`). Subscribers that are gone don't count.
    fn outstanding(&self, publisher: usize) -> u64 {
        let load = |c: &AtomicU64| c.load(Ordering::Relaxed);
        if self.paired {
            let sent = self.sent.get(publisher).map_or(0, load);
            let got = self.received.get(publisher).map_or(u64::MAX, load);
            return if got == u64::MAX {
                0
            } else {
                sent.saturating_sub(got)
            };
        }
        // Everyone receives everything: compare with the slowest subscriber.
        let sent: u64 = self.sent.iter().map(load).sum();
        let slowest = self.received.iter().map(load).min().unwrap_or(u64::MAX);
        if slowest == u64::MAX {
            0
        } else {
            sent.saturating_sub(slowest)
        }
    }
}

struct SubJob {
    index: usize,
    client: AsyncClient,
    messages: Messages,
    control: Arc<Control>,
    publishers: usize,
    warmup_end: u64,
    end: u64,
    latency: bool,
    /// Count deliveries for the publishers' flow control.
    track_received: bool,
}

#[derive(Default)]
struct SubOutcome {
    received: u64,
    received_bytes: u64,
    duplicates: u64,
    out_of_order: u64,
    foreign: u64,
    ended_early: bool,
    /// Why the connection ended, if it did before the run was over.
    end_reason: Option<String>,
    latency: Histogram,
}

async fn subscriber(job: SubJob) -> (SubOutcome, Option<AsyncClient>) {
    let SubJob {
        index,
        client,
        mut messages,
        control,
        publishers,
        warmup_end,
        end,
        latency,
        track_received,
    } = job;
    let mut out = SubOutcome::default();
    // The last sequence number seen from each publisher (-1 = none yet).
    let mut last_seq = vec![-1i64; publishers];
    let mut last_arrival = now_ns();
    loop {
        let received = tokio::time::timeout(Duration::from_millis(100), messages.recv()).await;
        let now = now_ns();
        let drain_until = control.drain_until_ns.load(Ordering::Relaxed);
        match received {
            Ok(Some(message)) => {
                last_arrival = now;
                if track_received && let Some(counter) = control.received.get(index) {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                let Some(stamp) = payload::decode(&message.payload) else {
                    out.foreign += 1;
                    continue;
                };
                // Order bookkeeping uses every message from our publishers.
                let Some(last) = last_seq.get_mut(stamp.publisher as usize) else {
                    out.foreign += 1;
                    continue;
                };
                let seq = i64::from(stamp.seq);
                match seq.cmp(last) {
                    std::cmp::Ordering::Equal => out.duplicates += 1,
                    std::cmp::Ordering::Less => out.out_of_order += 1,
                    std::cmp::Ordering::Greater => *last = seq,
                }
                // Only messages sent inside the measured window are counted.
                if stamp.sent_ns >= warmup_end && stamp.sent_ns < end {
                    out.received += 1;
                    out.received_bytes += message.payload.len() as u64;
                    if latency {
                        out.latency.record(now.saturating_sub(stamp.sent_ns));
                    }
                }
                if drain_until != 0 && now >= drain_until {
                    break;
                }
            }
            Ok(None) => {
                // The connection ended. After the run that is normal.
                out.ended_early = drain_until == 0;
                // `closed` says why (the broker's DISCONNECT reason, an I/O error...).
                let reason = match client.closed().await {
                    Ok(()) => "closed".to_owned(),
                    Err(err) => err.to_string(),
                };
                out.end_reason = Some(reason);
                if let Some(counter) = control.received.get(index) {
                    counter.store(u64::MAX, Ordering::Relaxed);
                }
                return (out, None);
            }
            Err(_timeout) => {
                let idle = Duration::from_nanos(now.saturating_sub(last_arrival));
                if drain_until != 0 && (now >= drain_until || idle >= IDLE_DONE) {
                    break;
                }
            }
        }
    }
    (out, Some(client))
}

// --- sampling the broker and ourselves ---------------------------------------------------------

async fn read_process(pid: u32) -> Option<sample::Sample> {
    tokio::task::spawn_blocking(move || sample::read(pid))
        .await
        .ok()
        .flatten()
}

/// Broker statistics through `$CONTROL`, if we have admin credentials. `Ok(None)`
/// when it is not worth trying (no credentials: a failed login would only count
/// against us at the broker).
async fn read_stats(
    args: &BenchArgs,
    port: u16,
    has_credentials: bool,
) -> anyhow::Result<Option<Stats>> {
    if args.no_admin_stats || !has_credentials {
        return Ok(None);
    }
    let fetch = admin_remote::fetch_stats(&args.host, port, &args.security, 3);
    match tokio::time::timeout(Duration::from_secs(5), fetch).await {
        Ok(Ok(stats)) => Ok(Some(stats)),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(anyhow!("timed out")),
    }
}

/// CPU percent of one core between two samples taken `secs` apart.
fn cpu_percent(from: Option<sample::Sample>, to: Option<sample::Sample>, secs: f64) -> Option<f64> {
    let (from, to) = (from?, to?);
    (secs > 0.0).then(|| (to.cpu_secs - from.cpu_secs).max(0.0) / secs * 100.0)
}

// --- the command ----------------------------------------------------------------------------------

#[allow(
    clippy::too_many_lines,
    reason = "one linear story: set up, run, report"
)]
async fn execute(args: BenchArgs) -> anyhow::Result<()> {
    let _ = now_ns(); // start the clock
    validate(&args)?;
    let resolved = args
        .security
        .resolve(&args.host, &|name| std::env::var(name).ok())?;
    let port = args.port.unwrap_or_else(|| args.security.default_port());
    let tls = matches!(resolved.transport, Transport::Tls { .. });
    let has_credentials = resolved.username.is_some();
    let link = Arc::new(Link {
        host: args.host.clone(),
        port,
        transport: resolved.transport,
        username: resolved.username,
        password: resolved.password,
        expected_ca: resolved.expected_ca,
        window: args.window,
    });
    let started_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let run_id = format!("{:x}{:x}", std::process::id(), started_unix & 0xffff);

    let mut warnings = Vec::new();
    let stats_before = match read_stats(&args, port, has_credentials).await {
        Ok(stats) => stats,
        Err(err) => {
            warnings.push(format!("broker statistics are not available ({err:#})"));
            None
        }
    };

    let mut report = Report {
        schema: report::SCHEMA,
        kestrel_version: env!("CARGO_PKG_VERSION"),
        label: args.label.clone(),
        started_unix,
        target: Target {
            host: args.host.clone(),
            port,
            tls,
        },
        config: Config {
            scenario: if args.connections_only {
                "connections".to_owned()
            } else {
                args.scenario.name().to_owned()
            },
            publishers: if args.connections_only {
                0
            } else {
                args.publishers
            },
            subscribers: if args.connections_only {
                0
            } else {
                args.subscribers
            },
            payload_bytes: args.payload,
            qos: qos_number(args.qos),
            rate_per_publisher: args.rate,
            duration_secs: args.duration,
            warmup_secs: args.warmup,
            topics: args.topics,
            window: args.window,
            outstanding_limit: 0,
            latency_measured: !args.no_latency && !args.connections_only,
        },
        throughput: None,
        connections: None,
        generator: Generator {
            cpu_percent: None,
            cpus: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            worker_threads: if args.threads > 0 {
                args.threads
            } else {
                std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
            },
        },
        broker: None,
        broker_stats: None,
        warnings,
    };

    if args.connections_only {
        run_connections(&args, &link, &run_id, &mut report).await?;
    } else {
        run_throughput(&args, &link, &run_id, &mut report).await?;
    }

    // Statistics after the run (the broker's own counters).
    if let Some(before) = stats_before {
        match read_stats(&args, port, has_credentials).await {
            Ok(Some(after)) => {
                let delta = StatsDelta::between(&before, &after);
                report.broker_stats = Some(BrokerStats {
                    before,
                    after,
                    delta,
                });
            }
            Ok(None) => {}
            Err(err) => report
                .warnings
                .push(format!("broker statistics after the run failed ({err:#})")),
        }
    }

    if let Some(path) = &args.csv_out {
        append_csv(path, &report).with_context(|| format!("cannot write {}", path.display()))?;
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).context("serialise the result")?
        );
    } else if args.csv {
        println!("{}\n{}", report::CSV_HEADER, report::csv_row(&report));
    } else {
        print!("{}", report::table(&report));
    }
    Ok(())
}

/// Appends one CSV row to `path`, with the header first if the file is new.
fn append_csv(path: &std::path::Path, report: &Report) -> std::io::Result<()> {
    use std::io::Write as _;
    let new = std::fs::metadata(path).map_or(true, |m| m.len() == 0);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if new {
        writeln!(file, "{}", report::CSV_HEADER)?;
    }
    writeln!(file, "{}", report::csv_row(report))
}

fn qos_number(qos: QoS) -> u8 {
    match qos {
        QoS::AtMostOnce => 0,
        QoS::AtLeastOnce => 1,
        QoS::ExactlyOnce => 2,
    }
}

fn validate(args: &BenchArgs) -> anyhow::Result<()> {
    if args.payload < MIN_PAYLOAD {
        return Err(usage(format!(
            "--payload must be at least {MIN_PAYLOAD} bytes (the header)"
        )));
    }
    if args.window == 0 || args.window > 65_535 {
        return Err(usage("--window must be between 1 and 65535"));
    }
    if !args.connections_only {
        if args.duration == 0 {
            return Err(usage("--duration must be at least 1 second"));
        }
        if args.publishers == 0 || args.subscribers == 0 {
            return Err(usage("--publishers and --subscribers must be at least 1"));
        }
        if args.rate > 1_000_000_000 {
            return Err(usage(
                "--rate is messages per second per publisher, at most 1000000000",
            ));
        }
        // Publishers and subscribers share one clock only if they are in this
        // process, which they always are; but a broker on another machine
        // adds a network we don't claim to measure (ADR-091).
        if !args.no_latency && !conn::is_loopback(&args.host) {
            return Err(usage(
                "latency is only measured against a broker on this machine (the number would \
                 contain the network). Pass --no-latency for a remote broker",
            ));
        }
    } else if args.connections == 0 {
        return Err(usage("--connections must be at least 1"));
    }
    Ok(())
}

/// Opens everything, runs the traffic, fills in the throughput part of the report.
#[allow(
    clippy::too_many_lines,
    reason = "one linear story: connect, run, collect"
)]
async fn run_throughput(
    args: &BenchArgs,
    link: &Arc<Link>,
    run_id: &str,
    report: &mut Report,
) -> anyhow::Result<()> {
    let prefix = format!("bench/{run_id}");
    let plan = scenario::plan(
        args.scenario,
        args.publishers,
        args.subscribers,
        args.topics,
        &prefix,
    )
    .map_err(usage)?;

    // 1. Connect everyone: subscribers first, so nothing is published unheard.
    let ids: Vec<String> = (0..args.subscribers)
        .map(|i| format!("bench-{run_id}-s{i}"))
        .chain((0..args.publishers).map(|i| format!("bench-{run_id}-p{i}")))
        .collect();
    let total = ids.len();
    let attempts = connect_many(link, ids).await;
    let mut connected = Vec::new();
    let mut failed = 0usize;
    let mut first_error: Option<ClientError> = None;
    for attempt in attempts {
        match attempt.result {
            Ok(pair) => connected.push(pair),
            Err(err) => {
                failed += 1;
                first_error.get_or_insert(err);
            }
        }
    }
    if let Some(first) = first_error {
        let established = connected.len();
        close_all(connected.into_iter().map(|(client, _)| client).collect()).await;
        // Nothing connected at all: the plain reason (not running, wrong CA...).
        if established == 0 {
            return Err(link.explain(first));
        }
        bail!(refused_message(failed, total, &first));
    }

    // 2. Subscribe.
    let mut clients = connected.into_iter();
    let mut subscribers = Vec::new();
    for filters in &plan.subscribe_filters {
        let (client, messages) = clients
            .next()
            .context("a subscriber connection is missing")?;
        let subscriptions = filters
            .iter()
            .map(|f| {
                Ok(Subscription {
                    filter: TopicFilter::parse(f).map_err(|e| anyhow!("{f}: {e}"))?,
                    options: SubscriptionOptions {
                        max_qos: args.qos,
                        ..SubscriptionOptions::default()
                    },
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let codes = client.subscribe(subscriptions).await?;
        if let Some(code) = codes.iter().find(|c| c.is_error()) {
            bail!(
                "the broker refused a subscription ({code:?}): does the user have read access to `bench/#`? (see scripts/bench/README.md)"
            );
        }
        subscribers.push((client, messages));
    }
    let publisher_clients: Vec<AsyncClient> = clients.map(|(client, _messages)| client).collect();

    // 3. The schedule: everything starts at t0.
    let t0 = now_ns() + u64::try_from(SETTLE.as_nanos()).unwrap_or(0);
    let warmup_end = t0 + args.warmup * 1_000_000_000;
    let end = warmup_end + args.duration * 1_000_000_000;
    let control = Arc::new(Control::new(
        args.publishers,
        args.subscribers,
        args.scenario == Scenario::Pair,
    ));
    let filler = Arc::new(payload::filler(args.payload));

    // End-to-end flow control for lossless closed-loop runs (ADR-091).
    let outstanding_limit =
        args.outstanding
            .unwrap_or(if args.rate == 0 && args.qos != QoS::AtMostOnce {
                DEFAULT_OUTSTANDING
            } else {
                0
            });
    report.config.outstanding_limit = outstanding_limit;
    let mut sub_tasks = JoinSet::new();
    for (index, (client, messages)) in subscribers.into_iter().enumerate() {
        sub_tasks.spawn(subscriber(SubJob {
            client,
            messages,
            control: Arc::clone(&control),
            publishers: args.publishers,
            warmup_end,
            end,
            latency: !args.no_latency,
            track_received: outstanding_limit > 0,
            index,
        }));
    }
    let mut pub_tasks = JoinSet::new();
    for (i, client) in publisher_clients.into_iter().enumerate() {
        let topic = plan
            .publish_topics
            .get(i)
            .context("a publisher topic is missing")?;
        pub_tasks.spawn(publisher(PubJob {
            id: u32::try_from(i).unwrap_or(u32::MAX),
            client,
            topic: TopicName::parse(topic).map_err(|e| anyhow!("{topic}: {e}"))?,
            qos: args.qos,
            filler: Arc::clone(&filler),
            interval_ns: 1_000_000_000_u64.checked_div(args.rate).unwrap_or(0),
            window: args.window,
            t0,
            warmup_end,
            end,
            outstanding_limit,
            control: Arc::clone(&control),
        }));
    }

    // 4. Sample CPU and memory over the measured window.
    sleep_until_ns(warmup_end).await;
    let own_pid = std::process::id();
    let gen_start = read_process(own_pid).await;
    let broker_start = match args.broker_pid {
        Some(pid) => read_process(pid).await,
        None => None,
    };
    let mut rss_samples: Vec<u64> = broker_start.iter().map(|s| s.rss_bytes).collect();
    let window_started = now_ns();
    while now_ns() + 1_000_000_000 <= end {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Some(pid) = args.broker_pid
            && let Some(s) = read_process(pid).await
        {
            rss_samples.push(s.rss_bytes);
        }
    }
    sleep_until_ns(end).await;
    let window_secs = (now_ns() - window_started) as f64 / 1e9;
    let gen_end = read_process(own_pid).await;
    let broker_end = match args.broker_pid {
        Some(pid) => read_process(pid).await,
        None => None,
    };
    if let Some(s) = &broker_end {
        rss_samples.push(s.rss_bytes);
    }

    // 5. Publishers finish, then the subscribers get a drain period.
    let mut sent = PubOutcome::default();
    let mut publishers_done = Vec::new();
    let mut errors = Vec::new();
    while let Some(joined) = pub_tasks.join_next().await {
        match joined {
            Ok((out, client)) => {
                sent.sent_messages += out.sent_messages;
                sent.sent_bytes += out.sent_bytes;
                sent.acked += out.acked;
                sent.refused += out.refused;
                if let Some(e) = out.error {
                    errors.push(format!("a publisher stopped: {e}"));
                }
                publishers_done.push(client);
            }
            Err(err) => errors.push(format!("a publisher task failed: {err}")),
        }
    }
    control
        .drain_until_ns
        .store(now_ns() + args.drain * 1_000_000_000, Ordering::Relaxed);
    let mut recv = SubOutcome::default();
    let mut subscribers_done = Vec::new();
    let mut dropped_connections = errors.len() as u64;
    while let Some(joined) = sub_tasks.join_next().await {
        match joined {
            Ok((out, client)) => {
                recv.received += out.received;
                recv.received_bytes += out.received_bytes;
                recv.duplicates += out.duplicates;
                recv.out_of_order += out.out_of_order;
                recv.foreign += out.foreign;
                recv.latency.merge(&out.latency);
                dropped_connections += u64::from(out.ended_early);
                if let (true, Some(reason)) = (out.ended_early, &out.end_reason) {
                    errors.push(format!("a subscriber connection ended: {reason}"));
                }
                subscribers_done.extend(client);
            }
            Err(err) => errors.push(format!("a subscriber task failed: {err}")),
        }
    }
    close_all(
        publishers_done
            .into_iter()
            .chain(subscribers_done)
            .collect(),
    )
    .await;

    // 6. The numbers.
    let secs = args.duration as f64;
    let expected = sent.sent_messages * plan.deliveries_per_message;
    let lost = expected.saturating_sub(recv.received);
    let latency = if args.no_latency {
        None
    } else {
        Latency::from_histogram(&recv.latency)
    };
    report.throughput = Some(Throughput {
        sent_messages: sent.sent_messages,
        sent_bytes: sent.sent_bytes,
        sent_per_sec: sent.sent_messages as f64 / secs,
        sent_bytes_per_sec: sent.sent_bytes as f64 / secs,
        acked_messages: sent.acked,
        publish_refused: sent.refused,
        expected_deliveries: expected,
        received_messages: recv.received,
        received_bytes: recv.received_bytes,
        received_per_sec: recv.received as f64 / secs,
        received_bytes_per_sec: recv.received_bytes as f64 / secs,
        lost_messages: lost,
        loss_percent: if expected == 0 {
            0.0
        } else {
            lost as f64 / expected as f64 * 100.0
        },
        duplicates: recv.duplicates,
        out_of_order: recv.out_of_order,
        foreign_messages: recv.foreign,
        dropped_connections,
        latency,
    });
    report.generator.cpu_percent = cpu_percent(gen_start, gen_end, window_secs);
    if let Some(pid) = args.broker_pid {
        if rss_samples.is_empty() {
            report.warnings.push(format!(
                "cannot read process {pid} (wrong pid, or not on this machine)"
            ));
        } else {
            report.broker = Some(BrokerProcess {
                pid,
                cpu_percent_avg: cpu_percent(broker_start, broker_end, window_secs),
                rss_bytes_peak: rss_samples.iter().copied().max().unwrap_or(0),
                rss_bytes_avg: rss_samples.iter().sum::<u64>() / rss_samples.len() as u64,
                samples: rss_samples.len(),
            });
        }
    }
    report.warnings.extend(errors);
    add_warnings(args, report, sent.sent_messages);
    Ok(())
}

/// Honest caveats the numbers come with.
fn add_warnings(args: &BenchArgs, report: &mut Report, sent: u64) {
    let cpus = report.generator.cpus as f64;
    if let Some(cpu) = report.generator.cpu_percent {
        if cpu / 100.0 >= 0.75 * cpus {
            report.warnings.push(format!(
                "the load generator used {cpu:.0} % of one core on a {}-CPU machine: it may be the limit, not the broker",
                report.generator.cpus
            ));
        }
        if let Some(broker_cpu) = report.broker.as_ref().and_then(|b| b.cpu_percent_avg)
            && cpu > broker_cpu * 1.5
            && cpu > 90.0
        {
            report.warnings.push(format!(
                "the load generator ({cpu:.0} %) works harder than the broker ({broker_cpu:.0} %): add CPUs or --threads, or this run measures the generator"
            ));
        }
    }
    if args.rate > 0 {
        let target = args.rate as f64 * args.publishers as f64 * args.duration as f64;
        if (sent as f64) < target * 0.95 {
            report.warnings.push(format!(
                "could not keep up with the requested rate: sent {sent} of {target:.0} messages (the generator or the broker is saturated; latency includes the delay)"
            ));
        }
    } else if !args.no_latency {
        report.warnings.push(
            "rate 0 is a closed loop at full speed: latency includes queueing (up to the in-flight window and --outstanding messages); use --rate for latency at a fixed load".to_owned(),
        );
    }
    if let Some(t) = &report.throughput {
        if t.dropped_connections > 0 {
            report.warnings.push(format!(
                "{} connections ended during the run: the numbers are incomplete",
                t.dropped_connections
            ));
        }
        if t.foreign_messages > 0 {
            report.warnings.push(format!(
                "{} messages without our header arrived (another client on bench/#?)",
                t.foreign_messages
            ));
        }
    }
}

/// Opens many connections and measures the rate and the broker's memory.
async fn run_connections(
    args: &BenchArgs,
    link: &Arc<Link>,
    run_id: &str,
    report: &mut Report,
) -> anyhow::Result<()> {
    let own_pid = std::process::id();
    let rss_before = broker_rss(args, link).await;
    let gen_start = read_process(own_pid).await;
    let ids: Vec<String> = (0..args.connections)
        .map(|i| format!("bench-{run_id}-c{i}"))
        .collect();
    let started = now_ns();
    let attempts = connect_many(link, ids).await;
    let connect_secs = (now_ns() - started) as f64 / 1e9;
    let gen_end = read_process(own_pid).await;

    let mut latency = Histogram::new();
    let mut clients = Vec::new();
    let mut failed = 0usize;
    let mut first_error: Option<ClientError> = None;
    for attempt in attempts {
        match attempt.result {
            Ok((client, messages)) => {
                latency.record(attempt.elapsed_ns);
                clients.push((client, messages));
            }
            Err(err) => {
                failed += 1;
                first_error.get_or_insert(err);
            }
        }
    }
    if clients.is_empty()
        && let Some(first) = first_error.take()
    {
        return Err(link.explain(first));
    }
    // A subscription each: what a real device holds, and proof the
    // connection works end to end (the client has no explicit PING call).
    let mut subscribed = 0usize;
    for (i, (client, _messages)) in clients.iter().enumerate() {
        let filter =
            TopicFilter::parse(&format!("bench/{run_id}/c{i}")).map_err(|e| anyhow!("{e}"))?;
        let subscription = Subscription {
            filter,
            options: SubscriptionOptions::default(),
        };
        if client
            .subscribe(vec![subscription])
            .await
            .is_ok_and(|codes| codes.iter().all(|c| !c.is_error()))
        {
            subscribed += 1;
        }
    }
    // Give the broker a moment to settle before reading its memory.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let rss_after = broker_rss(args, link).await;
    let established = clients.len();
    let per_connection = match (rss_before, rss_after) {
        (Some(before), Some(after)) if established > 0 => {
            Some(after.saturating_sub(before) / established as u64)
        }
        _ => None,
    };
    report.connections = Some(Connections {
        requested: args.connections,
        established,
        failed,
        connect_secs,
        connects_per_sec: established as f64 / connect_secs.max(1e-9),
        connect_latency: Latency::from_histogram(&latency),
        rss_before_bytes: rss_before,
        rss_after_bytes: rss_after,
        rss_per_connection_bytes: per_connection,
    });
    report.generator.cpu_percent = cpu_percent(gen_start, gen_end, connect_secs);
    if subscribed < established {
        report.warnings.push(format!(
            "{} connections could not subscribe",
            established - subscribed
        ));
    }
    if let Some(first) = first_error {
        report
            .warnings
            .push(refused_message(failed, args.connections, &first));
    }
    close_all(clients.into_iter().map(|(client, _)| client).collect()).await;
    Ok(())
}

/// The broker's resident memory: from its process if `--broker-pid` is given,
/// else from `kestrel admin stats`.
async fn broker_rss(args: &BenchArgs, link: &Arc<Link>) -> Option<u64> {
    if let Some(pid) = args.broker_pid {
        return read_process(pid).await.map(|s| s.rss_bytes);
    }
    let stats = read_stats(args, link.port, link.username.is_some())
        .await
        .ok()??;
    (stats.memory_rss_bytes > 0).then_some(stats.memory_rss_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_message_names_the_limits() {
        let text = refused_message(3, 10, &ClientError::ConnectionClosed);
        assert!(text.contains("refused or dropped 3 of 10"), "{text}");
        assert!(text.contains("max_connections_per_ip"), "{text}");
        assert!(text.contains("scripts/bench/README.md"), "{text}");
        let text = refused_message(
            1,
            2,
            &ClientError::Io("Too many open files (os error 24)".into()),
        );
        assert!(text.contains("ulimit -n"), "{text}");
    }

    #[test]
    fn cpu_percent_is_cpu_seconds_over_wall_seconds() {
        let a = sample::Sample {
            cpu_secs: 1.0,
            rss_bytes: 0,
        };
        let b = sample::Sample {
            cpu_secs: 3.0,
            rss_bytes: 0,
        };
        assert_eq!(cpu_percent(Some(a), Some(b), 4.0), Some(50.0));
        assert_eq!(cpu_percent(None, Some(b), 4.0), None);
    }

    #[test]
    fn the_clock_only_goes_forward() {
        let a = now_ns();
        let b = now_ns();
        assert!(b >= a);
    }
}
