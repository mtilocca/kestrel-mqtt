# Configuration

Kestrel runs with safe defaults and no configuration file. To change
anything, write a TOML file. [`dist/kestrel.toml`](../../dist/kestrel.toml)
lists **every** setting with its default and an explanation; this page covers
how configuration works and the settings most people change.

## Where settings come from

Highest wins:

1. command-line flags (`kestrel broker --bind …`, `--log-level`, `--log-format`, `-v`);
2. environment variables (`KESTREL_*`, below);
3. the configuration file;
4. built-in defaults.

The file is `--config <path>` (or `-c`), else `$KESTREL_CONFIG`, else
`/etc/kestrel/kestrel.toml` if it exists, else none.

## Check before you start

```sh
kestrel broker check-config -c kestrel.toml
```

It prints the **effective** configuration (your file plus defaults), the
users and ACL counts, and the total of the memory budgets. A mistake is
reported with its line and column, and the exit code is 2:

```text
kestrel: configuration error: kestrel.toml:7:1: unknown field `max_conections`, expected one of …
```

Values that would make memory unbounded (a budget or a limit of 0, an
"unlimited" setting) are refused too.

## Values

| Kind | Examples |
| --- | --- |
| Sizes | `"256KiB"`, `"32MiB"`, `"1GiB"`, or a number of bytes |
| Durations | `"500ms"`, `"10s"`, `"5m"`, `"1h"`, `"1d"` |
| Rates | `"50/10s"` (50 per 10 seconds) |
| Addresses | `"127.0.0.1:8883"`, `"0.0.0.0:8883"`, `"[::1]:8883"` |

## Environment variables

| Variable | Setting |
| --- | --- |
| `KESTREL_CONFIG` | path of the configuration file |
| `KESTREL_BIND` | `listener.bind` (the TLS listener), e.g. `0.0.0.0:8883` |
| `KESTREL_STATE_DIR` | `state_dir`: where development credentials live |
| `KESTREL_LOG` | `log.level`: `error`, `warn`, `info`, `debug`, `trace` |
| `KESTREL_LOG_FORMAT` | `log.format`: `text` or `json` |
| `KESTREL_WORKER_THREADS` | `runtime.worker_threads` (0 = one per CPU core, 1 = single-threaded) |
| `KESTREL_MAX_CONNECTIONS` | `limits.max_connections` |
| `KESTREL_MAX_CONNECTIONS_PER_IP` | `limits.max_connections_per_ip` |
| `KESTREL_MAX_CONNECTION_RATE_PER_IP` | `limits.max_connection_rate_per_ip`, e.g. `200/10s` |

The last two matter behind Docker port publishing or NAT, where many clients
share one address.

## The sections

| Section | What it controls |
| --- | --- |
| top level `state_dir` | development credentials (default `/var/lib/kestrel`, `$STATE_DIRECTORY` under systemd, else `~/.local/state/kestrel`) |
| `[listener]` | `bind`: the TLS listener (default `127.0.0.1:8883`) |
| `[listener.plain]` | an optional plain-TCP listener; needs `allow_insecure_plain = true` |
| `[tls]` | certificate and key, minimum TLS version, client certificates (mTLS), CRLs, certificate identity |
| `[auth]` | password file, anonymous access, password-check concurrency, failed-login backoff |
| `[acl]` | roles, users, rules: [access control](#access-control) |
| `[limits]` | connections, rates, packet and topic sizes, keep-alive, timeouts |
| `[memory]` | broker-wide byte budgets and the `memory_target` warning |
| `[outbox]`, `[sessions]`, `[retained]`, `[wills]` | per-client queues, persistent sessions, retained store, pending Wills |
| `[sys]`, `[metrics]` | [monitoring](#monitoring): `$SYS` statistics and the Prometheus endpoint |
| `[persistence]` | what survives a restart, how often it is written: [persistence](#persistence) |
| `[log]` | level and format (text or JSON on stderr) |
| `[runtime]` | worker threads, shutdown grace period |

## Access control

Deny by default: a user may do only what one of its roles allows.

```toml
[[acl.role]]
name = "sensor"
rules = [
  { allow = "write", topic = "devices/%u/telemetry/#" },   # %u = the user name
  { allow = "read",  topic = "devices/%u/cmd/#" },
]

[[acl.role]]
name = "dashboard"
rules = [
  { allow = "read", topic = "devices/+/telemetry/#" },
  { deny = true,   topic = "devices/+/telemetry/private/#" },
]

[[acl.user]]
name = "sensor-7"
roles = ["sensor"]

[[acl.user]]
name = "grafana"
roles = ["dashboard"]

[[acl.user]]
name = "ops"
roles = ["admin"]          # built in: everything, $SYS included
```

- `allow` is `read` (subscribe and receive), `write` (publish, Wills
  included) or `readwrite`; `deny = true` wins over any allow.
- Patterns use `+` and `#`; `%u` is the user name and `%c` the client id. A
  value containing `/`, `+`, `#` or starting with `$` never matches, so a
  user can't escape its own level. Prefer `%u`: with passwords the client
  chooses its client id.
- `+` and `#` never match topics starting with `$`; `$SYS/…` needs an
  explicit rule (or the `admin` role).
- A subscription must fit inside an allowed `read` pattern. A deny that only
  overlaps it doesn't refuse the subscription; the denied messages are just
  never delivered.
- Rules are checked again at every delivery, so after a change (and a
  reload) stored and queued messages follow the new rules.
- Rights on `$CONTROL/kestrel/v1/…` can be given per role like any topic, but
  **write access to `acl/set` or `users/set-password` is the same as full
  admin**: whoever can call them can give themselves every right or take over
  any user, so the broker. Delegate only the read-only commands
  (`clients/list`, `sessions/list`, `stats`) to non-admin roles.
- With the broker running, manage users with `kestrel admin users …`; the
  offline `kestrel admin passwd` has no lock shared with the running broker
  and is for a stopped broker or first setup.
- No user name is special: a user called `admin` gets nothing unless a rule
  gives it the role.

## Monitoring

**`$SYS` topics.** The broker publishes its statistics, retained, on
`$SYS/kestrel/…` (`version`, `uptime_seconds`, `clients/connected`,
`messages/received_total`, `memory/rss_bytes`, and so on: 22 topics) and
refreshes them every `[sys] interval` (default `"10s"`, at least 1 s;
`enabled = false` turns them off). Only users with the `admin` role, or an
explicit rule such as `{ allow = "read", topic = "$SYS/kestrel/#" }`, can read
them (`#` and `+` never match `$` topics). Nobody can publish there.

**Prometheus.** Off unless you set `[metrics] bind`:

```toml
[metrics]
bind = "127.0.0.1:9883"
```

`GET /metrics` then returns the same numbers in the Prometheus text format
(`kestrel_clients_connected`, `kestrel_messages_sent_total`, …). There is no
authentication: keep it on loopback or behind a firewall (the broker warns
about any other address). The release binaries, `.deb` packages and Docker
image include the endpoint; a build from source needs
`cargo build --release --features metrics`.

## Persistence

On by default: Kestrel writes **retained messages**, **persistent sessions**
(Session Expiry > 0: subscriptions, queued QoS 1/2 messages, in-flight QoS
state, owner) and **pending delayed Wills** to one file,
`<state_dir>/kestrel.redb` (mode 0600), and loads it before it accepts the
first connection. A restart, a power cut or `kill -9` loses at most the last
`flush_interval` (1 s) of changes; `systemctl stop`/SIGTERM loses nothing.

What is **not** stored: QoS 0 messages, sessions with Session Expiry 0,
statistics, login throttling, connections. A client that is *connected* when
the broker is killed loses the QoS 1/2 messages that were on the wire to it
(in its window and outbox); once it disconnects, its state is stored.

After a restart, time that passed counts: a session that would have expired,
a retained message whose Message Expiry Interval ran out and a Will whose
delay ended while the broker was down behave as if the broker had been up
(the Will is published right after start). If the clock is *earlier* than
when the file was written (a gateway without a battery clock booting in
1970), the downtime counts as zero and a warning is logged: nothing expires
because of a wrong clock. A session whose user was deleted from the password
file while the broker was down is removed at start.

```toml
[persistence]
enabled = true            # false: nothing is written, nothing survives
# path = "/var/lib/kestrel/kestrel.redb"   # default: <state_dir>/kestrel.redb
sync = "interval"         # or "every-write", "never"
flush_interval = "1s"     # 100ms..=1h
max_bytes = "64MiB"       # 1MiB..=64GiB
on_corrupt = "move-aside" # or "fail"
```

| `sync` | Behaviour | Use it when |
| --- | --- | --- |
| `"interval"` (default) | one durable commit per `flush_interval`; a crash loses at most that interval | most gateways |
| `"every-write"` | a commit after every change (changes arriving while a commit runs are merged into the next one); nothing is lost on a crash | the data is precious and writes are rare |
| `"never"` | commits are not forced to disk; the operating system decides. A durable commit still happens at least once a minute and at shutdown | SD cards, eMMC, anything with limited write cycles |

**Flash and SD-card wear.** Every commit rewrites database pages. A topic
published 100 times a second costs one write per `flush_interval`, not 100,
but a busy broker on an SD card still writes every second. On flash storage
use `sync = "never"` or a longer `flush_interval` (`"30s"`, `"5m"`), or put
`state_dir` on a `tmpfs` if you don't need the data to survive a power cut.
Watch `$SYS/kestrel/persistence/bytes` and `last_flush_age_seconds`.

**Size.** `max_bytes` caps the file. At the cap, new changes are not stored
(counted in `persistence/dropped_total`, one WARN in the log) while the
broker keeps serving from memory; what was stored earlier stays as it was.
The file is compacted at startup when it holds much more free space than
data. The memory the database itself uses (a 4 MiB cache) is part of the
startup memory summary.

**Disk problems never stop the broker.** A failed write (disk full, I/O
error) logs one ERROR, is counted in `persistence/errors_total`, and is
retried at the next flush; the broker keeps working from memory. A file that
cannot be read at start is moved to `kestrel.redb.corrupt-<unix time>` and
the broker starts empty with an ERROR; with `on_corrupt = "fail"` it refuses
to start instead. A file written by a **newer** Kestrel is always refused,
never touched. A second broker on the same state directory is refused too
(the file is locked).

Monitoring: `$SYS/kestrel/persistence/{enabled,errors_total,bytes,
last_flush_age_seconds,dropped_total}` (and `kestrel_persistence_…` in
Prometheus; `kestrel admin stats` prints them). `last_flush_age_seconds`
stays near 0; if it keeps growing, writes are failing.

The file contains message payloads in clear text: see
[security](security.md#6-data-on-disk).

## Reloading

`kill -HUP <pid>` (or `systemctl reload kestrel`) re-reads the file and
reloads **certificates, CRLs, the password file and the ACL** without
dropping connections. Everything is checked first; if anything is wrong, the
old configuration stays in use and the error is logged. Listener addresses,
limits, budgets, `[persistence]` and `[auth]` settings need a restart.

## Memory

At startup (and in `check-config`) Kestrel prints the sum of its memory
budgets: the most it can use, not what it uses (an idle broker needs a few
MB). The defaults add up to about 206 MiB for 1,000 connections (4 MiB of
that is the persistence database's cache). On a smaller
device, lower `limits.max_connections` and the `[memory]` budgets until the
total fits; `memory.memory_target` makes Kestrel warn when it doesn't.
