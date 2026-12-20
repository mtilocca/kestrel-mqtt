# 16 — Release 0.2.0 Plan: operations, connectivity, embedded SDK

0.1.0 shipped a secure broker. 0.2.0 makes it **operable** (admin, `$SYS`,
metrics, benchmarks), **connected** (WebSockets, bridging to a cloud broker)
and gives devices the **embedded client SDK**. Roadmap: Phase 7 in
[03-roadmap.md](03-roadmap.md), the SDK in [12-release-plan.md](12-release-plan.md) §5.

## 1. Decisions (2026-12-01)

| Topic | Decision |
| --- | --- |
| Q2 admin transport | **MQTT `$CONTROL/kestrel/…` topics**: request/response over MQTT 5 (Response Topic + Correlation Data), protected by TLS, login and the built-in `admin` role. No new listener, no new protocol. `kestrel admin` uses it |
| Q5 WebSockets | **Yes**: MQTT over WebSockets (subprotocol `mqtt`), TLS (`wss`) by default, same auth/ACL/limits as TCP |
| Q10 bridging | **Yes**: Kestrel connects out to an upstream broker as an MQTT 5 client (reusing `kestrel-client`), forwards configured topic patterns in either direction, buffers within a byte budget while offline |
| Metrics | `$SYS/kestrel/…` topics (ACL-restricted) + an optional **Prometheus** text endpoint behind a Cargo feature (loopback by default) |
| Q17 SDK targets | **ESP32-S3** (Xtensa); **STM32H753ZI** (Nucleo, on-board Ethernet), **STM32U** (Nucleo), **STM32F** chips. ESP32-C3/C6 (RISC-V) dropped from 0.2.0 (2026-12-12) |
| `.deb` maintainer | stays the project's issues page: no personal email is published. Docs show downloading with `curl` |
| Benchmark hardware | the user's **Arduino board (16 GB RAM, Linux)**, with Kestrel's memory capped by cgroups at 256 MB and 512 MB to mimic gateways; plus the same runs in Docker on the Mac for regression tracking |
| Q6 persistence | **redb**, **on by default**, 1 s batched flush; retained messages, persistent sessions, queued QoS 1/2 and pending Wills survive restarts and `kill -9` (ADR-084). Pulled forward from Phase 9 (2026-12-20) |
| Release scope (2026-12-20) | 0.2.0 now also contains persistence (M6); WebSockets and the bridge (M4) stay in. Benchmark numbers (M3) are the headline of the announcement. Each milestone is still merged and committed on its own, so any of them can be cut |
| Scope cut (2026-12-20) | **WebSockets and the bridge (M4) move to 0.3.0** so 0.2.0 can ship with persistence, `kestrel bench` and its numbers. M4's design stays in ADR-071/085. 0.2.0 is tagged once the benchmark numbers are in `docs/benchmarks.md` |
| Scope control | two tracks, five milestones, each merged and committed on its own; if one runs long, it moves to 0.3.0 rather than delaying the others |

## 2. Milestones

| # | Milestone | Contents | Exit criteria |
| --- | --- | --- | --- |
| M1 | **Observability** | `$SYS/kestrel/…`: version, uptime, clients (connected, max, refused), messages and bytes in/out, dropped/denied, retained, sessions, memory (RSS + budget use); published every `sys_interval` (default 10 s); deny-by-default (only `admin` or an explicit rule). Prometheus endpoint (feature `metrics`, `127.0.0.1:9883`, no auth beyond binding) | values correct under load in tests; `$SYS` invisible to non-admins; Prometheus output parses |
| M2 | **Admin** | `$CONTROL/kestrel/v1/<command>` with JSON request/response: `clients.list`, `clients.kick`, `sessions.list/delete`, `users.add/delete/list/passwd`, `acl.get/set`, `reload`, `stats`. Every change audited in the log. `kestrel admin` subcommands over TLS. Changes persist to the password file / config (atomic writes) | each command tested end to end over TLS with the admin role; a non-admin gets `0x87`; audit lines present |
| M3 | **Benchmarks** | `kestrel bench`: N publishers / M subscribers, payload, QoS, rate, duration → throughput, p50/p99/p999 latency (HDR histogram), CPU, RSS. `docs/benchmarks.md` with numbers on the Arduino board (cgroup 256 MB / 512 MB) and Docker on the Mac; comparison run against Mosquitto on the same board | reproducible numbers recorded; memory stays inside the budget under the heaviest run |
| M4 | **Connectivity** | WebSockets listener (`[listener.websocket]`, `wss` default, `allow_insecure_plain` for `ws`); bridge (`[[bridge]]`: remote address, TLS/CA/credentials or client cert, topic mappings with direction, QoS, prefix rewrite, store-and-forward budget, reconnect backoff; loop prevention); bridge state in `$SYS` | interop: MQTT.js over `wss`; bridge to Mosquitto and to a second Kestrel both ways, offline buffering, reconnect; no loops |
| M5 | **Embedded SDK** | `kestrel-client` adapters: `embassy-net` (all boards), ESP-IDF / `esp-hal` networking; examples: ESP32-S3 (Xtensa toolchain via espup, esp-hal + embassy, Wi-Fi), STM32H753ZI (embassy-stm32 + Ethernet), STM32F (build target; board example if a board with a network is available), STM32U (network decided by the board's model); TLS on device via `embedded-tls` where it fits, documented RAM/flash per example; CI builds every example target; hardware-in-the-loop by hand against a real Kestrel | each example builds in CI; each runs on the real board, connects over TLS with a password, publishes and subscribes; RAM/flash table published |
| M6 | **Persistence** | redb-backed `SessionStore`/retained store behind the router, dirty-set coalescing, flush thread, `[persistence]` config (ADR-084); `$SYS/kestrel/persistence/…`; startup load with expiry catch-up; corrupt-file handling; graceful flush on SIGTERM | 100 consecutive `kill -9` runs with no corruption and no lost QoS 1/2 older than the flush interval; restart keeps retained, sessions, queues, delayed Wills; e2e scenario extended with a mid-run restart |

C API (`cbindgen` static library) stays for 0.3.0, so the SDK lands first for
Rust firmware.

## 3. Work split (Writer A = client/SDK side, Writer B = broker side)

| Step | Who | What |
| --- | --- | --- |
| 0 | me | contract: `kestrel_broker::control` (`$CONTROL` commands and JSON types, the `Stats` type behind `$SYS` and Prometheus), config sections (§3a), ADR-071; you commit |
| 1 | B | M1 Observability, then M2 Admin (broker side) |
| 1 | A | M5 Embedded SDK (adapters, examples, CI targets) and `kestrel admin` client commands for M2 |
| 2 | me | merge, tests, review of M1+M2 → you commit (release candidate milestone 1) |
| 2b | you | commit round 1 and the admin fixes (done: `a7ecd7b`, `e48be6b`) |
| 3 | me | contract for round 2: ADR-084/085, `[persistence]` config (§3a), plan; you commit |
| 4 | **B** | **M6 persistence**: core/session/broker, `[persistence]`, kill -9 loop test, e2e restart check |
| 4 | **A** | **M3 `kestrel bench`** (+ the benchmark scripts for your board) |
| 5 | me | merge, full suite, review of M6 (security: file permissions, payloads on disk) → you commit |
| 6 | you + me | M3 benchmark runs on the Arduino board; numbers into `docs/benchmarks.md` |
| 7 | **B** | **M4a WebSockets** and the in-process connection seam (session transport generic over the stream) |
| 7 | **A** | **M4b bridge** (`[[bridge]]`, ADR-085) on that seam; interop with Mosquitto and a second Kestrel |
| 8 | me | merge, full suite, review of M4 → you commit |
| 9 | me | docs (guides: admin, monitoring, persistence, WebSockets, bridging, SDK), CHANGELOG, version bump, README table |
| 10 | you | `.deb`/systemd test on Linux, release dry run, tag `v0.2.0`, announce |

Reviews: one per merge point, critical/major only, one fix round (as before).

**File ownership.** Writer A: `sdk/` (new: adapters and examples),
`crates/kestrel-client/**`, `crates/kestrel-codec/**`, the client commands in
`crates/kestrel-mqtt/src/cmd/` (`pub`, `sub`, `conn`, `health`, `bench`, the
new remote `admin` subcommands). Writer B: `crates/kestrel-core/**`,
`kestrel-session/**`, `kestrel-broker/**`, the rest of `kestrel-mqtt/**`
(`broker`, config, `admin passwd`), `dist/**`, workflows. `control.rs` is the
contract. ADRs: A from 072, B from 080 for round 1; for round 2, 084 and 085 are the contract and A writes from 090, B from 086.

## 3a. Config sections (contract for Writer B)

```toml
[persistence]            # M6, on by default (ADR-084)
# enabled = true
# path = "<state_dir>/kestrel.redb"
# sync = "interval"          # "interval" | "every-write" | "never"
# flush_interval = "1s"      # 100ms..=1h; only for sync = "interval"
# max_bytes = "64MiB"
# on_corrupt = "move-aside"  # or "fail"

[sys]                    # on by default
enabled = true
interval = "10s"         # at least 1s

[metrics]                # absent = off; needs the `metrics` build feature
bind = "127.0.0.1:9883"

[acl]
file = "/var/lib/kestrel/acl.toml"   # optional: editable over $CONTROL; excludes inline roles/users

[listener.websocket]     # M4
bind = "127.0.0.1:8884"
path = "/mqtt"
# allow_insecure_plain = true        # ws:// instead of wss://

[[bridge]]               # M4; refined before M4 starts
name = "cloud"
address = "mqtt.example.com:8883"
ca_file = "/etc/kestrel/cloud-ca.pem"
username = "gateway-7"
password_file = "/etc/kestrel/cloud.pw"
buffer_bytes = "4MiB"
topics = [ { pattern = "plant/+/telemetry", direction = "out", qos = 1, remote_prefix = "site-7/" } ]
```

## 4. Known items carried into 0.2.0

| Item | Where |
| --- | --- |
| docs.rs shows `kestrel-client` without its tokio adapter | `[package.metadata.docs.rs] all-features = true` (A) |
| Phase 6 review minors (docs/14 §7b): dummy hash parameters, `[auth]` not reloaded on SIGHUP, shared name space for cert/password users, anonymous clients share an owner, state dir not re-checked | B, alongside M2 (the admin `reload` touches the same code) |
| Phase 5 minors (docs/13 §7): sub stdout blocking, adapter deadlock note, `max_transmit_buffer`, zero options, `KESTREL_LOG` filters | A with M5 (client core) |
| DDS research (2026-12-01): recommendation dust_dds/RustDDS behind a backend trait, spike in Phase 10.1 | me: record in docs/08 + Q7 notes |

## 5. What I need from you, later

- The exact STM32U Nucleo model and how it gets on a network (most have no Ethernet or Wi-Fi: an add-on module or USB networking), and which STM32F board you have, if any.
- For M3: SSH access isn't needed; I'll hand you a script to run on the Arduino board and paste back the output (plus `uname -m`, `lscpu`, `free -h`).
- For M4: an upstream broker to bridge to in the interop test (a local Mosquitto is enough; a cloud account is optional).
