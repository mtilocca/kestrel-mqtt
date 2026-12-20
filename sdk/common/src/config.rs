//! Settings baked in at build time:
//!
//! | variable | meaning | default |
//! |---|---|---|
//! | `KESTREL_WIFI_SSID`, `KESTREL_WIFI_PASS` | Wi-Fi (Wi-Fi boards) | none |
//! | `KESTREL_BROKER` | broker `IPv4:port` | `192.168.1.10:8883` |
//! | `KESTREL_SERVER_NAME` | DNS name in the broker's certificate | `kestrel.local` |
//! | `KESTREL_CA_FILE` | CA certificate (PEM) that signed it | none: TLS refuses to connect |
//! | `KESTREL_USER`, `KESTREL_PASSWORD` | login | none |
//! | `KESTREL_CLIENT_ID` | client id | `kestrel-device` |
//!
//! `option_env!` reads them while compiling, so they end up **in the flash
//! image**: treat a built firmware file as holding the password.

use core::net::SocketAddrV4;

use kestrel_client::ClientOptions;

/// CA certificate in DER form (empty when `KESTREL_CA_FILE` was not set).
pub const CA_DER: &[u8] = include!(concat!(env!("OUT_DIR"), "/ca.rs"));

/// Wi-Fi network name.
pub const WIFI_SSID: &str = or(option_env!("KESTREL_WIFI_SSID"), "");
/// Wi-Fi password.
pub const WIFI_PASSWORD: &str = or(option_env!("KESTREL_WIFI_PASS"), "");
/// Name checked against the broker's certificate.
pub const SERVER_NAME: &str = or(option_env!("KESTREL_SERVER_NAME"), "kestrel.local");
/// MQTT client id.
pub const CLIENT_ID: &str = or(option_env!("KESTREL_CLIENT_ID"), "kestrel-device");

const fn or(value: Option<&'static str>, default: &'static str) -> &'static str {
    match value {
        Some(value) => value,
        None => default,
    }
}

/// The broker's address, or `None` if `KESTREL_BROKER` isn't `IPv4:port`.
#[must_use]
pub fn broker() -> Option<SocketAddrV4> {
    or(option_env!("KESTREL_BROKER"), "192.168.1.10:8883")
        .parse()
        .ok()
}

/// Client options sized for a microcontroller: small packets and windows,
/// a resumable session (one hour), a 30 s keep-alive.
#[must_use]
pub fn options() -> ClientOptions {
    let mut options = ClientOptions::new(CLIENT_ID);
    options.keep_alive_secs = 30;
    options.session_expiry_secs = 3600;
    options.max_packet_size = 4096;
    options.receive_maximum = 8;
    options.max_inflight = 8;
    options.max_pending_acks = 4;
    options.max_events = 16;
    options.max_transmit_buffer = 8 * 1024;
    options.username = option_env!("KESTREL_USER").map(alloc::string::String::from);
    options.password =
        option_env!("KESTREL_PASSWORD").map(|p| bytes::Bytes::from_static(p.as_bytes()));
    options
}
