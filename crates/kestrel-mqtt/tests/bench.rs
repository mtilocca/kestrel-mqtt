//! `kestrel bench` (the built binary) against a real `kestrel broker`:
//! each scenario for a couple of seconds, and the checks that make the
//! numbers trustworthy: counts add up, latency percentiles don't decrease,
//! the JSON has its schema, a broker that refuses connections is reported
//! instead of producing wrong numbers.
#![cfg(feature = "bench")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers; a panic is a test failure"
)]

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const KESTREL: &str = env!("CARGO_BIN_EXE_kestrel");

fn test_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("kestrel-bench-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A `kestrel` command without inherited `KESTREL_*` settings, with an empty
/// config and its own state directory.
fn kestrel(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(KESTREL);
    command.args(args);
    for (name, _) in std::env::vars() {
        if name.starts_with("KESTREL_") {
            command.env_remove(name);
        }
    }
    let empty = dir.join("empty.toml");
    std::fs::write(&empty, "").unwrap();
    command.env("KESTREL_CONFIG", empty);
    command.env("KESTREL_STATE_DIR", dir.join("state"));
    command
}

/// A broker with the benchmark settings (anonymous clients may use `bench/#`).
struct Broker {
    child: Child,
    plain: u16,
}

impl Broker {
    fn start(dir: &Path, limits: &str) -> Self {
        let tls = free_port();
        let plain = free_port();
        let config = dir.join("broker.toml");
        std::fs::write(
            &config,
            format!(
                "[listener]\nbind = \"127.0.0.1:{tls}\"\n\
                 [listener.plain]\nbind = \"127.0.0.1:{plain}\"\nallow_insecure_plain = true\n\
                 [limits]\nmax_connection_rate_per_ip = \"100000/1s\"\n{limits}\n\
                 [auth]\nallow_insecure_anonymous = true\n\
                 [acl]\nanonymous_roles = [\"bench\"]\n\
                 [[acl.role]]\nname = \"bench\"\nrules = [{{ allow = \"readwrite\", topic = \"bench/#\" }}]\n"
            ),
        )
        .unwrap();
        let child = kestrel(dir, &["broker", "-c", config.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn broker");
        // `Drop` kills the child if we panic below.
        let mut broker = Self { child, plain };
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", plain)).is_ok() {
                return broker;
            }
            assert!(
                broker.child.try_wait().unwrap().is_none(),
                "broker exited early"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("broker did not start listening");
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bench(dir: &Path, broker: &Broker, extra: &[&str]) -> Output {
    let port = broker.plain.to_string();
    let pid = broker.child.id().to_string();
    let mut args = vec![
        "bench",
        "--no-tls",
        "-H",
        "127.0.0.1",
        "-p",
        &port,
        "--broker-pid",
        &pid,
        "--duration",
        "2",
        "--warmup",
        "1",
        "--drain",
        "4",
        "--json",
    ];
    args.extend_from_slice(extra);
    kestrel(dir, &args).output().expect("run kestrel bench")
}

fn json(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "bench failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("bench prints JSON")
}

/// The checks every throughput run must pass. Returns the `throughput` object.
fn check_run(report: &Value, scenario: &str, qos: u8) -> Value {
    assert_eq!(report["schema"], "kestrel-bench/1");
    assert_eq!(report["config"]["scenario"], scenario);
    assert_eq!(report["config"]["qos"], qos);
    assert_eq!(report["target"]["tls"], false);
    let t = report["throughput"].clone();
    let sent = t["sent_messages"].as_u64().unwrap();
    let expected = t["expected_deliveries"].as_u64().unwrap();
    let received = t["received_messages"].as_u64().unwrap();
    assert!(sent > 0, "nothing sent: {report}");
    assert!(received > 0, "nothing received: {report}");
    assert!(expected >= sent, "expected < sent: {report}");
    assert_eq!(
        t["lost_messages"].as_u64().unwrap(),
        expected.saturating_sub(received)
    );
    if qos > 0 {
        // Reliable delivery on a healthy local broker: nothing lost, nothing refused.
        assert_eq!(received, expected, "QoS {qos} lost messages: {report}");
        assert_eq!(t["acked_messages"].as_u64().unwrap(), sent);
        assert_eq!(t["publish_refused"], 0);
    } else {
        assert!(received <= expected);
    }
    assert_eq!(t["duplicates"], 0, "{report}");
    assert_eq!(t["out_of_order"], 0, "{report}");
    assert_eq!(t["foreign_messages"], 0);
    // Latency percentiles never decrease, and there is one sample per delivery.
    let l = &t["latency"];
    let points: Vec<u64> = ["min_ns", "p50_ns", "p90_ns", "p99_ns", "p999_ns", "max_ns"]
        .iter()
        .map(|k| l[*k].as_u64().unwrap())
        .collect();
    assert!(points.windows(2).all(|w| w[0] <= w[1]), "{points:?}");
    assert_eq!(l["count"].as_u64().unwrap(), received);
    // The generator reported its own CPU, and the broker was sampled.
    assert!(report["generator"]["cpu_percent"].as_f64().unwrap() >= 0.0);
    assert!(
        report["broker"]["rss_bytes_peak"].as_u64().unwrap() > 0,
        "{report}"
    );
    t
}

#[test]
fn fanout_qos0_and_qos1() {
    let dir = test_dir("fanout");
    let broker = Broker::start(&dir, "");
    let report = json(&bench(
        &dir,
        &broker,
        &[
            "--scenario",
            "fanout",
            "--publishers",
            "2",
            "--subscribers",
            "3",
        ],
    ));
    let t = check_run(&report, "fanout", 0);
    // Every message goes to all 3 subscribers.
    assert_eq!(
        t["expected_deliveries"].as_u64().unwrap(),
        t["sent_messages"].as_u64().unwrap() * 3
    );

    let report = json(&bench(
        &dir,
        &broker,
        &[
            "--scenario",
            "fanout",
            "--publishers",
            "2",
            "--subscribers",
            "3",
            "--qos",
            "1",
            "--payload",
            "256",
        ],
    ));
    check_run(&report, "fanout", 1);
}

#[test]
fn fanin_qos0_and_qos1() {
    let dir = test_dir("fanin");
    let broker = Broker::start(&dir, "");
    let report = json(&bench(
        &dir,
        &broker,
        &["--scenario", "fanin", "--publishers", "3"],
    ));
    check_run(&report, "fanin", 0);
    let report = json(&bench(
        &dir,
        &broker,
        &["--scenario", "fanin", "--publishers", "3", "--qos", "1"],
    ));
    let t = check_run(&report, "fanin", 1);
    assert_eq!(t["expected_deliveries"], t["sent_messages"]);
}

#[test]
fn pair_qos0_and_qos1_with_a_rate() {
    let dir = test_dir("pair");
    let broker = Broker::start(&dir, "");
    let report = json(&bench(
        &dir,
        &broker,
        &[
            "--scenario",
            "pair",
            "--publishers",
            "2",
            "--subscribers",
            "2",
        ],
    ));
    check_run(&report, "pair", 0);
    // A paced run: 200 msg/s x 2 publishers x 2 s = about 800 messages.
    let report = json(&bench(
        &dir,
        &broker,
        &[
            "--scenario",
            "pair",
            "--publishers",
            "2",
            "--subscribers",
            "2",
            "--qos",
            "1",
            "--rate",
            "200",
        ],
    ));
    let t = check_run(&report, "pair", 1);
    let sent = t["sent_messages"].as_u64().unwrap();
    assert!((700..=900).contains(&sent), "paced run sent {sent}");
}

fn connections_only(dir: &Path, broker: &Broker, count: &str) -> Value {
    let port = broker.plain.to_string();
    let pid = broker.child.id().to_string();
    let out = kestrel(
        dir,
        &[
            "bench",
            "--no-tls",
            "-H",
            "127.0.0.1",
            "-p",
            &port,
            "--connections-only",
            "--connections",
            count,
            "--broker-pid",
            &pid,
            "--json",
        ],
    )
    .output()
    .unwrap();
    json(&out)
}

#[test]
fn connections_only_counts_connections() {
    let dir = test_dir("conns");
    let broker = Broker::start(&dir, "max_connections_per_ip = 100");
    let report = connections_only(&dir, &broker, "40");
    let c = &report["connections"];
    assert_eq!(c["established"], 40);
    assert_eq!(c["failed"], 0);
    assert!(c["connects_per_sec"].as_f64().unwrap() > 0.0);
    assert!(c["rss_after_bytes"].as_u64().unwrap() > 0);
    assert!(report["throughput"].is_null());
}

#[test]
fn connections_only_reports_the_per_ip_limit() {
    let dir = test_dir("conns-limit");
    // The broker's default: 32 connections per address.
    let broker = Broker::start(&dir, "");
    let report = connections_only(&dir, &broker, "40");
    assert_eq!(report["connections"]["established"], 32);
    assert_eq!(report["connections"]["failed"], 8);
    let warnings = report["warnings"].to_string();
    assert!(warnings.contains("max_connections_per_ip"), "{warnings}");
}

#[test]
fn refused_connections_are_reported_not_measured() {
    let dir = test_dir("refused");
    // Two connections per address: a 2 + 2 client run can't all connect.
    let broker = Broker::start(&dir, "max_connections_per_ip = 2");
    let out = bench(
        &dir,
        &broker,
        &[
            "--scenario",
            "pair",
            "--publishers",
            "2",
            "--subscribers",
            "2",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("refused or dropped"), "{stderr}");
    assert!(stderr.contains("max_connections_per_ip"), "{stderr}");
    assert!(stderr.contains("scripts/bench/README.md"), "{stderr}");
    // And no numbers on stdout.
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn bad_arguments_are_usage_errors() {
    let dir = test_dir("usage");
    // A payload too small for the header.
    let out = kestrel(&dir, &["bench", "--no-tls", "--payload", "8"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    // Latency against a broker that is not on this machine.
    let out = kestrel(&dir, &["bench", "--no-tls", "-H", "broker.example.invalid"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--no-latency"));
    // A pair needs equal numbers.
    let out = kestrel(
        &dir,
        &[
            "bench",
            "--no-tls",
            "-H",
            "127.0.0.1",
            "-p",
            "9",
            "--scenario",
            "pair",
            "--publishers",
            "2",
        ],
    )
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn table_and_csv_outputs() {
    let dir = test_dir("formats");
    let broker = Broker::start(&dir, "");
    let port = broker.plain.to_string();
    let base = [
        "bench",
        "--no-tls",
        "-H",
        "127.0.0.1",
        "-p",
        &port,
        "--duration",
        "1",
        "--warmup",
        "0",
        "--drain",
        "2",
    ];
    let table = kestrel(&dir, &base).output().unwrap();
    let text = String::from_utf8_lossy(&table.stdout);
    assert!(
        table.status.success(),
        "{}",
        String::from_utf8_lossy(&table.stderr)
    );
    assert!(
        text.contains("latency") && text.contains("generator CPU"),
        "{text}"
    );
    let mut csv = base.to_vec();
    csv.push("--csv");
    let csv = kestrel(&dir, &csv).output().unwrap();
    let lines: Vec<String> = String::from_utf8_lossy(&csv.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0].split(',').count(), lines[1].split(',').count());
}
