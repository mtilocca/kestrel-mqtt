//! The device's TLS path (embedded-tls + our verification) against a real
//! Kestrel broker's TLS listener on 127.0.0.1.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers; a panic is a test failure"
)]

use std::net::SocketAddr;
use std::time::Duration;

use embedded_io_adapters::tokio_1::FromTokio;
use kestrel_broker::tls::TlsSettings;
use kestrel_broker::{BrokerConfig, Listener, serve_listeners};
use kestrel_sdk::kestrel_client::embedded::Handler;
use kestrel_sdk::kestrel_client::{
    Client, ClientError, ClientOptions, Event, OutgoingMessage, ReasonCode, Subscription,
    SubscriptionOptions, TopicFilter, TopicName,
};
use kestrel_sdk::{Buffers, tls_session};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, KeyUsagePurpose};

fn ca() -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}

/// A broker with a TLS listener whose certificate (for `name`) is signed by
/// `ca`; `through_intermediate` puts an intermediate CA in between.
async fn broker(
    ca: &CertifiedIssuer<'static, KeyPair>,
    name: &str,
    through_intermediate: bool,
) -> SocketAddr {
    let key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec![name.to_owned()]).unwrap();
    let chain = if through_intermediate {
        let mut middle = CertificateParams::new(Vec::<String>::new()).unwrap();
        middle.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        middle.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let middle = CertifiedIssuer::signed_by(middle, KeyPair::generate().unwrap(), ca).unwrap();
        params.signed_by(&key, &middle).unwrap().pem() + &middle.pem()
    } else {
        params.signed_by(&key, ca).unwrap().pem()
    };
    let dir = std::env::temp_dir().join(format!(
        "kestrel-sdk-test-{}-{}",
        std::process::id(),
        rand_core::RngCore::next_u64(&mut rand_core::OsRng)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert_file, key_file) = (dir.join("server.pem"), dir.join("server-key.pem"));
    std::fs::write(&cert_file, chain).unwrap();
    std::fs::write(&key_file, key.serialize_pem()).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let settings = TlsSettings {
        cert_file,
        key_file,
        min_version: kestrel_broker::tls::TlsVersion::V1_3,
        client_auth: kestrel_broker::tls::ClientAuth::Off,
        client_ca_file: None,
        crl_files: Vec::new(),
        identity: kestrel_broker::tls::IdentitySource::CommonName,
    };
    let tls = kestrel_broker::tls::TlsServer::new(&settings).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve_listeners(
        vec![Listener::tls(listener, std::sync::Arc::new(tls))],
        BrokerConfig::default(),
        CancellationToken::new(),
    ));
    addr
}

/// Subscribes, publishes to itself (bigger than one read), then disconnects
/// once the message is back: data in both directions under TLS.
#[derive(Default)]
struct Loopback {
    received: usize,
}

const PAYLOAD: usize = 3000;

impl Handler for Loopback {
    fn event(&mut self, event: Event, client: &mut Client, now: u64) -> Result<(), ClientError> {
        let topic = "loop/back";
        match event {
            Event::Connected(_) => {
                let filter = TopicFilter::parse(topic).unwrap();
                let options = SubscriptionOptions::default();
                client.subscribe(vec![Subscription { filter, options }], now)?;
            }
            Event::Subscribed { .. } => {
                let topic = TopicName::parse(topic).unwrap();
                let message = OutgoingMessage::new(topic, vec![5u8; PAYLOAD]);
                client.publish(message, now)?;
            }
            Event::Message(message) => {
                self.received = message.payload.len();
                client.disconnect(ReasonCode::Success, now)?;
            }
            _ => {}
        }
        Ok(())
    }
}

async fn connect(addr: SocketAddr, ca_der: &[u8], name: &str) -> (Result<(), ClientError>, usize) {
    let socket = TcpStream::connect(addr).await.unwrap();
    let (reader, writer) = socket.into_split();
    let mut client = Client::new(ClientOptions::new("device"));
    let mut buffers = Box::new(Buffers::new());
    let mut app = Loopback::default();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        tls_session(
            FromTokio::new(reader),
            FromTokio::new(writer),
            ca_der,
            name,
            &mut rand_core::OsRng,
            &mut client,
            &mut buffers,
            &mut app,
        ),
    )
    .await
    .expect("session ends");
    (result, app.received)
}

#[tokio::test]
async fn verified_tls_session_with_the_kestrel_broker() {
    let ca = ca();
    let addr = broker(&ca, "kestrel.local", false).await;
    let (result, received) = connect(addr, ca.der(), "kestrel.local").await;
    assert_eq!(result, Ok(()));
    assert_eq!(received, PAYLOAD);
}

#[tokio::test]
async fn untrusted_certificates_are_refused() {
    let good = ca();
    let addr = broker(&good, "kestrel.local", false).await;
    let refused = |(result, received): (Result<(), ClientError>, usize)| {
        assert!(matches!(result, Err(ClientError::Tls(_))), "{result:?}");
        assert_eq!(received, 0);
    };
    // Another CA.
    refused(connect(addr, ca().der(), "kestrel.local").await);
    // Another name.
    refused(connect(addr, good.der(), "other.local").await);
    // Signed by an intermediate, not directly by the CA.
    let addr = broker(&good, "kestrel.local", true).await;
    refused(connect(addr, good.der(), "kestrel.local").await);
    // No CA at all.
    refused(connect(addr, &[], "kestrel.local").await);
}
