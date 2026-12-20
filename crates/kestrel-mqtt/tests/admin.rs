//! `$CONTROL`, `$SYS` and metrics against the real `kestrel broker`
//! (ADR-080, ADR-081): a password file, an `acl.file`, real MQTT packets.
//!
//! Like `broker_cli.rs`, the broker gets a `[listener.plain]` so the tests can
//! speak MQTT with a few lines of blocking code; authentication and the ACL
//! are the same as on the TLS listener (the e2e suite covers TLS).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration-test helpers; a panic is a test failure"
)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use kestrel_codec::{
    Connect, Packet, PacketId, Password, Publish, PublishAck, QoS, ReasonCode, Subscribe,
    SubscribeProperties, Subscription, SubscriptionOptions, Will, WillProperties, decode, encode,
};
use kestrel_topic::{TopicFilter, TopicName};
use serde_json::{Value, json};

const KESTREL: &str = env!("CARGO_BIN_EXE_kestrel");
const PASSWORD: &str = "correct-horse-battery";

const ACL: &str = r##"
[[role]]
name = "device"
rules = [{ allow = "readwrite", topic = "devices/%u/#" }]

[[role]]
name = "watcher"
rules = [{ allow = "read", topic = "#" }]

[[role]]
name = "monitor"
rules = [{ allow = "read", topic = "$SYS/kestrel/#" }]

[[role]]
name = "kicker"
rules = [{ allow = "write", topic = "$CONTROL/kestrel/v1/clients/#" }]

[[user]]
name = "ops"
roles = ["admin"]

[[user]]
name = "dev1"
roles = ["device", "watcher"]

[[user]]
name = "grafana"
roles = ["monitor"]

[[user]]
name = "helpdesk"
roles = ["kicker"]
"##;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The broker, its files and everything it logs.
struct Broker {
    child: Child,
    address: String,
    dir: PathBuf,
    log: Arc<Mutex<String>>,
}

impl Broker {
    fn start(name: &str, extra: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("kestrel-admin-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("acl.toml"), ACL).unwrap();
        for user in ["ops", "dev1", "grafana", "helpdesk"] {
            add_user(&dir, user);
        }
        let address = format!("127.0.0.1:{}", free_port());
        let config = format!(
            "state_dir = \"{dir}/state\"\n\
             [listener]\nbind = \"127.0.0.1:{tls}\"\n\
             [listener.plain]\nbind = \"{address}\"\nallow_insecure_plain = true\n\
             [limits]\nmax_connection_rate_per_ip = \"1000/1s\"\nmax_connections_per_ip = 100\n\
             [auth]\npassword_file = \"{dir}/passwd\"\n\
             [acl]\nfile = \"{dir}/acl.toml\"\n{extra}",
            dir = dir.display(),
            tls = free_port(),
        );
        std::fs::write(dir.join("kestrel.toml"), config).unwrap();
        let mut child = Command::new(KESTREL)
            .args(["broker", "-c"])
            .arg(dir.join("kestrel.toml"))
            .env_remove("KESTREL_CONFIG")
            .env_remove("KESTREL_LOG")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn broker");
        // Read the log as it comes, so the pipe never fills up.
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
        let mut broker = Self {
            child,
            address,
            dir,
            log,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect(&broker.address).is_err() {
            assert!(
                broker.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
                "broker did not start: {}",
                broker.log.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        broker
    }

    fn wait_for_log(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.log.lock().unwrap().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "no {needle:?} in the log:\n{}",
                self.log.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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

/// One MQTT connection with its read buffer.
struct Client {
    stream: TcpStream,
    buffer: BytesMut,
    id: String,
    next_id: u16,
}

fn connect_packet(id: &str, user: &str, password: &str) -> Connect {
    let mut connect = Connect::new(id, 60);
    connect.username = Some(user.to_owned());
    connect.password = Some(Password::new(password.as_bytes().to_vec()));
    connect
}

impl Client {
    /// Sends `connect`; the client and the CONNACK reason.
    fn try_connect(broker: &Broker, connect: Connect) -> (Self, ReasonCode) {
        let id = connect.client_id.clone();
        let mut client = Self {
            stream: TcpStream::connect(&broker.address).unwrap(),
            buffer: BytesMut::new(),
            id,
            next_id: 0,
        };
        client.send(&Packet::Connect(Box::new(connect)));
        let reason = match client.read() {
            Some(Packet::ConnAck(c)) => c.reason_code,
            other => panic!("expected CONNACK, got {other:?}"),
        };
        (client, reason)
    }

    fn connect_with(broker: &Broker, connect: Connect) -> Self {
        let (client, reason) = Self::try_connect(broker, connect);
        assert_eq!(reason, ReasonCode::Success);
        client
    }

    fn connect(broker: &Broker, id: &str, user: &str) -> Self {
        Self::connect_with(broker, connect_packet(id, user, PASSWORD))
    }

    fn send(&mut self, packet: &Packet) {
        let mut out = BytesMut::new();
        encode(packet, &mut out).unwrap();
        self.stream.write_all(&out).unwrap();
    }

    /// The next packet; `None` on close or after 5 s of silence.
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

    fn publish(&mut self, topic: &str, payload: &str) -> Publish {
        let mut publish = Publish::new(TopicName::parse(topic).unwrap(), Bytes::new());
        publish.payload = Bytes::copy_from_slice(payload.as_bytes());
        self.next_id += 1;
        publish.qos = QoS::AtLeastOnce;
        publish.packet_id = PacketId::new(self.next_id);
        publish
    }

    /// Publishes at QoS 1; the PUBACK reason.
    fn puback(&mut self, publish: Publish) -> ReasonCode {
        self.send(&Packet::Publish(publish));
        match self.read() {
            Some(Packet::PubAck(ack)) => ack.reason_code,
            other => panic!("expected PUBACK, got {other:?}"),
        }
    }

    /// A `$CONTROL` request with this connection's reply topic.
    fn request(&mut self, command: &str, payload: &str) -> Publish {
        let mut publish = self.publish(&format!("$CONTROL/kestrel/v1/{command}"), payload);
        publish.properties.response_topic =
            Some(TopicName::parse(&format!("$CONTROL/kestrel/v1/reply/{}", self.id)).unwrap());
        publish.properties.correlation_data = Some(Bytes::from_static(b"42"));
        publish
    }

    /// Runs a command: PUBACK, then the reply on the reply topic.
    fn command(&mut self, command: &str, payload: &Value) -> Value {
        let request = self.request(command, &payload.to_string());
        assert_eq!(self.puback(request), ReasonCode::Success, "{command}");
        self.reply()
    }

    fn reply(&mut self) -> Value {
        match self.read() {
            Some(Packet::Publish(p)) => {
                assert_eq!(
                    p.topic.as_ref().map(TopicName::as_str),
                    Some(format!("$CONTROL/kestrel/v1/reply/{}", self.id).as_str())
                );
                assert_eq!(p.properties.correlation_data.as_deref(), Some(&b"42"[..]));
                serde_json::from_slice(&p.payload).unwrap()
            }
            other => panic!("expected the reply, got {other:?}"),
        }
    }

    /// SUBSCRIBE; the reason code.
    fn subscribe(&mut self, filter: &str) -> ReasonCode {
        self.next_id += 1;
        self.send(&Packet::Subscribe(Subscribe {
            packet_id: PacketId::new(self.next_id).unwrap(),
            properties: SubscribeProperties::default(),
            subscriptions: vec![Subscription {
                filter: TopicFilter::parse(filter).unwrap(),
                options: SubscriptionOptions::default(),
            }],
        }));
        match self.read() {
            Some(Packet::SubAck(ack)) => ack.reason_codes[0],
            other => panic!("expected SUBACK, got {other:?}"),
        }
    }

    /// Every PUBLISH arriving until `quiet` passes without one.
    fn published(&mut self, quiet: Duration) -> Vec<(String, String)> {
        let mut seen = Vec::new();
        while let Some(packet) = self.read_within(quiet) {
            if let Packet::Publish(p) = packet {
                seen.push((
                    p.topic.unwrap().as_str().to_owned(),
                    String::from_utf8_lossy(&p.payload).into_owned(),
                ));
            }
            if seen.len() > 200 {
                break;
            }
        }
        seen
    }

    fn disconnect_reason(&mut self) -> ReasonCode {
        loop {
            match self.read() {
                Some(Packet::Disconnect(d)) => return d.reason_code,
                Some(_) => {}
                None => panic!("closed without DISCONNECT"),
            }
        }
    }
}

fn names(reply: &Value, key: &str) -> Vec<String> {
    reply["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item[key].as_str().unwrap().to_owned())
        .collect()
}

fn code(reply: &Value) -> &str {
    assert_eq!(reply["ok"], false, "{reply}");
    reply["error"]["code"].as_str().unwrap()
}

const OK: &str = r#"{"ok":true}"#;

fn assert_ok(reply: &Value) {
    assert_eq!(reply.to_string(), OK);
}

#[test]
fn clients_and_sessions() {
    let broker = Broker::start("clients", "");
    let mut ops = Client::connect(&broker, "ops", "ops");
    // A persistent session with a subscription, and a plain client.
    let mut persistent = connect_packet("dev-b", "dev1", PASSWORD);
    persistent.properties.session_expiry_interval = Some(600);
    let mut b = Client::connect_with(&broker, persistent.clone());
    assert_eq!(b.subscribe("devices/dev1/cmd"), ReasonCode::Success);
    let mut a = Client::connect(&broker, "dev-a", "dev1");

    // Pages, sorted by client id.
    let first = ops.command("clients/list", &json!({"limit": 2}));
    assert_eq!(names(&first, "client_id"), ["dev-a", "dev-b"]);
    assert_eq!(first["data"]["next"], "dev-b");
    let b_info = &first["data"]["items"][1];
    assert_eq!(b_info["username"], "dev1");
    assert_eq!(b_info["subscriptions"], 1);
    assert!(b_info["peer"].as_str().unwrap().starts_with("127.0.0.1:"));
    let rest = ops.command("clients/list", &json!({"limit": 2, "after": "dev-b"}));
    assert_eq!(names(&rest, "client_id"), ["ops"]);
    assert_eq!(rest["data"].get("next"), None);

    // Kick: the target gets 0x98; its session stays.
    assert_ok(&ops.command("clients/kick", &json!({"client_id": "dev-b"})));
    assert_eq!(b.disconnect_reason(), ReasonCode::AdministrativeAction);
    // It counts as connected until its connection has wound down (it closes
    // gracefully, waiting up to 1 s for the client).
    drop(b);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let again = ops.command("clients/kick", &json!({"client_id": "dev-b"}));
        if again["ok"] == false {
            assert_eq!(code(&again), "not_found");
            break;
        }
        assert!(Instant::now() < deadline, "still connected");
        std::thread::sleep(Duration::from_millis(50));
    }
    let sessions = ops.command("sessions/list", &json!({}));
    assert_eq!(names(&sessions, "client_id"), ["dev-a", "dev-b", "ops"]);
    assert_eq!(sessions["data"]["items"][1]["connected"], false);
    assert_eq!(sessions["data"]["items"][1]["expiry_secs"], 600);

    // Deleting the offline session: a reconnect starts fresh.
    assert_ok(&ops.command("sessions/delete", &json!({"client_id": "dev-b"})));
    assert_eq!(
        code(&ops.command("sessions/delete", &json!({"client_id": "dev-b"}))),
        "not_found"
    );
    persistent.clean_start = false;
    let mut again = Client::try_connect(&broker, persistent);
    assert_eq!(again.1, ReasonCode::Success);
    let sessions = ops.command("sessions/list", &json!({}));
    assert_eq!(sessions["data"]["items"][1]["subscriptions"], 0);

    // Deleting a connected client's session disconnects it and publishes
    // its Will, delayed or not.
    let mut watcher = Client::connect(&broker, "watch", "dev1");
    assert_eq!(
        watcher.subscribe("devices/dev1/status"),
        ReasonCode::Success
    );
    let mut with_will = connect_packet("dev-w", "dev1", PASSWORD);
    with_will.properties.session_expiry_interval = Some(600);
    with_will.will = Some(Will {
        topic: TopicName::parse("devices/dev1/status").unwrap(),
        payload: Bytes::from_static(b"gone"),
        qos: QoS::AtMostOnce,
        retain: false,
        properties: WillProperties {
            will_delay_interval: Some(300),
            ..WillProperties::default()
        },
    });
    let mut w = Client::connect_with(&broker, with_will);
    assert_ok(&ops.command("sessions/delete", &json!({"client_id": "dev-w"})));
    assert_eq!(w.disconnect_reason(), ReasonCode::AdministrativeAction);
    drop(w); // the Will goes out once the connection has wound down
    assert_eq!(
        watcher.published(Duration::from_millis(500)),
        [("devices/dev1/status".to_owned(), "gone".to_owned())]
    );

    // Kicking yourself: the answer first, then the DISCONNECT.
    assert_ok(&ops.command("clients/kick", &json!({"client_id": "ops"})));
    assert_eq!(ops.disconnect_reason(), ReasonCode::AdministrativeAction);
    broker.wait_for_log("admin change");
    let _ = (&mut a, &mut again);
}

#[test]
fn users_acl_and_reload() {
    let broker = Broker::start("users", "");
    let mut ops = Client::connect(&broker, "ops", "ops");

    let users = ops.command("users/list", &json!({}));
    assert_eq!(
        names(&users, "username"),
        ["dev1", "grafana", "helpdesk", "ops"]
    );
    assert_eq!(users["data"]["items"][3]["roles"], json!(["admin"]));

    // Add, log in, change the password, delete.
    let new = json!({"username": "newbie", "password": "first-secret-pw"});
    assert_ok(&ops.command("users/add", &new));
    assert_eq!(code(&ops.command("users/add", &new)), "conflict");
    Client::connect_with(&broker, connect_packet("n1", "newbie", "first-secret-pw"));
    let changed = json!({"username": "newbie", "password": "second-secret-pw"});
    assert_ok(&ops.command("users/set-password", &changed));
    let mut newbie =
        Client::connect_with(&broker, connect_packet("n2", "newbie", "second-secret-pw"));
    let (_, reason) =
        Client::try_connect(&broker, connect_packet("n3", "newbie", "first-secret-pw"));
    assert_eq!(reason, ReasonCode::BadUserNameOrPassword);
    assert_ok(&ops.command("users/delete", &json!({"username": "newbie"})));
    let (_, reason) =
        Client::try_connect(&broker, connect_packet("n4", "newbie", "second-secret-pw"));
    assert_eq!(reason, ReasonCode::BadUserNameOrPassword);
    // The file is what was written, mode kept.
    let file = std::fs::read_to_string(broker.dir.join("passwd")).unwrap();
    assert!(!file.contains("newbie") && file.contains("ops:"), "{file}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(broker.dir.join("passwd"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Refusals.
    for (command, payload, expected) in [
        ("users/delete", json!({"username": "ops"}), "conflict"),
        ("users/delete", json!({"username": "nobody"}), "not_found"),
        (
            "users/set-password",
            json!({"username": "nobody", "password": "x"}),
            "not_found",
        ),
        (
            "users/add",
            json!({"username": "a/b", "password": "x"}),
            "bad_request",
        ),
        (
            "users/add",
            json!({"username": "empty", "password": ""}),
            "bad_request",
        ),
        (
            "users/add",
            json!({"username": "x", "password": 123_456_789}),
            "bad_request",
        ),
        ("users/add", json!({"usernam": "x"}), "bad_request"),
        ("clients/list", json!({"limit": 0}), "bad_request"),
        ("no/such/command", json!({}), "unknown_command"),
    ] {
        assert_eq!(
            code(&ops.command(command, &payload)),
            expected,
            "{command} {payload}"
        );
    }

    // acl/get, then a change that takes effect at once.
    let acl = ops.command("acl/get", &json!({}))["data"].clone();
    assert_eq!(acl["users"][0]["name"], "ops");
    let publish = newbie.publish("devices/dev1/x", "1");
    let mut dev = Client::connect(&broker, "d", "dev1");
    let allowed = dev.publish("other/topic", "1");
    assert_eq!(dev.puback(allowed), ReasonCode::NotAuthorized);
    let mut wider = acl.clone();
    wider["roles"][0]["rules"]
        .as_array_mut()
        .unwrap()
        .push(json!({"allow": "write", "topic": "other/#"}));
    assert_ok(&ops.command("acl/set", &wider));
    let allowed = dev.publish("other/topic", "1");
    assert_ne!(dev.puback(allowed), ReasonCode::NotAuthorized);
    assert_eq!(ops.command("acl/get", &json!({}))["data"], wider);
    let written = std::fs::read_to_string(broker.dir.join("acl.toml")).unwrap();
    assert!(written.contains("other/#"), "{written}");

    // Refused ACLs change nothing.
    let mut locked_out = wider.clone();
    locked_out["users"][0]["roles"] = json!([]);
    assert_eq!(code(&ops.command("acl/set", &locked_out)), "conflict");
    let mut unknown_role = wider.clone();
    unknown_role["users"][0]["roles"] = json!(["admin", "ghost"]);
    assert_eq!(code(&ops.command("acl/set", &unknown_role)), "bad_request");
    assert_eq!(
        std::fs::read_to_string(broker.dir.join("acl.toml")).unwrap(),
        written
    );

    // reload = SIGHUP: a broken file keeps what was in force, and [auth]
    // changes are reported.
    std::fs::write(broker.dir.join("acl.toml"), "nonsense").unwrap();
    assert_eq!(code(&ops.command("reload", &json!({}))), "internal");
    assert_eq!(ops.command("acl/get", &json!({}))["data"], wider);
    std::fs::write(broker.dir.join("acl.toml"), ACL).unwrap();
    let config = std::fs::read_to_string(broker.dir.join("kestrel.toml")).unwrap();
    std::fs::write(
        broker.dir.join("kestrel.toml"),
        config.replace("[auth]\n", "[auth]\nallow_insecure_anonymous = true\n"),
    )
    .unwrap();
    assert_ok(&ops.command("reload", &json!({})));
    assert_eq!(ops.command("acl/get", &json!({}))["data"], acl);
    broker.wait_for_log("auth.allow_insecure_anonymous");

    // A user deleted while connected is disconnected (and `Admin::check` still
    // refuses a password user missing from the file, as a second lock).
    add_user(&broker.dir, "ops2");
    let mut with_ops2 = acl.clone();
    with_ops2["users"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "ops2", "roles": ["admin"]}));
    assert_ok(&ops.command("acl/set", &with_ops2));
    assert_ok(&ops.command("reload", &json!({})));
    let mut ops2 = Client::connect(&broker, "ops2", "ops2");
    assert_ok(&ops.command("users/delete", &json!({"username": "ops2"})));
    assert_eq!(ops2.disconnect_reason(), ReasonCode::AdministrativeAction);

    // Audit lines name who and what, never a password.
    broker.wait_for_log("users/set-password");
    let log = broker.log.lock().unwrap().clone();
    for needle in [
        "admin change",
        "users/add",
        "acl/set",
        "\"newbie\"",
        "\"ops\"/Password",
    ] {
        assert!(log.contains(needle), "{needle}:\n{log}");
    }
    for secret in [
        "first-secret-pw",
        "second-secret-pw",
        "123456789",
        PASSWORD,
        "$argon2",
    ] {
        assert!(!log.contains(secret), "{secret} in the log");
    }
    drop(publish);
}

/// A persistent connect (session kept 10 minutes) as this user.
fn persistent(id: &str, user: &str, password: &str) -> Connect {
    let mut connect = connect_packet(id, user, password);
    connect.clean_start = false;
    connect.properties.session_expiry_interval = Some(600);
    connect
}

#[test]
fn deleting_a_user_or_changing_a_password_ends_their_connections() {
    let broker = Broker::start("kickuser", "");
    let mut ops = Client::connect(&broker, "ops", "ops");
    // `dev1` may use `devices/dev1/#` (see ACL above); it is in the file
    // with PASSWORD, and is deleted and re-created here.
    let new = json!({"username": "dev1", "password": "first-secret-pw"});
    assert_ok(&ops.command("users/delete", &json!({"username": "dev1"})));
    assert_ok(&ops.command("users/add", &new));

    // Set-password: the old connection gets 0x98 and is closed; the stored
    // session stays and the new password works.
    let mut dev1 = Client::connect_with(&broker, persistent("b1", "dev1", "first-secret-pw"));
    assert_eq!(dev1.subscribe("a/b"), ReasonCode::Success);
    let changed = json!({"username": "dev1", "password": "second-secret-pw"});
    assert_ok(&ops.command("users/set-password", &changed));
    assert_eq!(dev1.disconnect_reason(), ReasonCode::AdministrativeAction);
    assert!(dev1.read().is_none(), "the connection is closed");
    // The router notices the closed connection within a second.
    let mut b1 = json!(null);
    for _ in 0..50 {
        let sessions = ops.command("sessions/list", &json!({}));
        let items = sessions["data"]["items"].as_array().unwrap();
        b1 = items
            .iter()
            .find(|i| i["client_id"] == "b1")
            .unwrap()
            .clone();
        if b1["connected"] == false {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        (b1["connected"].clone(), b1["subscriptions"].clone()),
        (json!(false), json!(1))
    );
    let mut dev1 = Client::connect_with(&broker, persistent("b1", "dev1", "second-secret-pw"));

    // Delete: the connection ends, the user can't come back, and the stored
    // session is gone, so a user created again with this name starts empty.
    let mut other = Client::connect_with(&broker, persistent("b2", "dev1", "second-secret-pw"));
    assert_ok(&ops.command("users/delete", &json!({"username": "dev1"})));
    for client in [&mut dev1, &mut other] {
        assert_eq!(client.disconnect_reason(), ReasonCode::AdministrativeAction);
        assert!(client.read().is_none());
    }
    let (_, reason) = Client::try_connect(&broker, persistent("b1", "dev1", "second-secret-pw"));
    assert_eq!(reason, ReasonCode::BadUserNameOrPassword);
    let sessions = ops.command("sessions/list", &json!({}));
    assert_eq!(names(&sessions, "client_id"), ["ops"]);
    assert_ok(&ops.command("users/add", &new));
    let mut again = Client::connect_with(&broker, persistent("b1", "dev1", "first-secret-pw"));
    let sessions = ops.command("sessions/list", &json!({}));
    let items = sessions["data"]["items"].as_array().unwrap();
    let b1 = items.iter().find(|i| i["client_id"] == "b1").unwrap();
    assert_eq!(
        b1["subscriptions"], 0,
        "the old subscription was not inherited"
    );
    // The new login is a fresh, working connection.
    let publish = again.publish("devices/dev1/x", "1");
    assert_eq!(again.puback(publish), ReasonCode::Success);
}

#[test]
fn usernames_with_invisible_format_characters_are_refused() {
    let broker = Broker::start("formatchars", "");
    let mut ops = Client::connect(&broker, "ops", "ops");
    let evil = json!({"username": "ad\u{202E}min", "password": "some-secret-pw"});
    assert_eq!(code(&ops.command("users/add", &evil)), "bad_request");
    let status = Command::new(KESTREL)
        .args([
            "admin",
            "passwd",
            "add",
            "ad\u{202E}min",
            "--password-stdin",
        ])
        .args(["--memory-kib", "64", "--iterations", "1", "--file"])
        .arg(broker.dir.join("passwd2"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    assert!(!broker.dir.join("passwd2").exists());
}

#[test]
fn anonymous_attempts_are_refused_but_not_counted_as_failed_logins() {
    let broker = Broker::start("anonfail", "");
    let mut ops = Client::connect(&broker, "ops", "ops");
    // What `kestrel health` sends: no credentials at all.
    let (_, reason) = Client::try_connect(&broker, Connect::new("probe", 60));
    assert_eq!(reason, ReasonCode::NotAuthorized);
    std::thread::sleep(Duration::from_millis(100));
    let stats = ops.command("stats", &json!({}));
    assert_eq!(stats["data"]["auth_failures_total"], 0);
    assert_eq!(stats["data"]["clients_refused_total"], 1);
    // A wrong password does count.
    let (_, reason) = Client::try_connect(&broker, connect_packet("x", "ops", "wrong"));
    assert_eq!(reason, ReasonCode::BadUserNameOrPassword);
    std::thread::sleep(Duration::from_millis(100));
    let stats = ops.command("stats", &json!({}));
    assert_eq!(stats["data"]["auth_failures_total"], 1);
    assert_eq!(stats["data"]["clients_refused_total"], 2);
}

#[test]
fn only_admins_and_explicit_rules_may_ask() {
    let broker = Broker::start("refused", "");
    let mut dev = Client::connect(&broker, "d", "dev1");
    for command in [
        "clients/list",
        "clients/kick",
        "sessions/list",
        "sessions/delete",
        "users/list",
        "users/add",
        "users/set-password",
        "users/delete",
        "acl/get",
        "acl/set",
        "reload",
        "stats",
    ] {
        let request = dev.request(command, "{}");
        assert_eq!(dev.puback(request), ReasonCode::NotAuthorized, "{command}");
    }
    assert!(
        dev.published(Duration::from_millis(300)).is_empty(),
        "no replies"
    );
    assert_eq!(dev.subscribe("$CONTROL/#"), ReasonCode::NotAuthorized);

    // A rule grants one group, and nothing more.
    let mut help = Client::connect(&broker, "h", "helpdesk");
    let list = help.command("clients/list", &json!({}));
    assert_eq!(names(&list, "client_id"), ["d", "h"]);
    let request = help.request("users/list", "{}");
    assert_eq!(help.puback(request), ReasonCode::NotAuthorized);
}

#[test]
fn control_messages_are_never_routed_retained_or_redirected() {
    let broker = Broker::start("routing", "");
    // An admin listening to everything it can in $CONTROL.
    let mut spy = Client::connect(&broker, "spy", "ops");
    assert_eq!(spy.subscribe("$CONTROL/#"), ReasonCode::Success);
    assert_eq!(spy.subscribe("$share/g/$CONTROL/#"), ReasonCode::Success);
    assert_eq!(spy.subscribe("#"), ReasonCode::Success);
    let mut ops = Client::connect(&broker, "ops", "ops");

    // RETAIN is ignored: the command runs once, nothing is stored.
    let mut retained = ops.request(
        "users/add",
        r#"{"username":"r","password":"retained-pw-1"}"#,
    );
    retained.retain = true;
    assert_eq!(ops.puback(retained), ReasonCode::Success);
    assert_ok(&ops.reply());
    let stats = ops.command("stats", &json!({}));
    assert_eq!(stats["data"]["retained_count"], 0);

    // Through a topic alias: still a command, still not routed.
    let mut aliased = ops.request("stats", "{}");
    aliased.properties.topic_alias = Some(1);
    assert_eq!(ops.puback(aliased), ReasonCode::Success);
    assert_eq!(ops.reply()["ok"], true);
    let mut by_alias = ops.request("stats", "{}");
    by_alias.topic = None;
    by_alias.properties.topic_alias = Some(1);
    assert_eq!(ops.puback(by_alias), ReasonCode::Success);
    assert_eq!(ops.reply()["ok"], true);

    // QoS 2: run once, however often it is sent before PUBREL.
    let mut twice = ops.request(
        "users/add",
        r#"{"username":"q2","password":"exactly-once-pw"}"#,
    );
    twice.qos = QoS::ExactlyOnce;
    ops.send(&Packet::Publish(twice.clone()));
    assert!(matches!(ops.read(), Some(Packet::PubRec(_))));
    assert_ok(&ops.reply());
    twice.dup = true;
    ops.send(&Packet::Publish(twice.clone()));
    assert!(matches!(ops.read(), Some(Packet::PubRec(_))));
    ops.send(&Packet::PubRel(PublishAck::new(twice.packet_id.unwrap())));
    assert!(
        matches!(ops.read(), Some(Packet::PubComp(_))),
        "no second reply"
    );

    // QoS 0: runs, answered.
    let mut fire = ops.request("stats", "{}");
    fire.qos = QoS::AtMostOnce;
    fire.packet_id = None;
    ops.send(&Packet::Publish(fire));
    assert_eq!(ops.reply()["ok"], true);

    // Only the requester's own reply topic; otherwise nothing runs.
    for response in [
        None,
        Some("$CONTROL/kestrel/v1/reply/spy"),
        Some("devices/dev1/inbox"),
    ] {
        let mut request = ops.request("clients/kick", r#"{"client_id":"spy"}"#);
        request.properties.response_topic = response.map(|t| TopicName::parse(t).unwrap());
        assert_eq!(
            ops.puback(request),
            ReasonCode::ImplementationSpecificError,
            "{response:?}"
        );
    }
    // Other $CONTROL topics are nobody's.
    let other = ops.publish("$CONTROL/dynamic-security/v1", "{}");
    assert_eq!(ops.puback(other), ReasonCode::TopicNameInvalid);
    // A bare `$CONTROL` is the same: Topic Name Invalid (0x90).
    let bare = ops.publish("$CONTROL", "{}");
    assert_eq!(ops.puback(bare), ReasonCode::TopicNameInvalid);

    // A Will can't be a command (or fake a statistic), even for an admin.
    for topic in ["$CONTROL/kestrel/v1/reload", "$SYS/kestrel/version"] {
        let mut connect = connect_packet("willer", "ops", PASSWORD);
        connect.will = Some(Will {
            topic: TopicName::parse(topic).unwrap(),
            payload: Bytes::from_static(b"{}"),
            qos: QoS::AtMostOnce,
            retain: true,
            properties: WillProperties::default(),
        });
        let (_, reason) = Client::try_connect(&broker, connect);
        assert_eq!(reason, ReasonCode::NotAuthorized, "{topic}");
    }

    // The spy saw no request and no reply. ($SYS doesn't match `#`.)
    assert_eq!(spy.published(Duration::from_millis(500)), []);
}

#[test]
fn replies_fit_the_clients_maximum_packet_size() {
    let broker = Broker::start("small", "");
    let _others: Vec<Client> = (0..8)
        .map(|i| Client::connect(&broker, &format!("device-{i}"), "dev1"))
        .collect();
    let mut connect = connect_packet("ops", "ops", PASSWORD);
    connect.properties.maximum_packet_size = Some(400);
    let mut ops = Client::connect_with(&broker, connect);
    let mut seen = Vec::new();
    let mut after = None::<String>;
    for _ in 0..20 {
        let page = ops.command("clients/list", &json!({"after": after}));
        seen.extend(names(&page, "client_id"));
        after = page["data"]["next"].as_str().map(str::to_owned);
        if after.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 9, "every client, over several pages: {seen:?}");
    // What can't be split is answered with an error, not dropped.
    assert_eq!(code(&ops.command("acl/get", &json!({}))), "internal");
}

#[test]
fn sys_topics_are_for_admins_and_explicit_rules_only() {
    let broker = Broker::start("sys", "[sys]\ninterval = \"1s\"\n");
    let mut ops = Client::connect(&broker, "ops", "ops");
    let mut grafana = Client::connect(&broker, "g", "grafana");
    let mut dev = Client::connect(&broker, "d", "dev1");
    assert_eq!(dev.subscribe("$SYS/#"), ReasonCode::NotAuthorized);
    assert_eq!(
        dev.subscribe("$SYS/kestrel/version"),
        ReasonCode::NotAuthorized
    );
    assert_eq!(dev.subscribe("#"), ReasonCode::Success);
    assert_eq!(dev.subscribe("+/kestrel/#"), ReasonCode::Success);

    // Nobody can write there, not even an admin.
    let fake = ops.publish("$SYS/kestrel/clients/connected", "999");
    assert_eq!(ops.puback(fake), ReasonCode::NotAuthorized);

    // Retained: a new subscriber gets the values at once, then updates.
    assert_eq!(grafana.subscribe("$SYS/kestrel/#"), ReasonCode::Success);
    let values = grafana.published(Duration::from_millis(400));
    let get = |name: &str| {
        values
            .iter()
            .rev()
            .find(|(t, _)| t == &format!("$SYS/kestrel/{name}"))
            .map_or_else(|| panic!("no {name} in {values:?}"), |(_, v)| v.clone())
    };
    assert_eq!(get("version"), env!("CARGO_PKG_VERSION"));
    assert_eq!(get("clients/maximum"), "1000");

    // Values follow what happens.
    for i in 0..5 {
        let message = dev.publish("devices/dev1/t", &i.to_string());
        dev.send(&Packet::Publish(message));
    }
    std::thread::sleep(Duration::from_millis(2500));
    let values = grafana.published(Duration::from_millis(300));
    let last = |name: &str| -> u64 {
        values
            .iter()
            .rev()
            .find(|(t, _)| t == &format!("$SYS/kestrel/{name}"))
            .unwrap_or_else(|| panic!("no {name} in {values:?}"))
            .1
            .parse()
            .unwrap()
    };
    assert_eq!(last("clients/connected"), 3);
    assert_eq!(last("sessions/count"), 3);
    assert_eq!(
        last("messages/received_total"),
        6,
        "5 messages and the fake"
    );
    assert!(last("messages/sent_total") >= 5 + 17);
    assert!(last("messages/denied_total") >= 1);
    assert!(last("bytes/received_total") > 100 && last("bytes/sent_total") > 100);
    assert!(
        last("memory/budget_used_bytes") > 0,
        "subscriptions are held"
    );

    // The device's `#` never matched a $SYS topic.
    let seen = dev.published(Duration::from_millis(1500));
    assert!(seen.iter().all(|(t, _)| !t.starts_with("$SYS")), "{seen:?}");

    let stats = ops.command("stats", &json!({}));
    assert_eq!(stats["data"]["clients_connected"], 3);
    assert_eq!(stats["data"]["version"], env!("CARGO_PKG_VERSION"));
    let (_, reason) = Client::try_connect(&broker, connect_packet("x", "ops", "wrong"));
    assert_eq!(reason, ReasonCode::BadUserNameOrPassword);
    std::thread::sleep(Duration::from_millis(100));
    let stats = ops.command("stats", &json!({}));
    assert_eq!(stats["data"]["auth_failures_total"], 1);
    assert_eq!(stats["data"]["clients_refused_total"], 1);
}

#[test]
fn an_inline_acl_is_read_only() {
    let dir = std::env::temp_dir().join(format!("kestrel-admin-{}-inline", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Development credentials: user `admin` with the `admin` role.
    let address = format!("127.0.0.1:{}", free_port());
    std::fs::write(
        dir.join("kestrel.toml"),
        format!(
            "state_dir = \"{}/state\"\n[listener]\nbind = \"127.0.0.1:{}\"\n\
             [listener.plain]\nbind = \"{address}\"\nallow_insecure_plain = true\n",
            dir.display(),
            free_port()
        ),
    )
    .unwrap();
    let child = Command::new(KESTREL)
        .args(["broker", "-c"])
        .arg(dir.join("kestrel.toml"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let broker = Broker {
        child,
        address,
        dir,
        log: Arc::default(),
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(&broker.address).is_err() {
        assert!(Instant::now() < deadline, "broker did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    let password = std::fs::read_to_string(broker.dir.join("state/admin-password")).unwrap();
    let mut admin = Client::connect_with(&broker, connect_packet("a", "admin", &password));
    let acl = admin.command("acl/get", &json!({}))["data"].clone();
    assert_eq!(acl["users"], json!([{"name": "admin", "roles": ["admin"]}]));
    assert_eq!(code(&admin.command("acl/set", &acl)), "read_only");
}

#[cfg(feature = "metrics")]
#[test]
fn prometheus_endpoint() {
    let metrics = format!("127.0.0.1:{}", free_port());
    let broker = Broker::start("metrics", &format!("[metrics]\nbind = \"{metrics}\"\n"));
    let _client = Client::connect(&broker, "d", "dev1");
    let get = |request: &[u8]| {
        let mut stream = TcpStream::connect(&metrics).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(request).unwrap();
        let mut response = String::new();
        // A reset after the answer is fine; what was read is kept.
        let _ = stream.read_to_string(&mut response);
        response
    };
    let response = get(b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(response.contains("Content-Type: text/plain; version=0.0.4"));
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(body.contains("\nkestrel_clients_connected 1\n"), "{body}");
    assert!(body.contains("# TYPE kestrel_bytes_sent_total counter\n"));
    // 16 counters and gauges + 5 persistence ones (ADR-084) + the build info.
    assert_eq!(body.lines().filter(|l| !l.starts_with('#')).count(), 22);
    assert!(body.contains("\nkestrel_persistence_enabled 1\n"), "{body}");
    assert!(body.contains("# TYPE kestrel_persistence_errors_total counter\n"));
    assert!(get(b"GET /other HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
    assert!(get(b"PUT /metrics HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 405"));
    // An endless header is cut off at the size limit (431, or the reset that
    // closing on unread input causes).
    let huge = get(&[b'a'; 6000]);
    assert!(
        huge.is_empty() || huge.starts_with("HTTP/1.1 431"),
        "{huge}"
    );
    // Silent connections are dropped after the timeout, so they can't keep
    // the endpoint busy for ever.
    let _idle: Vec<TcpStream> = (0..4)
        .map(|_| TcpStream::connect(&metrics).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(5500));
    assert!(get(b"GET /metrics HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200"));
}
