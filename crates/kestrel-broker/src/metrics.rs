//! The Prometheus endpoint (ADR-081): `GET /metrics` in the text format, and
//! nothing else. Hand-written on purpose: one method, one path, no HTTP
//! framework to carry (and keep patched) on a gateway.
//!
//! There is no authentication: whoever can reach the address can read the
//! numbers, so it binds to loopback unless the operator says otherwise. Every
//! resource is bounded: [`MAX_REQUESTS`] at once, [`MAX_REQUEST_BYTES`] of
//! request, [`TIMEOUT`] per request.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::control::Stats;
use crate::stats::StatsSource;

/// Requests served at once; more are closed at once.
pub const MAX_REQUESTS: usize = 4;
/// Largest request (line and headers) read.
pub const MAX_REQUEST_BYTES: usize = 4096;
/// Time for a whole request and its answer.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// The text format: <https://prometheus.io/docs/instrumenting/exposition_formats/>.
fn render(stats: &Stats) -> String {
    let mut out = format!(
        "# TYPE kestrel_build_info gauge\nkestrel_build_info{{version=\"{}\"}} 1\n",
        stats.version
    );
    for (name, value) in stats.values() {
        let name = name.replace('/', "_");
        let kind = if name.ends_with("_total") {
            "counter"
        } else {
            "gauge"
        };
        // Writing to a `String` can't fail.
        let _ = write!(
            out,
            "# TYPE kestrel_{name} {kind}\nkestrel_{name} {value}\n"
        );
    }
    out
}

/// Status line and body for a request's first line.
fn answer(request: &[u8], stats: impl FnOnce() -> Stats) -> (&'static str, String) {
    let mut words = request
        .split(|&b| b == b'\r')
        .next()
        .unwrap_or_default()
        .split(|&b| b == b' ');
    match (words.next(), words.next()) {
        (Some(b"GET"), Some(b"/metrics")) => ("200 OK", render(&stats())),
        (Some(b"GET"), _) => ("404 Not Found", "only /metrics is here\n".to_owned()),
        _ => ("405 Method Not Allowed", "only GET\n".to_owned()),
    }
}

/// Reads one request, answers it, closes.
async fn handle(mut stream: TcpStream, source: &StatsSource) -> std::io::Result<()> {
    // A fixed buffer: a request can never make us allocate more.
    let mut buffer = [0u8; MAX_REQUEST_BYTES];
    let mut len = 0;
    let (status, body) = loop {
        let Some(free) = buffer.get_mut(len..).filter(|free| !free.is_empty()) else {
            break (
                "431 Request Header Fields Too Large",
                "request too large\n".to_owned(),
            );
        };
        let n = stream.read(free).await?;
        if n == 0 {
            return Ok(()); // closed before a whole request
        }
        len += n;
        let request = buffer.get(..len).unwrap_or_default();
        if request.windows(4).any(|w| w == b"\r\n\r\n") {
            break answer(request, || source.snapshot());
        }
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

/// Serves `/metrics` on `listener` until shutdown.
pub(crate) async fn serve(
    listener: Arc<TcpListener>,
    source: Arc<StatsSource>,
    shutdown: CancellationToken,
) {
    let slots = Arc::new(Semaphore::new(MAX_REQUESTS));
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = shutdown.cancelled() => return,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(err) => {
                // E.g. out of file descriptors: don't spin.
                warn!(%err, "metrics: accept failed");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            debug!("metrics: too many requests at once, closing");
            continue;
        };
        let source = Arc::clone(&source);
        tokio::spawn(async move {
            match tokio::time::timeout(TIMEOUT, handle(stream, &source)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => debug!(%err, "metrics: request failed"),
                Err(_elapsed) => debug!("metrics: request timed out"),
            }
            drop(slot);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_format() {
        let text = render(&Stats {
            version: "1.2.3".into(),
            clients_connected: 2,
            messages_sent_total: 7,
            ..Stats::default()
        });
        assert!(text.contains("kestrel_build_info{version=\"1.2.3\"} 1\n"));
        assert!(
            text.contains("# TYPE kestrel_clients_connected gauge\nkestrel_clients_connected 2\n")
        );
        assert!(text.contains(
            "# TYPE kestrel_messages_sent_total counter\nkestrel_messages_sent_total 7\n"
        ));
        // Every sample line is `name[{labels}] number`.
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let (name, value) = line.rsplit_once(' ').unwrap_or_default();
            assert!(
                name.starts_with("kestrel_") && !name.contains('/'),
                "{line}"
            );
            assert!(value.parse::<u64>().is_ok(), "{line}");
        }
    }

    #[test]
    fn only_get_metrics() {
        let status = |request: &[u8]| answer(request, Stats::default).0;
        assert_eq!(status(b"GET /metrics HTTP/1.1\r\n\r\n"), "200 OK");
        assert_eq!(status(b"GET / HTTP/1.1\r\n\r\n"), "404 Not Found");
        assert_eq!(
            status(b"POST /metrics HTTP/1.1\r\n\r\n"),
            "405 Method Not Allowed"
        );
        assert_eq!(status(b"\r\n\r\n"), "405 Method Not Allowed");
    }
}
