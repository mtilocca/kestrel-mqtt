# Changelog

All notable changes to Kestrel are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). While the version is `0.x`,
releases are previews: configuration keys and behaviour may still change, and
every such change is listed here.

## [Unreleased]

## [0.2.0] - 2026-12-21

Operable and restart-safe: the broker keeps its state across restarts, can be
watched (`$SYS`, Prometheus) and managed while running (`kestrel admin`),
comes with a load generator, and the embedded client gets a preview SDK.
Upgrading from 0.1.0: nothing in your configuration needs to change.
Persistence is on by default and creates `kestrel.redb` in the state
directory; set `[persistence] enabled = false` to keep the 0.1.0 behaviour.
WebSockets and bridging to cloud brokers move to 0.3.0. Building from source
now needs Rust 1.90 (the persistence database requires it, ADR-094).

### Added

- **Admin over MQTT** (ADR-071, ADR-080, ADR-083): request/response commands
  on `$CONTROL/kestrel/v1/…` (list or disconnect clients, list or delete
  sessions, add, change or delete users, read or replace the ACL, reload,
  statistics), allowed only to the `admin` role or an explicit rule, never
  routed, retained or logged with their payload, every change audited. The
  new `kestrel admin clients|sessions|users|acl|reload|stats` subcommands
  speak it over TLS. Users and the ACL can be changed remotely when their
  files are writable by the broker (`auth.password_file` and `acl.file`; under
  the systemd unit keep them in `/var/lib/kestrel`, see the security guide).
- **Embedded client SDK, preview** (ADR-072, `sdk/`): an `embassy` adapter for
  `kestrel-client` (feature `embedded`, `no_std`) with TLS on the device
  (`embedded-tls`, pinned CA), and examples for the ESP32-S3, the STM32H753ZI
  (Ethernet) and the STM32U575 with the ST67 Wi-Fi module. They build in CI;
  they have **not been run on hardware yet**. STM32F is a build target only.
- **Quick start for Linux** (`examples/quickstart/`): a step-by-step guide and
  three scripts: fake sensors and motors, a live terminal dashboard, and a
  performance and admin console.
- `kestrel bench`, a load generator in the binary (Cargo feature `bench`, on
  by default): fan-out, fan-in and pair scenarios, QoS 0/1/2, payload size,
  rate or full speed, connection-rate and memory-per-connection runs; reports
  throughput, loss, duplicates, out-of-order, latency percentiles (HDR-style
  histogram), its own CPU and the broker's CPU and memory; table, JSON and CSV
  output. `scripts/bench/run-matrix.sh` runs the comparison matrix against
  Kestrel and Mosquitto under memory caps; method and limits in
  `docs/benchmarks.md` (ADR-090 to ADR-093).
- `kestrel-client`: `AsyncClient::publish_start`, which hands a message to the
  driver and returns before the acknowledgement (`PendingPublish::wait`), for
  keeping several QoS 1/2 messages in flight from one task.
- `$SYS/kestrel/…` statistics (retained, every `[sys] interval`), readable
  only by the `admin` role or an explicit rule.
- An optional Prometheus endpoint (`[metrics] bind`, `GET /metrics`), off
  unless configured; built into the release binaries, `.deb` and Docker image
  (Cargo feature `metrics`).

- **Persistence across restarts** (ADR-084, ADR-086), on by default:
  retained messages, persistent sessions (subscriptions, queued QoS 1/2
  messages, in-flight state), and pending delayed Wills are kept in
  `<state_dir>/kestrel.redb` ([redb](https://crates.io/crates/redb), safe
  Rust) and loaded before the first client connects. A restart or `kill -9`
  loses at most one flush interval (default 1 s); a graceful stop loses
  nothing. New `[persistence]` section (`enabled`, `path`, `sync`,
  `flush_interval`, `max_bytes`, `on_corrupt`) and
  `$SYS/kestrel/persistence/{enabled,errors_total,bytes,last_flush_age_seconds,
  dropped_total}`, also in `kestrel admin stats` and Prometheus. Time spent
  down counts toward session, message and Will expiry; a clock that went
  backwards counts as no downtime. A disk error never stops the broker; a
  corrupt file is moved aside; a file from a newer Kestrel is refused. Cargo
  feature `persistence` (on in the `kestrel` binary). The file holds payloads
  in clear text: see the security guide.

### Security

- Deleting a user, or setting a new password, over `$CONTROL` now
  disconnects that user's live connections (DISCONNECT `0x98`); a deleted
  user's stored sessions are removed, so a new user with the same name does
  not inherit them (ADR-083).
- User names can no longer contain invisible Unicode format characters (such
  as U+202E) that disguise names in lists and logs.
- Documented: write access to `acl/set` or `users/set-password` equals full
  admin; use `kestrel admin users` while the broker runs.

### Fixed

- A stale temporary file no longer blocks every later write of the password
  or ACL file; a symlinked file stays a symlink; a refused `chown` (for
  example under the systemd unit's system call filter) no longer aborts the
  write.
- Refused connections without credentials (health checks) no longer count in
  `auth/failures_total`; they still count in `clients/refused_total`.
- The development server certificate now carries Authority and Subject Key
  Identifiers, so strict verifiers (Python 3.13) accept it. An older
  development certificate without them is replaced at the next start; the
  CA and the password are kept.

## [0.1.0] - 2026-12-01

The first public release: an MQTT 5 broker for embedded Linux gateways,
secure by default, plus the `kestrel` command-line tools.

### Added

- **MQTT 5 broker:** connect, keep-alive, publish and subscribe with `+` and
  `#` wildcards, QoS 0, 1 and 2 end to end, retained messages, Will messages
  (with Will Delay), persistent sessions with Session Expiry, client
  takeover, shared subscriptions (`$share/group/filter`), topic aliases from clients,
  Subscription Identifiers, user properties, message expiry, Receive Maximum
  and Maximum Packet Size in both directions. MQTT 3.1.1 clients are refused
  with a clear CONNACK.
- **Secure by default:**
  - TLS 1.2 and 1.3 only (rustls with the `ring` provider), forward-secret
    AEAD cipher suites only, ALPN `mqtt`. Listens on `127.0.0.1:8883` by
    default.
  - On a first run without certificates, Kestrel creates **development
    credentials**: a local CA (name-constrained to localhost), a server
    certificate and an `admin` user with a random password, in its state
    directory. The `kestrel` tools find them by themselves on the same
    machine.
  - Username and password authentication against a password file of
    Argon2id hashes, managed with `kestrel admin passwd`. Unknown users cost
    the same time as known ones.
  - Client certificates (mTLS): `off`, `optional` or `required`, identity
    from the CN, a DNS SAN or a URI SAN, revocation through CRL files.
  - Access control lists: deny by default, roles with `read`, `write`,
    `readwrite` and `deny` rules, `%u` / `%c` substitution, checked on
    publish, on subscribe and on every delivery (retained messages, shared
    groups, queued messages), so a changed rule also applies to stored
    messages. `$`-topics only by explicit rule. A session belongs to the
    user who created it.
  - Plain TCP and anonymous access only with explicit
    `allow_insecure_plain` / `allow_insecure_anonymous`, logged as warnings
    at every start.
- **Bounded memory:** every connection, queue, buffer, session store,
  subscription table and retained store has a limit in bytes; the defaults
  add up to about 200 MiB, sized for a 256 MB device. Settings that would make
  memory unbounded are refused.
- **Denial-of-service protection:** limits on connections (total and per
  address, IPv6 counted per /64), connection rate per address, concurrent
  handshakes, CONNECT timeout (TLS handshake included), keep-alive, packet
  sizes, topic length and depth, subscriptions per client, slow consumers;
  failed logins are throttled per address and user without locking out
  other users; password checks run off the network threads with a
  concurrency cap.
- **Operations:** one TOML configuration file with line and column in every
  error (`kestrel broker check-config`), `KESTREL_*` environment overrides,
  logs on stderr as text or JSON (no payloads or passwords, attacker-supplied
  text escaped), graceful shutdown on SIGTERM / SIGINT (clients get
  DISCONNECT "server shutting down"), reload of certificates, CRLs, the
  password file and ACLs on SIGHUP (a broken file keeps the previous
  configuration), a hardened systemd unit.
- **`kestrel` tools:** `kestrel pub`, `kestrel sub` (QoS 0/1/2, retained,
  persistent sessions, user properties, JSON output), `kestrel health` (for
  Docker and systemd health checks), `kestrel admin passwd`, shell
  completions.
- **Packages:** static binaries for x86_64, aarch64 and armv7 Linux, a
  multi-arch Docker image on GitHub Container Registry, `.deb` packages for
  amd64, arm64 and armhf, and the crates on crates.io
  (`cargo install kestrel-mqtt`). Every artifact is signed with cosign
  (keyless) and has a build-provenance attestation; an SBOM and `SHA256SUMS`
  are attached to the release.
- **Libraries:** `kestrel-codec` and `kestrel-topic` (MQTT 5 encoding and
  topic matching, `no_std`), and `kestrel-client`, a `no_std` MQTT 5 client
  core with a tokio adapter: a preview of the embedded client SDK.

### Security

- The MQTT decoder is fuzzed and tested byte for byte against Eclipse
  Mosquitto; `unsafe` code is forbidden in every Kestrel crate.
- Reviewed before release: an independent security review of the
  authentication, authorisation, TLS and denial-of-service code; all critical
  and major findings were fixed (see docs/00-decisions.md, ADR-068).

### Known limitations

- No `$SYS` status topics, metrics or admin API yet (planned for 0.2).
- Messages and sessions live in memory: a restart loses them (persistence is
  planned).
- No MQTT over WebSockets, no bridging to other brokers, no clustering.
- MQTT 3.1 / 3.1.1 clients are not supported.
- The embedded client SDK is a Rust core only; board adapters, examples and
  a C API are planned for 0.2.

[Unreleased]: https://github.com/mtilocca/kestrel-mqtt/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/mtilocca/kestrel-mqtt/releases/tag/v0.1.0
