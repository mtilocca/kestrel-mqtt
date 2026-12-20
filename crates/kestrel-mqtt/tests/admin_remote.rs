//! `kestrel admin` (the built binary) against a fake responder: a minimal
//! MQTT server that answers `$CONTROL` requests the way the contract in
//! `kestrel_broker::control` says. It doesn't depend on the broker's own
//! handling of those topics.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers; a panic is a test failure"
)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::sync::mpsc;

use bytes::{Bytes, BytesMut};
use kestrel_codec::{
    AckProperties, ConnAck, Packet, Publish, PublishAck, ReasonCode, SubscribeAck, decode, encode,
};

/// What the fake broker saw: command topic and JSON payload.
type Request = (String, String);

/// Serves one admin connection. `answer` gets the command (the part after
/// `v1/`) and the request payload; `None` refuses the PUBLISH (`0x87`).
fn fake_broker(
    answer: impl Fn(&str, &str) -> Option<String> + Send + 'static,
) -> (u16, mpsc::Receiver<Request>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen, requests) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = BytesMut::new();
        let mut chunk = [0; 4096];
        loop {
            while let Some(packet) = decode(&mut buf, u32::MAX).unwrap() {
                match packet {
                    Packet::Connect(_) => {
                        let ok = ConnAck::new(ReasonCode::Success);
                        send(&mut stream, &Packet::ConnAck(Box::new(ok)));
                    }
                    Packet::Subscribe(s) => send(
                        &mut stream,
                        &Packet::SubAck(SubscribeAck {
                            packet_id: s.packet_id,
                            properties: AckProperties::default(),
                            reason_codes: vec![ReasonCode::GrantedQos1],
                        }),
                    ),
                    Packet::Publish(request) => respond(&mut stream, request, &answer, &seen),
                    Packet::Disconnect(_) => return,
                    _ => {}
                }
            }
            let n = stream.read(&mut chunk).unwrap();
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    });
    (port, requests)
}

fn respond(
    stream: &mut TcpStream,
    request: Publish,
    answer: &impl Fn(&str, &str) -> Option<String>,
    seen: &mpsc::Sender<Request>,
) {
    let topic = request.topic.unwrap().as_str().to_owned();
    let command = topic.strip_prefix("$CONTROL/kestrel/v1/").unwrap();
    let payload = String::from_utf8(request.payload.to_vec()).unwrap();
    // A test that does not look at the requests has dropped the receiver.
    let _ = seen.send((command.to_owned(), payload.clone()));
    let mut ack = PublishAck::new(request.packet_id.unwrap());
    let Some(reply) = answer(command, &payload) else {
        ack.reason_code = ReasonCode::NotAuthorized;
        send(stream, &Packet::PubAck(ack));
        return;
    };
    send(stream, &Packet::PubAck(ack));
    let reply_to = request.properties.response_topic.unwrap();
    assert!(reply_to.as_str().starts_with("$CONTROL/kestrel/v1/reply/"));
    let mut message = Publish::new(reply_to, Bytes::from(reply));
    message.properties.correlation_data = request.properties.correlation_data;
    send(stream, &Packet::Publish(message));
}

fn send(stream: &mut TcpStream, packet: &Packet) {
    let mut bytes = BytesMut::new();
    encode(packet, &mut bytes).unwrap();
    stream.write_all(&bytes).unwrap();
}

fn kestrel(port: u16, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kestrel"))
        .arg("admin")
        .args(args)
        .args(["--no-tls", "-H", "127.0.0.1", "-p", &port.to_string()])
        .args(["--timeout", "10"])
        .env_remove("KESTREL_PASSWORD")
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn clients_list_follows_the_pages() {
    let (port, requests) = fake_broker(|_, payload| {
        let client = |id: &str| {
            format!(
                r#"{{"client_id":"{id}","peer":"10.0.0.1:5","connected_secs":3,"subscriptions":1}}"#
            )
        };
        Some(if payload.contains("after") {
            format!(r#"{{"ok":true,"data":{{"items":[{}]}}}}"#, client("b"))
        } else {
            format!(
                r#"{{"ok":true,"data":{{"items":[{}],"next":"a"}}}}"#,
                client("a")
            )
        })
    });
    let out = kestrel(port, &["clients", "list"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let lines: Vec<String> = text(&out.stdout).lines().map(str::to_owned).collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("a\tuser=(anonymous)\t"), "{lines:?}");
    assert!(lines[1].starts_with("b\t"));
    let sent: Vec<Request> = requests.try_iter().collect();
    assert_eq!(sent[0], ("clients/list".into(), r#"{"limit":500}"#.into()));
    assert_eq!(sent[1].1, r#"{"limit":500,"after":"a"}"#);
}

#[test]
fn a_change_sends_its_parameters() {
    let (port, requests) = fake_broker(|_, _| Some(r#"{"ok":true}"#.into()));
    let out = kestrel(port, &["clients", "kick", "sensor-7"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        requests.recv().unwrap(),
        ("clients/kick".into(), r#"{"client_id":"sensor-7"}"#.into())
    );
}

#[test]
fn an_error_reply_and_a_refusal_fail_with_a_message() {
    let (port, _) = fake_broker(|_, _| {
        Some(r#"{"ok":false,"error":{"code":"not_found","message":"no such user"}}"#.into())
    });
    let out = kestrel(port, &["users", "delete", "nobody"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("not found: no such user"));

    let (port, _) = fake_broker(|_, _| None);
    let out = kestrel(port, &["reload"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("admin role"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn stats_prints_every_value() {
    let (port, requests) = fake_broker(|_, _| {
        let stats = kestrel_broker::control::Stats {
            version: "0.2.0".into(),
            clients_connected: 4,
            ..Default::default()
        };
        let data = serde_json::to_string(&stats).unwrap();
        Some(format!(r#"{{"ok":true,"data":{data}}}"#))
    });
    let out = kestrel(port, &["stats"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("version 0.2.0\n"), "{stdout}");
    assert!(stdout.contains("clients/connected 4\n"), "{stdout}");
    assert_eq!(requests.recv().unwrap(), ("stats".into(), "{}".into()));
}
