//! One connection: TLS 1.3 (embedded-tls) with the server certificate
//! verified, then the adapter's `run` loop.
//!
//! What is checked: the server's certificate is signed by the CA baked into
//! the firmware, its name matches `KESTREL_SERVER_NAME`, and the server
//! proves it holds the key. **Not checked: expiry dates** — these boards have
//! no trusted clock.

use alloc::format;

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, with_timeout};
use embedded_io_async::{ErrorType, Read, Write};
use embedded_tls::pki::CertVerifier;
use embedded_tls::{
    Aes128GcmSha256, Certificate, CertificateEntryRef, CertificateRef, CertificateVerifyRef,
    CryptoProvider, NoClock, TlsCipherSuite, TlsConfig, TlsConnection, TlsContext, TlsError,
    TlsVerifier,
};
use kestrel_client::embedded::{Handler, run};
use kestrel_client::{Client, ClientError};
use rand_core::{CryptoRng, CryptoRngCore, RngCore};

/// The largest certificate chain kept for the signature check, in bytes.
const CERT_SIZE: usize = 2048;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

/// The connection's buffers. About 21 KiB: put it in a `static`
/// (`static_cell`), not on a task's stack.
#[derive(Debug)]
pub struct Buffers {
    /// One whole TLS record from the server (the protocol allows 16 KiB).
    tls_read: [u8; 16_640],
    /// Outgoing TLS records; bigger writes are split.
    tls_write: [u8; 4096],
    /// Decrypted bytes on their way into the client.
    read: [u8; 1024],
}

impl Buffers {
    /// Empty buffers (`const`, so it can initialise a `static`).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tls_read: [0; 16_640],
            tls_write: [0; 4096],
            read: [0; 1024],
        }
    }
}

impl Default for Buffers {
    fn default() -> Self {
        Self::new()
    }
}

/// Makes a board's random number generator usable by embedded-tls, whatever
/// HAL it comes from: pass a closure that fills a slice with random bytes.
///
/// **It must be a true (hardware) random number generator**: the TLS keys
/// are only as secret as these bytes.
pub struct SdkRng<F: FnMut(&mut [u8])>(pub F);

impl<F: FnMut(&mut [u8])> core::fmt::Debug for SdkRng<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SdkRng")
    }
}

impl<F: FnMut(&mut [u8])> RngCore for SdkRng<F> {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0; 4];
        (self.0)(&mut bytes);
        u32::from_le_bytes(bytes)
    }
    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0; 8];
        (self.0)(&mut bytes);
        u64::from_le_bytes(bytes)
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        (self.0)(dest);
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        (self.0)(dest);
        Ok(())
    }
}

impl<F: FnMut(&mut [u8])> CryptoRng for SdkRng<F> {}

/// Runs one connection over an open TCP socket (its two halves): plain TCP
/// with the `insecure-plain` feature, TLS otherwise.
///
/// # Errors
/// Why the connection ended (see [`run`]).
pub async fn session<R, W, H>(
    reader: R,
    writer: W,
    rng: &mut impl CryptoRngCore,
    client: &mut Client,
    buffers: &mut Buffers,
    handler: &mut H,
) -> Result<(), ClientError>
where
    R: Read,
    W: Write<Error = R::Error>,
    H: Handler,
{
    #[cfg(feature = "insecure-plain")]
    {
        let _ = rng;
        let (mut reader, mut writer) = (reader, writer);
        run(client, &mut reader, &mut writer, &mut buffers.read, handler).await
    }
    #[cfg(not(feature = "insecure-plain"))]
    {
        let ca = crate::config::CA_DER;
        let name = crate::config::SERVER_NAME;
        tls_session(reader, writer, ca, name, rng, client, buffers, handler).await
    }
}

/// [`session`] over TLS with an explicit CA (DER) and server name.
///
/// # Errors
/// [`ClientError::Tls`] if there is no CA, the handshake fails or the
/// certificate doesn't verify; otherwise as [`run`].
#[allow(
    clippy::too_many_arguments,
    reason = "one plain function beats a builder used once"
)]
pub async fn tls_session<R, W, H>(
    reader: R,
    writer: W,
    ca_der: &[u8],
    server_name: &str,
    rng: &mut impl CryptoRngCore,
    client: &mut Client,
    buffers: &mut Buffers,
    handler: &mut H,
) -> Result<(), ClientError>
where
    R: Read,
    W: Write<Error = R::Error>,
    H: Handler,
{
    if ca_der.is_empty() {
        return Err(ClientError::Tls(
            "no CA certificate: build with KESTREL_CA_FILE=/path/to/ca.pem".into(),
        ));
    }
    let reader = Mutex::<NoopRawMutex, _>::new(reader);
    let writer = Mutex::<NoopRawMutex, _>::new(writer);
    let socket = Duplex {
        reader: &reader,
        writer: &writer,
    };
    let mut tls: TlsConnection<'_, _, Aes128GcmSha256> =
        TlsConnection::new(socket, &mut buffers.tls_read, &mut buffers.tls_write);
    let config = TlsConfig::new()
        .with_server_name(server_name)
        .with_alpn(&[b"mqtt"]);
    let provider = Provider {
        rng,
        verifier: DirectlySigned {
            ca: ca_der,
            inner: CertVerifier::new(Certificate::X509(ca_der)),
        },
    };
    let failed = |err: TlsError| ClientError::Tls(format!("handshake: {err:?}"));
    with_timeout(
        HANDSHAKE_TIMEOUT,
        tls.open(TlsContext::new(&config, provider)),
    )
    .await
    .map_err(|_| ClientError::ConnectTimeout)?
    .map_err(failed)?;

    let (mut tls_reader, mut tls_writer) = tls.split();
    run(
        client,
        &mut tls_reader,
        &mut tls_writer,
        &mut buffers.read,
        handler,
    )
    .await
}

/// The two TCP halves as one stream, cheap to copy. embedded-tls needs one
/// stream for the handshake and a `Clone` one to split afterwards. Each half
/// has its own async mutex: reading never blocks writing.
struct Duplex<'a, R, W> {
    reader: &'a Mutex<NoopRawMutex, R>,
    writer: &'a Mutex<NoopRawMutex, W>,
}

impl<R, W> Clone for Duplex<'_, R, W> {
    fn clone(&self) -> Self {
        Self {
            reader: self.reader,
            writer: self.writer,
        }
    }
}

impl<R: Read, W: Write<Error = R::Error>> ErrorType for Duplex<'_, R, W> {
    type Error = R::Error;
}

impl<R: Read, W: Write<Error = R::Error>> Read for Duplex<'_, R, W> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.reader.lock().await.read(buf).await
    }
}

impl<R: Read, W: Write<Error = R::Error>> Write for Duplex<'_, R, W> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.writer.lock().await.write(buf).await
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.writer.lock().await.flush().await
    }
}

/// embedded-tls's `rustpki` verifier checks the chain signatures and the
/// name, but not that an intermediate is allowed to be a CA: any
/// certificate from our CA could then vouch for a forged server one. So
/// only a certificate signed **directly** by our CA is accepted.
struct DirectlySigned<'a, S: TlsCipherSuite> {
    ca: &'a [u8],
    inner: CertVerifier<'a, S, NoClock, CERT_SIZE>,
}

impl<S: TlsCipherSuite> TlsVerifier<S> for DirectlySigned<'_, S> {
    fn set_hostname_verification(&mut self, hostname: &str) -> Result<(), TlsError> {
        self.inner.set_hostname_verification(hostname)
    }

    fn verify_certificate(
        &mut self,
        transcript: &S::Hash,
        cert: CertificateRef,
    ) -> Result<(), TlsError> {
        // The leaf alone, or the leaf followed by the CA itself.
        let direct = match cert.entries.get(1..) {
            Some([]) => true,
            Some([CertificateEntryRef::X509(extra)]) => *extra == self.ca,
            _ => false,
        };
        if !direct {
            return Err(TlsError::InvalidCertificate);
        }
        self.inner.verify_certificate(transcript, cert)
    }

    fn verify_signature(&mut self, verify: CertificateVerifyRef) -> Result<(), TlsError> {
        self.inner.verify_signature(verify)
    }
}

struct Provider<'a, RNG, S: TlsCipherSuite> {
    rng: RNG,
    verifier: DirectlySigned<'a, S>,
}

impl<RNG: CryptoRngCore> CryptoProvider for Provider<'_, RNG, Aes128GcmSha256> {
    type CipherSuite = Aes128GcmSha256;
    type Signature = &'static [u8];

    fn rng(&mut self) -> impl CryptoRngCore {
        &mut self.rng
    }

    fn verifier(&mut self) -> Result<&mut impl TlsVerifier<Aes128GcmSha256>, TlsError> {
        Ok(&mut self.verifier)
    }
}
