# Kestrel embedded SDK

An MQTT 5 client for microcontrollers: the `no_std` core of
[`kestrel-client`](../crates/kestrel-client) plus its `embedded` adapter,
which drives it over any `embedded-io-async` stream (embassy-net TCP, or TLS
on top of it).

> **Status: the examples build; none has been run on real hardware yet.**
> The adapter and the TLS path are tested on a PC against a real Kestrel
> broker. Pins, clocks and Wi-Fi bring-up are unverified until flashed.

| Folder | What | State |
| --- | --- | --- |
| [`common/`](common) | settings, verified TLS, the demo application | tested on the host; builds for `thumbv7em-none-eabihf` |
| [`stm32h753/`](stm32h753) | NUCLEO-H753ZI, on-board Ethernet | builds, **not run on hardware** |
| [`stm32u575-st67/`](stm32u575-st67) | NUCLEO-U575ZI-Q + ST67W611M1 Wi-Fi | builds, **not run on hardware**; third-party Wi-Fi driver |
| [`esp32s3/`](esp32s3) | ESP32-S3, Wi-Fi | builds, **not run on hardware** |
| STM32F4 / F7 | no board | the adapter and `common` build for the target; no board example |

## What the demo does

Connects (TLS, login), resumes its session after a reconnect, subscribes to
`devices/<client id>/cmd`, publishes `{"count":n}` to
`devices/<client id>/telemetry` every 5 s with QoS 1, and echoes commands to
`devices/<client id>/echo`.

## 1. Broker side

The development certificates only work on the broker's own machine, so a
device needs a CA and a server certificate of your own. **ECDSA P-256**, and
the server certificate signed **directly** by the CA:

```bash
openssl ecparam -name prime256v1 -genkey -noout -out ca-key.pem
openssl req -x509 -new -key ca-key.pem -sha256 -days 3650 -subj "/CN=My Kestrel CA" -out ca.pem
openssl ecparam -name prime256v1 -genkey -noout -out server-key.pem
openssl req -new -key server-key.pem -subj "/CN=kestrel.local" -out server.csr
printf 'subjectAltName=DNS:kestrel.local,DNS:localhost\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n' > server.ext
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca-key.pem -CAcreateserial \
  -sha256 -days 825 -extfile server.ext -out server.pem
chmod 600 server-key.pem
kestrel admin passwd add device -f passwd
```

`kestrel.toml`:

```toml
[listener]
bind = "0.0.0.0:8883"

[tls]
cert_file = "server.pem"
key_file = "server-key.pem"

[auth]
password_file = "passwd"

[[acl.role]]
name = "device"
rules = [ { allow = "readwrite", topic = "devices/%c/#" } ]

[[acl.user]]
name = "device"
roles = ["device"]
```

Keep `ca-key.pem` off the devices and out of the repository.

## 2. Settings (read at build time)

| Variable | Meaning | Default |
| --- | --- | --- |
| `KESTREL_BROKER` | broker `IPv4:port` (no DNS names) | `192.168.1.10:8883` |
| `KESTREL_SERVER_NAME` | DNS name in the server certificate | `kestrel.local` |
| `KESTREL_CA_FILE` | path to `ca.pem` | unset: TLS refuses to connect |
| `KESTREL_USER`, `KESTREL_PASSWORD` | login | none |
| `KESTREL_CLIENT_ID` | client id (give each device its own) | `kestrel-device` |
| `KESTREL_WIFI_SSID`, `KESTREL_WIFI_PASS` | Wi-Fi boards (WPA2) | empty |

```bash
export KESTREL_BROKER=192.168.1.10:8883 KESTREL_CA_FILE=$PWD/ca.pem
export KESTREL_USER=device KESTREL_PASSWORD='...' KESTREL_WIFI_SSID='...' KESTREL_WIFI_PASS='...'
```

The values end up in the firmware image: **treat the binary as holding the
passwords**.

## 3. Build and flash

```bash
cargo install probe-rs-tools --locked        # STM32 boards
cargo install espup espflash --locked        # ESP32-S3
espup install --targets esp32s3 && . ~/export-esp.sh
rustup target add thumbv7em-none-eabihf
```

| Board | Commands | Flashes with |
| --- | --- | --- |
| NUCLEO-H753ZI | `cd sdk/stm32h753 && cargo run --release` | `probe-rs` over the on-board ST-LINK |
| NUCLEO-U575ZI-Q | `cd sdk/stm32u575-st67 && cargo run --release` (nightly is picked up from `rust-toolchain.toml`) | `probe-rs` over the on-board ST-LINK |
| ESP32-S3 | `. ~/export-esp.sh && cd sdk/esp32s3 && cargo run --release` | `espflash` over USB |

`cargo run` flashes and then prints the device's log.

## 4. Wiring

**NUCLEO-H753ZI.** An Ethernet cable and the ST-LINK USB port. DHCP is used.
RMII pins (in `src/main.rs`): PA1, PA2, PA7, PB13, PC1, PC4, PC5, PG11, PG13.

**NUCLEO-U575ZI-Q + X-NUCLEO-67W61M1.** Plug the expansion board on the
Arduino headers. Pins, taken from ST's X-CUBE-ST67W61 project for this board:

| Signal | STM32 | Arduino |
| --- | --- | --- |
| SPI1 SCK / MISO / MOSI | PA5 / PA6 / PA7 | D13 / D12 / D11 |
| CS (active high) | PD14 | D10 |
| SPI_RDY | PE13 | D3 |
| CHIP_EN | PE11 | D5 |
| BOOT (held low) | PE9 | D6 |

The module must run ST's **T02** mission firmware (flash it with the tools in
X-CUBE-ST67W61). The driver is
[`leftger/st67w611`](https://github.com/leftger/st67w611) v0.2.0: third party,
young, tested by its author on a NUCLEO-WBA65RI, not on a U5. Its T02 mode
is not on crates.io and pins an unreleased embassy revision, hence nightly.
(The crates.io release only has the T01 mode, whose socket receive is not
implemented, so it can't be used.) Another U5 Nucleo: change the chip feature
in `Cargo.toml`, the `--chip` in `.cargo/config.toml` and the pins.

**ESP32-S3.** Nothing to wire: USB only.

## 5. Size

Release builds with TLS, login and Wi-Fi settings, measured from the ELF
files. Stack is not included (it gets the rest of RAM).

| Board | Flash | Static RAM | of which |
| --- | --- | --- | --- |
| STM32H753ZI | 226 KiB | 100 KiB | heap 48 KiB, TLS buffers 21 KiB, socket buffers 8 KiB |
| STM32U575ZI | 253 KiB | 216 KiB | heap 48 KiB, TLS 21 KiB, ST67 driver and packet pool about 130 KiB |
| ESP32-S3 | 662 KiB (with the Wi-Fi driver) | about 216 KiB | heap 112 KiB, TLS 21 KiB, socket buffers 8 KiB |

## 6. TLS: what is and isn't checked

TLS 1.3 with [`embedded-tls`](https://github.com/drogue-iot/embedded-tls)
(`TLS_AES_128_GCM_SHA256`, P-256).

* **Checked:** the server certificate is signed by your CA, its name matches
  `KESTREL_SERVER_NAME`, and the server holds the key.
* **Not checked: expiry dates** (no trusted clock) **and revocation.** A
  stolen server key stays usable until the firmware gets a new CA.
* Certificate chains with intermediates are refused: `embedded-tls` does not
  check that an intermediate is allowed to be a CA.
* No client certificates (mTLS) on the device yet.
* `embedded-tls` has had far less review than rustls, which the broker uses.
* Without `KESTREL_CA_FILE` the firmware **refuses to connect**; it never
  skips verification.

Plain TCP, for a bench only: `cargo run --release --features insecure-plain`
against a `[listener.plain]`. The password and every message travel in clear.

## 7. Using the adapter in your own firmware

Add `kestrel-client` with the `embedded` feature, a global allocator, and an
`embassy-time` driver. Implement `embedded::Handler` (`event`, and `wait` /
`act` if you publish), then call `embedded::run` with the two halves of your
socket; call it again after `Backoff::next_delay` to reconnect.
[`common/src/demo.rs`](common/src/demo.rs) is a complete handler.

* Memory is bounded by `ClientOptions`; start from `config::options()`, not
  from the defaults (those are sized for a PC).
* `Handler::wait` must be cancel-safe (`Timer::at`, `Channel::receive`).
* `publish` returns `InflightFull` or `TransmitBufferFull` when the link is
  slow: skip or retry, don't treat it as fatal.
* Set a socket timeout longer than the keep-alive.
* The session is kept in RAM: it survives reconnects, not a reset.

The host tests:

```bash
cargo test -p kestrel-client --test embedded        # adapter against the broker
cargo test --manifest-path sdk/common/Cargo.toml    # the device's TLS path
```
