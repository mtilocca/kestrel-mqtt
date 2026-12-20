//! The embedded adapter against a real Kestrel broker, on the host: the same
//! `run` loop the firmware uses, with tokio sockets behind
//! `embedded-io-async` (`FromTokio`) and embassy-time's `std` clock.
#![cfg(feature = "embedded")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers; a panic is a test failure"
)]

use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use embedded_io_adapters::tokio_1::FromTokio;
use kestrel_broker::{BrokerConfig, serve};
use kestrel_client::embedded::{Handler, run};
use kestrel_client::{
    Client, ClientError, ClientOptions, Event, OutgoingMessage, QoS, ReasonCode, Subscription,
    SubscriptionOptions, TopicFilter, TopicName,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

async fn start() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, BrokerConfig::default()));
    addr
}

/// What the test asks the running client to do.
enum Cmd {
    Publish(OutgoingMessage),
    Subscribe(&'static str),
    Disconnect,
}

struct App {
    commands: mpsc::UnboundedReceiver<Cmd>,
    next: Option<Cmd>,
    events: mpsc::UnboundedSender<Event>,
}

impl Handler for App {
    async fn wait(&mut self) {
        match self.commands.recv().await {
            Some(cmd) => self.next = Some(cmd),
            None => std::future::pending().await,
        }
    }

    fn act(&mut self, client: &mut Client, now: u64) -> Result<(), ClientError> {
        match self.next.take() {
            Some(Cmd::Publish(message)) => client.publish(message, now).map(drop),
            Some(Cmd::Subscribe(filter)) => {
                let options = SubscriptionOptions {
                    max_qos: QoS::ExactlyOnce,
                    ..SubscriptionOptions::default()
                };
                let subscription = Subscription {
                    filter: TopicFilter::parse(filter).unwrap(),
                    options,
                };
                client.subscribe(vec![subscription], now).map(drop)
            }
            Some(Cmd::Disconnect) => client.disconnect(ReasonCode::Success, now),
            None => Ok(()),
        }
    }

    fn event(&mut self, event: Event, _: &mut Client, _: u64) -> Result<(), ClientError> {
        let _ = self.events.send(event);
        Ok(())
    }
}

/// The test's ends of the channels.
struct Remote {
    commands: mpsc::UnboundedSender<Cmd>,
    events: mpsc::UnboundedReceiver<Event>,
}

impl Remote {
    fn send(&self, cmd: Cmd) {
        assert!(self.commands.send(cmd).is_ok(), "client task alive");
    }

    async fn event(&mut self) -> Event {
        timeout(Duration::from_secs(10), self.events.recv())
            .await
            .expect("event in time")
            .expect("app alive")
    }

    async fn connected(&mut self) -> bool {
        match self.event().await {
            Event::Connected(info) => info.session_present,
            other => panic!("expected Connected, got {other:?}"),
        }
    }

    async fn subscribe(&mut self, filter: &'static str) {
        self.send(Cmd::Subscribe(filter));
        match self.event().await {
            Event::Subscribed { reason_codes, .. } => {
                assert!(!reason_codes[0].is_error(), "{reason_codes:?}");
            }
            other => panic!("expected Subscribed, got {other:?}"),
        }
    }
}

fn app() -> (App, Remote) {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    (
        App {
            commands: command_rx,
            next: None,
            events: event_tx,
        },
        Remote {
            commands: command_tx,
            events: event_rx,
        },
    )
}

/// One connection over a fresh socket. Returns what `run` returned, and hands
/// back the client and the app so the caller can reconnect with them.
async fn connection(
    addr: SocketAddr,
    mut client: Client,
    mut app: App,
    buf_len: usize,
) -> (Result<(), ClientError>, Client, App) {
    let socket = TcpStream::connect(addr).await.unwrap();
    let (reader, writer) = socket.into_split();
    let (mut reader, mut writer) = (FromTokio::new(reader), FromTokio::new(writer));
    let mut buf = vec![0u8; buf_len];
    let result = run(&mut client, &mut reader, &mut writer, &mut buf, &mut app).await;
    (result, client, app)
}

fn message(topic: &str, payload: impl Into<Bytes>, qos: QoS) -> OutgoingMessage {
    let mut m = OutgoingMessage::new(TopicName::parse(topic).unwrap(), payload);
    m.qos = qos;
    m
}

/// Reads events until `messages` messages and `acks` publish acks arrived.
async fn collect(
    remote: &mut Remote,
    messages: usize,
    acks: usize,
) -> Vec<kestrel_client::Message> {
    let mut got = Vec::new();
    let mut acked = 0;
    while got.len() < messages || acked < acks {
        match remote.event().await {
            Event::Message(m) => got.push(m),
            Event::Published { .. } => acked += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    got
}

#[tokio::test]
async fn publish_subscribe_and_receive_at_every_qos() {
    let addr = start().await;
    let (app, mut remote) = app();
    let client = Client::new(ClientOptions::new("device"));
    // A tiny read buffer: packets arrive in many pieces.
    let task = tokio::spawn(connection(addr, client, app, 16));
    assert!(!remote.connected().await);
    remote.subscribe("d/#").await;
    for (qos, payload) in [
        (QoS::AtMostOnce, "zero"),
        (QoS::AtLeastOnce, "one"),
        (QoS::ExactlyOnce, "two"),
    ] {
        remote.send(Cmd::Publish(message("d/t", payload, qos)));
        let acks = usize::from(qos != QoS::AtMostOnce);
        let got = collect(&mut remote, 1, acks).await;
        assert_eq!(&got[0].payload[..], payload.as_bytes());
        assert_eq!(got[0].qos, qos);
    }
    // Bigger than the read buffer.
    let big = vec![7u8; 8 * 1024];
    remote.send(Cmd::Publish(message(
        "d/big",
        big.clone(),
        QoS::AtLeastOnce,
    )));
    assert_eq!(collect(&mut remote, 1, 1).await[0].payload, big);

    remote.send(Cmd::Disconnect);
    let (result, client, ..) = task.await.unwrap();
    assert_eq!(result, Ok(()));
    assert!(!client.is_connected());
}

#[tokio::test]
async fn keep_alive_pings_hold_an_idle_connection_open() {
    let addr = start().await;
    let (app, mut remote) = app();
    let mut options = ClientOptions::new("idle");
    options.keep_alive_secs = 1;
    let task = tokio::spawn(connection(addr, Client::new(options), app, 256));
    remote.connected().await;
    // The broker closes a silent connection after 1.5 × keep-alive.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    remote.send(Cmd::Publish(message("k/t", "alive", QoS::AtLeastOnce)));
    assert!(matches!(remote.event().await, Event::Published { .. }));
    remote.send(Cmd::Disconnect);
    assert_eq!(task.await.unwrap().0, Ok(()));
}

#[tokio::test]
async fn reconnect_resumes_the_session() {
    let addr = start().await;
    let (app_, mut remote) = app();
    let mut options = ClientOptions::new("sleepy");
    options.session_expiry_secs = 60;

    // First connection, cut without DISCONNECT by closing the socket.
    let socket = TcpStream::connect(addr).await.unwrap().into_std().unwrap();
    let cutter = socket.try_clone().unwrap();
    let socket = TcpStream::from_std(socket).unwrap();
    let first = tokio::spawn(async move {
        let (reader, writer) = socket.into_split();
        let (mut reader, mut writer) = (FromTokio::new(reader), FromTokio::new(writer));
        let (mut client, mut app_) = (Client::new(options), app_);
        let mut buf = [0u8; 256];
        let result = run(&mut client, &mut reader, &mut writer, &mut buf, &mut app_).await;
        (result, client, app_)
    });
    assert!(!remote.connected().await);
    remote.subscribe("s/#").await;
    cutter.shutdown(std::net::Shutdown::Both).unwrap();
    let (result, client, app_) = first.await.unwrap();
    assert!(result.is_err(), "{result:?}");

    // Published while the device is away: the broker keeps it.
    let (other_app, mut other) = app();
    let publisher = tokio::spawn(connection(
        addr,
        Client::new(ClientOptions::new("other")),
        other_app,
        256,
    ));
    other.connected().await;
    other.send(Cmd::Publish(message("s/t", "queued", QoS::AtLeastOnce)));
    assert!(matches!(other.event().await, Event::Published { .. }));
    other.send(Cmd::Disconnect);
    publisher.await.unwrap().0.unwrap();

    let second = tokio::spawn(connection(addr, client, app_, 256));
    assert!(remote.connected().await, "session present");
    let got = collect(&mut remote, 1, 0).await;
    assert_eq!(&got[0].payload[..], b"queued");
    remote.send(Cmd::Disconnect);
    assert_eq!(second.await.unwrap().0, Ok(()));
}

#[tokio::test]
async fn zero_limits_and_an_empty_buffer_are_refused() {
    let addr = start().await;
    let (app_, _remote) = app();
    let mut options = ClientOptions::new("x");
    options.max_events = 0;
    let (result, ..) = connection(addr, Client::new(options), app_, 64).await;
    assert!(matches!(result, Err(ClientError::InvalidOptions(_))));
    let (app_, _remote) = app();
    let (result, ..) = connection(addr, Client::new(ClientOptions::new("y")), app_, 0).await;
    assert!(matches!(result, Err(ClientError::InvalidOptions(_))));
}
