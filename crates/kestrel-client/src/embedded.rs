//! The embedded adapter (feature **`embedded`**): drives the sans-I/O
//! [`Client`] over any async byte stream that implements
//! [`embedded_io_async`], with timers from [`embassy_time`]. No `std`: the
//! same code runs on STM32 (embassy-net), ESP32 (embassy on esp-hal) and, in
//! the tests, on Linux (ADR-072).
//!
//! ```text
//!              ┌──────── run() ─────────┐
//!   reader ───►│ Client::handle_bytes   │──► Handler::event   (CONNACK, messages, acks)
//!   writer ◄───│ Client::poll_transmit  │◄── Handler::act     (publish, subscribe, disconnect)
//!              │ keep-alive timer       │◄── Handler::wait    ("I want to act now")
//!              └────────────────────────┘
//! ```
//!
//! **Why two halves (`reader`, `writer`)?** A read must be able to stay
//! pending while we write (a keep-alive ping, a sensor reading). `run` keeps
//! one read future alive until it finishes and never drops it half way:
//! dropping it is harmless on a plain TCP socket, but a TLS library that has
//! read half a record would lose its place. With two halves the borrow
//! checker lets us write while that read future still borrows the reader.
//! `TcpSocket::split()` gives you the halves.
//!
//! **Memory** is bounded by [`ClientOptions`](crate::ClientOptions) (lower the
//! defaults on a microcontroller) plus the read buffer you pass in.
//!
//! **Reconnect**: `run` returns when the connection ends. Call it again with
//! the same [`Client`] after [`Backoff::next_delay`]: if
//! `session_expiry_secs > 0` the session is resumed (unacknowledged QoS 1/2
//! messages are sent again, and the broker delivers what it queued for us).

use alloc::format;
use core::future::Future;
use core::pin::pin;

use embassy_futures::select::{Either3, select3};
use embassy_time::{Duration, Instant, Timer};
use embedded_io_async::{Error as _, Read, Write};

use crate::{Client, ClientError, Event};

/// The application's side of a running connection.
///
/// All methods get the [`Client`], so they can publish, subscribe or
/// disconnect; `now` is the time in milliseconds those calls take. The bytes
/// they queue are written as soon as the method returns.
pub trait Handler {
    /// Resolves when the application wants to act: a sensor timer, a
    /// channel from another task... Only polled while connected.
    ///
    /// It must be **cancel-safe** (dropped and called again without losing
    /// anything): `Timer::at`, `Ticker::next` and `Channel::receive` are.
    /// It must not be ready all the time, or incoming data is never read.
    ///
    /// The default never resolves (a subscribe-only application).
    fn wait(&mut self) -> impl Future<Output = ()> {
        core::future::pending()
    }

    /// Called after [`wait`](Self::wait) resolved.
    ///
    /// # Errors
    /// An error ends [`run`]. A full window ([`ClientError::InflightFull`])
    /// is normal: handle it here (skip the sample, or keep it for later)
    /// instead of returning it.
    fn act(&mut self, _client: &mut Client, _now: u64) -> Result<(), ClientError> {
        Ok(())
    }

    /// Something happened: connected, a message, an acknowledgement...
    ///
    /// # Errors
    /// An error ends [`run`].
    fn event(&mut self, event: Event, client: &mut Client, now: u64) -> Result<(), ClientError>;
}

/// Milliseconds since boot, the clock the core is driven with.
#[must_use]
pub fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// Runs one connection over an already opened stream (TCP connected, TLS
/// handshake done): sends CONNECT, then moves bytes, timers and events until
/// the connection ends.
///
/// `buf` is the read buffer; a few hundred bytes to a few KiB is plenty
/// (bigger packets simply take several reads). Give your socket a timeout:
/// a write to a dead link is only noticed by the transport.
///
/// # Errors
/// Why the connection ended. `Ok(())` only after the application called
/// [`Client::disconnect`]. In every case the client is left disconnected,
/// ready for the next `run`, and every pending event was handed over.
pub async fn run<R, W, H>(
    client: &mut Client,
    reader: &mut R,
    writer: &mut W,
    buf: &mut [u8],
    handler: &mut H,
) -> Result<(), ClientError>
where
    R: Read,
    W: Write,
    H: Handler,
{
    if buf.is_empty() {
        return Err(ClientError::InvalidOptions("the read buffer is empty"));
    }
    client.connect(now_ms())?;
    let result = drive(client, reader, writer, buf, handler).await;
    if result.is_err() {
        // Best effort: acks (or the DISCONNECT explaining a protocol error)
        // queued before the failure.
        let _ = flush(client, writer).await;
    }
    client.connection_lost();
    // Nothing decoded is lost (ADR-055): hand over what is still queued.
    while let Some(event) = client.poll_event() {
        let _ = handler.event(event, client, now_ms());
    }
    result
}

async fn drive<R, W, H>(
    client: &mut Client,
    reader: &mut R,
    writer: &mut W,
    buf: &mut [u8],
    handler: &mut H,
) -> Result<(), ClientError>
where
    R: Read,
    W: Write,
    H: Handler,
{
    let mut was_connected = false;
    loop {
        let space = client.receive_capacity().min(buf.len());
        let read_into = buf.get_mut(..space).unwrap_or_default();
        // The block limits how long `read` borrows `buf`: the future is gone
        // by the time we look at the bytes it wrote.
        let n = {
            // `pin!`: the future is polled again and again in the inner loop
            // without being recreated, so it must not move in memory.
            let mut read = pin!(reader.read(read_into));
            loop {
                client.handle_bytes(&[], now_ms())?;
                while let Some(event) = client.poll_event() {
                    if matches!(event, Event::Connected(_)) {
                        was_connected = true;
                        // The next connection resumes this session.
                        if client.options().session_expiry_secs > 0 {
                            client.set_clean_start(false);
                        }
                    }
                    handler.event(event, client, now_ms())?;
                    // Room for more events: decode what is already buffered.
                    client.handle_bytes(&[], now_ms())?;
                }
                flush(client, writer).await?;
                if was_connected && !client.is_connected() {
                    // The application disconnected; DISCONNECT is sent.
                    return Ok(());
                }

                let deadline = client.next_deadline();
                let connected = client.is_connected();
                // Each `select3` creates the timer and `wait` futures anew and
                // drops them again; only `read` lives on.
                let woke = select3(
                    sleep_until(deadline),
                    async {
                        if connected {
                            handler.wait().await;
                        } else {
                            core::future::pending::<()>().await;
                        }
                    },
                    read.as_mut(),
                )
                .await;
                match woke {
                    Either3::First(()) => client.handle_timeout(now_ms())?,
                    Either3::Second(()) => handler.act(client, now_ms())?,
                    Either3::Third(read) => {
                        break read
                            .map_err(|err| ClientError::Io(format!("read: {:?}", err.kind())))?;
                    }
                }
            }
        };
        if n == 0 {
            return Err(ClientError::ConnectionClosed);
        }
        let now = now_ms();
        client.handle_bytes(buf.get(..n).unwrap_or_default(), now)?;
        // Under a steady stream of data the timer above may never win: run
        // the keep-alive here too.
        client.handle_timeout(now)?;
    }
}

/// Writes everything the core wants to send.
async fn flush<W: Write>(client: &mut Client, writer: &mut W) -> Result<(), ClientError> {
    let failed = |err: W::Error| ClientError::Io(format!("write: {:?}", err.kind()));
    let mut wrote = false;
    while let Some(bytes) = client.poll_transmit() {
        writer.write_all(&bytes).await.map_err(failed)?;
        wrote = true;
    }
    if wrote {
        writer.flush().await.map_err(failed)?;
    }
    Ok(())
}

async fn sleep_until(deadline_ms: Option<u64>) {
    match deadline_ms {
        Some(at) => Timer::at(Instant::from_millis(at)).await,
        None => core::future::pending().await,
    }
}

/// Exponential reconnect delay: 1 s, 2 s, 4 s ... up to 60 s. Call
/// [`reset`](Self::reset) once connected.
#[derive(Debug, Clone, Default)]
pub struct Backoff {
    attempts: u32,
}

impl Backoff {
    /// The longest delay, in seconds.
    pub const MAX_SECS: u64 = 60;

    /// Starts at one second again.
    pub fn reset(&mut self) {
        self.attempts = 0;
    }

    /// How long to wait before the next attempt.
    pub fn next_delay(&mut self) -> Duration {
        let secs = (1u64 << self.attempts.min(6)).min(Self::MAX_SECS);
        self.attempts = self.attempts.saturating_add(1);
        Duration::from_secs(secs)
    }
}
