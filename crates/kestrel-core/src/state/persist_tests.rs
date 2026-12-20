//! The router's side of persistence (ADR-084): what it collects for the
//! disk, what it does with what was loaded, and that it never waits for
//! the writer.
//!
//! A child module of `state`, like `authz_tests`.
#![allow(
    clippy::field_reassign_with_default,
    reason = "test code: readability over style"
)]

use std::sync::Mutex;

use super::*;
use crate::outbox::OutboxReceiver;
use crate::persist::RestoredSession;
use crate::types::{MessageProperties, Outbound};
use bytes::Bytes;
use kestrel_topic::TopicName;

/// A sink that records batches, and can pretend to be busy.
#[derive(Default)]
struct Recorder {
    batches: Mutex<Vec<Batch>>,
    busy: std::sync::atomic::AtomicBool,
}

struct MockSink(Arc<Recorder>);

impl PersistSink for MockSink {
    fn ready(&self) -> bool {
        !self.0.busy.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn submit(&mut self, batch: Batch) {
        self.0.batches.lock().unwrap().push(batch);
    }
    fn finish(&mut self, batch: Batch) {
        self.submit(batch);
    }
}

fn persistent_state(restored: Restored) -> (RouterState, Arc<Recorder>) {
    let config = RouterConfig::default();
    let mut state = RouterState::new(
        config,
        Arc::new(RouterStats::new(config.outbox_budget_bytes)),
        Arc::new(crate::AllowAll),
    );
    let recorder = Arc::new(Recorder::default());
    state.enable_persistence(
        Persistence {
            restored,
            sink: Box::new(MockSink(Arc::clone(&recorder))),
            stats: Arc::new(PersistStats::new()),
            flush_interval: Duration::from_secs(1),
        },
        Instant::now(),
    );
    (state, recorder)
}

fn message(topic: &str, payload: &str, qos: QoS, retain: bool) -> Message {
    Message {
        topic: TopicName::parse(topic).unwrap(),
        payload: Bytes::copy_from_slice(payload.as_bytes()),
        qos,
        retain,
        properties: MessageProperties::default(),
        origin: None,
        published_at: Instant::now(),
    }
}

fn persistent_request() -> SessionRequest {
    SessionRequest {
        clean_start: false,
        expiry_secs: 3600,
        principal: Principal::default(),
        peer: None,
    }
}

fn join(state: &mut RouterState, id: &str) -> (ConnectionId, OutboxReceiver) {
    let connection = ConnectionId::new();
    let connected =
        state.connect_session(id.into(), connection, persistent_request(), Instant::now());
    (connection, connected.outbox)
}

fn payloads(rx: &mut OutboxReceiver) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(Outbound::Deliver(d)) = rx.try_recv() {
        out.push(String::from_utf8(d.message.payload.to_vec()).unwrap());
    }
    out
}

fn sub(filter: &str, qos: QoS) -> SubscriptionRequest {
    SubscriptionRequest {
        filter: TopicFilter::parse(filter).unwrap(),
        options: SubscriptionOptions {
            max_qos: qos,
            ..SubscriptionOptions::default()
        },
        identifier: None,
    }
}

/// Runs the flush tick two seconds from now.
fn flush(state: &mut RouterState) {
    state.persist_arm(Instant::now());
    state.tick(Instant::now() + Duration::from_secs(2));
}

#[test]
fn changes_are_collected_once_per_flush_and_coalesced() {
    let (mut s, recorder) = persistent_state(Restored::default());
    assert!(s.next_deadline().is_none(), "nothing changed, no timer");

    // The same topic retained three times: one record at the flush.
    for value in ["1", "2", "3"] {
        s.publish(message("r/t", value, QoS::AtMostOnce, true));
    }
    let (dev, _rx) = join(&mut s, "dev");
    s.subscribe(dev, vec![sub("cmd/#", QoS::AtLeastOnce)]);
    s.disconnect(dev, None, Instant::now());
    s.publish(message("cmd/a", "queued", QoS::AtLeastOnce, false));
    s.publish(message("cmd/b", "qos0", QoS::AtMostOnce, false));
    s.persist_arm(Instant::now());
    assert!(s.next_deadline().is_some(), "a flush is planned");
    assert!(
        recorder.batches.lock().unwrap().is_empty(),
        "not before the interval"
    );

    s.tick(Instant::now() + Duration::from_secs(2));
    let batches = recorder.batches.lock().unwrap();
    assert_eq!(batches.len(), 1);
    let retained: Vec<_> = batches[0]
        .changes
        .iter()
        .filter_map(|c| match c {
            Change::PutRetained(m) => Some(String::from_utf8(m.payload.to_vec()).unwrap()),
            _ => None,
        })
        .collect();
    assert_eq!(retained, ["3"], "only the last value");
    let session = batches[0]
        .changes
        .iter()
        .find_map(|c| match c {
            Change::PutSession(id, snapshot) if &**id == "dev" => Some(snapshot),
            _ => None,
        })
        .expect("the persistent session is written");
    assert_eq!(session.subscriptions.len(), 1);
    assert_eq!(session.queue.len(), 1, "QoS 1 queued, QoS 0 never");
    assert!(session.expires_at_unix.is_some(), "offline: has a deadline");
}

#[test]
fn sessions_without_expiry_are_never_written() {
    let (mut s, recorder) = persistent_state(Restored::default());
    let connection = ConnectionId::new();
    let _ = s.connect_session(
        "temp".into(),
        connection,
        SessionRequest::default(),
        Instant::now(),
    );
    s.disconnect(connection, None, Instant::now());
    flush(&mut s);
    assert!(recorder.batches.lock().unwrap().is_empty());
}

#[test]
fn a_busy_writer_is_never_waited_for() {
    let (mut s, recorder) = persistent_state(Restored::default());
    recorder
        .busy
        .store(true, std::sync::atomic::Ordering::Relaxed);
    s.publish(message("r/t", "1", QoS::AtMostOnce, true));
    flush(&mut s);
    assert!(recorder.batches.lock().unwrap().is_empty());
    assert!(s.next_deadline().is_some(), "tries again soon");

    // More changes while busy merge into the same record.
    s.publish(message("r/t", "2", QoS::AtMostOnce, true));
    recorder
        .busy
        .store(false, std::sync::atomic::Ordering::Relaxed);
    s.tick(Instant::now() + Duration::from_secs(5));
    let batches = recorder.batches.lock().unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].changes.len(), 1);
}

#[test]
fn restored_data_is_served_and_leftovers_are_deleted() {
    // What a previous run left: a retained message, a persistent session
    // with a subscription and a queued message, and two records (an expired
    // retained message, a session) that were not restored.
    let queued = Delivery {
        message: Arc::new(message("cmd/a", "from before", QoS::AtLeastOnce, false)),
        qos: QoS::AtLeastOnce,
        retain: false,
        subscription_identifiers: Vec::new(),
    };
    let restored = Restored {
        retained: vec![message("r/t", "kept", QoS::AtMostOnce, true)],
        sessions: vec![RestoredSession {
            client_id: "dev".into(),
            saved_at_unix: 1,
            snapshot: SessionSnapshot {
                owner: Principal::default(),
                expiry_secs: 3600,
                expires_at_unix: None,
                subscriptions: vec![SubscriptionRecord {
                    filter: TopicFilter::parse("cmd/#").unwrap(),
                    options: SubscriptionOptions {
                        max_qos: QoS::AtLeastOnce,
                        ..SubscriptionOptions::default()
                    },
                    identifier: None,
                }],
                outbound: Vec::new(),
                inbound_awaiting_pubrel: Vec::new(),
                queue: vec![queued],
                will: None,
            },
            remaining_secs: 1800,
            will: Some((message("will/t", "bye", QoS::AtMostOnce, false), 10)),
        }],
        file_topics: vec!["r/t".into(), "r/expired".into()],
        file_sessions: vec!["dev".into(), "ghost".into()],
    };
    let (mut s, recorder) = persistent_state(restored);
    assert_eq!(s.sessions.len(), 1);
    assert_eq!(
        s.subscription_count(),
        1,
        "the subscription is routable offline"
    );
    assert_eq!(s.wills.len(), 1, "the delayed Will is pending again");
    assert!(s.next_deadline().is_some());

    // A client comes back and gets its queue; a new subscriber gets the
    // retained message.
    let back = ConnectionId::new();
    let mut connected = s.connect_session("dev".into(), back, persistent_request(), Instant::now());
    assert!(connected.session_present);
    assert_eq!(payloads(&mut connected.outbox), ["from before"]);
    assert_eq!(s.wills.len(), 0, "reconnecting cancels the Will");
    let (watcher, mut rx) = join(&mut s, "watcher");
    s.subscribe(watcher, vec![sub("r/#", QoS::AtMostOnce)]);
    assert_eq!(payloads(&mut rx), ["kept"]);

    // The first flush deletes what the file had and the state doesn't.
    flush(&mut s);
    let batches = recorder.batches.lock().unwrap();
    let deleted_topics: Vec<_> = batches[0]
        .changes
        .iter()
        .filter_map(|c| match c {
            Change::DeleteRetained(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(deleted_topics, ["r/expired"]);
    let deleted_sessions: Vec<_> = batches[0]
        .changes
        .iter()
        .filter_map(|c| match c {
            Change::DeleteSession(id) => Some(id.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(deleted_sessions, ["ghost"]);
}

#[test]
fn finish_writes_what_is_left() {
    let (mut s, recorder) = persistent_state(Restored::default());
    s.publish(message("r/t", "last", QoS::AtMostOnce, true));
    s.persist_finish(Instant::now());
    let batches = recorder.batches.lock().unwrap();
    assert_eq!(batches.len(), 1);
    assert!(matches!(
        batches[0].changes.first(),
        Some(Change::PutRetained(_))
    ));
}
