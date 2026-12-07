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
| Q17 SDK boards | **ESP32-C3/C6** (RISC-V), **ESP32-S3** (Xtensa), **STM32 F, H and U** families |
| Benchmark hardware | the user's **Arduino board (16 GB RAM, Linux)**, with Kestrel's memory capped by cgroups at 256 MB and 512 MB to mimic gateways; plus the same runs in Docker on the Mac for regression tracking |
| Scope control | two tracks, five milestones, each merged and committed on its own; if one runs long, it moves to 0.3.0 rather than delaying the others |

## 2. Milestones

| # | Milestone | Contents | Exit criteria |
| --- | --- | --- | --- |
| M1 | **Observability** | `$SYS/kestrel/…`: version, uptime, clients (connected, max, refused), messages and bytes in/out, dropped/denied, retained, sessions, memory (RSS + budget use); published every `sys_interval` (default 10 s); deny-by-default (only `admin` or an explicit rule). Prometheus endpoint (feature `metrics`, `127.0.0.1:9883`, no auth beyond binding) | values correct under load in tests; `$SYS` invisible to non-admins; Prometheus output parses |
| M2 | **Admin** | `$CONTROL/kestrel/v1/<command>` with JSON request/response: `clients.list`, `clients.kick`, `sessions.list/delete`, `users.add/delete/list/passwd`, `acl.get/set`, `reload`, `stats`. Every change audited in the log. `kestrel admin` subcommands over TLS. Changes persist to the password file / config (atomic writes) | each command tested end to end over TLS with the admin role; a non-admin gets `0x87`; audit lines present |
| M3 | **Benchmarks** | `kestrel bench`: N publishers / M subscribers, payload, QoS, rate, duration → throughput, p50/p99/p999 latency (HDR histogram), CPU, RSS. `docs/benchmarks.md` with numbers on the Arduino board (cgroup 256 MB / 512 MB) and Docker on the Mac; comparison run against Mosquitto on the same board | reproducible numbers recorded; memory stays inside the budget under the heaviest run |
| M4 | **Connectivity** | WebSockets listener (`[listener.websocket]`, `wss` default, `allow_insecure_plain` for `ws`); bridge (`[[bridge]]`: remote address, TLS/CA/credentials or client cert, topic mappings with direction, QoS, prefix rewrite, store-and-forward budget, reconnect backoff; loop prevention); bridge state in `$SYS` | interop: MQTT.js over `wss`; bridge to Mosquitto and to a second Kestrel both ways, offline buffering, reconnect; no loops |
| M5 | **Embedded SDK** | `kestrel-client` adapters: `embassy-net` (all boards), ESP-IDF / `esp-hal` networking; examples: ESP32-C3/C6 (esp-hal + embassy), ESP32-S3 (Xtensa toolchain via espup), STM32 F/H (embassy-stm32 + Ethernet), STM32U (Wi-Fi module or USB/Ethernet adapter: decided per board); TLS on device via `embedded-tls` where it fits, documented RAM/flash per example; CI builds every example target; hardware-in-the-loop by hand against a real Kestrel | each example builds in CI; each runs on the real board, connects over TLS with a password, publishes and subscribes; RAM/flash table published |

C API (`cbindgen` static library) stays for 0.3.0, so the SDK lands first for
Rust firmware.

## 3. Work split (Writer A = client/SDK side, Writer B = broker side)

| Step | Who | What |
| --- | --- | --- |
| 0 | me | contract: `$SYS` and `$CONTROL` topic/JSON schemas, `RouterStats` fields, config sections (`[sys]`, `[metrics]`, `[listener.websocket]`, `[[bridge]]`), ADR-071; you commit |
| 1 | B | M1 Observability, then M2 Admin (broker side) |
| 1 | A | M5 Embedded SDK (adapters, examples, CI targets) and `kestrel admin` client commands for M2 |
| 2 | me | merge, tests, review of M1+M2 → you commit (release candidate milestone 1) |
| 3 | B | M4 Connectivity (WebSockets, bridge); A: bridge client side if needed, `kestrel bench` (M3 tool) |
| 4 | you + me | M3 benchmark runs on the Arduino board (I prepare the scripts; you run them on the board) |
| 5 | me | merge, full suite, docs (guides: admin, monitoring, bridging, SDK), CHANGELOG |
| 6 | you | dry run, tag `v0.2.0` |

Reviews: one per merge point, critical/major only, one fix round (as before).

## 4. Known items carried into 0.2.0

| Item | Where |
| --- | --- |
| docs.rs shows `kestrel-client` without its tokio adapter | `[package.metadata.docs.rs] all-features = true` (A) |
| `.deb` maintainer field is a placeholder | you decide an address; B updates `[package.metadata.deb]` |
| Phase 6 review minors (docs/14 §7b): dummy hash parameters, `[auth]` not reloaded on SIGHUP, shared name space for cert/password users, anonymous clients share an owner, state dir not re-checked | B, alongside M2 (the admin `reload` touches the same code) |
| Phase 5 minors (docs/13 §7): sub stdout blocking, adapter deadlock note, `max_transmit_buffer`, zero options, `KESTREL_LOG` filters | A with M5 (client core) |
| DDS research (2026-12-01): recommendation dust_dds/RustDDS behind a backend trait, spike in Phase 10.1 | me: record in docs/08 + Q7 notes |

## 5. What I need from you, later

- The exact STM32 board models (e.g. Nucleo-F429ZI, Nucleo-H743ZI, B-U585I-IOT02A) and which network each uses.
- For M3: SSH access isn't needed; I'll hand you a script to run on the Arduino board and paste back the output (plus `uname -m`, `lscpu`, `free -h`).
- For M4: an upstream broker to bridge to in the interop test (a local Mosquitto is enough; a cloud account is optional).
