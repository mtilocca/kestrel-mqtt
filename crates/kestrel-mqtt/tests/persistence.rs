//! Persistence across restarts against the real `kestrel broker` binary
//! (ADR-084, ADR-086): start it, do things over a plain MQTT listener, stop it
//! (SIGTERM or `kill -9`), start it again on the same state directory, and
//! look at what survived.
//!
//! Like `admin.rs`, the broker gets a `[listener.plain]` so the tests can
//! speak MQTT with a few lines of blocking code. Every test has its own
//! temporary directory and picks free ports.

#![cfg(feature = "persistence")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::assert_is_empty,
    reason = "integration-test helpers; a panic is a test failure"
)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use kestrel_codec::{
    Connect, Disconnect, Packet, PacketId, Password, Publish, QoS, ReasonCode, Subscribe,
    SubscribeProperties, Subscription, SubscriptionOptions, Will, WillProperties, decode, encode,
};
use kestrel_topic::{TopicFilter, TopicName};

const KESTREL: &str = env!("CARGO_BIN_EXE_kestrel");
const PASSWORD: &str = "correct-horse-battery";

const ACL: &str = r#"
[[role]]
name = "device"
rules = [{ allow = "readwrite", topic = "devices/%u/#" }, { allow = "readwrite", topic = "retained/#" }]

[[user]]
name = "dev1"
roles = ["device"]

[[user]]
name = "ops"
roles = ["admin"]
"#;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A scratch directory with a password file, an ACL and a state directory;
/// removed at the end of the test. Brokers started in it share its state.
struct Env {
    dir: PathBuf,
}

impl Env {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("kestrel-persist-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("acl.toml"), ACL).unwrap();
        for user in ["dev1", "ops"] {
            add_user(&dir, user);
        }
        Self { dir }
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state")
    }

    fn file(&self) -> PathBuf {
        self.state().join("kestrel.redb")
    }

    /// Starts a broker; `extra` is appended to the config (tables!).
    fn start(&self, extra: &str) -> Broker {
        self.try_start(extra)
            .unwrap_or_else(|log| panic!("broker did not start:\n{log}"))
    }

    /// Like `start`, but `Err(log)` if it exits before listening.
    fn try_start(&self, extra: &str) -> Result<Broker, String> {
        let address = format!("127.0.0.1:{}", free_port());
        let config = format!(
            "state_dir = \"{dir}/state\"\n\
             [listener]\nbind = \"127.0.0.1:{tls}\"\n\
             [listener.plain]\nbind = \"{address}\"\nallow_insecure_plain = true\n\
             [limits]\nmax_connection_rate_per_ip = \"1000/1s\"\nmax_connections_per_ip = 100\n\
             [auth]\npassword_file = \"{dir}/passwd\"\n\
             [acl]\nfile = \"{dir}/acl.toml\"\n{extra}",
            dir = self.dir.display(),
            tls = free_port(),
        );
        std::fs::write(self.dir.join("kestrel.toml"), config).unwrap();
        let mut child = Command::new(KESTREL)
            .args(["broker", "-c"])
            .arg(self.dir.join("kestrel.toml"))
            .env_remove("KESTREL_CONFIG")
            .env_remove("KESTREL_LOG")
            .env_remove("KESTREL_STATE_DIR")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn broker");
        let log = Arc::new(Mutex::new(String::new()));
        let mut stderr = child.stderr.take().unwrap();
        let sink = Arc::clone(&log);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = stderr.read(&mut chunk) {
                sink.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&chunk[..n]));
            }
        });
        let mut broker = Broker {
            child,
            address,
            log,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect(&broker.address).is_err() {
            if broker.child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
                // Give the log thread a moment to read the last lines.
                std::thread::sleep(Duration::from_millis(200));
                return Err(broker.log());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(broker)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn add_user(dir: &Path, user: &str) {
    let mut child = Command::new(KESTREL)
        .args(["admin", "passwd", "add", user, "--password-stdin"])
        .args(["--memory-kib", "64", "--iterations", "1", "--file"])
        .arg(dir.join("passwd"))
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn admin passwd");
    writeln!(child.stdin.take().unwrap(), "{PASSWORD}").unwrap();
    assert!(child.wait().unwrap().success());
}

struct Broker {
    child: Child,
    address: String,
    log: Arc<Mutex<String>>,
}

impl Broker {
    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    /// SIGTERM, and wait for the process to leave (a graceful shutdown).
    fn stop(mut self) -> ExitStatus {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "no exit:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `kill -9`: no chance to flush anything.
    fn crash(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Client {
    stream: TcpStream,
    buffer: BytesMut,
    next_id: u16,
}

fn connect_packet(id: &str, user: &str) -> Connect {
    let mut connect = Connect::new(id, 60);
    connect.username = Some(user.to_owned());
    connect.password = Some(Password::new(PASSWORD.as_bytes().to_vec()));
    connect
}

/// A persistent session (Clean Start 0, Session Expiry `secs`).
fn session_packet(id: &str, clean_start: bool, secs: u32) -> Connect {
    let mut connect = connect_packet(id, "dev1");
    connect.clean_start = clean_start;
    connect.properties.session_expiry_interval = Some(secs);
    connect
}

impl Client {
    /// The client, and whether CONNACK said Session Present.
    fn connect_with(broker: &Broker, connect: Connect) -> (Self, bool) {
        let mut client = Self {
            stream: TcpStream::connect(&broker.address).unwrap(),
            buffer: BytesMut::new(),
            next_id: 0,
        };
        client.send(&Packet::Connect(Box::new(connect)));
        match client.read() {
            Some(Packet::ConnAck(c)) => {
                assert_eq!(c.reason_code, ReasonCode::Success);
                (client, c.session_present)
            }
            other => panic!("expected CONNACK, got {other:?}"),
        }
    }

    fn connect(broker: &Broker, id: &str, user: &str) -> Self {
        Self::connect_with(broker, connect_packet(id, user)).0
    }

    fn send(&mut self, packet: &Packet) {
        let mut out = BytesMut::new();
        encode(packet, &mut out).unwrap();
        self.stream.write_all(&out).unwrap();
    }

    fn read(&mut self) -> Option<Packet> {
        self.read_within(Duration::from_secs(5))
    }

    fn read_within(&mut self, wait: Duration) -> Option<Packet> {
        self.stream.set_read_timeout(Some(wait)).unwrap();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(packet) = decode(&mut self.buffer, 1 << 20).unwrap() {
                return Some(packet);
            }
            let n = self.stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            self.buffer.extend_from_slice(&chunk[..n]);
        }
    }

    /// Publishes at QoS 1 and waits for the PUBACK.
    fn publish(&mut self, topic: &str, payload: &[u8], retain: bool) {
        let mut publish = Publish::new(TopicName::parse(topic).unwrap(), Bytes::new());
        publish.payload = Bytes::copy_from_slice(payload);
        publish.retain = retain;
        self.next_id += 1;
        publish.qos = QoS::AtLeastOnce;
        publish.packet_id = PacketId::new(self.next_id);
        self.send(&Packet::Publish(publish));
        match self.read() {
            Some(Packet::PubAck(ack)) => assert_eq!(ack.reason_code, ReasonCode::Success),
            other => panic!("expected PUBACK, got {other:?}"),
        }
    }

    fn subscribe(&mut self, filter: &str, qos: QoS) {
        self.next_id += 1;
        self.send(&Packet::Subscribe(Subscribe {
            packet_id: PacketId::new(self.next_id).unwrap(),
            properties: SubscribeProperties::default(),
            subscriptions: vec![Subscription {
                filter: TopicFilter::parse(filter).unwrap(),
                options: SubscriptionOptions {
                    max_qos: qos,
                    ..SubscriptionOptions::default()
                },
            }],
        }));
        match self.read() {
            Some(Packet::SubAck(ack)) => assert!(ack.reason_codes[0] as u8 <= 2),
            other => panic!("expected SUBACK, got {other:?}"),
        }
    }

    /// Every PUBLISH arriving until `quiet` passes without one, as
    /// `(topic, payload)`; QoS 1 ones are acknowledged.
    fn published(&mut self, quiet: Duration) -> Vec<(String, Vec<u8>)> {
        let mut seen = Vec::new();
        while let Some(packet) = self.read_within(quiet) {
            if let Packet::Publish(p) = packet {
                if let (QoS::AtLeastOnce, Some(id)) = (p.qos, p.packet_id) {
                    self.send(&Packet::PubAck(kestrel_codec::PublishAck::new(id)));
                }
                seen.push((p.topic.unwrap().as_str().to_owned(), p.payload.to_vec()));
            }
        }
        seen
    }

    fn close(mut self) {
        self.send(&Packet::Disconnect(Disconnect {
            reason_code: ReasonCode::Success,
            properties: kestrel_codec::DisconnectProperties::default(),
        }));
    }
}

/// Waits until `path` exists and has some content, or fails.
fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::metadata(path).map_or(true, |m| m.len() == 0) {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `[persistence]` with a short flush interval, so tests don't wait long.
const FAST: &str = "[persistence]\nflush_interval = \"100ms\"\n";

#[test]
fn retained_message_survives_a_graceful_restart() {
    let env = Env::new("retained");
    let broker = env.start(FAST);
    let mut dev = Client::connect(&broker, "dev-a", "dev1");
    dev.publish("retained/greeting", b"hello", true);
    dev.publish("retained/gone", b"temporary", true);
    dev.publish("retained/gone", b"", true); // deleted again
    dev.close();
    assert!(broker.stop().success());
    assert!(env.file().exists());

    let broker = env.start(FAST);
    let mut reader = Client::connect(&broker, "reader", "dev1");
    reader.subscribe("retained/#", QoS::AtMostOnce);
    assert_eq!(
        reader.published(Duration::from_millis(500)),
        [("retained/greeting".to_owned(), b"hello".to_vec())],
        "the retained message is back, the deleted one is not"
    );
    assert!(broker.log().contains("persistence: on"), "{}", broker.log());
}

#[test]
fn retained_message_survives_kill_9_after_a_flush() {
    let env = Env::new("retained-kill");
    let broker = env.start(FAST);
    let mut dev = Client::connect(&broker, "dev-a", "dev1");
    dev.publish("retained/state", b"on", true);
    std::thread::sleep(Duration::from_millis(600)); // well past one flush
    broker.crash();
    drop(dev);

    let broker = env.start(FAST);
    let mut reader = Client::connect(&broker, "reader", "dev1");
    reader.subscribe("retained/#", QoS::AtMostOnce);
    assert_eq!(
        reader.published(Duration::from_millis(500)),
        [("retained/state".to_owned(), b"on".to_vec())]
    );
}

#[test]
fn persistent_session_and_its_queued_qos1_message_survive() {
    let env = Env::new("session");
    let broker = env.start(FAST);
    // A persistent session with a QoS 1 subscription, then offline.
    let (mut sleeper, present) =
        Client::connect_with(&broker, session_packet("sleeper", true, 600));
    assert!(!present);
    sleeper.subscribe("devices/dev1/cmd", QoS::AtLeastOnce);
    sleeper.close();
    // Something is published for it while it is away.
    let mut other = Client::connect(&broker, "other", "dev1");
    other.publish("devices/dev1/cmd", b"reboot", false);
    other.publish("devices/dev1/cmd", b"update", false);
    std::thread::sleep(Duration::from_millis(600));
    broker.crash(); // no graceful flush: what's on disk is what the interval wrote
    drop(other);

    let broker = env.start(FAST);
    let (mut back, present) = Client::connect_with(&broker, session_packet("sleeper", false, 600));
    assert!(present, "the session was restored");
    let got = back.published(Duration::from_millis(500));
    assert_eq!(
        got,
        [
            ("devices/dev1/cmd".to_owned(), b"reboot".to_vec()),
            ("devices/dev1/cmd".to_owned(), b"update".to_vec()),
        ],
        "queued messages, in order"
    );
    // The subscription came back too: a new message reaches it.
    let mut other = Client::connect(&broker, "other", "dev1");
    other.publish("devices/dev1/cmd", b"live", false);
    assert_eq!(
        back.published(Duration::from_millis(500)),
        [("devices/dev1/cmd".to_owned(), b"live".to_vec())]
    );
}

#[test]
fn a_session_that_expired_while_the_broker_was_down_is_gone() {
    let env = Env::new("expired");
    let broker = env.start(FAST);
    let (mut c, _) = Client::connect_with(&broker, session_packet("short", true, 1));
    c.subscribe("devices/dev1/cmd", QoS::AtLeastOnce);
    c.close();
    std::thread::sleep(Duration::from_millis(300));
    assert!(broker.stop().success());
    std::thread::sleep(Duration::from_millis(2500)); // longer than its 1 s expiry

    let broker = env.start(FAST);
    let (_c, present) = Client::connect_with(&broker, session_packet("short", false, 1));
    assert!(!present, "the downtime counted against the session");
}

#[test]
fn a_delayed_will_fires_after_the_restart() {
    let env = Env::new("will");
    let broker = env.start(FAST);
    let mut connect = session_packet("mortal", true, 60);
    connect.will = Some(Will {
        topic: TopicName::parse("devices/dev1/status").unwrap(),
        payload: Bytes::from_static(b"gone"),
        qos: QoS::AtMostOnce,
        retain: false,
        properties: WillProperties {
            will_delay_interval: Some(4),
            ..WillProperties::default()
        },
    });
    let (mortal, _) = Client::connect_with(&broker, connect);
    drop(mortal); // closed without DISCONNECT: the Will is scheduled, 4 s
    std::thread::sleep(Duration::from_millis(500));
    assert!(broker.stop().success());

    let broker = env.start(FAST);
    let mut watcher = Client::connect(&broker, "watcher", "dev1");
    watcher.subscribe("devices/dev1/status", QoS::AtMostOnce);
    // Due about 4 s after the disconnect, less what the restart took.
    let got = watcher.read_within(Duration::from_secs(8));
    match got {
        Some(Packet::Publish(p)) => assert_eq!(&p.payload[..], b"gone"),
        other => panic!("expected the Will, got {other:?}\n{}", broker.log()),
    }
}

#[test]
fn a_corrupt_file_is_moved_aside_and_the_broker_starts_empty() {
    let env = Env::new("corrupt");
    std::fs::create_dir_all(env.state()).unwrap();
    std::fs::write(env.file(), vec![0xAB; 20_000]).unwrap();
    let broker = env.start(FAST);
    assert!(broker.log().contains("moved aside"), "{}", broker.log());
    let aside: Vec<_> = std::fs::read_dir(env.state())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("kestrel.redb.corrupt-")
        })
        .collect();
    assert_eq!(aside.len(), 1);
    // It works, and writes a fresh file.
    let mut dev = Client::connect(&broker, "dev-a", "dev1");
    dev.publish("retained/x", b"1", true);
    wait_for_file(&env.file());
    drop(broker);

    // `on_corrupt = "fail"` refuses instead, and leaves the file alone.
    std::fs::write(env.file(), vec![0xCD; 20_000]).unwrap();
    let err = env
        .try_start("[persistence]\non_corrupt = \"fail\"\n")
        .err()
        .expect("the broker must not start");
    assert!(err.contains("persistence.on_corrupt"), "{err}");
    assert_eq!(std::fs::read(env.file()).unwrap(), vec![0xCD; 20_000]);
}

#[test]
fn a_file_of_a_newer_format_is_refused() {
    let env = Env::new("newer");
    std::fs::create_dir_all(env.state()).unwrap();
    {
        let db = redb::Database::create(env.file()).unwrap();
        let txn = db.begin_write().unwrap();
        {
            let meta: redb::TableDefinition<&str, u64> = redb::TableDefinition::new("meta");
            txn.open_table(meta)
                .unwrap()
                .insert("format", 999u64)
                .unwrap();
        }
        txn.commit().unwrap();
    }
    let err = env.try_start("").err().expect("the broker must not start");
    assert!(err.contains("newer"), "{err}");
    // Left as it was: still format 999 (opening a redb file may touch its
    // header flags, so the bytes themselves are not compared).
    {
        let db = redb::Database::open(env.file()).unwrap();
        let meta: redb::TableDefinition<&str, u64> = redb::TableDefinition::new("meta");
        let txn = redb::ReadableDatabase::begin_read(&db).unwrap();
        let table = txn.open_table(meta).unwrap();
        let format = redb::ReadableTable::get(&table, "format").unwrap();
        assert_eq!(format.unwrap().value(), 999);
    }
    // Not even `on_corrupt = "move-aside"` touches it.
    assert!(
        env.state()
            .read_dir()
            .unwrap()
            .flatten()
            .all(|e| { !e.file_name().to_string_lossy().contains("corrupt") })
    );
}

#[test]
fn max_bytes_stops_storing_without_stopping_the_broker() {
    let env = Env::new("cap");
    let config = "[persistence]\nflush_interval = \"100ms\"\nmax_bytes = \"1MiB\"\n\
                  [sys]\ninterval = \"1s\"\n";
    let broker = env.start(config);
    let mut dev = Client::connect(&broker, "dev-a", "dev1");
    // ~1.6 MiB of retained messages in 8 topics, a flush apart.
    let big = vec![b'x'; 200 * 1024];
    for i in 0..8 {
        dev.publish(&format!("retained/big{i}"), &big, true);
        std::thread::sleep(Duration::from_millis(250));
    }
    // Still serving, from memory.
    let mut reader = Client::connect(&broker, "reader", "dev1");
    reader.subscribe("retained/big7", QoS::AtMostOnce);
    let got = reader.published(Duration::from_millis(500));
    assert_eq!(
        got.len(),
        1,
        "the newest retained message is served from memory"
    );
    assert_eq!(got[0].1.len(), big.len());

    // The counters say what happened.
    let mut ops = Client::connect(&broker, "ops", "ops");
    ops.subscribe("$SYS/kestrel/persistence/#", QoS::AtMostOnce);
    // `$SYS` keeps coming every second: take the retained five and stop.
    let mut stats = std::collections::HashMap::new();
    while stats.len() < 5 {
        match ops.read_within(Duration::from_secs(3)) {
            Some(Packet::Publish(p)) => {
                stats.insert(
                    p.topic.unwrap().as_str().to_owned(),
                    String::from_utf8(p.payload.to_vec()).unwrap(),
                );
            }
            other => panic!("expected $SYS statistics, got {other:?} after {stats:?}"),
        }
    }
    let value = |name: &str| -> u64 {
        stats[&format!("$SYS/kestrel/persistence/{name}")]
            .parse()
            .unwrap()
    };
    assert_eq!(value("enabled"), 1);
    assert!(value("dropped_total") > 0, "{stats:?}");
    assert_eq!(value("errors_total"), 0, "{stats:?}");
    assert!(value("bytes") > 0);
    assert!(
        broker.log().contains("persistence.max_bytes"),
        "{}",
        broker.log()
    );
}

#[test]
fn disabled_persistence_writes_no_file_and_forgets_everything() {
    let env = Env::new("off");
    let config = "[persistence]\nenabled = false\n";
    let broker = env.start(config);
    let mut dev = Client::connect(&broker, "dev-a", "dev1");
    dev.publish("retained/state", b"on", true);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!env.file().exists());
    dev.close();
    assert!(broker.stop().success());
    assert!(!env.file().exists());

    let broker = env.start(config);
    let mut reader = Client::connect(&broker, "reader", "dev1");
    reader.subscribe("retained/#", QoS::AtMostOnce);
    assert!(reader.published(Duration::from_millis(500)).is_empty());
}

#[cfg(unix)]
#[test]
fn the_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new("mode");
    let broker = env.start(FAST);
    wait_for_file(&env.file());
    let mode = std::fs::metadata(env.file()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    drop(broker);
}
