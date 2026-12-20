//! The demo application (a `Handler` for the adapter).

use alloc::format;
use core::fmt::Arguments;

use embassy_time::{Duration, Instant, Timer};
use kestrel_client::embedded::Handler;
use kestrel_client::{
    Client, ClientError, Event, OutgoingMessage, QoS, Subscription, SubscriptionOptions,
    TopicFilter, TopicName,
};

use crate::config::CLIENT_ID;

const PERIOD: Duration = Duration::from_secs(5);

/// Subscribes to `devices/<id>/cmd`, publishes a counter to
/// `devices/<id>/telemetry` every 5 s (QoS 1) and echoes commands to
/// `devices/<id>/echo`.
///
/// The ACL must allow that, for example:
/// `{ allow = "readwrite", topic = "devices/%c/#" }`.
#[derive(Debug)]
pub struct Demo {
    /// Where log lines go (defmt, UART...): a plain function, so this crate
    /// doesn't pick a logging library for the board.
    log: fn(Arguments<'_>),
    next_publish: Instant,
    counter: u32,
    connected: bool,
}

impl Demo {
    /// A demo application logging through `log`.
    #[must_use]
    pub fn new(log: fn(Arguments<'_>)) -> Self {
        Self {
            log,
            next_publish: Instant::from_millis(0),
            counter: 0,
            connected: false,
        }
    }

    /// True once after a successful connection: time to reset the backoff.
    pub fn take_connected(&mut self) -> bool {
        core::mem::take(&mut self.connected)
    }

    /// Log a line from the board code.
    pub fn log(&self, line: Arguments<'_>) {
        (self.log)(line);
    }

    fn publish(
        client: &mut Client,
        leaf: &str,
        payload: bytes::Bytes,
        now: u64,
    ) -> Result<(), ClientError> {
        let Ok(topic) = TopicName::parse(&format!("devices/{CLIENT_ID}/{leaf}")) else {
            return Err(ClientError::InvalidOptions(
                "client id not usable in a topic",
            ));
        };
        let mut message = OutgoingMessage::new(topic, payload);
        message.qos = QoS::AtLeastOnce;
        match client.publish(message, now) {
            // A full window or buffer is normal on a slow link: skip.
            Err(ClientError::InflightFull | ClientError::TransmitBufferFull) => Ok(()),
            other => other.map(drop),
        }
    }
}

impl Handler for Demo {
    async fn wait(&mut self) {
        // An absolute deadline: dropping and re-creating this future (which
        // the adapter does) doesn't move it.
        Timer::at(self.next_publish).await;
    }

    fn act(&mut self, client: &mut Client, now: u64) -> Result<(), ClientError> {
        self.next_publish = Instant::now() + PERIOD;
        self.counter = self.counter.wrapping_add(1);
        let payload = format!("{{\"count\":{}}}", self.counter);
        Self::publish(client, "telemetry", payload.into(), now)
    }

    fn event(&mut self, event: Event, client: &mut Client, now: u64) -> Result<(), ClientError> {
        match event {
            Event::Connected(info) => {
                self.connected = true;
                (self.log)(format_args!(
                    "connected (session resumed: {})",
                    info.session_present
                ));
                let Ok(filter) = TopicFilter::parse(&format!("devices/{CLIENT_ID}/cmd")) else {
                    return Err(ClientError::InvalidOptions(
                        "client id not usable in a topic",
                    ));
                };
                let options = SubscriptionOptions {
                    max_qos: QoS::AtLeastOnce,
                    ..SubscriptionOptions::default()
                };
                client.subscribe(alloc::vec![Subscription { filter, options }], now)?;
            }
            Event::Message(message) => {
                (self.log)(format_args!(
                    "message on {}: {} bytes",
                    message.topic.as_str(),
                    message.payload.len()
                ));
                Self::publish(client, "echo", message.payload, now)?;
            }
            Event::Subscribed { reason_codes, .. } => {
                (self.log)(format_args!("subscribed: {reason_codes:?}"));
            }
            Event::PublishFailed { reason_code, .. } => {
                (self.log)(format_args!("publish failed: {reason_code:?}"));
            }
            _ => {}
        }
        Ok(())
    }
}
